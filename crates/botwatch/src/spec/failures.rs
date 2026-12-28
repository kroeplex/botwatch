//! The design spec "a source that stays broken is told, and at most twice as an outage and
//! twice as a failure", as a property test: sources, each read at its own pace, break, change
//! how they're broken, and are mended, at random, while a caller runs botwatch again and again,
//! each run with an end of its own. It's all in virtual time, so months of it take seconds,
//! and each case follows from its seed, so that a failure reproduces.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::config::Ack;
use crate::health::OUTAGE;
use crate::health::WAKE_EVERY;
use crate::health::testing::Call;
use crate::health::testing::Condition;
use crate::health::testing::Kill;
use crate::health::testing::Left;
use crate::health::testing::Reading;
use crate::health::testing::World;
use crate::record;
use crate::record::Record;

/// How many cases there are, each from its own seed.
const CASES: u64 = 20;

/// How many times a caller runs botwatch in a case.
const RUNS: usize = 60;

/// The sources: two services on the network, and a command.
const KEYS: [&str; 3] = ["test:alerts", "test:releases", "test:deploys"];

const COMMAND: &str = KEYS[2];

const SECOND: Duration = Duration::from_secs(1);

const MINUTE: Duration = Duration::from_secs(60);

const HOUR: Duration = Duration::from_secs(3600);

/// The longest a read takes that finds nothing wrong.
const MAX_READ_TIME: Duration = Duration::from_secs(5);

/// Choices that follow from a seed, by SplitMix64.
struct Chance(u64);

impl Chance {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);

        let mixed = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);

        mixed ^ (mixed >> 31)
    }

    /// One of `choices`.
    fn pick<T: Copy>(&mut self, choices: &[T]) -> T {
        choices[usize::try_from(self.next() % choices.len() as u64).expect("a small index")]
    }

    /// Up to `limit`, to the second.
    fn within(&mut self, limit: Duration) -> Duration {
        Duration::from_secs(self.next() % limit.as_secs().max(1))
    }
}

/// How often each source has broken, going from working to broken, by key. An error says which
/// time it is, so that a record says what it's about.
type Breaks = BTreeMap<&'static str, u64>;

/// What the source `key` comes to next: working, or broken in some way, for the `number`th
/// time. It breaks anew only from working.
fn choose_condition(chance: &mut Chance, number: &mut u64, is_working: &mut bool) -> Condition {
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
            Condition::Failed,
            Condition::Failed,
        ]);

        kind(error)
    }
}

/// How the source `key` is read: at any pace, down to once a run.
fn choose_reading(chance: &mut Chance, key: &str) -> Reading {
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

    /// The type of its event: that the source is down, or failed.
    kind: String,

    /// What it says of the source.
    error: String,
}

/// The text of `record`'s event under `field`.
fn text(record: &Record, field: &str) -> String {
    record.event[field].as_str().unwrap_or_default().to_owned()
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
                kind: text(record, "type"),
                error: text(record, "error"),
            });
        }
    }
}

/// Checks that `wakes`, one source's, are at most two of each kind for each time it broke, and
/// that a wake comes an hour or more after the one before it, unless a later run finds that
/// nobody has acknowledged that one, which happens at most twice in a row: for an outage, and
/// for the failure it has turned into.
fn check_limit(seed: u64, wakes: &[Wake]) {
    let mut by_break: BTreeMap<(&str, &str), usize> = BTreeMap::new();

    for wake in wakes {
        *by_break.entry((&wake.error, &wake.kind)).or_default() += 1;
    }

    let is_soon: Vec<bool> = wakes
        .windows(2)
        .map(|pair| pair[1].at - pair[0].at < WAKE_EVERY)
        .collect();

    assert!(
        by_break.values().all(|count| *count <= 2),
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

/// When `left` first woke the caller for the source `key`, if it did.
fn find_wake(world: &World, key: &str, left: &Left) -> Option<Duration> {
    left.records
        .iter()
        .find(|record| record.wake && record.source == key)
        .map(|record| world.issued_at(record))
}

/// Checks that the caller hears of the source `key` once it works and then fails: within an
/// hour, whatever came before.
async fn check_failure_told(seed: u64, world: &mut World, key: &str) {
    mend(world).await;
    world.set(key, Condition::Failed("the last failure".to_owned()));

    let broken_at = world.now();
    let left = world.run(Call::default()).await;
    let woken = find_wake(world, key, &left);

    assert!(
        woken.is_some_and(|woken| woken - broken_at <= WAKE_EVERY + MAX_READ_TIME),
        "seed {seed}: {left:?}"
    );
}

/// Checks that the caller hears of the source `key`, read as `reading` says, once it works and
/// then goes down, as `condition` says, while the machine stays online, whatever the runs'
/// lengths and ends: by the first read to fail in a run that isn't killed, once it has been
/// down for [`OUTAGE`] by the least that the runs can have counted.
async fn check_outage_told(
    seed: u64,
    chance: &mut Chance,
    world: &mut World,
    (key, reading): (&str, Reading),
    condition: Condition,
) {
    mend(world).await;
    tokio::time::sleep(WAKE_EVERY).await;
    world.set(key, condition);

    let mut counted = Duration::ZERO;
    let mut calls = Vec::new();

    loop {
        let mut call = choose_call(chance, &[MINUTE / 2, MINUTE, 5 * MINUTE, 20 * MINUTE]);

        // Two runs in a row killed as they tell the caller leave it untold.
        if world
            .state()
            .failures
            .get(key)
            .is_some_and(|failure| failure.told.is_some())
        {
            call.kill = None;
        }

        // Another source's event ends the run early.
        if chance.pick(&[true, false]) {
            world.happen(KEYS[1]);
        }

        let is_due = counted >= OUTAGE;
        let left = world.run(call).await;
        calls.push((call, left.lasted));

        if find_wake(world, key, &left).is_some() {
            break;
        }

        let has_failed_read = left.lasted > reading.failing_time() && !left.is_killed;
        assert!(
            !(is_due && has_failed_read),
            "seed {seed}: {key} {reading:?} {calls:?}"
        );

        // A run counts from the first read that fails, and later ones from when another source
        // shows that the machine is online. A killed one loses up to a minute.
        let uncounted = if counted.is_zero() {
            reading.failing_time()
        } else {
            MAX_READ_TIME
        };
        let lost = if left.is_killed {
            MINUTE
        } else {
            Duration::ZERO
        };

        counted += left.lasted.saturating_sub(uncounted + lost);
        tokio::time::sleep(chance.pick(&[Duration::ZERO, 3 * HOUR])).await;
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

    let down = Condition::Down("HTTP 503".to_owned());
    let unreachable = Condition::Unreachable("connection refused".to_owned());

    for (source, condition) in [
        (sources[0], down.clone()),
        (sources[0], unreachable),
        (sources[2], down),
    ] {
        check_outage_told(seed, &mut chance, &mut world, source, condition).await;
    }

    check_failure_told(seed, &mut world, KEYS[0]).await;

    (breaks.values().sum(), wakes.values().map(Vec::len).sum())
}

#[tokio::test(start_paused = true)]
async fn run_tells_of_a_broken_source_at_most_twice_as_down_and_twice_as_failed() {
    let mut broken = 0;
    let mut woken = 0;

    for seed in 0..CASES {
        let (breaks, wakes) = check_case(seed).await;

        broken += breaks;
        woken += wakes;
    }

    // The cases do break sources, and tell the caller of them.
    assert!(broken > 200, "{broken}");
    assert!(woken > 200, "{woken}");
}
