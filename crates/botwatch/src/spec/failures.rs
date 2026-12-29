//! The design spec "a broken source is told, and wakes the agent four times at most", as a
//! property test: sources, each read at its own pace, break, change how they're broken, and are
//! mended, at random, while a caller runs botwatch again and again, each run with an end of its
//! own. Then an agent whose turns fail for a while hears of one in the end. It's all in virtual
//! time, so months of it take seconds, and each case follows from its seed, so that a failure
//! reproduces.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::config::Ack;
use crate::health::OUTAGE;
use crate::health::OUTAGE_OFFLINE;
use crate::health::WAKE_EVERY;
use crate::health::testing::Call;
use crate::health::testing::Condition;
use crate::health::testing::Kill;
use crate::health::testing::Left;
use crate::health::testing::Reading;
use crate::health::testing::World;
use crate::network::REACHED_FOR;
use crate::record;
use crate::record::Record;

/// How many cases there are, each from its own seed.
const CASES: u64 = 40;

/// The most times that a source wakes the caller each time it breaks.
const MAX_WAKES: usize = 4;

/// How many times a caller runs botwatch in a case.
const RUNS: usize = 60;

/// The sources: two services on the network, and a command.
pub const KEYS: [&str; 3] = ["test:alerts", "test:releases", "test:deploys"];

const COMMAND: &str = KEYS[2];

const SECOND: Duration = Duration::from_secs(1);

const MINUTE: Duration = Duration::from_secs(60);

const HOUR: Duration = Duration::from_secs(3600);

/// The longest a read takes that finds nothing wrong.
const MAX_READ_TIME: Duration = Duration::from_secs(5);

/// Choices that follow from a seed, by SplitMix64.
pub struct Chance(pub u64);

impl Chance {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);

        let mixed = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);

        mixed ^ (mixed >> 31)
    }

    /// One of `choices`.
    pub fn pick<T: Copy>(&mut self, choices: &[T]) -> T {
        choices[usize::try_from(self.next() % choices.len() as u64).expect("a small index")]
    }

    /// Up to `limit`, to the second.
    pub fn within(&mut self, limit: Duration) -> Duration {
        Duration::from_secs(self.next() % limit.as_secs().max(1))
    }
}

/// How often each source has broken, going from working to broken, by key. An error says which
/// time it is, so that a record says what it's about.
type Breaks = BTreeMap<&'static str, u64>;

/// What the source `key` comes to next: working, or broken in some way, for the `number`th
/// time. It breaks anew only from working.
pub fn choose_condition(chance: &mut Chance, number: &mut u64, is_working: &mut bool) -> Condition {
    let is_mended = chance.pick(&[true, false]);

    if !is_mended && *is_working {
        *number += 1;
    }

    *is_working = is_mended;

    let error = format!("break {number}");

    if is_mended {
        Condition::Works
    } else {
        let kind: fn(String) -> Condition = chance.pick(&[
            Condition::Down,
            Condition::Unreachable,
            Condition::Tokenless,
            Condition::Failed,
            Condition::Failed,
        ]);

        kind(error)
    }
}

/// How the source `key` is read: at any pace, down to once a run.
pub fn choose_reading(chance: &mut Chance, key: &str) -> Reading {
    Reading {
        uses_network: key != COMMAND,
        poll_interval: chance.pick(&[MINUTE, 5 * MINUTE, 31 * MINUTE, 24 * HOUR]),
        read_time: chance.pick(&[SECOND, MAX_READ_TIME]),
    }
}

/// How the caller runs botwatch next, waiting up to one of `quiet_timeouts`.
fn choose_call(chance: &mut Chance, quiet_timeouts: &[Duration]) -> Call {
    let quiet_timeout = chance.pick(quiet_timeouts);

    let kill = match chance.next() % 8 {
        0 => Some(Kill::At(chance.within(quiet_timeout))),
        1 => Some(Kill::AsSaved(chance.pick(&[1, 2, 3, 4]))),
        2 => Some(Kill::AfterSaved(chance.pick(&[1, 2, 3, 4]))),
        _ => None,
    };

    Call {
        quiet_timeout,
        linger: chance.pick(&[Duration::ZERO, MINUTE / 2, 5 * MINUTE]),
        ack: chance.pick(&[Ack::Explicit, Ack::Explicit, Ack::Exit]),
        is_acking: chance.pick(&[true, false]),
        has_state_file: true,
        kill,
    }
}

/// A record that woke the caller for a broken source.
#[derive(Clone, Debug)]
struct Wake {
    /// The run that wrote it.
    run: usize,

    /// When it was issued.
    at: Duration,

    /// What it says of the source.
    error: String,
}

/// Notes in `wakes` each record in `left`, what the `run`th run left, that woke the caller for
/// a broken source, by source.
fn note_wakes(
    world: &World,
    run: usize,
    left: &Left,
    wakes: &mut BTreeMap<&'static str, Vec<Wake>>,
) {
    for record in &left.records {
        let key = KEYS.into_iter().find(|key| *key == record.source);

        if let Some(key) = key
            && record.wake
            && record::is_failure(&record.event)
        {
            wakes.entry(key).or_default().push(Wake {
                run,
                at: world.issued_at(record),
                error: record.event["error"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            });
        }
    }
}

/// Checks that `wakes`, one source's, are at most [`MAX_WAKES`] for each time it broke, and
/// that a wake comes an hour or more after the one before it, unless a later run finds that
/// nobody has acknowledged that one, which happens at most twice in a row: for an outage, and
/// for the failure it has turned into.
fn check_limit(seed: u64, wakes: &[Wake]) {
    let mut by_break: BTreeMap<&str, usize> = BTreeMap::new();

    for wake in wakes {
        *by_break.entry(&wake.error).or_default() += 1;
    }

    let is_soon: Vec<bool> = wakes
        .windows(2)
        .map(|pair| pair[1].at - pair[0].at < WAKE_EVERY)
        .collect();

    assert!(
        by_break.values().all(|count| *count <= MAX_WAKES),
        "seed {seed}: {wakes:?}"
    );
    assert!(
        !is_soon
            .windows(3)
            .any(|soon| soon.iter().all(|is_soon| *is_soon)),
        "seed {seed}: {wakes:?}"
    );

    for (pair, _is_soon) in wakes.windows(2).zip(&is_soon).filter(|(_, soon)| **soon) {
        assert!(pair[0].run < pair[1].run, "seed {seed}: {wakes:?}");
    }
}

/// Checks that `left`, what `call` left, lasted its whole quiet timeout, unless something woke
/// the caller or it was killed, so that a loop around it is paced.
fn check_pace(seed: u64, call: Call, left: &Left) {
    let is_woken = left.records.iter().any(|record| record.wake);

    assert!(
        is_woken || left.is_killed || left.lasted == call.quiet_timeout,
        "seed {seed}: {call:?} {left:?}"
    );
}

/// Mends every source, and has runs see it.
async fn mend(world: &mut World) {
    for key in KEYS {
        world.set(key, Condition::Works);
    }

    // What an earlier run left to replay may end the first.
    for _ in 0..3 {
        world.run(Call::default()).await;
    }
}

/// The records in `left` that the guide's scripts give the agent: all but those of a broken
/// source that say nothing new.
fn give(left: &Left) -> Vec<&Record> {
    left.records
        .iter()
        .filter(|record| record.wake || record.replay || !record::is_failure(&record.event))
        .collect()
}

/// The first of those that says that the source `key` is broken, if one does.
fn find_told<'a>(key: &str, left: &'a Left) -> Option<&'a Record> {
    give(left)
        .into_iter()
        .find(|record| record.source == key && record::is_failure(&record.event))
}

/// Checks that the caller hears of the source `key` once it works and then fails: within an
/// hour, whatever came before.
async fn check_failure_told(seed: u64, world: &mut World, key: &str) {
    mend(world).await;
    world.set(key, Condition::Failed("the last failure".to_owned()));

    let broken_at = world.now();
    let left = world.run(Call::default()).await;
    let woken = find_told(key, &left)
        .filter(|record| record.wake)
        .map(|record| world.issued_at(record));

    assert!(
        woken.is_some_and(|woken| woken - broken_at <= WAKE_EVERY + MAX_READ_TIME),
        "seed {seed}: {left:?}"
    );
}

/// An outage to check that the caller hears of, as every source but the one it's of works, or
/// as the machine goes offline.
struct Outage {
    key: &'static str,
    reading: Reading,
    condition: Condition,
    is_offline: bool,

    /// The most of a run that counts towards how long it lasts.
    most_of_run: Duration,
}

impl Outage {
    /// How long it lasts before it's told.
    fn least(&self) -> Duration {
        if self.is_offline {
            OUTAGE_OFFLINE
        } else {
            OUTAGE
        }
    }

    /// How long the runs that it's checked with wait.
    fn quiet_timeouts(&self) -> [Duration; 4] {
        if self.is_offline {
            [5 * MINUTE, 20 * MINUTE, HOUR, 6 * HOUR]
        } else {
            [MINUTE / 2, MINUTE, 5 * MINUTE, 20 * MINUTE]
        }
    }

    /// The least of `left` that counts, `is_first` being whether nothing has before it. A run
    /// counts from the first read that fails, and later ones from when another source shows
    /// how the network is. A killed one loses up to a minute.
    fn count(&self, left: &Left, is_first: bool) -> Duration {
        let uncounted = if is_first {
            self.reading.failing_time()
        } else {
            MAX_READ_TIME
        };
        let lost = if left.is_killed {
            MINUTE
        } else {
            Duration::ZERO
        };

        left.lasted
            .saturating_sub(uncounted)
            .min(self.most_of_run)
            .saturating_sub(lost)
    }
}

/// Whether `left` lasted long enough to see a source that `reading` reads fail, and to say so.
fn has_failed_read(reading: Reading, left: &Left) -> bool {
    left.lasted > reading.failing_time() && !left.is_killed
}

/// Checks that the caller hears of `outage`, which comes after every source has worked, and of
/// nothing else that's broken, whatever the runs' lengths and ends: by the first read to fail
/// in a run that isn't killed, once it has lasted long enough by the least that the runs can
/// have counted, and no sooner than by all the time they lasted. Returns whether the run that
/// told it acknowledged that by itself.
async fn check_outage_told(
    seed: u64,
    chance: &mut Chance,
    world: &mut World,
    outage: &Outage,
) -> bool {
    let key = outage.key;

    mend(world).await;
    tokio::time::sleep(WAKE_EVERY).await;

    for service in KEYS.into_iter().filter(|key| *key != COMMAND) {
        if outage.is_offline {
            world.set(service, Condition::Unreachable("offline".to_owned()));
        }
    }

    world.set(key, outage.condition.clone());

    let mut counted = Duration::ZERO;
    let mut waited = Duration::ZERO;
    let mut calls = Vec::new();

    loop {
        let call = choose_call(chance, &outage.quiet_timeouts());

        // A run killed as it told the caller has the next one tell it.
        let is_told = world
            .state()
            .failures
            .get(key)
            .is_some_and(|failure| failure.told.is_some());

        // Another source's event ends the run early.
        if chance.pick(&[true, false]) {
            world.happen(KEYS[1]);
        }

        let is_due = is_told || counted >= outage.least();
        let left = world.run(call).await;
        waited += left.lasted;
        calls.push((call, left.lasted));

        let is_other_told = KEYS
            .into_iter()
            .filter(|other| *other != key)
            .any(|other| find_told(other, &left).is_some());
        assert!(!is_other_told, "seed {seed}: {key} {left:?}");

        if find_told(key, &left).is_some() {
            assert!(waited >= outage.least(), "seed {seed}: {key} {calls:?}");

            break call.ack == Ack::Exit && !left.is_killed;
        }

        assert!(
            !(is_due && has_failed_read(outage.reading, &left)),
            "seed {seed}: {key} {:?} {calls:?}",
            outage.reading
        );

        counted += outage.count(&left, counted.is_zero());
        tokio::time::sleep(chance.pick(&[Duration::ZERO, 3 * HOUR])).await;
    }
}

/// Checks that an agent that has just been told that the source `key`, which `reading` reads
/// and which stays broken, is told so again in every run that sees that, until one of its turns
/// succeeds, however many fail before. It runs botwatch as the guide's scripts do: it gets a
/// turn when a run leaves it something, and what a run leaves is acknowledged once the turn
/// succeeds, or at once if there's nothing in it for the agent.
async fn check_told_until_handled(
    seed: u64,
    chance: &mut Chance,
    world: &mut World,
    (key, reading): (&str, Reading),
    quiet_timeouts: &[Duration],
) {
    let mut failing_turns = chance.next() % 6;
    let mut is_acking = false;
    let mut is_handled = false;

    while !is_handled {
        let call = Call {
            ack: Ack::Explicit,
            is_acking,
            ..choose_call(chance, quiet_timeouts)
        };

        // Another source's event may end the run before it sees that this one is broken.
        if chance.pick(&[true, false]) {
            world.happen(KEYS[1]);
        }

        let left = world.run(call).await;
        let is_told = find_told(key, &left).is_some();

        assert!(
            is_told || !has_failed_read(reading, &left),
            "seed {seed}: {key} {call:?} {left:?}"
        );

        // The scripts drop what a run that's killed has written.
        let is_turn = !left.is_killed && !give(&left).is_empty();
        let is_failing = is_turn && failing_turns > 0;

        if is_failing {
            failing_turns -= 1;
        }

        is_acking = !left.is_killed && !left.records.is_empty() && !is_failing;
        is_handled = is_acking && is_told;
        tokio::time::sleep(chance.pick(&[Duration::ZERO, 3 * HOUR])).await;
    }

    let left = world.run(Call::default()).await;

    assert!(
        find_told(key, &left).is_none(),
        "seed {seed}: {key} {left:?}"
    );
}

/// The outage to check in a case that reads `sources`: while the machine is online, one of any
/// kind, and while it's offline, one that may not be the network's.
fn choose_outage(chance: &mut Chance, sources: [(&'static str, Reading); 3]) -> Outage {
    let down = Condition::Down("HTTP 503".to_owned());
    let unreachable = Condition::Unreachable("connection refused".to_owned());
    let tokenless = Condition::Tokenless("login expired".to_owned());
    let [service, other, command] = sources;

    let (condition, is_offline, (key, reading)) = match chance.next() % 6 {
        0 => (down, false, service),
        1 => (unreachable, false, service),
        2 => (tokenless, false, service),
        3 => (down, false, command),
        4 => (tokenless, true, service),
        _ => (down, true, command),
    };

    // While the service can't be connected to, only the other one shows that the machine is
    // online, by its last read.
    let is_seldom_shown =
        matches!(condition, Condition::Unreachable(_)) && other.1.poll_interval >= REACHED_FOR;

    Outage {
        key,
        reading,
        condition,
        is_offline,
        most_of_run: if is_seldom_shown {
            REACHED_FOR
        } else {
            Duration::MAX
        },
    }
}

/// Runs the case of `seed`, and returns how often sources broke, and how often they woke the
/// caller.
async fn check_case(seed: u64) -> (u64, usize) {
    let mut chance = Chance(seed);
    let sources = KEYS.map(|key| (key, choose_reading(&mut chance, key)));
    let mut world = World::reading(&sources);
    let mut breaks = Breaks::new();
    let mut working: BTreeMap<&str, bool> = KEYS.into_iter().map(|key| (key, true)).collect();
    let mut wakes: BTreeMap<&'static str, Vec<Wake>> = BTreeMap::new();

    for run in 0..RUNS {
        let call = choose_call(
            &mut chance,
            &[MINUTE / 2, 5 * MINUTE, 20 * MINUTE, HOUR, 6 * HOUR],
        );

        for key in KEYS {
            let number = breaks.entry(key).or_default();
            let is_working = working.get_mut(key).expect("each source is there");

            // It changes between two runs, during one, or not at all.
            match chance.next() % 4 {
                0 => world.set(key, choose_condition(&mut chance, number, is_working)),
                1 => {
                    let after = chance.within(call.quiet_timeout);
                    let condition = choose_condition(&mut chance, number, is_working);

                    world.set_after(key, after, condition);
                }
                _ => {}
            }

            if chance.next().is_multiple_of(16) {
                world.happen(key);
            }
        }

        let left = world.run(call).await;

        // A change the run ended before is made before the next.
        world.settle().await;
        check_pace(seed, call, &left);
        note_wakes(&world, run, &left, &mut wakes);
        tokio::time::sleep(chance.pick(&[Duration::ZERO, MINUTE, 3 * HOUR])).await;
    }

    for wakes in wakes.values() {
        check_limit(seed, wakes);
    }

    let outage = choose_outage(&mut chance, sources);
    let timeouts = outage.quiet_timeouts();
    let is_acked = check_outage_told(seed, &mut chance, &mut world, &outage).await;

    if !is_acked {
        let source = (outage.key, outage.reading);

        check_told_until_handled(seed, &mut chance, &mut world, source, &timeouts).await;
    }

    check_failure_told(seed, &mut world, KEYS[0]).await;
    check_told_until_handled(seed, &mut chance, &mut world, sources[0], &timeouts).await;

    (breaks.values().sum(), wakes.values().map(Vec::len).sum())
}

#[tokio::test(start_paused = true)]
async fn run_tells_of_a_broken_source_four_times_at_most() {
    let mut broken = 0;
    let mut woken = 0;

    for seed in 0..CASES {
        let (breaks, wakes) = check_case(seed).await;

        broken += breaks;
        woken += wakes;
    }

    // The cases do break sources, and tell the caller of them.
    assert!(broken > 400, "{broken}");
    assert!(woken > 400, "{woken}");
}
