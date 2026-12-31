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
use crate::network::Reach;
use crate::record::RunEvent;
use crate::source::Fault;
use crate::time::Time;

/// How long an outage lasts before it's news, counting only time that a run spent waiting
/// with the machine awake and online.
pub const OUTAGE: Duration = Duration::from_secs(30 * 60);

/// How long an outage lasts before it's news even while the machine looks offline, counting
/// all the time that a run spent waiting with the machine awake. It's only for a source that
/// fails in some other way than by not connecting, since its outage may not be the network's.
pub const OUTAGE_OFFLINE: Duration = Duration::from_secs(12 * 3600);

/// How much sooner than either an outage is told along with another that's news, so that
/// sources that go down together wake the caller once.
pub const JOINS_EARLY: Duration = Duration::from_secs(5 * 60);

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

/// How the caller is owed being told again of a broken source.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Owed {
    /// Once, as news.
    Wake,

    /// In every run, without waking it, since it has been told again as news already.
    Replay,
}

/// What the state file keeps of a source's failures: that it's broken, until it works again,
/// and when it last woke the caller, for [`WAKE_EVERY`].
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Failure {
    /// What the caller has been told of it, if anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub told: Option<Told>,

    /// The `seq` of the last record that told the caller so, until it's acknowledged. The next
    /// run to start takes one that isn't for `owed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unacknowledged: Option<u64>,

    /// How the caller is owed being told so again, if it is: until it acknowledges a record
    /// that does, whatever else it acknowledges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owed: Option<Owed>,

    /// How long it has been down, while the caller hasn't been told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub down_for: Option<Span>,

    /// How long it has been down with the machine awake, whether it was online or not, since
    /// it last failed to connect, while the caller hasn't been told or is owed being told
    /// again as news.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awake_for: Option<Span>,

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

    /// This failure, acknowledged if the last record that told the caller is up to `seq`.
    pub fn acknowledge(&self, seq: u64) -> Self {
        let mut failure = self.clone();

        if failure
            .unacknowledged
            .take_if(|told| *told <= seq)
            .is_some()
        {
            failure.owed = None;
            failure.awake_for = None;
        }

        failure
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

    /// By the run's own clock, which stops while the machine sleeps.
    pub awake: Instant,

    /// How long the run has been online, by its own clock, which stops while the machine
    /// sleeps.
    pub online: Duration,

    /// Whether the machine looks offline.
    pub is_offline: bool,
}

/// A failure to write now.
#[derive(Debug, PartialEq)]
pub struct Report {
    pub event: RunEvent,

    /// Whether an earlier run told the caller that the source is broken, and the caller hasn't
    /// acknowledged that.
    pub replay: bool,

    /// Whether it's news, so that it wakes the caller.
    pub wake: bool,
}

/// One source's health, as a run has it.
#[derive(Debug)]
pub struct Health {
    /// What the state file keeps, but for the time this run has added to `down_for` and
    /// `awake_for`.
    failure: Failure,

    /// The `start_after` the config gives the source.
    start_after: Option<Value>,

    /// How long the run had been online when it began to count the source as down, while it
    /// does.
    down_since: Option<Duration>,

    /// When the run began to add to `awake_for`, while it does.
    awake_since: Option<Instant>,

    /// Why the source couldn't be read, by its last read in this run that failed without
    /// failing the source; none until one has.
    down_error: Option<String>,

    /// The source's last read, if it failed and its outage would have been news then, had the
    /// machine not looked offline: when, by the run's own clock, and why.
    passed_over: Option<(Instant, String)>,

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
            awake_since: None,
            down_error: None,
            passed_over: None,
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

        if failure.unacknowledged.take().is_some() {
            failure.owed.get_or_insert(Owed::Wake);
        }

        Self {
            down_since: failure.down_for.map(|_down_for| now.online),
            awake_since: failure.awake_for.map(|_awake_for| now.awake),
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

    /// How long the source has been down with the machine awake, over every run, up to
    /// [`OUTAGE_OFFLINE`], since it last failed to connect.
    fn awake_for(&self, now: Now) -> Duration {
        let earlier = self.failure.awake_for.map_or(Duration::ZERO, |span| span.0);

        let since = self.awake_since.map_or(Duration::ZERO, |since| {
            now.awake.saturating_duration_since(since)
        });

        (earlier + since).min(OUTAGE_OFFLINE)
    }

    /// What the state file keeps of the source, with the time this run has added by `now`.
    fn counted(&self, now: Now) -> Failure {
        let down_for = self.failure.down_for;
        let awake_for = self.failure.awake_for;

        Failure {
            down_for: down_for.map(|_earlier| Span(self.down_for(now))),
            awake_for: awake_for.map(|_earlier| Span(self.awake_for(now))),
            ..self.failure.clone()
        }
    }

    /// How much longer the source can't wake the caller for. A clock set back counts as if
    /// the source had just woken the caller, so that it's never kept from it for longer.
    fn wait(&self, now: Time) -> Duration {
        self.failure.woke_at.map_or(Duration::ZERO, |woke_at| {
            WAKE_EVERY.saturating_sub(now.since(woke_at))
        })
    }

    /// Whether the caller is owed being told again, as news, that the source is broken.
    fn is_owed_news(&self) -> bool {
        self.failure.owed == Some(Owed::Wake)
    }

    /// Whether the source has been down for long enough to tell the caller, or will have been
    /// in `early`. An outage that the caller is owed has been, as soon as the machine is online.
    fn is_due(&self, early: Duration, now: Now) -> bool {
        let is_outage = self.is_owed_news() || self.down_for(now) + early >= OUTAGE;

        (is_outage && !now.is_offline) || self.awake_for(now) + early >= OUTAGE_OFFLINE
    }

    /// Whether the caller hasn't been told of an outage that [`Self::is_due`], and may be.
    fn is_untold(&self, early: Duration, now: Now) -> bool {
        self.failure.told.is_none() && self.is_due(early, now) && self.wait(now.time).is_zero()
    }

    /// Whether an outage that a read has just shown to go on is news: the caller hasn't been
    /// told of it, or is owed being told again.
    fn is_outage_news(&self, now: Now) -> bool {
        self.is_untold(Duration::ZERO, now)
            || (self.is_owed_news() && self.is_due(Duration::ZERO, now))
    }

    /// The report of `event`, which is news if it's to `wake` the caller.
    fn report(&self, event: RunEvent, wake: bool) -> Report {
        Report {
            event,
            replay: self.failure.owed.is_some(),
            wake,
        }
    }

    /// The report that the source is down, as `error` says, which is news if it's to `wake`
    /// the caller.
    fn report_down(&mut self, error: String, wake: bool) -> Report {
        self.is_down_written = true;

        self.report(RunEvent::source_down(error), wake)
    }

    /// Takes in that a read of the source failed, as `fault` says, short of failing it. Unless
    /// another source reports it, that starts an outage, if there's none. Returns what to write
    /// of it: the outage once it's due, or that the source is still broken, once a run, if the
    /// caller is owed that.
    pub fn take_failing(&mut self, fault: Fault, now: Now) -> Option<Report> {
        if self.failure.told.is_none() && (!fault.is_shared || self.is_broken()) {
            self.failure.down_for.get_or_insert_default();
            self.down_since.get_or_insert(now.online);
            self.down_error = Some(fault.error.clone());
        }

        // An outage that may be the network's is told only while the machine is online.
        if fault.reach == Reach::Unconnected {
            self.failure.awake_for = None;
            self.awake_since = None;
        } else if self.failure.down_for.is_some() || self.is_owed_news() {
            self.failure.awake_for.get_or_insert_default();
            self.awake_since.get_or_insert(now.awake);
        }

        let is_news = self.is_outage_news(now);

        let as_online = Now {
            is_offline: false,
            ..now
        };

        let is_passed_over =
            !is_news && fault.reach != Reach::Unconnected && self.is_outage_news(as_online);

        self.passed_over = is_passed_over.then(|| (now.awake, fault.error.clone()));

        let is_repeat = self.failure.owed.is_some() && !self.is_down_written;

        (is_news || is_repeat).then(|| self.report_down(fault.error, is_news))
    }

    /// Takes in that a read of the source failed, as `fault` says, which has taken it down.
    /// Returns what to write of it: that it's news, or else that it's down, once per outage.
    pub fn go_down(&mut self, fault: Fault, now: Now) -> Option<Report> {
        let error = fault.error.clone();

        self.take_failing(fault, now)
            .or_else(|| (!self.is_down_written).then(|| self.report_down(error, false)))
    }

    /// Takes in that the source has failed, as `error` says. The run no longer reads it, so an
    /// outage's time stops. Returns the failure to write now: news may have to wait. It's news
    /// even after an outage the caller has been told of.
    pub fn fail(&mut self, error: String, now: Now) -> Option<Report> {
        let event = RunEvent::source_failed(error);

        self.failure = self.counted(now);
        self.down_since = None;
        self.awake_since = None;
        self.down_error = None;
        self.passed_over = None;

        if self.is_owed_news() || self.failure.told == Some(Told::Failed) {
            Some(self.report(event, self.is_owed_news()))
        } else {
            self.held = Some(event);

            self.review(now)
        }
    }

    /// Takes in that a read of the source has succeeded, and has left part of it unread, so that
    /// there's no telling yet whether all of it works. The read before is no longer its last.
    pub fn take_reached(&mut self) {
        self.passed_over = None;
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
            .map(|event| self.report(event, true))
    }

    /// The outage that a read of the last [`CHECK_EVERY`] passed over as the machine looked
    /// offline, once another source has shown that it's online. A source that's seldom read
    /// may not fail again for hours.
    pub fn catch_up(&mut self, now: Now) -> Option<Report> {
        let is_news = !now.is_offline && self.is_outage_news(now);

        let (_failed_at, error) = self.passed_over.take_if(|(failed_at, _error)| {
            is_news && now.awake.saturating_duration_since(*failed_at) <= CHECK_EVERY
        })?;

        Some(self.report_down(error, true))
    }

    /// The outage to tell the caller of along with another source's, if this run has seen it
    /// and it's due in [`JOINS_EARLY`].
    pub fn join(&mut self, now: Now) -> Option<Report> {
        let error = self
            .down_error
            .clone()
            .filter(|_error| self.is_untold(JOINS_EARLY, now))?;

        Some(self.report_down(error, true))
    }

    /// Takes back a failure still held as the run departs, to write without waking the
    /// caller. The next run takes it for news again.
    pub fn release(&mut self) -> Option<Report> {
        self.held.take().map(|event| self.report(event, false))
    }

    /// Takes in that the run writes `report`, under `seq`, for the caller to acknowledge if it
    /// tells it that the source is broken, for the first time or again.
    pub fn take_written(&mut self, report: &Report, seq: u64, now: Now) {
        if report.wake {
            self.told(&report.event, seq, now);
        } else if report.replay {
            self.failure.unacknowledged = Some(seq);
        }
    }

    /// Takes in that the run has told the caller that the source is broken, as news, with
    /// `event`, under `seq`. Told so for the second time, it's owed no more news of it.
    fn told(&mut self, event: &RunEvent, seq: u64, now: Now) {
        let is_down = matches!(event, RunEvent::SourceDown { .. });

        let told = if is_down && self.failure.told != Some(Told::Failed) {
            Told::Down
        } else {
            Told::Failed
        };

        let is_first = self.failure.told != Some(told);

        self.failure = Failure {
            told: Some(told),
            unacknowledged: Some(seq),
            owed: (!is_first).then_some(Owed::Replay),
            woke_at: Some(now.time),
            ..Failure::default()
        };

        self.down_since = None;
        self.awake_since = None;
        self.down_error = None;
        self.passed_over = None;
    }

    /// How long until how long the source has been down is next to be saved, if the run is
    /// counting it, `saved` being what the state file has of the source: by the time online,
    /// or while the machine looks offline, by the time awake.
    pub fn checkpoint_in(&self, saved: Option<&Failure>, now: Now) -> Option<Duration> {
        let until_due = |saved: Option<Span>, lasted: Duration, most: Duration| {
            let saved = saved.map_or(Duration::ZERO, |span| span.0);
            let due = (saved + CHECK_EVERY).min(most);

            (saved < most).then(|| due.saturating_sub(lasted))
        };

        if now.is_offline {
            let saved = saved.and_then(|failure| failure.awake_for);

            self.awake_since
                .and_then(|_since| until_due(saved, self.awake_for(now), OUTAGE_OFFLINE))
        } else {
            let saved = saved.and_then(|failure| failure.down_for);

            self.down_since
                .and_then(|_since| until_due(saved, self.down_for(now), OUTAGE))
        }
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
                unconnected: is_unconnected,
                woke_at,
                start_after: self.start_after.clone(),
                ..self.counted(now)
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
    use crate::record;

    const KEY: &str = "test:alerts";

    const OTHER: &str = "test:deploys";

    const SECOND: Duration = Duration::from_secs(1);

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

    fn tokenless() -> Condition {
        Condition::Tokenless("login expired".to_owned())
    }

    /// A service on the network, polled every `poll_interval`.
    fn polled_every(poll_interval: Duration) -> Reading {
        Reading {
            poll_interval,
            ..SERVICE
        }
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

    /// The marks of a failure that's none of the caller's business, as it's too short, or as
    /// the caller has acknowledged it.
    const NOT_NEWS: (bool, bool) = (false, false);

    /// Those of one the caller is told of for the first time.
    const TOLD: (bool, bool) = (false, true);

    /// Those of one it's told of for the second time, not having acknowledged the first.
    const TOLD_AGAIN: (bool, bool) = (true, true);

    /// Those of one it still hasn't acknowledged.
    const REPEATED: (bool, bool) = (true, false);

    /// Whether each failure `left` has is a replay, and whether it woke the caller, in order.
    fn marks(left: &Left) -> Vec<(bool, bool)> {
        left.records
            .iter()
            .filter(|record| record::is_failure(&record.event))
            .map(|record| (record.replay, record.wake))
            .collect()
    }

    /// A call that acknowledges nothing.
    fn unacked() -> Call {
        Call {
            is_acking: false,
            ..Call::default()
        }
    }

    /// A call that waits `quiet_timeout`, and acknowledges nothing.
    fn unacked_for(quiet_timeout: Duration) -> Call {
        Call {
            quiet_timeout,
            ..unacked()
        }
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

    /// The other service is reached, whatever it answers, and however much of its source is
    /// still unread, so the machine is online. It has nothing new, and is read as often as a
    /// source is by default, or as seldom as while a doorbell rings for it, or less.
    #[tokio::test(start_paused = true)]
    async fn run_wakes_the_caller_for_a_service_it_cannot_connect_to_while_online() {
        for (condition, poll_interval) in [
            (Condition::Works, MINUTE),
            (Condition::Works, 5 * MINUTE),
            (Condition::Works, 12 * MINUTE),
            (Condition::PartUnread, MINUTE),
            (Condition::PartUnread, 12 * MINUTE),
            (Condition::Down("HTTP 503".to_owned()), MINUTE),
        ] {
            let mut world = World::reading(&[(KEY, SERVICE), (OTHER, polled_every(poll_interval))]);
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
                "{condition:?}, {poll_interval:?}: {waited:?}"
            );
        }
    }

    /// The source's own service goes on answering, so the machine is online.
    #[tokio::test(start_paused = true)]
    async fn run_wakes_the_caller_for_part_of_a_source_that_it_cannot_connect_to() {
        let mut world = World::reading(&[(KEY, SERVICE)]);
        let error = "connection refused".to_owned();
        world.set(KEY, Condition::PartUnreachable(error));

        let (left, _earlier, waited) = run_until_woken(&mut world, waiting(20 * MINUTE)).await;

        assert!(
            left.failures()
                .contains(&(KEY, record::SOURCE_DOWN, true, "connection refused"))
        );
        assert!(is_soon_after(30 * MINUTE, waited), "{waited:?}");
    }

    /// The service that refused the other source shows, at the start of each run, that the
    /// machine is online.
    #[tokio::test(start_paused = true)]
    async fn run_wakes_the_caller_for_an_outage_beside_a_source_its_service_refuses() {
        let mut world = World::reading(&[(KEY, SERVICE), (OTHER, SERVICE)]);
        world.set(OTHER, failed());
        world.run(waiting(10 * MINUTE)).await;
        world.set(KEY, unreachable());

        let (left, _earlier, waited) = run_until_woken(&mut world, waiting(10 * MINUTE)).await;

        assert!(kinds(&left).contains(&(record::SOURCE_DOWN, true)));
        assert!((30 * MINUTE..35 * MINUTE).contains(&waited), "{waited:?}");
    }

    /// The other source shows that the machine is online, and then, as the network goes, isn't
    /// read again for a long time: its service has refused it, or it's seldom read.
    #[tokio::test(start_paused = true)]
    async fn run_tells_of_no_outage_that_began_as_the_network_went() {
        for (condition, poll_interval) in [
            (failed(), MINUTE),
            (Condition::Works, HOUR),
            (Condition::Works, 24 * HOUR),
        ] {
            let mut world = World::reading(&[(KEY, SERVICE), (OTHER, polled_every(poll_interval))]);
            world.set(OTHER, condition.clone());
            world.run(waiting(5 * MINUTE)).await;
            world.set_after(KEY, MINUTE, unreachable());
            world.set_after(OTHER, MINUTE, unreachable());

            let left = world.run(waiting(48 * HOUR)).await;

            let outages: Vec<bool> = left
                .failures()
                .into_iter()
                .filter(|(_source, kind, _wake, _error)| *kind == record::SOURCE_DOWN)
                .map(|(_source, _kind, wake, _error)| wake)
                .collect();
            assert!(
                !outages.is_empty() && !outages.contains(&true),
                "{condition:?}, {poll_interval:?}: {left:?}"
            );
        }
    }

    /// The source beside it can't connect for as long as the runs go on, and isn't told of.
    #[tokio::test(start_paused = true)]
    async fn run_tells_of_an_outage_after_12_hours_awake_while_offline() {
        for (reading, condition, error) in [
            (Reading::default(), down(), "exit status 1"),
            (SERVICE, tokenless(), "login expired"),
        ] {
            let mut world = World::reading(&[(KEY, reading), (OTHER, SERVICE)]);
            world.set(KEY, condition);
            world.set(OTHER, unreachable());

            let (left, _earlier, waited) = run_until_woken(&mut world, waiting(HOUR)).await;
            let after = wakes_of_runs(&mut world, waiting(HOUR), 48).await;

            let news: Vec<(&str, &str, bool, &str)> = left
                .failures()
                .into_iter()
                .filter(|(_source, _kind, wake, _error)| *wake)
                .collect();
            assert_eq!(news, [(KEY, record::SOURCE_DOWN, true, error)]);
            assert!(is_soon_after(12 * HOUR, waited), "{error}: {waited:?}");
            assert!(!after.concat().contains(&true));
        }
    }

    /// Each run reads the command once, as it starts. It looks offline until the third source
    /// answers, a moment after the command has failed.
    #[tokio::test(start_paused = true)]
    async fn run_tells_of_an_outage_of_a_source_read_once_a_run_beside_a_service_thats_gone() {
        const THIRD: &str = "test:releases";

        for poll_interval in [20 * MINUTE, 30 * MINUTE, 24 * HOUR] {
            let seldom = Reading {
                poll_interval,
                read_time: Duration::from_millis(100),
                ..Reading::default()
            };
            let answering = Reading {
                read_time: Duration::from_millis(400),
                ..SERVICE
            };
            let mut world = World::reading(&[(KEY, seldom), (OTHER, SERVICE), (THIRD, answering)]);
            world.set(OTHER, unreachable());
            run_until_woken(&mut world, waiting(20 * MINUTE)).await;
            world.run(waiting(MINUTE)).await;
            world.set(KEY, down());

            let (left, _earlier, waited) =
                run_until_woken(&mut world, unacked_for(20 * MINUTE)).await;
            let again = world.run(unacked_for(20 * MINUTE)).await;
            let after = wakes_of_runs(&mut world, unacked_for(20 * MINUTE), 6).await;

            let news = (KEY, record::SOURCE_DOWN, true, "exit status 1");
            assert!(left.failures().contains(&news), "{left:?}");
            assert!(
                (30 * MINUTE..=45 * MINUTE).contains(&waited),
                "{poll_interval:?}: {waited:?}"
            );
            assert!(again.failures().contains(&news), "{again:?}");
            assert!(!after.concat().contains(&true), "{after:?}");
        }
    }

    /// The source has been down for longer than an outage takes to be news, and fails once more
    /// as the run starts, while the machine looks offline. Then the third source answers.
    #[tokio::test(start_paused = true)]
    async fn run_tells_of_a_read_that_failed_offline_only_within_the_minute_and_if_it_connected() {
        const THIRD: &str = "test:releases";

        let command = Reading {
            poll_interval: 24 * HOUR,
            read_time: Duration::from_millis(100),
            ..Reading::default()
        };
        let service = Reading {
            uses_network: true,
            ..command
        };

        // The third source is read every 41 seconds or so while it's down.
        for (seldom, condition, mended_after, is_told) in [
            (command, down(), 20 * SECOND, true),
            (command, down(), MINUTE, false),
            (service, unreachable(), 20 * SECOND, false),
        ] {
            let answering = polled_every(10 * SECOND);
            let mut world = World::reading(&[(KEY, seldom), (OTHER, SERVICE), (THIRD, answering)]);
            world.set(OTHER, unreachable());
            run_until_woken(&mut world, waiting(20 * MINUTE)).await;
            world.run(waiting(MINUTE)).await;
            world.set(KEY, condition.clone());

            for _ in 0..2 {
                let left = world.run(waiting(16 * MINUTE)).await;
                assert!(!wakes(&left).contains(&true), "{condition:?}: {left:?}");
            }

            world.set(THIRD, unreachable());
            world.run(waiting(MINUTE)).await;
            world.set_after(THIRD, mended_after, Condition::Works);

            let left = world.run(waiting(10 * MINUTE)).await;

            assert_eq!(
                wakes(&left).contains(&true),
                is_told,
                "{condition:?}, {mended_after:?}: {left:?}"
            );
        }
    }

    /// The login works again within the minute, and that read, which leaves part of the source
    /// unread, is what shows that the machine is online.
    #[tokio::test(start_paused = true)]
    async fn run_tells_of_no_outage_that_the_sources_own_next_read_has_ended() {
        // So that the machine looks offline by the time that the source fails.
        let quick = Reading {
            read_time: SECOND,
            ..SERVICE
        };
        let mut world = World::reading(&[(KEY, polled_every(HOUR)), (OTHER, quick)]);
        world.run(waiting(MINUTE)).await;
        world.set(KEY, tokenless());

        for _ in 0..2 {
            world.run(waiting(16 * MINUTE)).await;
        }

        world.set(OTHER, unreachable());
        world.run(waiting(MINUTE)).await;
        let mut later = World::reading(&[(KEY, polled_every(10 * SECOND)), (OTHER, quick)]);
        later.runner = world.runner;
        later.set(OTHER, unreachable());
        later.set(KEY, tokenless());
        later.set_after(KEY, 40 * SECOND, Condition::PartUnread);

        let left = later.run(waiting(10 * MINUTE)).await;

        let failure = &later.state().failures[KEY];
        assert!(failure.told.is_none(), "{failure:?}");
        assert!(!wakes(&left).contains(&true), "{left:?}");
    }

    /// The command that prints its token fails for 11 hours. Then it works, but the service
    /// can't be connected to.
    #[tokio::test(start_paused = true)]
    async fn run_holds_an_outage_once_its_source_cannot_connect_while_offline() {
        let mut world = World::reading(&[(KEY, SERVICE), (OTHER, SERVICE)]);
        world.set(OTHER, unreachable());
        world.set(KEY, tokenless());
        world.set_after(KEY, 11 * HOUR, unreachable());

        let left = world.run(waiting(48 * HOUR)).await;

        assert!(!wakes(&left).contains(&true));
    }

    /// Only the last source shows that the machine is offline, and it's held. The third is down
    /// for too short a time.
    #[tokio::test(start_paused = true)]
    async fn run_tells_of_outages_that_began_minutes_apart_together_while_offline() {
        const THIRD: &str = "test:releases";

        const HELD: &str = "test:incidents";

        let mut world = World::reading(&[
            (KEY, Reading::default()),
            (OTHER, Reading::default()),
            (THIRD, Reading::default()),
            (HELD, SERVICE),
        ]);
        world.set(HELD, unreachable());
        world.set(OTHER, down());
        world.set_after(KEY, 4 * MINUTE, down());
        world.set_after(THIRD, HOUR, down());

        let left = world.run(waiting(24 * HOUR)).await;

        let news: Vec<&str> = left
            .failures()
            .into_iter()
            .filter(|(_source, _kind, wake, _error)| *wake)
            .map(|(source, _kind, _wake, _error)| source)
            .collect();
        assert_eq!(news, [OTHER, KEY]);
    }

    /// The first answer once the network is back is an error, as a service gives that's
    /// swamped, or a sign-in page. All the time before was the network's.
    #[tokio::test(start_paused = true)]
    async fn run_starts_an_outage_afresh_once_the_network_is_back() {
        let mut world = World::reading(&[(KEY, SERVICE)]);
        world.set(KEY, unreachable());
        world.set_after(KEY, 13 * HOUR, Condition::Down("HTTP 503".to_owned()));

        let left = world.run(waiting(48 * HOUR)).await;

        assert_eq!(
            kinds(&left),
            [(record::SOURCE_DOWN, false), (record::SOURCE_DOWN, true)]
        );
        assert!((13 * HOUR + 30 * MINUTE..=13 * HOUR + 34 * MINUTE).contains(&left.lasted));
    }

    /// The agent can't act while the machine is offline, so it never acknowledges.
    #[tokio::test(start_paused = true)]
    async fn run_tells_of_an_outage_again_after_12_hours_more_while_offline() {
        let mut world = World::reading(&[(KEY, Reading::default()), (OTHER, SERVICE)]);
        world.set(KEY, down());
        world.set(OTHER, unreachable());
        let unacked = Call {
            is_acking: false,
            ..waiting(HOUR)
        };

        let (_left, _earlier, first) = run_until_woken(&mut world, unacked).await;
        let (_left, _earlier, second) = run_until_woken(&mut world, unacked).await;
        world.set(OTHER, Condition::Works);
        let after = wakes_of_runs(&mut world, unacked, 6).await;

        assert!(is_soon_after(12 * HOUR, first));
        assert!(is_soon_after(12 * HOUR, second));
        assert!(!after.concat().contains(&true));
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
    async fn run_killed_loses_no_more_than_a_minute_of_an_outage_while_offline() {
        let mut world = World::reading(&[(KEY, Reading::default()), (OTHER, SERVICE)]);
        world.set(KEY, down());
        world.set(OTHER, unreachable());
        let killed = Call {
            kill: Some(Kill::At(11 * HOUR)),
            ..waiting(24 * HOUR)
        };
        world.run(killed).await;

        let left = world.run(waiting(24 * HOUR)).await;

        assert!(wakes(&left).contains(&true));
        assert!(left.lasted <= HOUR + 2 * MINUTE + Call::default().linger);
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
        let mut failing = World::new(&[KEY, OTHER]);
        failing.set(KEY, failed());

        let failing = wakes_of_runs(&mut failing, unacked(), 4).await;

        assert_eq!(failing, [[true], [true], [false], [false]]);
    }

    /// The caller acknowledges after any number of runs that tell it.
    #[tokio::test(start_paused = true)]
    async fn run_repeats_a_failure_until_the_caller_acknowledges_it() {
        for (condition, first) in [(failed(), vec![TOLD]), (down(), vec![NOT_NEWS, TOLD])] {
            for unacked_runs in 1..=4 {
                let mut world = World::new(&[KEY]);
                world.set(KEY, condition.clone());
                let mut told = Vec::new();

                for _ in 0..unacked_runs {
                    told.push(marks(&world.run(unacked()).await));
                }

                let acked = world.run(Call::default()).await;
                let later = world.run(unacked()).await;

                let expected = [
                    first.clone(),
                    vec![TOLD_AGAIN],
                    vec![REPEATED],
                    vec![REPEATED],
                ];
                assert_eq!(told, expected[..unacked_runs]);
                assert_eq!(marks(&acked), [NOT_NEWS]);
                assert_eq!(marks(&later), [NOT_NEWS]);
            }
        }
    }

    /// Runs that find the source broken only after an event has ended them say nothing of it.
    /// The caller acknowledges the events.
    #[tokio::test(start_paused = true)]
    async fn run_repeats_a_failure_whatever_else_the_caller_acknowledges() {
        let slow = Reading {
            read_time: Duration::from_secs(10),
            ..Reading::default()
        };

        for told_runs in 1..=3 {
            let mut world = World::reading(&[(KEY, slow), (OTHER, Reading::default())]);
            world.set(KEY, down());

            for _ in 0..told_runs {
                world.run(unacked()).await;
            }

            world.happen(OTHER);
            let event = world
                .run(Call {
                    linger: Duration::ZERO,
                    ..unacked()
                })
                .await;
            let after = world.run(Call::default()).await;

            let expected = if told_runs == 1 { TOLD_AGAIN } else { REPEATED };
            assert_eq!(event.records.len(), 1);
            assert_eq!(event.records[0].source, OTHER);
            assert_eq!(marks(&after), [expected]);
        }
    }

    /// The runs are killed as a save lands, among them both that would have woken the caller.
    #[tokio::test(start_paused = true)]
    async fn run_repeats_a_failure_that_killed_runs_never_wrote() {
        let mut world = World::new(&[KEY]);
        world.set(KEY, failed());
        let mut printed = 0;

        for saves in [1, 2, 1, 2] {
            let killed = Call {
                kill: Some(Kill::AsSaved(saves)),
                ..unacked()
            };

            printed += world.run(killed).await.records.len();
        }

        let after = world.run(unacked()).await;
        let acked = world.run(Call::default()).await;

        assert_eq!(printed, 0);
        assert_eq!(marks(&after), [REPEATED]);
        assert_eq!(marks(&acked), [NOT_NEWS]);
    }

    /// Runs too short for the source to say it's down still see that a read of it fails, even
    /// if what the caller was told is that it had failed.
    #[tokio::test(start_paused = true)]
    async fn run_repeats_an_outage_in_short_runs() {
        for told in [down(), failed()] {
            let mut world = World::new(&[KEY]);
            world.set(KEY, told);
            world.run(unacked()).await;
            world.run(unacked()).await;
            world.set(KEY, down());
            let short = Call {
                quiet_timeout: MINUTE / 2,
                ..unacked()
            };

            let repeated = [world.run(short).await, world.run(short).await];

            assert_eq!(repeated.each_ref().map(marks), [[REPEATED], [REPEATED]]);
        }
    }

    /// The second telling waits until the machine is online.
    #[tokio::test(start_paused = true)]
    async fn run_repeats_an_outage_while_offline() {
        let mut world = World::reading(&[(KEY, SERVICE), (OTHER, SERVICE)]);
        world.set(KEY, unreachable());
        world.run(unacked()).await;
        world.set(OTHER, unreachable());

        let offline = world.run(unacked()).await;
        world.set(OTHER, Condition::Works);
        let online = world.run(unacked()).await;

        let of_key: Vec<(bool, bool)> = offline
            .records
            .iter()
            .filter(|record| record.source == KEY)
            .map(|record| (record.replay, record.wake))
            .collect();
        assert_eq!(of_key, [REPEATED]);
        assert_eq!(marks(&online).last(), Some(&TOLD_AGAIN));
    }

    /// The machine is offline throughout. A run that counts how long the outage lasts saves that
    /// every minute.
    #[tokio::test(start_paused = true)]
    async fn run_stops_counting_an_outage_the_caller_has_acknowledged() {
        let mut world = World::reading(&[(KEY, Reading::default()), (OTHER, SERVICE)]);
        world.set(KEY, down());
        world.set(OTHER, unreachable());
        run_until_woken(&mut world, unacked()).await;
        world.run(unacked()).await;
        let counted = world.state().failures[KEY].awake_for;

        world.run(Call::default()).await;

        assert!(counted.is_some());
        assert_eq!(world.state().failures[KEY].awake_for, None);
    }

    /// The failure is news an hour after the outage was, and until then, the run that finds it
    /// still says that the outage is unacknowledged.
    #[tokio::test(start_paused = true)]
    async fn run_repeats_an_outage_that_has_turned_into_a_failure() {
        let mut world = World::new(&[KEY]);
        world.set(KEY, down());
        world.run(unacked()).await;
        world.run(unacked()).await;
        world.set(KEY, failed());

        let soon = Call {
            quiet_timeout: 5 * MINUTE,
            ..unacked()
        };
        let within_the_hour = world.run(soon).await;
        let news = world.run(unacked()).await;
        let acked = world.run(Call::default()).await;

        assert_eq!(marks(&within_the_hour), [REPEATED]);
        assert_eq!(marks(&news), [TOLD_AGAIN]);
        assert_eq!(marks(&acked), [NOT_NEWS]);
    }

    /// The source is down, fails, and is down again, without working in between.
    #[tokio::test(start_paused = true)]
    async fn run_wakes_a_caller_that_never_acknowledges_four_times_at_most() {
        let mut world = World::new(&[KEY]);
        world.set(KEY, down());
        let outage = world.run(unacked()).await;
        let outage_again = world.run(unacked()).await;
        world.set(KEY, failed());
        let failure = world.run(unacked()).await;
        world.set(KEY, down());

        let failure_again = world.run(unacked()).await;
        let after = wakes_of_runs(&mut world, unacked(), 3).await;

        assert_eq!(kinds(&outage).last(), Some(&(record::SOURCE_DOWN, true)));
        assert_eq!(kinds(&outage_again), [(record::SOURCE_DOWN, true)]);
        assert_eq!(kinds(&failure), [(record::SOURCE_FAILED, true)]);
        assert_eq!(kinds(&failure_again), [(record::SOURCE_DOWN, true)]);
        assert_eq!(after, [[false], [false], [false]]);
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
            awake: Instant::now() + online,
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
    fn acknowledge_takes_no_failure_told_after_seq() {
        let failure = Failure {
            told: Some(Told::Failed),
            unacknowledged: Some(5),
            owed: Some(Owed::Replay),
            ..Failure::default()
        };

        let earlier = failure.acknowledge(4);
        let same = failure.acknowledge(5);

        assert_eq!(earlier, failure);
        assert_eq!(
            same,
            Failure {
                told: Some(Told::Failed),
                ..Failure::default()
            }
        );
    }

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
