//! The source driver: it turns a poller, which only polls, into a source, and owns what
//! every polling source shares: pacing, the capped delay, one-pass mode, and counting
//! transient failures into `botwatch.source_down`.

use std::future::Future;
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::time::Instant;

use crate::delay::Delay;
use crate::delay::Held;
use crate::source::BoxError;
use crate::source::Next;
use crate::source::Source;
use crate::source::SourceError;
use crate::source::Step;
use crate::source::Update;
use crate::time::Time;

/// How many transient failures in a row report a source down.
pub const DOWN_AFTER: u32 = 3;

/// What one poll found: the events to report, and the state to save with them.
#[derive(Clone, Debug, PartialEq)]
pub struct Polled<S, E> {
    /// The state after these events, holding nothing.
    pub state: S,

    /// What's new since the state last saved, in source order.
    pub events: Vec<E>,
}

/// Why a poll failed.
#[derive(Debug, thiserror::Error)]
pub enum PollError {
    /// It may succeed next time, as when a command exits non-zero. Counted, and reported as
    /// `botwatch.source_down` at [`DOWN_AFTER`] in a row.
    #[error("{0}")]
    Transient(BoxError),

    /// It fails the source.
    #[error("{0}")]
    Fatal(BoxError),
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

    /// Tells the poller that the run has saved what its last poll found, so a poller that keeps
    /// what it has read since its last update can let it go.
    fn saved(&mut self) {}
}

/// How a driver paces its poller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Pacing {
    /// How long after a poll ends the next starts.
    pub poll_interval: Duration,

    /// The capped delay.
    pub delay: Delay,

    /// Whether to make one poll and end, for a peek.
    pub once: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Starting,
    Polling { is_first: bool },
    Ended,
}

/// What one poll of `P` comes to.
type PollResult<P> = Result<Polled<<P as Poller>::State, <P as Poller>::Event>, PollError>;

/// A step of a driven `P`.
type DriverStep<P> = Step<<P as Poller>::State, <P as Poller>::Event>;

/// A poller driven as a source.
pub struct Driver<P: Poller> {
    poller: P,
    pacing: Pacing,

    /// The state last delivered, which the run saves before it calls `next` again.
    saved: P::State,

    phase: Phase,
    failures: u32,
    is_down: bool,

    /// An update found by the poll that brought the source back up, delivered after
    /// [`Step::Recovered`].
    pending: Option<Update<P::State, P::Event>>,

    /// Whether the poller is owed a `saved` once the run saves the last update.
    is_owed_saved: bool,

    checkpointed_at: Instant,
}

impl<P: Poller> Driver<P> {
    /// A source that delivers `start` as its first checkpoint, and then polls `poller`.
    pub fn new(poller: P, pacing: Pacing, start: P::State) -> Self {
        Self {
            poller,
            pacing,
            saved: start,
            phase: Phase::Starting,
            failures: 0,
            is_down: false,
            pending: None,
            is_owed_saved: false,
            checkpointed_at: Instant::now(),
        }
    }

    /// What a poll delivers, from the state last delivered: once due, or without a delay, the
    /// report of what it found; the checkpoint that starts holding it; a checkpoint of
    /// progress, once one is allowed; or nothing.
    fn choose(
        &self,
        polled: Polled<P::State, P::Event>,
        now: Time,
    ) -> Option<Update<P::State, P::Event>> {
        let delay = self.pacing.delay;
        let held_since = self.saved.held_since();
        let state = polled.state.with_held_since(None);

        let may_checkpoint = self.checkpointed_at.elapsed() >= self.poller.checkpoint_interval();

        if held_since.is_some() {
            delay.is_due(held_since, now).then(|| Update {
                events: polled.events,
                state,
            })
        } else if !polled.events.is_empty() && delay.is_on() {
            Some(Update::checkpoint(
                self.saved.clone().with_held_since(Some(now)),
            ))
        } else if !polled.events.is_empty() {
            Some(Update {
                events: polled.events,
                state,
            })
        } else if state != self.saved && may_checkpoint {
            Some(Update::checkpoint(state))
        } else {
            None
        }
    }

    /// Records `update` as delivered, and wraps it.
    fn deliver(&mut self, update: Update<P::State, P::Event>) -> Step<P::State, P::Event> {
        self.saved = update.state.clone();
        self.checkpointed_at = Instant::now();
        self.is_owed_saved = self.saved.held_since().is_none();

        Step::Update(update)
    }

    /// The step a poll's outcome makes, if any: a report, a checkpoint, the third transient
    /// failure in a row, or coming back up. In one-pass mode any failure fails the source.
    fn step_after(&mut self, polled: PollResult<P>) -> Result<Option<DriverStep<P>>, SourceError> {
        let step = match polled {
            Err(PollError::Transient(error)) if !self.pacing.once => {
                self.failures += 1;
                tracing::warn!("{error}");

                let is_down = self.failures == DOWN_AFTER;
                self.is_down = self.is_down || is_down;

                is_down.then(|| Step::Down(error.to_string()))
            }
            Err(PollError::Transient(error) | PollError::Fatal(error)) => {
                return Err(SourceError::Failed(error));
            }
            Ok(polled) => {
                self.failures = 0;

                let update = self.choose(polled, Time::now());

                if self.is_down {
                    self.is_down = false;
                    self.pending = update;

                    Some(Step::Recovered)
                } else {
                    update.map(|update| self.deliver(update))
                }
            }
        };

        Ok(step)
    }

    /// Polls at its pace until there's a step to take, or a one-pass source has made its
    /// poll.
    async fn poll_until_step(&mut self, mut is_first: bool) -> Next<P::State, P::Event> {
        loop {
            if !is_first {
                let wait = self.pacing.delay.wait(
                    self.saved.held_since(),
                    self.pacing.poll_interval,
                    Time::now(),
                );

                tokio::time::sleep(wait).await;
            }

            is_first = false;

            let polled = self.poller.poll(&self.saved).await;
            let step = self.step_after(polled);

            self.phase = if self.pacing.once {
                Phase::Ended
            } else {
                Phase::Polling { is_first: false }
            };

            match step {
                Ok(None) if !self.pacing.once => {}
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
        match (self.phase, self.pending.take()) {
            (_, Some(update)) => Ok(self.deliver(update)),
            (Phase::Starting, None) => {
                self.phase = Phase::Polling { is_first: true };

                Ok(Step::Update(Update::checkpoint(self.saved.clone())))
            }
            (Phase::Polling { is_first }, None) => self.poll_until_step(is_first).await,
            (Phase::Ended, None) => Ok(Step::Done),
        }
    }

    fn saved(&mut self) {
        if self.is_owed_saved {
            self.is_owed_saved = false;
            self.poller.saved();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::VecDeque;

    use serde::Deserialize;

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

    /// A poller that replays scripted results, each the number of events found or whether a
    /// failure is transient, and reports everything found since the state last saved.
    struct Script {
        results: VecDeque<Result<u64, bool>>,
        found: u64,
    }

    impl Poller for Script {
        type State = Count;

        type Event = u64;

        async fn poll(&mut self, saved: &Count) -> Result<Polled<Count, u64>, PollError> {
            match self.results.pop_front().unwrap_or(Ok(0)) {
                Ok(found) => {
                    self.found += found;

                    Ok(Polled {
                        state: Count {
                            seen: self.found,
                            held_since: None,
                        },
                        events: (saved.seen..self.found).collect(),
                    })
                }
                Err(true) => Err(PollError::Transient("exit status 1".into())),
                Err(false) => Err(PollError::Fatal("no such file".into())),
            }
        }
    }

    fn driver(script: Vec<Result<u64, bool>>, delay: Duration, once: bool) -> Driver<Script> {
        let pacing = Pacing {
            poll_interval: Duration::from_millis(10),
            delay: Delay(delay),
            once,
        };

        let script = Script {
            results: script.into(),
            found: 0,
        };

        Driver::new(
            script,
            pacing,
            Count {
                seen: 0,
                held_since: None,
            },
        )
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
            vec![Err(true), Err(true), Err(true), Ok(1)],
            Duration::ZERO,
            false,
        );
        next_update(&mut driver).await;

        let down = driver.next().await.unwrap();
        let recovered = driver.next().await.unwrap();
        let update = next_update(&mut driver).await;

        assert_eq!(down, Step::Down("exit status 1".to_owned()));
        assert_eq!(recovered, Step::Recovered);
        assert_eq!(update.events, vec![0]);
    }

    #[tokio::test]
    async fn next_fails_on_a_fatal_error() {
        let mut driver = driver(vec![Err(false)], Duration::ZERO, false);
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
}
