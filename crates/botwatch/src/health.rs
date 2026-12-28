//! The health of each source, as a run with a state file keeps it: whether the source is
//! broken, and whether the caller knows, which decide whether its next failure is news. A
//! failure that's news wakes the caller.

#[cfg(test)]
pub(crate) mod testing;

use std::time::Duration;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use tokio::time::Instant;

use crate::duration::Span;
use crate::record::RunEvent;
use crate::time::Time;

/// How long an outage lasts before it's news, counting only time that a run spent waiting
/// and the machine awake.
pub const OUTAGE: Duration = Duration::from_secs(30 * 60);

/// How long after a source last woke the caller for being broken it may break again and wake
/// it, by the local clock.
pub const WAKE_EVERY: Duration = Duration::from_secs(3600);

/// How often a run saves how long an outage has lasted, and how long it goes at most without
/// reading the local clock while it holds a failure, since that clock can jump, as when the
/// machine wakes.
pub const CHECK_EVERY: Duration = Duration::from_secs(60);

fn is_false(value: &bool) -> bool {
    !value
}

/// What the state file keeps of a source's failures: that it's broken, until it works again,
/// and when it last woke the caller, for [`WAKE_EVERY`].
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Failure {
    /// Whether the caller has been told that it's broken.
    #[serde(default, skip_serializing_if = "is_false")]
    pub told: bool,

    /// The `seq` of the record that told the caller, until it's acknowledged, or the caller
    /// has been told again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unacknowledged: Option<u64>,

    /// How long it has been down, if it's down rather than failed; once the caller has been
    /// told, how long it had been.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub down_for: Option<Span>,

    /// When it last woke the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub woke_at: Option<Time>,

    /// The `start_after` the config gave it when it broke. Another one makes it a new source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_after: Option<Value>,
}

impl Failure {
    fn is_broken(&self) -> bool {
        self.told || self.down_for.is_some()
    }

    /// This failure, acknowledged if the record that told the caller is up to `seq`.
    pub fn acknowledge(&self, seq: u64) -> Self {
        Self {
            unacknowledged: self.unacknowledged.filter(|told| *told > seq),
            ..self.clone()
        }
    }

    /// Nothing but when it last woke the caller, as for a source that works.
    fn mended(&self) -> Self {
        Self {
            woke_at: self.woke_at,
            ..Self::default()
        }
    }
}

/// What time it is, by each clock a source's health goes by.
#[derive(Clone, Copy, Debug)]
pub struct Now {
    /// By the local clock, which runs on between runs and while the machine sleeps.
    pub time: Time,

    /// By the run's own, which stops while the machine sleeps.
    pub instant: Instant,
}

/// A failure to write now, and whether it's news, so that it wakes the caller.
#[derive(Debug, PartialEq)]
pub struct Report {
    pub event: RunEvent,
    pub wake: bool,
}

/// One source's health, as a run has it.
#[derive(Debug)]
pub struct Health {
    /// What the state file keeps, but for the time this run has added to `down_for`.
    failure: Failure,

    /// The `start_after` the config gives the source.
    start_after: Option<Value>,

    /// Whether an earlier run told the caller that the source is broken, and the caller
    /// hasn't acknowledged it, so that this run tells it once more.
    is_owed: bool,

    /// Since when this run has counted the source as down, while that isn't news yet.
    down_since: Option<Instant>,

    /// Why the source couldn't be read, by its last read in this run that failed without
    /// failing the source; none until one has.
    down_error: Option<String>,

    /// Whether the source has said that it's down since it last worked in this run.
    is_down_said: bool,

    /// Whether this run has written that the source is down before the source said so, going
    /// by what an earlier run saved, so that it isn't written twice.
    is_down_foretold: bool,

    /// A failure that's news, held until the source may wake the caller again.
    held: Option<RunEvent>,
}

impl Health {
    /// The health of a source from what the state file keeps of its failures, if anything. A
    /// source the config now gives another `start_after` is a new one, and so is one the
    /// state file keeps nothing of: both count as working.
    pub fn new(stored: Option<&Failure>, start_after: Option<&Value>, now: Now) -> Self {
        let stored = stored.cloned().unwrap_or_default();

        let is_restarted = start_after.is_some() && start_after != stored.start_after.as_ref();

        let failure = if is_restarted {
            stored.mended()
        } else {
            stored
        };

        let is_counting = failure.down_for.is_some() && !failure.told;

        Self {
            is_owed: failure.told && failure.unacknowledged.is_some(),
            down_since: is_counting.then_some(now.instant),
            failure,
            start_after: start_after.cloned(),
            down_error: None,
            is_down_said: false,
            is_down_foretold: false,
            held: None,
        }
    }

    /// Whether the source is broken, as far as the run knows, so that the run needs to hear
    /// when it works.
    pub fn is_broken(&self) -> bool {
        self.failure.is_broken()
    }

    /// How long the source has been down, over every run, up to [`OUTAGE`].
    fn down_for(&self, now: Instant) -> Duration {
        let earlier = self.failure.down_for.map_or(Duration::ZERO, |span| span.0);

        let since = self
            .down_since
            .map_or(Duration::ZERO, |since| now.saturating_duration_since(since));

        if self.failure.told {
            earlier
        } else {
            (earlier + since).min(OUTAGE)
        }
    }

    /// How much longer the source can't wake the caller for. A clock set back counts as if
    /// the source had just woken the caller, so that it's never kept from it for longer.
    fn wait(&self, now: Time) -> Duration {
        self.failure.woke_at.map_or(Duration::ZERO, |woke_at| {
            WAKE_EVERY.saturating_sub(now.since(woke_at))
        })
    }

    /// The report that the source is down, as news, as its last failed read has it.
    fn outage(&mut self, error: String) -> Report {
        self.is_down_foretold = !self.is_down_said;

        Report {
            event: RunEvent::source_down(error),
            wake: true,
        }
    }

    /// Takes in that the source has failed or gone down, as `event` says, and returns what to
    /// write of it now, if anything: news may have to wait.
    pub fn take(&mut self, event: RunEvent, now: Now) -> Option<Report> {
        match &event {
            RunEvent::SourceDown { error, .. } => {
                let error = error.clone();

                self.go_down(event, error, now)
            }
            RunEvent::SourceFailed { .. } => self.fail(event, now),
            RunEvent::DoorbellFailed { .. } | RunEvent::SourceQuiet { .. } => {
                Some(Report { event, wake: false })
            }
        }
    }

    /// Takes in that the source has failed. The run no longer reads it, so an outage's time
    /// stops.
    fn fail(&mut self, event: RunEvent, now: Now) -> Option<Report> {
        let down_for = Span(self.down_for(now.instant));

        self.failure.down_for = self.failure.down_for.map(|_down_for| down_for);
        self.down_since = None;
        self.down_error = None;

        if self.failure.told {
            let wake = std::mem::take(&mut self.is_owed);

            Some(Report { event, wake })
        } else {
            self.held = Some(event);

            self.review(now)
        }
    }

    /// Takes in that the source says it's down.
    fn go_down(&mut self, event: RunEvent, error: String, now: Now) -> Option<Report> {
        self.down_error = Some(error);
        self.is_down_said = true;

        if !self.failure.told {
            self.failure.down_for.get_or_insert_default();
            self.down_since.get_or_insert(now.instant);
        }

        let is_known = std::mem::take(&mut self.is_down_foretold);

        if std::mem::take(&mut self.is_owed) {
            Some(Report { event, wake: true })
        } else {
            self.review(now)
                .or_else(|| (!is_known).then_some(Report { event, wake: false }))
        }
    }

    /// Takes in that a read of the source failed, as `error` says, which shows that one that
    /// was down still is.
    pub fn take_failing(&mut self, error: String, now: Now) -> Option<Report> {
        self.down_error = Some(error.clone());

        if self.failure.down_for.is_some() && std::mem::take(&mut self.is_owed) {
            Some(self.outage(error))
        } else {
            self.review(now)
        }
    }

    /// Takes in that the source works. Returns whether it was broken, so that the state file
    /// has it so.
    pub fn take_up(&mut self) -> bool {
        let was_broken = self.is_broken();

        *self = Self {
            failure: self.failure.mended(),
            start_after: self.start_after.take(),
            is_owed: false,
            down_since: None,
            down_error: None,
            is_down_said: false,
            is_down_foretold: false,
            held: None,
        };

        was_broken
    }

    /// The news of the source there is to write by `now`, if any: a failure held until the
    /// source may wake the caller again, or an outage that this run has seen and that has
    /// lasted [`OUTAGE`].
    pub fn review(&mut self, now: Now) -> Option<Report> {
        // The local clock may have been set back.
        self.failure.woke_at = self.failure.woke_at.map(|woke_at| woke_at.min(now.time));

        if self.failure.told || !self.wait(now.time).is_zero() {
            None
        } else if let Some(event) = self.held.take() {
            Some(Report { event, wake: true })
        } else if self.down_for(now.instant) >= OUTAGE
            && let Some(error) = self.down_error.clone()
        {
            Some(self.outage(error))
        } else {
            None
        }
    }

    /// Takes back a failure still held as the run departs, to write without waking the
    /// caller. The next run takes it for news again.
    pub fn release(&mut self) -> Option<Report> {
        self.held.take().map(|event| Report { event, wake: false })
    }

    /// Takes in that the run has told the caller that the source is broken, with `event`,
    /// under `seq`. The first time, it's to be acknowledged.
    pub fn told(&mut self, event: &RunEvent, seq: u64, now: Now) {
        let is_first = !self.failure.told;
        let is_down = matches!(event, RunEvent::SourceDown { .. });
        let down_for = Span(self.down_for(now.instant));

        self.failure = Failure {
            told: true,
            unacknowledged: is_first.then_some(seq),
            down_for: is_down.then_some(down_for),
            woke_at: Some(now.time),
            start_after: self.start_after.clone(),
        };

        self.down_since = None;
    }

    /// Whether the run is counting how long the source has been down, which it saves as it
    /// goes.
    pub fn is_counting(&self, now: Instant) -> bool {
        self.down_since.is_some() && self.down_for(now) < OUTAGE
    }

    /// How long until there may be news of the source to write, unless something else happens
    /// to it first, or `None` if there can't be.
    pub fn next_review(&self, now: Now) -> Option<Duration> {
        let outage = self
            .down_error
            .as_ref()
            .map(|_error| OUTAGE.saturating_sub(self.down_for(now.instant)));

        let wait = if self.held.is_some() {
            Some(Duration::ZERO)
        } else {
            outage
        };

        wait.filter(|_wait| !self.failure.told)
            .map(|wait| wait.max(self.wait(now.time)).min(CHECK_EVERY))
    }

    /// What the state file keeps of the source's failures, if anything.
    pub fn to_save(&self, now: Now) -> Option<Failure> {
        let woke_at = self
            .failure
            .woke_at
            .filter(|_woke_at| !self.wait(now.time).is_zero());

        let failure = if self.is_broken() {
            Failure {
                down_for: self
                    .failure
                    .down_for
                    .map(|_down_for| Span(self.down_for(now.instant))),
                woke_at,
                start_after: self.start_after.clone(),
                ..self.failure.clone()
            }
        } else {
            Failure {
                woke_at,
                ..Failure::default()
            }
        };

        (failure != Failure::default()).then_some(failure)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::config::Ack;
    use crate::health::testing::Call;
    use crate::health::testing::Condition;
    use crate::health::testing::Kill;
    use crate::health::testing::Left;
    use crate::health::testing::POLL_INTERVAL;
    use crate::health::testing::World;
    use crate::record;

    const KEY: &str = "test:alerts";

    const OTHER: &str = "test:deploys";

    const MINUTE: Duration = Duration::from_secs(60);

    const HOUR: Duration = Duration::from_secs(3600);

    /// How long after a source starts to fail each poll it says it's down: at the third.
    const NOTICED: Duration = Duration::from_secs(2 * 60);

    fn failed() -> Condition {
        Condition::Failed("not_in_channel".to_owned())
    }

    fn down() -> Condition {
        Condition::Down("exit status 1".to_owned())
    }

    /// A call that waits `quiet_timeout`.
    fn waiting(quiet_timeout: Duration) -> Call {
        Call {
            quiet_timeout,
            ..Call::default()
        }
    }

    /// Whether each failure `left` has woke the caller, in order.
    fn wakes(left: &Left) -> Vec<bool> {
        left.failures()
            .into_iter()
            .map(|(_source, _kind, wake, _error)| wake)
            .collect()
    }

    /// The type of each failure `left` has, and whether it woke the caller, in order.
    fn kinds(left: &Left) -> Vec<(&str, bool)> {
        left.failures()
            .into_iter()
            .map(|(_source, kind, wake, _error)| (kind, wake))
            .collect()
    }

    /// Whether each failure of [`KEY`] woke the caller, for each of `count` runs of `call`.
    async fn wakes_of_runs(world: &mut World, call: Call, count: usize) -> Vec<Vec<bool>> {
        let mut woken = Vec::new();

        for _ in 0..count {
            woken.push(wakes(&world.run(call).await));
        }

        woken
    }

    #[tokio::test(start_paused = true)]
    async fn run_ends_after_its_linger_when_a_source_fails_partway() {
        let mut world = World::new(&[KEY, OTHER]);
        world.set_after(KEY, 10 * MINUTE - MINUTE / 2, failed());

        let left = world.run(Call::default()).await;

        assert_eq!(
            left.failures(),
            [(KEY, record::SOURCE_FAILED, true, "not_in_channel")]
        );
        assert_eq!(left.lasted, 10 * MINUTE + Call::default().linger);
    }

    #[tokio::test(start_paused = true)]
    async fn run_lasts_its_quiet_timeout_once_the_caller_knows_of_a_failure() {
        let mut world = World::new(&[KEY, OTHER]);
        world.set(KEY, failed());
        world.run(Call::default()).await;

        let left = world.run(Call::default()).await;

        assert_eq!(kinds(&left), [(record::SOURCE_FAILED, false)]);
        assert_eq!(left.lasted, Call::default().quiet_timeout);
    }

    #[tokio::test(start_paused = true)]
    async fn run_wakes_the_caller_once_a_source_has_been_down_for_30_minutes() {
        let mut world = World::new(&[KEY]);
        world.set(KEY, down());

        let left = world.run(Call::default()).await;

        let issued: Vec<Duration> = left
            .records
            .iter()
            .map(|record| world.issued_at(record))
            .collect();
        assert_eq!(
            kinds(&left),
            [(record::SOURCE_DOWN, false), (record::SOURCE_DOWN, true)]
        );
        assert_eq!(issued, [NOTICED, NOTICED + 30 * MINUTE]);
    }

    /// Each run is short of 30 minutes, and hours apart, which don't count.
    #[tokio::test(start_paused = true)]
    async fn run_adds_up_how_long_a_source_is_down_over_short_runs() {
        let mut world = World::new(&[KEY]);
        world.set(KEY, down());

        let mut waited = Duration::ZERO;
        let mut runs = 0;

        loop {
            let left = world.run(waiting(10 * MINUTE)).await;
            runs += 1;

            if wakes(&left).contains(&true) {
                waited += left.lasted - Call::default().linger;

                break;
            }

            assert_eq!(left.lasted, 10 * MINUTE);
            waited += left.lasted;
            tokio::time::sleep(3 * HOUR).await;
        }

        assert_eq!(runs, 4);
        assert_eq!(waited, NOTICED + 30 * MINUTE);
    }

    #[tokio::test(start_paused = true)]
    async fn run_killed_loses_no_more_than_a_minute_of_an_outage() {
        let mut world = World::new(&[KEY]);
        world.set(KEY, down());
        let killed = Call {
            kill: Some(Kill::At(NOTICED + 20 * MINUTE)),
            ..Call::default()
        };
        world.run(killed).await;

        let left = world.run(Call::default()).await;

        assert_eq!(
            kinds(&left),
            [(record::SOURCE_DOWN, false), (record::SOURCE_DOWN, true)]
        );
        assert!(left.lasted <= 11 * MINUTE + Call::default().linger);
    }

    #[tokio::test(start_paused = true)]
    async fn run_says_nothing_more_of_an_outage_that_passes() {
        let mut world = World::new(&[KEY]);

        for _ in 0..3 {
            world.set(KEY, down());
            world.set_after(KEY, 25 * MINUTE, Condition::Works);

            let left = world.run(waiting(HOUR)).await;

            assert_eq!(kinds(&left), [(record::SOURCE_DOWN, false)]);
            assert_eq!(left.lasted, HOUR);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn run_wakes_the_caller_at_once_when_a_source_that_is_down_fails() {
        let mut world = World::new(&[KEY]);
        world.set(KEY, down());
        world.set_after(KEY, 10 * MINUTE - MINUTE / 2, failed());

        let left = world.run(Call::default()).await;

        assert_eq!(
            kinds(&left),
            [(record::SOURCE_DOWN, false), (record::SOURCE_FAILED, true)]
        );
        assert_eq!(left.lasted, 10 * MINUTE);
    }

    /// The first run is killed as it lingers, just after it wrote the failure.
    fn killed_lingering() -> Call {
        Call {
            is_acking: false,
            kill: Some(Kill::At(MINUTE / 4)),
            ..Call::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn run_after_a_killed_one_tells_the_caller_again_if_the_source_is_still_broken() {
        let mut world = World::new(&[KEY, OTHER]);
        world.set(KEY, failed());

        let killed = world.run(killed_lingering()).await;
        let unacked = Call {
            is_acking: false,
            ..Call::default()
        };
        let told_again = world.run(unacked).await;

        assert!(killed.is_killed);
        assert_eq!(wakes(&killed), [true]);
        assert_eq!(wakes(&told_again), [true]);
        assert_eq!(told_again.lasted, Call::default().linger);
    }

    #[tokio::test(start_paused = true)]
    async fn run_after_a_killed_one_says_nothing_if_the_source_works() {
        let mut world = World::new(&[KEY, OTHER]);
        world.set(KEY, failed());
        world.run(killed_lingering()).await;
        world.set(KEY, Condition::Works);

        let unacked = Call {
            is_acking: false,
            ..Call::default()
        };
        let left = world.run(unacked).await;

        assert_eq!(left.records, []);
        assert_eq!(left.lasted, Call::default().quiet_timeout);
    }

    /// The run is killed as each save lands in turn, until one that has the failure.
    #[tokio::test(start_paused = true)]
    async fn run_tells_the_caller_of_a_failure_saved_but_never_written() {
        let mut world = World::new(&[KEY]);
        world.set(KEY, failed());
        let mut saves = 1;

        let killed = loop {
            let killed = Call {
                kill: Some(Kill::AsSaved(saves)),
                ..Call::default()
            };
            let left = world.run(killed).await;

            if world.state().failures.contains_key(KEY) {
                break left;
            }

            saves += 1;
        };
        let left = world.run(Call::default()).await;

        assert_eq!(killed.records, []);
        assert_eq!(wakes(&left), [true]);
    }

    #[tokio::test(start_paused = true)]
    async fn run_wakes_a_caller_that_never_acknowledges_twice_for_one_failure() {
        let unacked = Call {
            is_acking: false,
            ..Call::default()
        };
        let mut failing = World::new(&[KEY, OTHER]);
        failing.set(KEY, failed());

        let failing = wakes_of_runs(&mut failing, unacked, 4).await;

        assert_eq!(failing, [[true], [true], [false], [false]]);
    }

    /// A run too short for the source to say it's down still sees that it is.
    #[tokio::test(start_paused = true)]
    async fn run_tells_the_caller_of_an_outage_again_once() {
        let mut world = World::new(&[KEY]);
        world.set(KEY, down());
        let unacked = |quiet_timeout| Call {
            is_acking: false,
            ..waiting(quiet_timeout)
        };
        world.run(unacked(HOUR)).await;

        let short = world.run(unacked(MINUTE / 2)).await;
        let long = world.run(unacked(6 * HOUR)).await;

        assert_eq!(kinds(&short), [(record::SOURCE_DOWN, true)]);
        assert_eq!(kinds(&long), [(record::SOURCE_DOWN, false)]);
        assert_eq!(long.lasted, 6 * HOUR);
    }

    /// In the first world, an earlier run has printed an event.
    #[tokio::test(start_paused = true)]
    async fn run_acknowledges_a_failure_by_ending_normally_under_ack_exit() {
        let by_exit = Call {
            ack: Ack::Exit,
            is_acking: false,
            ..Call::default()
        };
        let mut ended = World::new(&[KEY, OTHER]);
        ended.run(waiting(MINUTE)).await;
        ended.happen(OTHER);
        let earlier = ended.run(by_exit).await;
        ended.set(KEY, failed());
        let mut killed = World::new(&[KEY, OTHER]);
        killed.set(KEY, failed());

        let after_ended = wakes_of_runs(&mut ended, by_exit, 2).await;
        killed
            .run(Call {
                kill: Some(Kill::At(MINUTE / 4)),
                ..by_exit
            })
            .await;
        let after_killed = wakes_of_runs(&mut killed, by_exit, 2).await;

        assert_eq!(earlier.records.len(), 1);
        assert_eq!(after_ended, [[true], [false]]);
        assert_eq!(after_killed, [[true], [false]]);
    }

    /// The source fails, works, and fails again ten minutes after it first did, while a run
    /// waits.
    #[tokio::test(start_paused = true)]
    async fn run_holds_a_source_that_breaks_again_until_an_hour_after_it_last_woke() {
        let mut world = World::new(&[KEY, OTHER]);
        world.set(KEY, failed());
        let first = world.run(Call::default()).await;
        world.set(KEY, Condition::Works);
        world.run(waiting(5 * MINUTE)).await;
        world.set(KEY, failed());

        let second = world.run(Call::default()).await;

        let woken = [&first, &second].map(|left| world.issued_at(&left.records[0]));
        assert_eq!(wakes(&second), [true]);
        assert_eq!(woken[1] - woken[0], HOUR);
    }

    /// Each run is shorter than what's left of the hour, so each says what's broken as it
    /// ends, until one is waiting as the hour is up.
    #[tokio::test(start_paused = true)]
    async fn run_reports_a_failure_it_still_holds_as_it_ends_without_waking() {
        let mut world = World::new(&[KEY, OTHER]);
        world.set(KEY, failed());
        world.run(Call::default()).await;
        world.set(KEY, Condition::Works);
        world.run(waiting(5 * MINUTE)).await;
        world.set(KEY, failed());

        let woken = wakes_of_runs(&mut world, waiting(20 * MINUTE), 4).await;

        assert_eq!(woken, [[false], [false], [true], [false]]);
    }

    /// An event ends the run while the failure is held.
    #[tokio::test(start_paused = true)]
    async fn run_reports_a_failure_it_still_holds_with_the_event_that_ends_it() {
        let mut world = World::new(&[KEY, OTHER]);
        world.set(KEY, failed());
        world.run(Call::default()).await;
        world.set(KEY, Condition::Works);
        world.run(waiting(5 * MINUTE)).await;
        world.set(KEY, failed());
        world.happen(OTHER);

        let left = world.run(Call::default()).await;

        assert_eq!(left.lasted, Call::default().linger);
        assert_eq!(left.records.len(), 2);
        assert_eq!(wakes(&left), [false]);
    }

    #[tokio::test(start_paused = true)]
    async fn run_wakes_at_once_for_a_source_that_breaks_again_after_an_hour() {
        let mut world = World::new(&[KEY, OTHER]);
        world.set(KEY, failed());
        world.run(Call::default()).await;
        world.set(KEY, Condition::Works);
        world.run(waiting(2 * HOUR)).await;
        world.set(KEY, failed());

        let left = world.run(Call::default()).await;

        assert_eq!(wakes(&left), [true]);
        assert_eq!(left.lasted, Call::default().linger);
    }

    /// The run that sees the source work is killed as soon as it has saved that.
    #[tokio::test(start_paused = true)]
    async fn run_saves_at_once_that_a_source_works_again() {
        let mut world = World::new(&[KEY]);
        world.set(KEY, failed());
        world.run(Call::default()).await;
        world.set(KEY, Condition::Works);
        tokio::time::sleep(2 * HOUR).await;
        world
            .run(Call {
                kill: Some(Kill::At(POLL_INTERVAL / 2)),
                ..Call::default()
            })
            .await;
        world.set(KEY, failed());

        let left = world.run(Call::default()).await;

        assert_eq!(wakes(&left), [true]);
    }

    #[tokio::test(start_paused = true)]
    async fn run_tells_the_caller_of_every_source_that_breaks_at_once_together() {
        let mut world = World::new(&[KEY, OTHER]);
        world.set(KEY, failed());
        world.set(OTHER, failed());

        let woken = wakes_of_runs(&mut world, Call::default(), 3).await;

        assert_eq!(woken, [[true, true], [false, false], [false, false]]);
    }

    #[tokio::test(start_paused = true)]
    async fn run_is_paced_by_its_quiet_timeout_once_every_source_is_broken() {
        let mut world = World::new(&[KEY, OTHER]);
        world.set(KEY, failed());
        world.set(OTHER, down());
        let unacked = Call {
            is_acking: false,
            ..waiting(HOUR)
        };

        let mut lasted = Vec::new();

        for _ in 0..8 {
            lasted.push(world.run(unacked).await.lasted);
        }

        // Each source can cut short two runs at most.
        assert!(lasted[4..].iter().all(|lasted| *lasted == HOUR));
    }

    #[tokio::test(start_paused = true)]
    async fn run_without_a_state_file_never_wakes_for_a_failure() {
        let mut world = World::new(&[KEY, OTHER]);
        world.set(KEY, failed());
        world.set(OTHER, down());
        let stateless = Call {
            has_state_file: false,
            ..Call::default()
        };

        for _ in 0..2 {
            let left = world.run(stateless).await;

            assert_eq!(
                kinds(&left),
                [(record::SOURCE_FAILED, false), (record::SOURCE_DOWN, false)]
            );
            assert_eq!(left.lasted, Call::default().quiet_timeout);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn run_takes_a_source_with_a_new_start_after_for_a_new_one() {
        let mut world = World::new(&[KEY, OTHER]);
        world.start_after = Some(serde_json::json!("1"));
        world.set(KEY, failed());
        world.run(Call::default()).await;
        tokio::time::sleep(2 * HOUR).await;

        let same = world.run(Call::default()).await;
        world.start_after = None;
        let unset = world.run(Call::default()).await;
        world.start_after = Some(serde_json::json!("2"));
        let restarted = world.run(Call::default()).await;
        let after = world.run(Call::default()).await;

        assert_eq!(wakes(&same), [false]);
        assert_eq!(wakes(&unset), [false]);
        assert_eq!(wakes(&restarted), [true]);
        assert_eq!(wakes(&after), [false]);
    }

    /// A botwatch from before the state file had `failures` refuses a file with it.
    #[tokio::test(start_paused = true)]
    async fn run_keeps_nothing_of_failures_while_nothing_has_been_broken_for_an_hour() {
        let mut world = World::new(&[KEY]);
        let is_kept = |world: &World| world.state().to_yaml().unwrap().contains("failures");

        world.run(Call::default()).await;
        let before = is_kept(&world);
        world.set(KEY, failed());
        world.run(Call::default()).await;
        let broken = is_kept(&world);
        world.set(KEY, Condition::Works);
        world.run(waiting(2 * HOUR)).await;
        let mended = is_kept(&world);

        assert!(!before);
        assert!(broken);
        assert!(!mended);
    }

    fn now(time: &str, instant: Instant) -> Now {
        Now {
            time: Time::parse(time).unwrap(),
            instant,
        }
    }

    fn wake_of(report: Option<Report>) -> Option<bool> {
        report.map(|report| report.wake)
    }

    /// The local clock goes on while the machine sleeps, and the run's own doesn't.
    #[test]
    fn review_leaves_the_time_asleep_out_of_an_outage() {
        let start = Instant::now();
        let mut health = Health::new(None, None, now("2026-08-01T09:00:00Z", start));

        let first = health.take(
            RunEvent::source_down("exit status 1".to_owned()),
            now("2026-08-01T09:00:00Z", start),
        );
        let woken_up = health.review(now("2026-08-01T17:00:00Z", start + 10 * MINUTE));
        let lasting = health.review(now("2026-08-01T17:20:00Z", start + 30 * MINUTE));

        assert_eq!(wake_of(first), Some(false));
        assert_eq!(wake_of(woken_up), None);
        assert_eq!(wake_of(lasting), Some(true));
    }

    #[test]
    fn review_counts_the_time_asleep_towards_the_hour_between_wakes() {
        let start = Instant::now();
        let woke = Failure {
            woke_at: Some(Time::parse("2026-08-01T09:00:00Z").unwrap()),
            ..Failure::default()
        };
        let mut health = Health::new(Some(&woke), None, now("2026-08-01T09:10:00Z", start));

        let held = health.take(
            RunEvent::source_failed("not_in_channel".to_owned()),
            now("2026-08-01T09:10:00Z", start),
        );
        let next = health.next_review(now("2026-08-01T09:10:00Z", start));
        let woken_up = health.review(now("2026-08-01T17:00:00Z", start + MINUTE));

        assert_eq!(wake_of(held), None);
        assert!(next.is_some_and(|wait| wait <= MINUTE));
        assert_eq!(wake_of(woken_up), Some(true));
    }

    #[test]
    fn review_waits_no_longer_than_an_hour_after_the_clock_is_set_back() {
        let start = Instant::now();
        let woke = Failure {
            woke_at: Some(Time::parse("2026-08-09T09:00:00Z").unwrap()),
            ..Failure::default()
        };
        let mut health = Health::new(Some(&woke), None, now("2026-08-01T09:00:00Z", start));

        let held = health.take(
            RunEvent::source_failed("not_in_channel".to_owned()),
            now("2026-08-01T09:00:00Z", start),
        );
        let later = health.review(now("2026-08-01T10:00:00Z", start + HOUR));

        assert_eq!(wake_of(held), None);
        assert_eq!(wake_of(later), Some(true));
    }
}
