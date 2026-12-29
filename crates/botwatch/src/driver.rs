//! The source driver: it turns a poller, which only polls, into a source, and owns what
//! every polling source shares: pacing, by activity too, prompts to poll at once, the capped
//! delay, one-pass mode, counting transient failures and outages into `botwatch.source_down`,
//! saying when a source the run follows works, and finding where a fresh source starts.

use std::future::Future;
use std::time::Duration;

use futures::future::BoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::time::Instant;

use crate::delay::Delay;
use crate::delay::Held;
use crate::network::Reach;
use crate::source;
use crate::source::BoxError;
use crate::source::Changes;
use crate::source::Fault;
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

/// Whether a source works, as far as its poller can tell after a poll that succeeded.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Condition {
    Working,

    /// Part of what it watches hasn't been read yet in this run.
    Unknown,

    /// An API it reads is down for part of what it watches: a call's retries ran out, however
    /// far it got. The poll itself reached its service.
    Down(Fault),
}

impl Condition {
    /// The condition of a source with one part in this condition, and another in `other`.
    pub fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::Down(fault), _) | (_, Self::Down(fault)) => Self::Down(fault),
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
            (Self::Working, Self::Working) => Self::Working,
        }
    }
}

/// Why a poll failed.
#[derive(Debug, thiserror::Error)]
pub enum PollError {
    /// It may succeed next time, as when a command exits non-zero. Counted, and reported as
    /// `botwatch.source_down` at [`DOWN_AFTER`] in a row. It fails a one-pass source.
    #[error("{0}")]
    Transient(BoxError),

    /// An API it reads is down: a call's retries ran out, the last having got as far as
    /// `reach`. Reported as `botwatch.source_down` at once, once per run of failed polls,
    /// which a poll that succeeds ends. A one-pass source polls again at its pace, since its
    /// look isn't finished.
    #[error("{error}")]
    Down { error: BoxError, reach: Reach },

    /// As [`Self::Down`], for an outage that another source reports, such as of a page that
    /// sources share, so this one never reports it.
    #[error("{error}")]
    SharedDown { error: BoxError, reach: Reach },

    /// It fails the source.
    #[error("{0}")]
    Fatal(BoxError),

    /// As [`Self::Fatal`], for an answer of its service, which was reached.
    #[error("{0}")]
    Refused(BoxError),
}

impl PollError {
    /// Whether it's an outage, which leaves a one-pass source's look unfinished.
    pub fn is_outage(&self) -> bool {
        matches!(self, Self::Down { .. } | Self::SharedDown { .. })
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

    /// Whether the source works, as of its last poll, if that succeeded: by default, yes. One
    /// that doesn't, for a part its poll doesn't read, counts as a source whose polls fail,
    /// but what the poll found is delivered.
    fn condition(&self) -> Condition {
        Condition::Working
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
    /// returns the step that says so: that the source is down, at the failure that makes it
    /// so, once per run of them, and otherwise that the poll failed. It fails the source on an
    /// error that isn't transient, or in one-pass mode on one that isn't an outage.
    fn fail<S, E>(&mut self, error: PollError, once: bool) -> Result<Step<S, E>, SourceError> {
        let is_shared = matches!(error, PollError::SharedDown { .. });

        let (error, reach, is_due) = match error {
            PollError::Transient(error) if !once => {
                self.count += 1;

                (error, Reach::Unknown, self.count >= DOWN_AFTER)
            }
            PollError::Down { error, reach } => (error, reach, true),
            PollError::SharedDown { error, reach } => (error, reach, false),
            PollError::Refused(error) => return Err(SourceError::Refused(error)),
            PollError::Transient(error) | PollError::Fatal(error) => {
                return Err(SourceError::Failed(error));
            }
        };

        let fault = Fault {
            error: source::chain(&*error),
            reach,
            is_shared,
        };

        Ok(self.note(fault, is_due))
    }

    /// Records `fault`, and logs it, returning the step that says so. If it `is_due`, the
    /// source is down.
    fn note<S, E>(&mut self, fault: Fault, is_due: bool) -> Step<S, E> {
        let is_newly_down = is_due && !self.is_down;

        tracing::warn!("{}", fault.error);
        self.is_down = self.is_down || is_due;

        if is_newly_down {
            Step::Down(fault)
        } else {
            Step::Failing(fault)
        }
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

    /// From when the run is owed word of its next poll that succeeds, if it is.
    followed_from: Option<Instant>,

    /// What the last poll makes, to deliver next, after a step that says how the source is.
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

    /// Whether the last poll was to report what it holds as it fell due. If that failed, the
    /// next waits its interval.
    has_tried_due: bool,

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
            followed_from: None,
            ready: None,
            changes: Changes::default(),
            is_owed_saved: false,
            checkpointed_at: Instant::now(),
            polled_at: Instant::now(),
            interval: pacing.poll_interval,
            has_tried_due: false,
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
        self.has_tried_due = self.is_reporting(now);

        let update = if self.has_tried_due {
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

    /// The step a poll that succeeded makes: `word` of it, if the run is owed that, with
    /// `update`, if any, to come next, or else that at once.
    fn deliver_after(
        &mut self,
        word: DriverStep<P>,
        update: Option<DriverUpdate<P>>,
    ) -> Option<DriverStep<P>> {
        if self.take_followed() {
            self.ready = update;

            Some(word)
        } else {
            update.map(|update| self.deliver(update))
        }
    }

    /// Whether the run is owed word of a poll that has just succeeded, which it's then given.
    fn take_followed(&mut self) -> bool {
        self.followed_from
            .take_if(|from| *from <= Instant::now())
            .is_some()
    }

    /// The checkpoint of its start, or first, for a source the run follows, word that it
    /// works, if its start was itself a poll.
    fn start(&mut self) -> DriverStep<P> {
        let start = Update::checkpoint(self.saved.clone());
        self.changes = self.poller.changes();

        self.phase = match (self.is_start_polled, self.pacing.once) {
            (true, true) => Phase::Ended,
            (true, false) => Phase::Polling { is_first: false },
            (false, _) => Phase::Polling { is_first: true },
        };

        if self.is_start_polled && self.take_followed() {
            self.ready = Some(start);

            Step::Up
        } else {
            Step::Update(start)
        }
    }

    /// The step a poll's outcome makes, if any: how it failed, or its update, after word that
    /// the source works, or that its service was reached, if the run follows it, or that part
    /// of it is down. In one-pass mode any failure but an outage fails the source.
    fn step_after(
        &mut self,
        polled: Result<Option<DriverUpdate<P>>, PollError>,
    ) -> Result<Option<DriverStep<P>>, SourceError> {
        match (polled, self.poller.condition()) {
            (Ok(update), Condition::Working) => {
                self.failures = Failures::default();

                Ok(self.deliver_after(Step::Up, update))
            }
            (Ok(update), Condition::Unknown) => Ok(self.deliver_after(Step::Reached, update)),
            (Ok(update), Condition::Down(fault)) => {
                self.ready = update;

                let fault = Fault {
                    reach: Reach::Reached,
                    ..fault
                };

                Ok(Some(self.failures.note(fault, true)))
            }
            (Err(error), _) => self.failures.fail(error, self.pacing.once).map(Some),
        }
    }

    /// Waits until the next poll is due: the interval after the last poll ended, or sooner
    /// while it holds events, as they fall due, or once the poller is prompted.
    async fn wait_for_poll(&mut self) {
        let interval = self.poller.pace(self.interval);
        let paced = (self.polled_at + interval).saturating_duration_since(Instant::now());
        let held_since = self.saved.held_since().filter(|_since| !self.has_tried_due);
        let wait = self.pacing.delay.wait(held_since, paced, Time::now());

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
        match (self.ready.take(), self.phase) {
            (Some(update), _) => Ok(self.deliver(update)),
            (None, Phase::Starting) => Ok(self.start()),
            (None, Phase::Polling { is_first }) => self.poll_until_step(is_first).await,
            (None, Phase::Ended) => Ok(Step::Done),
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

    fn follow(&mut self, from: Instant) {
        self.followed_from = Some(from);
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

/// One try, after `wait`, at finding a fresh source's start with `find`, which counts as its
/// first poll if `is_polled`, and the driver of the poller that `poller` makes for it, or,
/// while an API it reads is down, the outage and the next try, at `pacing`'s interval.
fn try_finding<P, F, Fut, M>(
    mut find: F,
    poller: M,
    pacing: Pacing,
    is_polled: bool,
    wait: Duration,
) -> Building<P>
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
            Ok(start) => {
                let mut driver = Driver::new(poller(&start), pacing, start);
                driver.is_start_polled = is_polled;

                Ok(driver)
            }
            Err(error @ (PollError::Down { .. } | PollError::SharedDown { .. })) => {
                let again = try_finding(find, poller, pacing, is_polled, pacing.poll_interval);

                Err(Unstarted::Down { error, again })
            }
            Err(PollError::Refused(error)) => Err(Unstarted::Failed(SourceError::Refused(error))),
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

    /// From when the run follows it, if it does, which its driver is told once it's built.
    followed_from: Option<Instant>,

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
            followed_from: None,
            once: pacing.once,
        }
    }

    /// A source that starts from `start`, or without one, from what `find` finds as it first
    /// starts, polling the poller `poller` makes for its starting state.
    pub fn new<F, M>(start: Option<P::State>, find: F, poller: M, pacing: Pacing) -> Self
    where
        F: Future<Output = Result<P::State, SourceError>> + Send + 'static,
        M: FnOnce(&P::State) -> P + Send + 'static,
    {
        let building = async move {
            let start = match start {
                Some(start) => start,
                None => find.await.map_err(Unstarted::Failed)?,
            };

            Ok(Driver::new(poller(&start), pacing, start))
        };

        Self::of(Box::pin(building), pacing)
    }

    /// As [`Self::retrying`], whose found start counts as its first poll if `is_polled`.
    fn finding<F, Fut, M>(
        start: Option<P::State>,
        find: F,
        poller: M,
        pacing: Pacing,
        is_polled: bool,
    ) -> Self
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
            None => try_finding(find, poller, pacing, is_polled, Duration::ZERO),
        };

        Self::of(building, pacing)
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
        Self::finding(start, find, poller, pacing, false)
    }

    /// As [`Self::retrying`], for a poller whose found start is a poll of its own, such as a
    /// policy's baseline: from it, the next poll waits its interval, and a one-pass source
    /// makes no other.
    pub fn found_as_poll<F, Fut, M>(
        start: Option<P::State>,
        find: F,
        poller: M,
        pacing: Pacing,
    ) -> Self
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<P::State, PollError>> + Send + 'static,
        M: FnOnce(&P::State) -> P + Send + 'static,
    {
        Self::finding(start, find, poller, pacing, true)
    }

    /// Builds its driver, if it hasn't yet. While an API its start reads is down, it returns
    /// the step that says so, and tries again at its next call.
    async fn start(&mut self) -> Result<Option<DriverStep<P>>, SourceError> {
        let built = match self.building.as_mut() {
            Some(building) => Some(building.await),
            None => None,
        };

        self.building = None;

        let failing = match built {
            None => None,
            Some(Ok(mut driver)) => {
                driver.followed_from = self.followed_from;
                self.driver = Some(driver);

                None
            }
            Some(Err(Unstarted::Failed(error))) => return Err(error),
            Some(Err(Unstarted::Down { error, again })) => {
                self.building = Some(again);

                Some(self.failures.fail(error, self.once)?)
            }
        };

        Ok(failing)
    }
}

impl<P: Poller + 'static> Source for Deferred<P> {
    type State = P::State;

    type Event = P::Event;

    async fn next(&mut self) -> Next<P::State, P::Event> {
        let failing = self.start().await?;

        match (failing, self.driver.as_mut()) {
            (Some(failing), _) => Ok(failing),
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

    fn follow(&mut self, from: Instant) {
        match self.driver.as_mut() {
            Some(driver) => driver.follow(from),
            None => self.followed_from = Some(from),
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
                Self::Down => PollError::Down {
                    error: "HTTP 503, after 5 retries".into(),
                    reach: Reach::Reached,
                },
                Self::SharedDown => PollError::SharedDown {
                    error: "connection refused, after 5 retries".into(),
                    reach: Reach::Unconnected,
                },
                Self::Fatal => PollError::Fatal("no such file".into()),
            }
        }

        /// What a source says of a poll that failed so, short of failing the source.
        fn fault(self) -> Fault {
            let (error, reach) = match self {
                Self::Transient => ("exit status 1", Reach::Unknown),
                Self::Down => ("HTTP 503, after 5 retries", Reach::Reached),
                Self::SharedDown => ("connection refused, after 5 retries", Reach::Unconnected),
                Self::Fatal => panic!("it fails the source"),
            };

            Fault {
                error: error.to_owned(),
                reach,
                is_shared: matches!(self, Self::SharedDown),
            }
        }
    }

    /// A poller that replays scripted results, each the number of events found or how it
    /// fails, and reports everything found since the state last saved, as active now when
    /// `is_active`. It counts its full polls, it's prompted through `prompt`, and it's in
    /// `condition` after a poll that succeeds.
    struct Script {
        results: VecDeque<Result<u64, Failure>>,
        found: u64,
        polls: u32,
        is_active: bool,
        prompt: Arc<Notify>,
        condition: Condition,
    }

    impl Script {
        fn new(results: Vec<Result<u64, Failure>>) -> Self {
            Self {
                results: results.into(),
                found: 0,
                polls: 0,
                is_active: false,
                prompt: Arc::new(Notify::new()),
                condition: Condition::Working,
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

        fn condition(&self) -> Condition {
            self.condition.clone()
        }
    }

    const POLL_INTERVAL: Duration = Duration::from_millis(10);

    fn pacing(delay: Duration, once: bool) -> Pacing {
        Pacing {
            poll_interval: POLL_INTERVAL,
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

    /// The driver's next step but for polls that only failed.
    async fn next_step(driver: &mut Driver<Script>) -> DriverStep<Script> {
        loop {
            let step = driver.next().await.unwrap();

            if !matches!(step, Step::Failing(_)) {
                break step;
            }
        }
    }

    /// The driver's next step but for polls that only failed, which must be an update, saved
    /// as the run saves it.
    async fn next_update(driver: &mut Driver<Script>) -> Update<Count, u64> {
        match next_step(driver).await {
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
    async fn next_reports_each_hold_as_it_falls_due_not_at_its_pace() {
        let pacing = Pacing {
            poll_interval: Duration::from_secs(3600),
            ..pacing(Duration::from_millis(50), false)
        };
        let mut driver = driven(vec![Ok(1), Ok(0), Ok(1)], pacing, false);
        next_update(&mut driver).await;

        let reports = tokio::time::timeout(Duration::from_secs(5), async {
            next_update(&mut driver).await;
            let first = next_update(&mut driver).await;
            driver.poller.prompt.notify_one();
            next_update(&mut driver).await;
            let second = next_update(&mut driver).await;

            [first.events, second.events]
        });

        assert_eq!(reports.await.unwrap(), [vec![0], vec![1]]);
    }

    #[tokio::test(start_paused = true)]
    async fn next_keeps_its_pace_while_polls_fail_once_what_it_holds_is_due() {
        let pacing = Pacing {
            poll_interval: Duration::from_secs(30),
            ..pacing(Duration::from_secs(60), false)
        };
        let script = (0..20)
            .map(|_poll| Err(Failure::Transient))
            .chain([Ok(1)])
            .collect();
        let held = Count {
            seen: 0,
            held_since: Some(Time::parse("2026-08-01T16:00:00Z").unwrap()),
        };
        let mut driver = Driver::new(Script::new(script), pacing, held);
        next_update(&mut driver).await;
        let started = Instant::now();

        let report = loop {
            if let Step::Update(update) = driver.next().await.unwrap() {
                break update;
            }
        };

        assert_eq!(report.events, vec![0]);
        assert_eq!(started.elapsed(), 20 * pacing.poll_interval);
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

        let down = next_step(&mut driver).await;
        let recovered = next_update(&mut driver).await;

        assert_eq!(down, Step::Down(Failure::Transient.fault()));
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

        assert_eq!(down, Step::Down(Failure::Down.fault()));
        assert_eq!(recovered.events, vec![0]);
        assert_eq!(down_again, Step::Down(Failure::Down.fault()));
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
        let down = next_step(&mut driver).await;
        let recovered_again = next_update(&mut driver).await;

        assert_eq!(recovered.events, vec![0]);
        assert_eq!(down, Step::Down(Failure::Down.fault()));
        assert_eq!(recovered_again.events, vec![1]);
    }

    #[tokio::test]
    async fn next_says_how_each_poll_fails_and_once_asked_when_one_succeeds() {
        let script = vec![
            Err(Failure::Transient),
            Err(Failure::SharedDown),
            Err(Failure::Down),
            Err(Failure::Down),
            Ok(1),
            Ok(1),
        ];
        let mut driver = driver(script, Duration::ZERO, false);
        driver.follow(Instant::now());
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
                Step::Failing(Failure::Transient.fault()),
                Step::Failing(Failure::SharedDown.fault()),
                Step::Down(Failure::Down.fault()),
                Step::Failing(Failure::Down.fault()),
                Step::Up,
            ]
        );
        assert_eq!(recovered.events, vec![0]);
        assert_eq!(unfollowed.events, vec![1]);
    }

    /// The first poll finds something, before the run wants to know that the source works.
    #[tokio::test(start_paused = true)]
    async fn next_says_a_followed_source_works_no_sooner_than_asked() {
        let started = Instant::now();
        let from = Duration::from_millis(35);
        let script = [vec![Ok(1)], vec![Ok(0); 8]].concat();
        let mut driver = driver(script, Duration::ZERO, false);
        driver.follow(started + from);
        next_update(&mut driver).await;

        let found = next_update(&mut driver).await;
        let up = driver.next().await.unwrap();

        assert_eq!(found.events, vec![0]);
        assert_eq!(up, Step::Up);
        assert!((from..from + 2 * POLL_INTERVAL).contains(&started.elapsed()));
    }

    #[tokio::test]
    async fn next_says_a_followed_source_works_when_its_poll_finds_nothing_new() {
        let mut driver = driver(vec![Ok(0), Ok(1)], Duration::ZERO, false);
        driver.follow(Instant::now());
        next_update(&mut driver).await;

        let up = driver.next().await.unwrap();
        let found = next_update(&mut driver).await;

        assert_eq!(up, Step::Up);
        assert_eq!(found.events, vec![0]);
    }

    #[tokio::test]
    async fn next_delivers_what_it_finds_while_part_of_its_source_is_down() {
        let fault = Failure::Down.fault();
        let mut driver = driver(vec![Ok(1), Ok(1), Ok(1)], Duration::ZERO, false);

        // The part couldn't be connected to, unlike what the poll itself read.
        driver.poller.condition = Condition::Down(Fault {
            reach: Reach::Unconnected,
            ..fault.clone()
        });
        driver.follow(Instant::now());
        next_update(&mut driver).await;

        let down = driver.next().await.unwrap();
        let found = next_update(&mut driver).await;
        let still_down = driver.next().await.unwrap();
        let found_next = next_update(&mut driver).await;
        driver.poller.condition = Condition::Working;
        let up = driver.next().await.unwrap();
        let found_last = next_update(&mut driver).await;

        assert_eq!(down, Step::Down(fault.clone()));
        assert_eq!(found.events, vec![0]);
        assert_eq!(still_down, Step::Failing(fault));
        assert_eq!(found_next.events, vec![1]);
        assert_eq!(up, Step::Up);
        assert_eq!(found_last.events, vec![2]);
    }

    #[tokio::test]
    async fn next_says_a_source_works_only_once_all_of_it_has_been_read() {
        let mut driver = driver(vec![Ok(1), Ok(1)], Duration::ZERO, false);
        driver.poller.condition = Condition::Unknown;
        driver.follow(Instant::now());
        next_update(&mut driver).await;

        let reached = driver.next().await.unwrap();
        let found = next_update(&mut driver).await;
        driver.follow(Instant::now());
        driver.poller.condition = Condition::Working;
        let up = driver.next().await.unwrap();

        assert_eq!(reached, Step::Reached);
        assert_eq!(found.events, vec![0]);
        assert_eq!(up, Step::Up);
    }

    #[tokio::test]
    async fn next_polls_again_after_an_outage_in_one_pass_mode() {
        let script = vec![Err(Failure::Down), Err(Failure::SharedDown), Ok(1)];
        let mut driver = driver(script, Duration::ZERO, true);
        next_update(&mut driver).await;

        let down = driver.next().await.unwrap();
        let looked = next_step(&mut driver).await;
        let ended = driver.next().await.unwrap();

        assert_eq!(down, Step::Down(Failure::Down.fault()));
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
                || async { Ok(count(0)) },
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

    /// The start is a poll, so it shows that the source works, unlike one it's given.
    #[tokio::test(start_paused = true)]
    async fn found_as_poll_says_a_followed_source_works_as_it_finds_its_start() {
        let found_as_poll = |start: Option<Count>| {
            Deferred::found_as_poll(
                start,
                finding(vec![Err(Failure::Down), Ok(5)]),
                |_start: &Count| Script::new(vec![Err(Failure::Down)]),
                pacing(Duration::ZERO, false),
            )
        };
        let mut found = found_as_poll(None);
        let mut given = found_as_poll(Some(count(2)));
        found.follow(Instant::now());
        given.follow(Instant::now());

        let mut steps = Vec::new();

        for _ in 0..3 {
            steps.push(found.next().await.unwrap());
        }

        let given = given.next().await.unwrap();

        assert_eq!(
            steps,
            [
                Step::Down(Failure::Down.fault()),
                Step::Up,
                Step::Update(Update::checkpoint(count(5))),
            ]
        );
        assert_eq!(given, Step::Update(Update::checkpoint(count(2))));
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
        let failing = source.next().await.unwrap();
        let start = source.next().await.unwrap();

        assert_eq!(down, Step::Down(Failure::Down.fault()));
        assert_eq!(failing, Step::Failing(Failure::Down.fault()));
        assert_eq!(start, Step::Update(Update::checkpoint(count(5))));
        assert_eq!(started.elapsed(), Duration::from_secs(120));
    }

    #[tokio::test(start_paused = true)]
    async fn retrying_says_a_followed_source_works_at_its_first_poll() {
        let mut source = retrying(vec![Ok(5)], false);
        source.follow(Instant::now());

        let start = source.next().await.unwrap();
        source.saved();
        let up = source.next().await.unwrap();

        assert_eq!(start, Step::Update(Update::checkpoint(count(5))));
        assert_eq!(up, Step::Up);
    }

    #[tokio::test(start_paused = true)]
    async fn retrying_keeps_trying_a_start_that_is_down_in_one_pass_mode() {
        let mut source = retrying(vec![Err(Failure::SharedDown), Ok(5)], true);
        source.next().await.unwrap();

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
