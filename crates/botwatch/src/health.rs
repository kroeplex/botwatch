//! The health of each source, as a run with a state file keeps it: whether the source is
//! broken, and whether the caller knows, which decide whether its next failure is news. A
//! failure that's news wakes the caller.

#[cfg(test)]
pub(crate) mod testing;

use std::time::Duration;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::duration::Span;
use crate::record::RunEvent;
use crate::source::Fault;
use crate::time::Time;

/// How long an outage lasts before it's news, counting only time that a run spent waiting
/// with the machine awake and online.
pub const OUTAGE: Duration = Duration::from_secs(30 * 60);

/// How long an outage lasts before it's told along with another that's news, so that sources
/// that go down together wake the caller once.
pub const JOINS_AFTER: Duration = Duration::from_secs(25 * 60);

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

/// What the caller has been told of a broken source.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Told {
    /// That it's down.
    Down,

    /// That it failed, whatever has come of it since.
    Failed,
}

/// What the state file keeps of a source's failures: that it's broken, until it works again,
/// and when it last woke the caller, for [`WAKE_EVERY`].
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Failure {
    /// What the caller has been told of it, if anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub told: Option<Told>,

    /// The `seq` of the record that first told the caller so, until it's acknowledged. The
    /// next run to start takes one that isn't for `owed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unacknowledged: Option<u64>,

    /// Whether the caller is owed being told again, whatever it has acknowledged since.
    #[serde(default, skip_serializing_if = "is_false")]
    pub owed: bool,

    /// How long it has been down, while the caller hasn't been told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub down_for: Option<Span>,

    /// Whether it uses the network and couldn't connect at its last try.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unconnected: bool,

    /// When it last woke the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub woke_at: Option<Time>,

    /// The `start_after` the config gave it when it broke. Another one makes it a new source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_after: Option<Value>,
}

impl Failure {
    /// Whether the source is broken, rather than one that has been.
    pub fn is_broken(&self) -> bool {
        self.told.is_some() || self.down_for.is_some()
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

    /// How long the run has been online, by its own clock, which stops while the machine
    /// sleeps.
    pub online: Duration,

    /// Whether the machine looks offline.
    pub is_offline: bool,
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

    /// How long the run had been online when it began to count the source as down, while it
    /// does.
    down_since: Option<Duration>,

    /// Why the source couldn't be read, by its last read in this run that failed without
    /// failing the source; none until one has.
    down_error: Option<String>,

    /// Whether this run has written that the source is down, since it last worked.
    is_down_written: bool,

    /// A failure that's news, held until the source may wake the caller again.
    held: Option<RunEvent>,
}

impl Health {
    /// A source whose failures so far are `failure`, none of them in this run.
    fn of(failure: Failure, start_after: Option<Value>) -> Self {
        Self {
            failure,
            start_after,
            down_since: None,
            down_error: None,
            is_down_written: false,
            held: None,
        }
    }

    /// The health of a source from what the state file keeps of its failures, if anything. A
    /// source the config now gives another `start_after` is a new one, and so is one the
    /// state file keeps nothing of: both count as working. A failure that the caller hasn't
    /// acknowledged by now is owed.
    pub fn new(stored: Option<&Failure>, start_after: Option<&Value>, now: Now) -> Self {
        let stored = stored.cloned().unwrap_or_default();

        let is_restarted = start_after.is_some() && start_after != stored.start_after.as_ref();

        let mut failure = if is_restarted {
            stored.mended()
        } else {
            stored
        };

        failure.owed |= failure.unacknowledged.take().is_some();

        Self {
            down_since: failure.down_for.map(|_down_for| now.online),
            ..Self::of(failure, start_after.cloned())
        }
    }

    /// Whether the source is broken, as far as the run knows, so that the run needs to hear
    /// when it works.
    pub fn is_broken(&self) -> bool {
        self.failure.is_broken()
    }

    /// How long the source has been down, over every run, up to [`OUTAGE`], while the caller
    /// hasn't been told.
    fn down_for(&self, now: Now) -> Duration {
        let earlier = self.failure.down_for.map_or(Duration::ZERO, |span| span.0);

        let since = self
            .down_since
            .map_or(Duration::ZERO, |since| now.online.saturating_sub(since));

        (earlier + since).min(OUTAGE)
    }

    /// How much longer the source can't wake the caller for. A clock set back counts as if
    /// the source had just woken the caller, so that it's never kept from it for longer.
    fn wait(&self, now: Time) -> Duration {
        self.failure.woke_at.map_or(Duration::ZERO, |woke_at| {
            WAKE_EVERY.saturating_sub(now.since(woke_at))
        })
    }

    /// Whether the caller hasn't been told of an outage that has lasted `least`, and may be.
    /// While the machine looks offline, there's no telling whether the source is down.
    fn is_untold(&self, least: Duration, now: Now) -> bool {
        self.failure.told.is_none()
            && self.down_for(now) >= least
            && self.wait(now.time).is_zero()
            && !now.is_offline
    }

    /// The report that the source is down, as `error` says, as news.
    fn tell_down(&mut self, error: String) -> Report {
        self.is_down_written = true;

        Report {
            event: RunEvent::source_down(error),
            wake: true,
        }
    }

    /// Takes in that a read of the source failed, as `fault` says, short of failing it. Unless
    /// another source reports it, that starts an outage, if there's none. Returns the outage
    /// to write, once it has lasted [`OUTAGE`], or if the caller is owed it.
    pub fn take_failing(&mut self, fault: Fault, now: Now) -> Option<Report> {
        if self.failure.told.is_none() && (!fault.is_shared || self.is_broken()) {
            self.failure.down_for.get_or_insert_default();
            self.down_since.get_or_insert(now.online);
            self.down_error = Some(fault.error.clone());
        }

        let is_owed = self.failure.owed && self.failure.told == Some(Told::Down) && !now.is_offline;

        (is_owed || self.is_untold(OUTAGE, now)).then(|| self.tell_down(fault.error))
    }

    /// Takes in that a read of the source failed, as `fault` says, which has taken it down.
    /// Returns what to write of it: that it's news, or else that it's down, once per outage.
    pub fn go_down(&mut self, fault: Fault, now: Now) -> Option<Report> {
        let error = fault.error.clone();
        let is_owed = self.failure.owed && !now.is_offline;
        let news = self.take_failing(fault, now);

        if news.is_some() {
            news
        } else if is_owed {
            Some(self.tell_down(error))
        } else {
            let is_written = std::mem::replace(&mut self.is_down_written, true);

            (!is_written).then(|| Report {
                event: RunEvent::source_down(error),
                wake: false,
            })
        }
    }

    /// Takes in that the source has failed, as `error` says. The run no longer reads it, so an
    /// outage's time stops. Returns the failure to write now: news may have to wait. It's news
    /// even after an outage the caller has been told of.
    pub fn fail(&mut self, error: String, now: Now) -> Option<Report> {
        let event = RunEvent::source_failed(error);
        let down_for = Span(self.down_for(now));

        self.failure.down_for = self.failure.down_for.map(|_down_for| down_for);
        self.down_since = None;
        self.down_error = None;

        if self.failure.owed || self.failure.told == Some(Told::Failed) {
            Some(Report {
                event,
                wake: self.failure.owed,
            })
        } else {
            self.held = Some(event);

            self.review(now)
        }
    }

    /// Takes in that the source works.
    pub fn take_up(&mut self) {
        *self = Self::of(self.failure.mended(), self.start_after.take());
    }

    /// The failure held until the source may wake the caller again, once it may, by `now`.
    pub fn review(&mut self, now: Now) -> Option<Report> {
        // The local clock may have been set back.
        self.failure.woke_at = self.failure.woke_at.map(|woke_at| woke_at.min(now.time));

        let may_wake = self.wait(now.time).is_zero();

        self.held
            .take_if(|_event| may_wake)
            .map(|event| Report { event, wake: true })
    }

    /// The outage to tell the caller of along with another source's, if this run has seen it
    /// and it has lasted [`JOINS_AFTER`].
    pub fn join(&mut self, now: Now) -> Option<Report> {
        let error = self
            .down_error
            .clone()
            .filter(|_error| self.is_untold(JOINS_AFTER, now))?;

        Some(self.tell_down(error))
    }

    /// Takes back a failure still held as the run departs, to write without waking the
    /// caller. The next run takes it for news again.
    pub fn release(&mut self) -> Option<Report> {
        self.held.take().map(|event| Report { event, wake: false })
    }

    /// Takes in that the run has told the caller that the source is broken, with `event`,
    /// under `seq`. The first time it's told so, it's to be acknowledged.
    pub fn told(&mut self, event: &RunEvent, seq: u64, now: Now) {
        let is_down = matches!(event, RunEvent::SourceDown { .. });

        let told = if is_down && self.failure.told != Some(Told::Failed) {
            Told::Down
        } else {
            Told::Failed
        };

        let is_first = self.failure.told != Some(told);

        self.failure = Failure {
            told: Some(told),
            unacknowledged: is_first.then_some(seq),
            woke_at: Some(now.time),
            ..Failure::default()
        };

        self.down_since = None;
        self.down_error = None;
    }

    /// How long until how long the source has been down is next to be saved, if the run is
    /// counting it, `saved` being what the state file has of the source.
    pub fn checkpoint_in(&self, saved: Option<&Failure>, now: Now) -> Option<Duration> {
        let saved = saved
            .and_then(|failure| failure.down_for)
            .map_or(Duration::ZERO, |span| span.0);
        let due = (saved + CHECK_EVERY).min(OUTAGE);

        let is_counting = self.down_since.is_some() && !now.is_offline && saved < OUTAGE;

        is_counting.then(|| due.saturating_sub(self.down_for(now)))
    }

    /// How long until the run is to look again at the failure it holds, if it holds one.
    pub fn next_review(&self, now: Now) -> Option<Duration> {
        self.held
            .as_ref()
            .map(|_event| self.wait(now.time).min(CHECK_EVERY))
    }

    /// What the state file keeps of the source's failures, if anything, given whether it
    /// couldn't connect at its last try.
    pub fn to_save(&self, is_unconnected: bool, now: Now) -> Option<Failure> {
        let woke_at = self
            .failure
            .woke_at
            .filter(|_woke_at| !self.wait(now.time).is_zero());

        let failure = if self.is_broken() {
            Failure {
                down_for: self
                    .failure
                    .down_for
                    .map(|_down_for| Span(self.down_for(now))),
                unconnected: is_unconnected,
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
    use crate::health::testing::READ_TIME;
    use crate::health::testing::RETRY_TIME;
    use crate::health::testing::Reading;
    use crate::health::testing::World;
    use crate::network::Reach;
    use crate::record;

    const KEY: &str = "test:alerts";

    const OTHER: &str = "test:deploys";

    const MINUTE: Duration = Duration::from_secs(60);

    const HOUR: Duration = Duration::from_secs(3600);

    /// How long after a poll of a command ends the next one does.
    const POLLED_EVERY: Duration = POLL_INTERVAL.saturating_add(READ_TIME);

    /// The longest that news of an outage waits for a read to fail: a service's.
    const FAILS_EVERY: Duration = POLLED_EVERY.saturating_add(RETRY_TIME);

    /// A service on the network, polled as by default.
    const SERVICE: Reading = Reading {
        uses_network: true,
        poll_interval: POLL_INTERVAL,
        read_time: READ_TIME,
    };

    fn failed() -> Condition {
        Condition::Failed("not_in_channel".to_owned())
    }

    fn down() -> Condition {
        Condition::Down("exit status 1".to_owned())
    }

    fn unreachable() -> Condition {
        Condition::Unreachable("connection refused".to_owned())
    }

    /// Whether `actual` is `least`, or longer by no more than a poll takes to come round.
    fn is_soon_after(least: Duration, actual: Duration) -> bool {
        (least..=least + FAILS_EVERY).contains(&actual)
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

    /// Runs `call` until a run wakes the caller for a broken source. Returns that run, how
    /// many there were before it, and how long they all waited, but for the linger of the last.
    async fn run_until_woken(world: &mut World, call: Call) -> (Left, usize, Duration) {
        let mut left = world.run(call).await;
        let mut waited = left.lasted;
        let mut earlier = 0;

        while !wakes(&left).contains(&true) {
            assert!(earlier < 100, "never woken in {waited:?}");

            left = world.run(call).await;
            waited += left.lasted;
            earlier += 1;
        }

        (left, earlier, waited.saturating_sub(call.linger))
    }

    #[tokio::test(start_paused = true)]
    async fn run_ends_after_its_linger_when_a_source_fails_partway() {
        let mut world = World::new(&[KEY, OTHER]);
        world.set_after(KEY, 10 * MINUTE, failed());

        let left = world.run(Call::default()).await;

        assert_eq!(
            left.failures(),
            [(KEY, record::SOURCE_FAILED, true, "not_in_channel")]
        );
        assert!(is_soon_after(
            10 * MINUTE + Call::default().linger,
            left.lasted
        ));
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

        // The first read fails, and the third says that it's down.
        let issued: Vec<Duration> = left
            .records
            .iter()
            .map(|record| world.issued_at(record))
            .collect();
        assert_eq!(
            kinds(&left),
            [(record::SOURCE_DOWN, false), (record::SOURCE_DOWN, true)]
        );
        assert_eq!(issued[0], READ_TIME + 2 * POLLED_EVERY);
        assert!(is_soon_after(READ_TIME + 30 * MINUTE, issued[1]));
    }

    /// Each run is short of 30 minutes, and hours apart, which don't count.
    #[tokio::test(start_paused = true)]
    async fn run_adds_up_how_long_a_source_is_down_over_short_runs() {
        let mut world = World::new(&[KEY]);
        world.set(KEY, down());

        for _ in 0..3 {
            let left = world.run(waiting(9 * MINUTE)).await;

            assert_eq!(kinds(&left), [(record::SOURCE_DOWN, false)]);
            tokio::time::sleep(3 * HOUR).await;
        }

        let (_left, earlier, waited) = run_until_woken(&mut world, waiting(9 * MINUTE)).await;

        assert_eq!(earlier, 0);
        assert!(is_soon_after(READ_TIME + 3 * MINUTE, waited));
    }

    /// No run is long enough for the source to say that it's down.
    #[tokio::test(start_paused = true)]
    async fn run_adds_up_an_outage_of_a_source_read_once_a_run() {
        let daily = Reading {
            poll_interval: 24 * HOUR,
            ..Reading::default()
        };
        let mut world = World::reading(&[(KEY, daily)]);
        world.set(KEY, down());

        let (left, _earlier, waited) = run_until_woken(&mut world, waiting(MINUTE)).await;

        assert_eq!(
            left.failures(),
            [(KEY, record::SOURCE_DOWN, true, "exit status 1")]
        );
        assert!((30 * MINUTE..=32 * MINUTE).contains(&waited));
    }

    /// Each run ends as it lingers after the other source's event.
    #[tokio::test(start_paused = true)]
    async fn run_adds_up_an_outage_while_another_source_keeps_ending_the_run() {
        let mut world = World::new(&[KEY, OTHER]);
        world.set(KEY, down());
        let mut waited = Duration::ZERO;

        let woken = loop {
            world.happen(OTHER);
            let left = world.run(Call::default()).await;
            waited += left.lasted;

            if left.failures().len() == 1 || waited > HOUR {
                break kinds(&left)[0] == (record::SOURCE_DOWN, true);
            }
        };

        assert!(woken);
        assert!((30 * MINUTE..=32 * MINUTE).contains(&waited));
    }

    /// The service is down for a minute, and isn't read again for half an hour.
    #[tokio::test(start_paused = true)]
    async fn run_tells_of_an_outage_only_as_a_read_fails() {
        let slow = Reading {
            poll_interval: 31 * MINUTE,
            ..SERVICE
        };
        let mut world = World::reading(&[(KEY, slow)]);
        world.set(KEY, down());
        world.set_after(KEY, MINUTE, Condition::Works);

        let left = world.run(Call::default()).await;

        assert_eq!(kinds(&left), [(record::SOURCE_DOWN, false)]);
        assert_eq!(left.lasted, Call::default().quiet_timeout);
    }

    /// The command fails too, as one that needs the network does. Its outage has lasted ten
    /// minutes as the network goes, and goes on for five hours without it. How soon a poll of
    /// the service notices either adds or takes a minute or so.
    #[tokio::test(start_paused = true)]
    async fn run_leaves_the_time_offline_out_of_an_outage() {
        let mut world = World::reading(&[(KEY, Reading::default()), (OTHER, SERVICE)]);
        world.set(KEY, down());
        world.set_after(OTHER, 10 * MINUTE, unreachable());
        world.set_after(OTHER, 5 * HOUR + 10 * MINUTE, Condition::Works);

        let left = world.run(Call::default()).await;

        let failures = left.failures();
        assert_eq!(
            failures[..2],
            [
                (KEY, record::SOURCE_DOWN, false, "exit status 1"),
                (OTHER, record::SOURCE_DOWN, false, "connection refused"),
            ]
        );
        assert_eq!(
            failures[2..],
            [(KEY, record::SOURCE_DOWN, true, "exit status 1")]
        );
        assert!((5 * HOUR + 28 * MINUTE..=5 * HOUR + 33 * MINUTE).contains(&left.lasted));
    }

    /// The service answers at first, and by its next read, half an hour later, can't be
    /// reached any more.
    #[tokio::test(start_paused = true)]
    async fn run_tells_of_no_outage_as_a_read_finds_the_machine_offline() {
        let slow = Reading {
            poll_interval: 31 * MINUTE,
            ..SERVICE
        };
        let mut world = World::reading(&[(KEY, slow)]);
        world.set(KEY, down());
        world.set_after(KEY, MINUTE, unreachable());

        let left = world.run(Call::default()).await;

        assert_eq!(kinds(&left), [(record::SOURCE_DOWN, false)]);
        assert_eq!(left.lasted, Call::default().quiet_timeout);
    }

    /// Each run takes most of its time to find for itself that the service can't be reached.
    #[tokio::test(start_paused = true)]
    async fn run_knows_from_the_one_before_that_the_machine_is_offline() {
        let slow = Reading {
            read_time: Duration::from_secs(20),
            ..SERVICE
        };
        let mut world = World::reading(&[(KEY, Reading::default()), (OTHER, slow)]);
        world.set(KEY, down());
        world.set(OTHER, unreachable());

        let offline = wakes_of_runs(&mut world, waiting(MINUTE), 100).await;
        world.set(OTHER, Condition::Works);
        let online = world.run(waiting(20 * MINUTE)).await;
        let (_left, _earlier, waited) = run_until_woken(&mut world, Call::default()).await;

        assert!(!offline.concat().contains(&true));
        assert_eq!(wakes(&online), [false]);
        assert!(waited <= 12 * MINUTE);
    }

    /// The other service is reached, whatever it answers, so the machine is online.
    #[tokio::test(start_paused = true)]
    async fn run_wakes_the_caller_for_a_service_it_cannot_connect_to_while_online() {
        for condition in [Condition::Works, failed()] {
            let mut world = World::reading(&[(KEY, SERVICE), (OTHER, SERVICE)]);
            world.set(OTHER, condition.clone());
            world.run(Call::default()).await;
            world.set(KEY, unreachable());

            let (left, _earlier, waited) = run_until_woken(&mut world, Call::default()).await;

            assert!(left.failures().contains(&(
                KEY,
                record::SOURCE_DOWN,
                true,
                "connection refused"
            )));
            assert!(
                is_soon_after(30 * MINUTE, waited),
                "{condition:?}: {waited:?}"
            );
        }
    }

    /// There's nothing to tell that the machine is offline by.
    #[tokio::test(start_paused = true)]
    async fn run_counts_all_of_an_outage_of_a_lone_command() {
        let mut world = World::new(&[KEY]);
        world.set(KEY, unreachable());

        let (_left, _earlier, waited) = run_until_woken(&mut world, Call::default()).await;

        assert!(is_soon_after(READ_TIME + 30 * MINUTE, waited));
    }

    #[tokio::test(start_paused = true)]
    async fn run_waits_to_be_online_to_tell_the_caller_of_an_outage_again() {
        let mut world = World::reading(&[(KEY, SERVICE)]);
        world.set(KEY, down());
        world.run(Call::default()).await;
        let unacked = Call {
            is_acking: false,
            ..waiting(HOUR)
        };

        world.set(KEY, unreachable());
        let offline = world.run(unacked).await;
        world.set(KEY, down());
        let online = world.run(unacked).await;

        assert_eq!(kinds(&offline), [(record::SOURCE_DOWN, false)]);
        assert_eq!(offline.lasted, HOUR);
        assert_eq!(kinds(&online), [(record::SOURCE_DOWN, true)]);
    }

    /// The third is down for too short a time to be news, or to be told with the others.
    #[tokio::test(start_paused = true)]
    async fn run_tells_of_outages_that_began_minutes_apart_together() {
        const THIRD: &str = "test:releases";

        let mut world = World::new(&[KEY, OTHER, THIRD]);
        world.set(OTHER, down());
        world.set_after(KEY, 4 * MINUTE, down());
        world.set_after(THIRD, 10 * MINUTE, down());

        let left = world.run(Call::default()).await;
        let next = world.run(waiting(5 * MINUTE)).await;

        let news: Vec<&str> = left
            .failures()
            .into_iter()
            .filter(|(_source, _kind, wake, _error)| *wake)
            .map(|(source, _kind, _wake, _error)| source)
            .collect();
        assert_eq!(news, [OTHER, KEY]);
        assert!(!wakes(&next).contains(&true));
    }

    #[tokio::test(start_paused = true)]
    async fn run_killed_loses_no_more_than_a_minute_of_an_outage() {
        let mut world = World::new(&[KEY]);
        world.set(KEY, down());
        let killed = Call {
            kill: Some(Kill::At(20 * MINUTE)),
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
        world.set_after(KEY, 10 * MINUTE, failed());

        let left = world.run(Call::default()).await;

        assert_eq!(
            kinds(&left),
            [(record::SOURCE_DOWN, false), (record::SOURCE_FAILED, true)]
        );
        assert!(is_soon_after(
            10 * MINUTE + Call::default().linger,
            left.lasted
        ));
    }

    /// The caller knows of the outage, and hears of the failure an hour after that.
    #[tokio::test(start_paused = true)]
    async fn run_wakes_the_caller_once_more_when_an_outage_turns_into_a_failure() {
        let mut world = World::new(&[KEY]);
        world.set(KEY, down());
        let outage = world.run(Call::default()).await;
        world.set(KEY, failed());

        let failure = world.run(Call::default()).await;
        let after = world.run(Call::default()).await;
        world.set(KEY, down());
        let down_again = world.run(Call::default()).await;

        let told = [outage.records.last(), failure.records.last()]
            .map(|record| world.issued_at(record.unwrap()));
        assert_eq!(kinds(&failure), [(record::SOURCE_FAILED, true)]);
        assert_eq!(told[1] - told[0], HOUR);
        assert_eq!(kinds(&after), [(record::SOURCE_FAILED, false)]);
        assert_eq!(kinds(&down_again), [(record::SOURCE_DOWN, false)]);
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
        assert_eq!(told_again.lasted, READ_TIME + Call::default().linger);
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

    /// The run after the killed one ends for another source's event before it can tell the
    /// caller, which acknowledges that event, and with it every `seq` before.
    #[tokio::test(start_paused = true)]
    async fn run_still_tells_of_a_failure_nobody_saw_after_a_later_event_is_acknowledged() {
        let slow = Reading {
            read_time: Duration::from_secs(10),
            ..Reading::default()
        };
        let mut world = World::reading(&[(KEY, slow), (OTHER, Reading::default())]);
        world.set(KEY, failed());
        let unacked = Call {
            is_acking: false,
            linger: Duration::ZERO,
            ..Call::default()
        };

        let killed = world.run(killed_lingering()).await;
        world.happen(OTHER);
        let event = world.run(unacked).await;
        let told = world.run(Call::default()).await;
        let after = world.run(Call::default()).await;

        assert_eq!(wakes(&killed), [true]);
        assert_eq!(kinds(&event), []);
        assert_eq!(event.records.len(), 1);
        assert_eq!(wakes(&told), [true]);
        assert_eq!(wakes(&after), [false]);
    }

    /// Both runs that nobody saw the failure in are killed, the second as soon as it has
    /// replayed an event, which came after the failure, and which the caller acknowledges.
    #[tokio::test(start_paused = true)]
    async fn run_still_tells_of_a_failure_nobody_saw_after_a_replay_is_acknowledged() {
        let slow = Reading {
            read_time: 2 * READ_TIME,
            ..Reading::default()
        };
        let mut world = World::reading(&[(KEY, Reading::default()), (OTHER, slow)]);
        world.set(KEY, failed());
        world.happen(OTHER);
        let killed = world.run(killed_lingering()).await;

        let replay = world
            .run(Call {
                kill: Some(Kill::At(READ_TIME / 2)),
                ..killed_lingering()
            })
            .await;
        let told = world.run(Call::default()).await;

        assert_eq!(killed.records.len(), 2);
        assert_eq!(replay.records.len(), 1);
        assert_eq!(wakes(&told), [true]);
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

        let short = world.run(unacked(MINUTE)).await;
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

    /// The run no longer reads the source, so it can't tell.
    #[tokio::test(start_paused = true)]
    async fn run_tells_of_a_failure_it_held_though_the_source_has_been_fixed() {
        let mut world = World::new(&[KEY, OTHER]);
        world.set(KEY, failed());
        world.run(Call::default()).await;
        world.set(KEY, Condition::Works);
        world.run(waiting(5 * MINUTE)).await;
        world.set(KEY, failed());
        world.set_after(KEY, 10 * MINUTE, Condition::Works);

        let held = world.run(Call::default()).await;
        let after = world.run(waiting(5 * MINUTE)).await;

        assert_eq!(wakes(&held), [true]);
        assert_eq!(after.records, []);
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

        assert_eq!(left.lasted, READ_TIME + Call::default().linger);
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
        assert_eq!(left.lasted, READ_TIME + Call::default().linger);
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

    /// The time `time` by the local clock, `online` into the run.
    fn now(time: &str, online: Duration) -> Now {
        Now {
            time: Time::parse(time).unwrap(),
            online,
            is_offline: false,
        }
    }

    fn fault() -> Fault {
        Fault::new("exit status 1".to_owned(), Reach::Unknown)
    }

    fn wake_of(report: Option<Report>) -> Option<bool> {
        report.map(|report| report.wake)
    }

    /// The local clock goes on while the machine sleeps, and the run's own doesn't.
    #[test]
    fn take_failing_leaves_the_time_asleep_out_of_an_outage() {
        let mut health = Health::new(None, None, now("2026-08-01T09:00:00Z", Duration::ZERO));

        let first = health.take_failing(fault(), now("2026-08-01T09:00:00Z", Duration::ZERO));
        let woken_up = health.take_failing(fault(), now("2026-08-01T17:00:00Z", 10 * MINUTE));
        let lasting = health.take_failing(fault(), now("2026-08-01T17:20:00Z", 30 * MINUTE));

        assert_eq!(wake_of(first), None);
        assert_eq!(wake_of(woken_up), None);
        assert_eq!(wake_of(lasting), Some(true));
    }

    /// The source shares what it reads with one that reports the outage.
    #[test]
    fn take_failing_leaves_an_outage_another_source_reports_to_it() {
        let shared = Fault {
            is_shared: true,
            ..fault()
        };
        let mut health = Health::new(None, None, now("2026-08-01T09:00:00Z", Duration::ZERO));

        health.take_failing(shared.clone(), now("2026-08-01T09:00:00Z", Duration::ZERO));
        let lasting = health.take_failing(shared, now("2026-08-01T10:00:00Z", HOUR));

        assert_eq!(lasting, None);
        assert!(!health.is_broken());
    }

    #[test]
    fn review_counts_the_time_asleep_towards_the_hour_between_wakes() {
        let woke = Failure {
            woke_at: Some(Time::parse("2026-08-01T09:00:00Z").unwrap()),
            ..Failure::default()
        };
        let failed_at = now("2026-08-01T09:10:00Z", Duration::ZERO);
        let mut health = Health::new(Some(&woke), None, failed_at);

        let held = health.fail("not_in_channel".to_owned(), failed_at);
        let next = health.next_review(failed_at);
        let woken_up = health.review(now("2026-08-01T17:00:00Z", MINUTE));

        assert_eq!(wake_of(held), None);
        assert!(next.is_some_and(|wait| wait <= MINUTE));
        assert_eq!(wake_of(woken_up), Some(true));
    }

    #[test]
    fn review_waits_no_longer_than_an_hour_after_the_clock_is_set_back() {
        let woke = Failure {
            woke_at: Some(Time::parse("2026-08-09T09:00:00Z").unwrap()),
            ..Failure::default()
        };
        let failed_at = now("2026-08-01T09:00:00Z", Duration::ZERO);
        let mut health = Health::new(Some(&woke), None, failed_at);

        let held = health.fail("not_in_channel".to_owned(), failed_at);
        let later = health.review(now("2026-08-01T10:00:00Z", HOUR));

        assert_eq!(wake_of(held), None);
        assert_eq!(wake_of(later), Some(true));
    }
}
