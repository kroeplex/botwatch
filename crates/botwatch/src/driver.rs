//! The source driver: it turns a poller, which only polls, into a source, and owns what
//! every polling source shares: pacing, by activity too, prompts to poll at once, the capped
//! delay, one-pass mode, counting transient failures and outages into `botwatch.source_down`,
//! saying when a broken source works again, and finding where a fresh source starts.

use std::future::Future;
use std::time::Duration;

use futures::future::BoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::time::Instant;

use crate::delay::Delay;
use crate::delay::Held;
use crate::source;
use crate::source::BoxError;
use crate::source::Changes;
use crate::source::Next;
use crate::source::Source;
use crate::source::SourceError;
use crate::source::Step;
use crate::source::Update;
use crate::time::Time;

/// How many transient failures in a row report a source down.
pub const DOWN_AFTER: u32 = 3;

/// What one poll found: the events to report, the state to save with them, and when the
/// source was last active.
#[derive(Clone, Debug, PartialEq)]
pub struct Polled<S, E> {
    /// The state after these events, holding nothing.
    pub state: S,

    /// What's new since the state last saved, in source order.
    pub events: Vec<E>,

    /// When the source was last active, such as when its newest message was posted, for a
    /// poller paced by its activity.
    pub active_at: Option<Time>,
}

/// What a poll that doesn't list what's new found: whether there's anything, and the state
/// to save with it.
#[derive(Clone, Debug, PartialEq)]
pub struct Detected<S> {
    /// The state, holding nothing.
    pub state: S,

    /// Whether there's anything new since the state last saved.
    pub is_new: bool,
}

/// Why a poll failed.
#[derive(Debug, thiserror::Error)]
pub enum PollError {
    /// It may succeed next time, as when a command exits non-zero. Counted, and reported as
    /// `botwatch.source_down` at [`DOWN_AFTER`] in a row. It fails a one-pass source.
    #[error("{0}")]
    Transient(BoxError),

    /// An API it reads is down: a call's retries ran out. Reported as `botwatch.source_down`
    /// at once, once per run of failed polls, which a poll that succeeds ends. A one-pass
    /// source polls again at its pace, since its look isn't finished.
    #[error("{0}")]
    Down(BoxError),

    /// As [`Self::Down`], for an outage that another source reports, such as of a page that
    /// sources share, so this one never reports it.
    #[error("{0}")]
    SharedDown(BoxError),

    /// It fails the source.
    #[error("{0}")]
    Fatal(BoxError),
}

impl PollError {
    /// Whether it's an outage, which leaves a one-pass source's look unfinished.
    pub fn is_outage(&self) -> bool {
        matches!(self, Self::Down(_) | Self::SharedDown(_))
    }
}

/// A source that polls: the driver calls `poll` at its pace, and decides what to deliver.
pub trait Poller: Send {
    /// Its state, which records when it started holding events back.
    type State: Clone + DeserializeOwned + Held + PartialEq + Send + Serialize + Sync;

    /// Its events.
    type Event: Clone + Send + Serialize;

    /// How often, at most, the driver saves progress that has no events, such as past records
    /// that don't match; zero saves it at once.
    fn checkpoint_interval(&self) -> Duration {
        Duration::ZERO
    }

    /// Polls once, returning what's new since `saved`, the state last delivered, and the
    /// state to save with it.
    fn poll(
        &mut self,
        saved: &Self::State,
    ) -> impl Future<Output = Result<Polled<Self::State, Self::Event>, PollError>> + Send;

    /// Polls once without listing what's new since `saved`, as the driver does when it would
    /// only hold it, under a delay that isn't yet due. By default, a full poll.
    fn detect(
        &mut self,
        saved: &Self::State,
    ) -> impl Future<Output = Result<Detected<Self::State>, PollError>> + Send {
        async move {
            let polled = self.poll(saved).await?;

            Ok(Detected {
                state: polled.state,
                is_new: !polled.events.is_empty(),
            })
        }
    }

    /// What it does to the sources beside it, for the driver to hand the run with an update:
    /// asked for with its start, and after each full poll. By default, nothing.
    fn changes(&mut self) -> Changes<Self::State> {
        Changes::default()
    }

    /// Tells the poller that the run has saved what its last poll found, so a poller that keeps
    /// what it has read since its last update can let it go.
    fn saved(&mut self) {}

    /// Resolves once something prompts a poll before the pace has one due, such as a push
    /// hint that the source has changed; by default, never. The driver then polls at once.
    fn prompted(&mut self) -> impl Future<Output = ()> + Send {
        std::future::pending()
    }

    /// How long after a poll ends the next starts, from `paced`, the driver's pace by the
    /// poller's activity; by default, `paced`. A Slack source stretches it to its doorbell's
    /// safety net while that's up.
    fn pace(&self, paced: Duration) -> Duration {
        paced
    }
}

/// How a driver paces a poller while it's active, by when each poll says it last was.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Active {
    /// How long after a poll ends the next starts while it's active, if sooner than the poll
    /// interval.
    pub poll_interval: Duration,

    /// How long it stays active after it last was.
    pub window: Duration,
}

/// How a driver paces its poller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Pacing {
    /// How long after a poll ends the next starts, while it isn't active.
    pub poll_interval: Duration,

    /// How it's paced while active, for a poller paced by its activity.
    pub active: Option<Active>,

    /// The capped delay.
    pub delay: Delay,

    /// Whether to make one poll and end, for a peek.
    pub once: bool,
}

impl Pacing {
    /// How long after a poll ends the next starts, for a poller last active at `active_at`:
    /// the active poll interval, if it's the shorter, while `active_at` is within the active
    /// window of `now`, and the poll interval otherwise. An `active_at` after `now`, as clock
    /// skew can make one, counts as just now.
    pub fn interval(&self, active_at: Option<Time>, now: Time) -> Duration {
        let active = self
            .active
            .filter(|active| active_at.is_some_and(|at| now.since(at) < active.window));

        active.map_or(self.poll_interval, |active| {
            self.poll_interval.min(active.poll_interval)
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Starting,
    Polling { is_first: bool },
    Ended,
}

/// An update a driven `P` delivers.
type DriverUpdate<P> = Update<<P as Poller>::State, <P as Poller>::Event>;

/// A step of a driven `P`.
type DriverStep<P> = Step<<P as Poller>::State, <P as Poller>::Event>;

/// A source's run of failed polls: how many transient failures in a row, and whether it has
/// been reported down.
#[derive(Debug, Default)]
struct Failures {
    count: u32,
    is_down: bool,
}

impl Failures {
    /// Records a poll that failed with `error`, in one-pass mode if `once`, and logs it. It
    /// returns the step that says why the source is down at the failure that makes it so, once
    /// per run of them, and for a source the run follows, if `is_followed`, the step that says
    /// how each other poll failed. It fails the source on an error that isn't transient, or in
    /// one-pass mode on one that isn't an outage.
    fn fail<S, E>(
        &mut self,
        error: PollError,
        once: bool,
        is_followed: bool,
    ) -> Result<Option<Step<S, E>>, SourceError> {
        let (error, is_due) = match error {
            PollError::Transient(error) if !once => {
                self.count += 1;

                (error, self.count >= DOWN_AFTER)
            }
            PollError::Down(error) => (error, true),
            PollError::SharedDown(error) => (error, false),
            PollError::Transient(error) | PollError::Fatal(error) => {
                return Err(SourceError::Failed(error));
            }
        };

        let message = source::chain(&*error);
        let is_newly_down = is_due && !self.is_down;

        tracing::warn!("{message}");
        self.is_down = self.is_down || is_due;

        let step = if is_newly_down {
            Some(Step::Down(message))
        } else {
            is_followed.then_some(Step::Failing(message))
        };

        Ok(step)
    }
}

/// A poller driven as a source.
pub struct Driver<P: Poller> {
    poller: P,
    pacing: Pacing,

    /// The state last delivered, which the run saves before it calls `next` again.
    saved: P::State,

    phase: Phase,
    failures: Failures,

    /// Whether the run is owed word of its next poll that succeeds.
    is_followed: bool,

    /// What the poll that gave the run that word found, to deliver next.
    ready: Option<DriverUpdate<P>>,

    /// What the poller does to the sources beside it, to go with the next update.
    changes: Changes<P::State>,

    /// Whether the poller is owed a `saved` once the run saves the last update.
    is_owed_saved: bool,

    checkpointed_at: Instant,

    /// When the last poll ended.
    polled_at: Instant,

    /// How long after the last poll ended the next starts, by the poller's activity then.
    interval: Duration,

    /// Whether its start was itself a poll, as a found baseline is, so that the next waits
    /// its interval, and a one-pass source makes no other.
    is_start_polled: bool,
}

impl<P: Poller> Driver<P> {
    /// A source that delivers `start` as its first checkpoint, and then polls `poller`.
    pub fn new(poller: P, pacing: Pacing, start: P::State) -> Self {
        Self {
            poller,
            pacing,
            saved: start,
            phase: Phase::Starting,
            failures: Failures::default(),
            is_followed: false,
            ready: None,
            changes: Changes::default(),
            is_owed_saved: false,
            checkpointed_at: Instant::now(),
            polled_at: Instant::now(),
            interval: pacing.poll_interval,
            is_start_polled: false,
        }
    }

    /// Whether a poll at `now` reports what it finds: at once without a delay, or as what's
    /// held falls due. Otherwise it only learns whether there's anything new to hold.
    fn is_reporting(&self, now: Time) -> bool {
        let held_since = self.saved.held_since();

        if held_since.is_some() {
            self.pacing.delay.is_due(held_since, now)
        } else {
            !self.pacing.delay.is_on()
        }
    }

    /// A checkpoint of `state`, if it's progress and one is allowed, or if changes to the
    /// sources beside it wait for an update to go with.
    fn progress(&self, state: P::State) -> Option<DriverUpdate<P>> {
        let may_checkpoint = self.checkpointed_at.elapsed() >= self.poller.checkpoint_interval();
        let is_progress = state != self.saved && may_checkpoint;

        (is_progress || !self.changes.is_empty()).then(|| Update::checkpoint(state))
    }

    /// What a full poll delivers: what it found, or a checkpoint of progress.
    fn report(&self, polled: Polled<P::State, P::Event>) -> Option<DriverUpdate<P>> {
        let state = polled.state.with_held_since(None);

        if self.saved.held_since().is_some() || !polled.events.is_empty() {
            Some(Update {
                events: polled.events,
                state,
            })
        } else {
            self.progress(state)
        }
    }

    /// What a poll that only detected delivers, from `now`: nothing while holding, or else the
    /// checkpoint that starts holding, or a checkpoint of progress.
    fn hold(&self, detected: Detected<P::State>, now: Time) -> Option<DriverUpdate<P>> {
        if self.saved.held_since().is_some() {
            None
        } else if detected.is_new {
            Some(Update::checkpoint(
                self.saved.clone().with_held_since(Some(now)),
            ))
        } else {
            self.progress(detected.state.with_held_since(None))
        }
    }

    /// Polls once, in full or only to detect, as decided before polling, so that a deadline
    /// passing during the poll can't report one that didn't list.
    async fn poll_once(&mut self) -> Result<Option<DriverUpdate<P>>, PollError> {
        let now = Time::now();

        let update = if self.is_reporting(now) {
            let polled = self.poller.poll(&self.saved).await?;
            self.interval = self.pacing.interval(polled.active_at, Time::now());
            self.changes = self.poller.changes();

            self.report(polled)
        } else {
            let detected = self.poller.detect(&self.saved).await?;

            self.hold(detected, now)
        };

        Ok(update)
    }

    /// Records `update` as delivered, and wraps it.
    fn deliver(&mut self, update: DriverUpdate<P>) -> DriverStep<P> {
        self.saved = update.state.clone();
        self.checkpointed_at = Instant::now();
        self.is_owed_saved = self.saved.held_since().is_none();

        Step::Update(update)
    }

    /// The step a poll's outcome makes, if any: an update, or the failure that reports the
    /// source down, or, for a source the run follows, how the poll went, ahead of its update.
    /// In one-pass mode any failure but an outage fails the source.
    fn step_after(
        &mut self,
        polled: Result<Option<DriverUpdate<P>>, PollError>,
    ) -> Result<Option<DriverStep<P>>, SourceError> {
        match polled {
            Ok(update) => {
                self.failures = Failures::default();

                let step = if std::mem::take(&mut self.is_followed) {
                    self.ready = update;

                    Some(Step::Up)
                } else {
                    update.map(|update| self.deliver(update))
                };

                Ok(step)
            }
            Err(error) => self
                .failures
                .fail(error, self.pacing.once, self.is_followed),
        }
    }

    /// Waits until the next poll is due: the interval after the last poll ended, or sooner
    /// while it holds events, as they fall due, or once the poller is prompted.
    async fn wait_for_poll(&mut self) {
        let interval = self.poller.pace(self.interval);
        let paced = (self.polled_at + interval).saturating_duration_since(Instant::now());
        let wait = self
            .pacing
            .delay
            .wait(self.saved.held_since(), paced, Time::now());

        // A prompt due with the pace wins, as a doorbell's ring does over its safety net.
        tokio::select! {
            biased;

            () = self.poller.prompted() => {}
            () = tokio::time::sleep(wait) => {}
        }
    }

    /// Polls at its pace until there's a step to take, or a one-pass source has made its
    /// look, which a poll an outage fails doesn't.
    async fn poll_until_step(&mut self, mut is_first: bool) -> Next<P::State, P::Event> {
        loop {
            if !is_first {
                self.wait_for_poll().await;
            }

            is_first = false;

            let polled = self.poll_once().await;
            self.polled_at = Instant::now();

            let is_ending = self.pacing.once && !polled.as_ref().is_err_and(PollError::is_outage);
            let step = self.step_after(polled);

            self.phase = if is_ending {
                Phase::Ended
            } else {
                Phase::Polling { is_first: false }
            };

            match step {
                Ok(None) if !is_ending => {}
                Ok(step) => break Ok(step.unwrap_or(Step::Done)),
                Err(error) => break Err(error),
            }
        }
    }
}

impl<P: Poller> Source for Driver<P> {
    type State = P::State;

    type Event = P::Event;

    async fn next(&mut self) -> Next<P::State, P::Event> {
        if let Some(update) = self.ready.take() {
            return Ok(self.deliver(update));
        }

        match self.phase {
            Phase::Starting => {
                self.phase = match (self.is_start_polled, self.pacing.once) {
                    (true, true) => Phase::Ended,
                    (true, false) => Phase::Polling { is_first: false },
                    (false, _) => Phase::Polling { is_first: true },
                };

                self.changes = self.poller.changes();

                Ok(Step::Update(Update::checkpoint(self.saved.clone())))
            }
            Phase::Polling { is_first } => self.poll_until_step(is_first).await,
            Phase::Ended => Ok(Step::Done),
        }
    }

    fn changes(&mut self) -> Changes<P::State> {
        std::mem::take(&mut self.changes)
    }

    fn saved(&mut self) {
        if self.is_owed_saved {
            self.is_owed_saved = false;
            self.poller.saved();
        }
    }

    fn follow(&mut self) {
        self.is_followed = true;
    }
}

/// Why a deferred source's start, or one try at it, built no driver.
enum Unstarted<P: Poller> {
    /// It fails the source.
    Failed(SourceError),

    /// An API it reads is down, as `error` says, and `again` is the next try, at the source's
    /// pace.
    Down {
        error: PollError,
        again: Building<P>,
    },
}

/// A deferred source's start, under way: its driver, once built.
type Building<P> = BoxFuture<'static, Result<Driver<P>, Unstarted<P>>>;

/// One try, after `wait`, at finding a fresh source's start with `find`, and the driver of the
/// poller that `poller` makes for it, or, while an API it reads is down, the outage and the
/// next try, at `pacing`'s interval.
fn try_finding<P, F, Fut, M>(mut find: F, poller: M, pacing: Pacing, wait: Duration) -> Building<P>
where
    P: Poller + 'static,
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = Result<P::State, PollError>> + Send + 'static,
    M: FnOnce(&P::State) -> P + Send + 'static,
{
    Box::pin(async move {
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }

        match find().await {
            Ok(start) => Ok(Driver::new(poller(&start), pacing, start)),
            Err(error @ (PollError::Down(_) | PollError::SharedDown(_))) => {
                let again = try_finding(find, poller, pacing, pacing.poll_interval);

                Err(Unstarted::Down { error, again })
            }
            Err(PollError::Transient(error) | PollError::Fatal(error)) => {
                Err(Unstarted::Failed(SourceError::Failed(error)))
            }
        }
    })
}

/// A source whose driver is built as it first starts, from its saved state, or else from the
/// state it finds, for a poller whose fresh start needs a look at its source, such as where a
/// file ends. Dropped mid-start, its next call resumes the start.
pub struct Deferred<P: Poller> {
    building: Option<Building<P>>,
    driver: Option<Driver<P>>,

    /// Its start's run of failed tries.
    failures: Failures,

    /// Whether the run follows it, which its driver is told once it's built.
    is_followed: bool,

    /// Whether it makes one look, for a peek.
    once: bool,
}

impl<P: Poller + 'static> Deferred<P> {
    /// A source whose driver `building` builds, paced by `pacing`.
    fn of(building: Building<P>, pacing: Pacing) -> Self {
        Self {
            building: Some(building),
            driver: None,
            failures: Failures::default(),
            is_followed: false,
            once: pacing.once,
        }
    }

    /// A source as [`Self::new`] builds it, whose found start counts as its first poll when
    /// `is_found_polled`.
    fn build<F, M>(
        start: Option<P::State>,
        find: F,
        poller: M,
        pacing: Pacing,
        is_found_polled: bool,
    ) -> Self
    where
        F: Future<Output = Result<P::State, SourceError>> + Send + 'static,
        M: FnOnce(&P::State) -> P + Send + 'static,
    {
        let building = async move {
            let (start, is_found) = match start {
                Some(start) => (start, false),
                None => (find.await.map_err(Unstarted::Failed)?, true),
            };

            let mut driver = Driver::new(poller(&start), pacing, start);
            driver.is_start_polled = is_found && is_found_polled;

            Ok(driver)
        };

        Self::of(Box::pin(building), pacing)
    }

    /// A source that starts from `start`, or without one, from what `find` finds as it first
    /// starts, polling the poller `poller` makes for its starting state.
    pub fn new<F, M>(start: Option<P::State>, find: F, poller: M, pacing: Pacing) -> Self
    where
        F: Future<Output = Result<P::State, SourceError>> + Send + 'static,
        M: FnOnce(&P::State) -> P + Send + 'static,
    {
        Self::build(start, find, poller, pacing, false)
    }

    /// As [`Self::new`], for a poller whose found start is a poll of its own, such as a
    /// policy's baseline: from it, the next poll waits its interval, and a one-pass source
    /// makes no other.
    pub fn found_as_poll<F, M>(start: Option<P::State>, find: F, poller: M, pacing: Pacing) -> Self
    where
        F: Future<Output = Result<P::State, SourceError>> + Send + 'static,
        M: FnOnce(&P::State) -> P + Send + 'static,
    {
        Self::build(start, find, poller, pacing, true)
    }

    /// As [`Self::new`], for a poller whose start is found through an API that can be down:
    /// each call of `find` is one try. A try that an outage fails is reported as a poll's
    /// is, and the source tries again at its pace, in one-pass mode too.
    pub fn retrying<F, Fut, M>(start: Option<P::State>, find: F, poller: M, pacing: Pacing) -> Self
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<P::State, PollError>> + Send + 'static,
        M: FnOnce(&P::State) -> P + Send + 'static,
    {
        let building = match start {
            Some(start) => {
                let driver = Driver::new(poller(&start), pacing, start);

                Box::pin(async move { Ok(driver) })
            }
            None => try_finding(find, poller, pacing, Duration::ZERO),
        };

        Self::of(building, pacing)
    }

    /// Builds its driver, trying again while an API its start reads is down, unless a try
    /// has something to report first, such as the source down, as the step it returns.
    async fn start(&mut self) -> Result<Option<DriverStep<P>>, SourceError> {
        let mut down = None;

        while down.is_none()
            && let Some(building) = self.building.as_mut()
        {
            let built = building.await;

            self.building = None;

            match built {
                Ok(mut driver) => {
                    driver.is_followed = self.is_followed;
                    self.driver = Some(driver);
                }
                Err(Unstarted::Failed(error)) => return Err(error),
                Err(Unstarted::Down { error, again }) => {
                    self.building = Some(again);
                    down = self.failures.fail(error, self.once, self.is_followed)?;
                }
            }
        }

        Ok(down)
    }
}

impl<P: Poller + 'static> Source for Deferred<P> {
    type State = P::State;

    type Event = P::Event;

    async fn next(&mut self) -> Next<P::State, P::Event> {
        let down = self.start().await?;

        match (down, self.driver.as_mut()) {
            (Some(down), _) => Ok(down),
            (None, Some(driver)) => driver.next().await,
            (None, None) => Ok(Step::Done),
        }
    }

    fn changes(&mut self) -> Changes<P::State> {
        self.driver
            .as_mut()
            .map(Driver::changes)
            .unwrap_or_default()
    }

    fn saved(&mut self) {
        if let Some(driver) = self.driver.as_mut() {
            driver.saved();
        }
    }

    fn follow(&mut self) {
        match self.driver.as_mut() {
            Some(driver) => driver.follow(),
            None => self.is_followed = true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::VecDeque;
    use std::sync::Arc;

    use serde::Deserialize;
    use tokio::sync::Notify;

    #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
    struct Count {
        seen: u64,
        held_since: Option<Time>,
    }

    impl Held for Count {
        fn held_since(&self) -> Option<Time> {
            self.held_since
        }

        fn with_held_since(self, held_since: Option<Time>) -> Self {
            Self { held_since, ..self }
        }
    }

    /// How a scripted poll fails.
    #[derive(Clone, Copy, Debug)]
    enum Failure {
        Transient,
        Down,
        SharedDown,
        Fatal,
    }

    impl Failure {
        fn error(self) -> PollError {
            match self {
                Self::Transient => PollError::Transient("exit status 1".into()),
                Self::Down => PollError::Down("HTTP 503, after 5 retries".into()),
                Self::SharedDown => PollError::SharedDown("HTTP 502, after 5 retries".into()),
                Self::Fatal => PollError::Fatal("no such file".into()),
            }
        }
    }

    /// A poller that replays scripted results, each the number of events found or how it
    /// fails, and reports everything found since the state last saved, as active now when
    /// `is_active`. It counts its full polls, and it's prompted through `prompt`.
    struct Script {
        results: VecDeque<Result<u64, Failure>>,
        found: u64,
        polls: u32,
        is_active: bool,
        prompt: Arc<Notify>,
    }

    impl Script {
        fn new(results: Vec<Result<u64, Failure>>) -> Self {
            Self {
                results: results.into(),
                found: 0,
                polls: 0,
                is_active: false,
                prompt: Arc::new(Notify::new()),
            }
        }

        /// Plays the next scripted result, counting what it found.
        fn play(&mut self) -> Result<(), PollError> {
            match self.results.pop_front().unwrap_or(Ok(0)) {
                Ok(found) => {
                    self.found += found;

                    Ok(())
                }
                Err(failure) => Err(failure.error()),
            }
        }

        fn state(&self) -> Count {
            Count {
                seen: self.found,
                held_since: None,
            }
        }
    }

    impl Poller for Script {
        type State = Count;

        type Event = u64;

        async fn poll(&mut self, saved: &Count) -> Result<Polled<Count, u64>, PollError> {
            self.play()?;
            self.polls += 1;

            Ok(Polled {
                state: self.state(),
                events: (saved.seen..self.found).collect(),
                active_at: self.is_active.then(Time::now),
            })
        }

        async fn detect(&mut self, saved: &Count) -> Result<Detected<Count>, PollError> {
            self.play()?;

            Ok(Detected {
                state: self.state(),
                is_new: self.found > saved.seen,
            })
        }

        fn prompted(&mut self) -> impl Future<Output = ()> + Send {
            let prompt = Arc::clone(&self.prompt);

            async move { prompt.notified().await }
        }
    }

    fn pacing(delay: Duration, once: bool) -> Pacing {
        Pacing {
            poll_interval: Duration::from_millis(10),
            active: None,
            delay: Delay(delay),
            once,
        }
    }

    fn count(seen: u64) -> Count {
        Count {
            seen,
            held_since: None,
        }
    }

    fn driver(script: Vec<Result<u64, Failure>>, delay: Duration, once: bool) -> Driver<Script> {
        Driver::new(Script::new(script), pacing(delay, once), count(0))
    }

    /// A driver of `script`, paced by `pacing`, as active now when `is_active`.
    fn driven(
        script: Vec<Result<u64, Failure>>,
        pacing: Pacing,
        is_active: bool,
    ) -> Driver<Script> {
        let script = Script {
            is_active,
            ..Script::new(script)
        };

        Driver::new(script, pacing, count(0))
    }

    /// The driver's next step, which must be an update, saved as the run saves it.
    async fn next_update(driver: &mut Driver<Script>) -> Update<Count, u64> {
        match driver.next().await.unwrap() {
            Step::Update(update) => {
                driver.saved();

                update
            }
            other => panic!("not an update: {other:?}"),
        }
    }

    #[tokio::test]
    async fn next_starts_with_a_checkpoint_then_reports() {
        let mut driver = driver(vec![Ok(0), Ok(2)], Duration::ZERO, false);

        let first = next_update(&mut driver).await;
        let second = next_update(&mut driver).await;

        assert_eq!(
            first,
            Update::checkpoint(Count {
                seen: 0,
                held_since: None
            })
        );
        assert_eq!(second.events, vec![0, 1]);
        assert_eq!(second.state.seen, 2);
    }

    #[tokio::test]
    async fn next_holds_under_a_delay_then_reports_everything_found() {
        let mut driver = driver(vec![Ok(1), Ok(1)], Duration::from_millis(50), false);
        next_update(&mut driver).await;

        let hold = next_update(&mut driver).await;
        let report = next_update(&mut driver).await;

        assert!(hold.events.is_empty());
        assert!(hold.state.held_since.is_some());
        assert_eq!(report.events, vec![0, 1]);
        assert_eq!(
            report.state,
            Count {
                seen: 2,
                held_since: None
            }
        );
    }

    #[tokio::test]
    async fn next_reports_the_third_transient_failure_as_down() {
        let mut driver = driver(
            vec![
                Err(Failure::Transient),
                Err(Failure::Transient),
                Err(Failure::Transient),
                Ok(1),
            ],
            Duration::ZERO,
            false,
        );
        next_update(&mut driver).await;

        let down = driver.next().await.unwrap();
        let recovered = next_update(&mut driver).await;

        assert_eq!(down, Step::Down("exit status 1".to_owned()));
        assert_eq!(recovered.events, vec![0]);
    }

    #[tokio::test]
    async fn next_fails_on_a_fatal_error() {
        let mut driver = driver(vec![Err(Failure::Fatal)], Duration::ZERO, false);
        next_update(&mut driver).await;

        assert!(matches!(driver.next().await, Err(SourceError::Failed(_))));
    }

    #[tokio::test]
    async fn next_reports_an_outage_once_per_run_of_failed_polls() {
        let script = vec![
            Err(Failure::Down),
            Err(Failure::Down),
            Ok(1),
            Err(Failure::Down),
            Ok(1),
        ];
        let mut driver = driver(script, Duration::ZERO, false);
        next_update(&mut driver).await;

        let down = driver.next().await.unwrap();
        let recovered = next_update(&mut driver).await;
        let down_again = driver.next().await.unwrap();
        let recovered_again = next_update(&mut driver).await;

        let error = "HTTP 503, after 5 retries".to_owned();
        assert_eq!(down, Step::Down(error.clone()));
        assert_eq!(recovered.events, vec![0]);
        assert_eq!(down_again, Step::Down(error));
        assert_eq!(recovered_again.events, vec![1]);
    }

    #[tokio::test]
    async fn next_leaves_an_outage_another_source_reports_unreported() {
        let script = vec![
            Err(Failure::SharedDown),
            Ok(1),
            Err(Failure::SharedDown),
            Err(Failure::Down),
            Ok(1),
        ];
        let mut driver = driver(script, Duration::ZERO, false);
        next_update(&mut driver).await;

        let recovered = next_update(&mut driver).await;
        let down = driver.next().await.unwrap();
        let recovered_again = next_update(&mut driver).await;

        assert_eq!(recovered.events, vec![0]);
        assert_eq!(down, Step::Down("HTTP 503, after 5 retries".to_owned()));
        assert_eq!(recovered_again.events, vec![1]);
    }

    #[tokio::test]
    async fn next_says_how_a_followed_sources_polls_go_until_one_succeeds() {
        let script = vec![
            Err(Failure::Transient),
            Err(Failure::SharedDown),
            Err(Failure::Down),
            Err(Failure::Down),
            Ok(1),
            Err(Failure::Transient),
            Ok(1),
        ];
        let mut driver = driver(script, Duration::ZERO, false);
        driver.follow();
        next_update(&mut driver).await;

        let mut steps = Vec::new();

        for _ in 0..5 {
            steps.push(driver.next().await.unwrap());
        }

        let recovered = next_update(&mut driver).await;
        let unfollowed = next_update(&mut driver).await;

        assert_eq!(
            steps,
            [
                Step::Failing("exit status 1".to_owned()),
                Step::Failing("HTTP 502, after 5 retries".to_owned()),
                Step::Down("HTTP 503, after 5 retries".to_owned()),
                Step::Failing("HTTP 503, after 5 retries".to_owned()),
                Step::Up,
            ]
        );
        assert_eq!(recovered.events, vec![0]);
        assert_eq!(unfollowed.events, vec![1]);
    }

    #[tokio::test]
    async fn next_says_a_followed_source_works_when_its_poll_finds_nothing_new() {
        let mut driver = driver(vec![Ok(0), Ok(1)], Duration::ZERO, false);
        driver.follow();
        next_update(&mut driver).await;

        let up = driver.next().await.unwrap();
        let found = next_update(&mut driver).await;

        assert_eq!(up, Step::Up);
        assert_eq!(found.events, vec![0]);
    }

    #[tokio::test]
    async fn next_polls_again_after_an_outage_in_one_pass_mode() {
        let script = vec![Err(Failure::Down), Err(Failure::SharedDown), Ok(1)];
        let mut driver = driver(script, Duration::ZERO, true);
        next_update(&mut driver).await;

        let down = driver.next().await.unwrap();
        let looked = driver.next().await.unwrap();
        let ended = driver.next().await.unwrap();

        assert_eq!(down, Step::Down("HTTP 503, after 5 retries".to_owned()));
        assert!(matches!(looked, Step::Update(update) if update.events == vec![0]));
        assert_eq!(ended, Step::Done);
    }

    #[tokio::test]
    async fn next_fails_on_a_transient_failure_in_one_pass_mode() {
        let mut driver = driver(vec![Err(Failure::Transient)], Duration::ZERO, true);
        next_update(&mut driver).await;

        assert!(matches!(driver.next().await, Err(SourceError::Failed(_))));
    }

    #[tokio::test]
    async fn next_ends_after_one_poll_in_one_pass_mode() {
        let mut driver = driver(vec![Ok(0)], Duration::ZERO, true);
        next_update(&mut driver).await;

        let polled = driver.next().await.unwrap();
        let ended = driver.next().await.unwrap();

        assert_eq!(polled, Step::Done);
        assert_eq!(ended, Step::Done);
    }

    #[tokio::test]
    async fn next_lists_only_once_a_hold_falls_due() {
        let mut driver = driver(vec![Ok(1), Ok(1), Ok(1)], Duration::from_millis(50), false);
        next_update(&mut driver).await;

        let hold = next_update(&mut driver).await;
        let report = next_update(&mut driver).await;

        assert!(hold.state.held_since.is_some());
        assert_eq!(report.events, vec![0, 1, 2]);
        assert_eq!(driver.poller.polls, 1);
    }

    #[tokio::test]
    async fn deferred_finds_its_start_only_without_one() {
        let pacing = pacing(Duration::ZERO, false);
        let mut found = Deferred::new(
            None,
            async { Ok(count(5)) },
            |_start: &Count| Script::new(Vec::new()),
            pacing,
        );
        let mut given = Deferred::new(
            Some(count(2)),
            async { Err(SourceError::Failed("not looked for".into())) },
            |_start: &Count| Script::new(Vec::new()),
            pacing,
        );

        let found = found.next().await.unwrap();
        let given = given.next().await.unwrap();

        assert_eq!(found, Step::Update(Update::checkpoint(count(5))));
        assert_eq!(given, Step::Update(Update::checkpoint(count(2))));
    }

    #[tokio::test(start_paused = true)]
    async fn found_as_poll_waits_its_interval_after_a_found_start() {
        let found_as_poll = |once: bool, start: Option<Count>| {
            Deferred::found_as_poll(
                start,
                async { Ok(count(0)) },
                |_start: &Count| Script::new(vec![Ok(1)]),
                Pacing {
                    poll_interval: Duration::from_secs(60),
                    ..pacing(Duration::ZERO, once)
                },
            )
        };
        let mut looked = found_as_poll(true, None);
        let mut watched = found_as_poll(false, None);
        let mut given = found_as_poll(true, Some(count(0)));

        looked.next().await.unwrap();
        let looked_ended = looked.next().await.unwrap();
        watched.next().await.unwrap();
        let started = Instant::now();
        let polled = watched.next().await.unwrap();
        given.next().await.unwrap();
        let given_polled = given.next().await.unwrap();

        assert_eq!(looked_ended, Step::Done);
        assert!(matches!(polled, Step::Update(update) if update.events == vec![0]));
        assert!(started.elapsed() >= Duration::from_secs(60));
        assert!(matches!(given_polled, Step::Update(update) if update.events == vec![0]));
    }

    /// A start found from `tries`, one each call, each the count found or how it fails.
    fn finding(
        tries: Vec<Result<u64, Failure>>,
    ) -> impl FnMut() -> BoxFuture<'static, Result<Count, PollError>> + Send + 'static {
        let mut tries: VecDeque<Result<u64, Failure>> = tries.into();

        move || {
            let tried = tries.pop_front().unwrap_or(Ok(0));

            Box::pin(async move { tried.map(count).map_err(Failure::error) })
        }
    }

    /// A source whose start is found from `tries`, polling every minute.
    fn retrying(tries: Vec<Result<u64, Failure>>, once: bool) -> Deferred<Script> {
        let pacing = Pacing {
            poll_interval: Duration::from_secs(60),
            ..pacing(Duration::ZERO, once)
        };

        Deferred::retrying(
            None,
            finding(tries),
            |_start: &Count| Script::new(Vec::new()),
            pacing,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn retrying_reports_a_start_that_is_down_once_and_tries_again_at_its_pace() {
        let mut source = retrying(vec![Err(Failure::Down), Err(Failure::Down), Ok(5)], false);
        let started = Instant::now();

        let down = source.next().await.unwrap();
        let start = source.next().await.unwrap();

        assert_eq!(down, Step::Down("HTTP 503, after 5 retries".to_owned()));
        assert_eq!(start, Step::Update(Update::checkpoint(count(5))));
        assert_eq!(started.elapsed(), Duration::from_secs(120));
    }

    #[tokio::test(start_paused = true)]
    async fn retrying_says_how_a_followed_sources_start_goes_and_then_its_polls() {
        let mut source = retrying(vec![Err(Failure::Down), Err(Failure::Down), Ok(5)], false);
        source.follow();

        let down = source.next().await.unwrap();
        let failing = source.next().await.unwrap();
        let start = source.next().await.unwrap();
        source.saved();
        let up = source.next().await.unwrap();

        let error = "HTTP 503, after 5 retries".to_owned();
        assert_eq!(down, Step::Down(error.clone()));
        assert_eq!(failing, Step::Failing(error));
        assert_eq!(start, Step::Update(Update::checkpoint(count(5))));
        assert_eq!(up, Step::Up);
    }

    #[tokio::test(start_paused = true)]
    async fn retrying_keeps_trying_a_start_that_is_down_in_one_pass_mode() {
        let mut source = retrying(vec![Err(Failure::SharedDown), Ok(5)], true);

        let start = source.next().await.unwrap();

        assert_eq!(start, Step::Update(Update::checkpoint(count(5))));
    }

    #[tokio::test]
    async fn retrying_fails_on_a_start_that_fails_otherwise() {
        let mut source = retrying(vec![Err(Failure::Fatal)], false);

        let failed = source.next().await;
        let after = source.next().await.unwrap();

        assert!(matches!(failed, Err(SourceError::Failed(_))));
        assert_eq!(after, Step::Done);
    }

    #[tokio::test]
    async fn retrying_starts_from_a_given_start_without_finding_one() {
        let mut source = Deferred::retrying(
            Some(count(2)),
            finding(vec![Err(Failure::Fatal)]),
            |_start: &Count| Script::new(Vec::new()),
            pacing(Duration::ZERO, false),
        );

        let start = source.next().await.unwrap();

        assert_eq!(start, Step::Update(Update::checkpoint(count(2))));
    }

    #[tokio::test]
    async fn deferred_fails_when_its_start_cant_be_found() {
        let mut source = Deferred::new(
            None,
            async { Err(SourceError::Failed("no such file".into())) },
            |_start: &Count| Script::new(Vec::new()),
            pacing(Duration::ZERO, false),
        );

        let failed = source.next().await;
        let after = source.next().await.unwrap();

        assert!(matches!(failed, Err(SourceError::Failed(_))));
        assert_eq!(after, Step::Done);
    }

    #[test]
    fn interval_is_the_active_one_within_the_window() {
        let pacing = Pacing {
            poll_interval: Duration::from_secs(30),
            active: Some(Active {
                poll_interval: Duration::from_secs(10),
                window: Duration::from_secs(600),
            }),
            ..pacing(Duration::ZERO, false)
        };
        let now = Time::parse("2026-08-01T16:00:00Z").unwrap();
        let recent = Time::parse("2026-08-01T15:55:00Z").unwrap();
        let old = Time::parse("2026-08-01T15:50:00Z").unwrap();
        let ahead = Time::parse("2026-08-01T16:00:05Z").unwrap();

        assert_eq!(pacing.interval(Some(recent), now), Duration::from_secs(10));
        assert_eq!(pacing.interval(Some(old), now), Duration::from_secs(30));
        assert_eq!(pacing.interval(Some(ahead), now), Duration::from_secs(10));
        assert_eq!(pacing.interval(None, now), Duration::from_secs(30));
    }

    #[test]
    fn interval_never_slows_to_the_active_one() {
        let pacing = Pacing {
            poll_interval: Duration::from_secs(5),
            active: Some(Active {
                poll_interval: Duration::from_secs(10),
                window: Duration::from_secs(600),
            }),
            ..pacing(Duration::ZERO, false)
        };
        let now = Time::now();

        assert_eq!(pacing.interval(Some(now), now), Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn next_polls_at_the_active_interval_while_active() {
        let pacing = Pacing {
            poll_interval: Duration::from_secs(30),
            active: Some(Active {
                poll_interval: Duration::from_secs(10),
                window: Duration::from_secs(600),
            }),
            ..pacing(Duration::ZERO, false)
        };
        let mut driver = driven(vec![Ok(1), Ok(1)], pacing, true);
        next_update(&mut driver).await;
        next_update(&mut driver).await;

        let started = Instant::now();
        next_update(&mut driver).await;

        assert_eq!(started.elapsed(), Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn next_polls_at_once_when_prompted() {
        let pacing = Pacing {
            poll_interval: Duration::from_secs(3600),
            ..pacing(Duration::ZERO, false)
        };
        let mut driver = driven(vec![Ok(1), Ok(1)], pacing, false);
        next_update(&mut driver).await;
        next_update(&mut driver).await;

        let started = Instant::now();
        driver.poller.prompt.notify_one();
        let prompted = next_update(&mut driver).await;

        assert_eq!(prompted.events, vec![1]);
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
