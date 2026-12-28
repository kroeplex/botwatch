//! The design spec "a broken source wakes the caller at most twice each time it breaks", as a
//! property test: sources that break, change how they're broken, and are mended, at random,
//! while a caller runs botwatch again and again, each run with a timeout, a linger, an
//! acknowledgement and an end of its own, some of them killed. It's all in virtual time, so
//! months of it take seconds, and each case follows from its seed, so that a failure
//! reproduces.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::config::Ack;
use crate::health::OUTAGE;
use crate::health::WAKE_EVERY;
use crate::health::testing::Call;
use crate::health::testing::Condition;
use crate::health::testing::Kill;
use crate::health::testing::Left;
use crate::health::testing::POLL_INTERVAL;
use crate::health::testing::World;
use crate::record;

/// How many cases there are, each from its own seed.
const CASES: u64 = 30;

/// How many times a caller runs botwatch in a case.
const RUNS: usize = 60;

const KEYS: [&str; 2] = ["test:alerts", "test:deploys"];

const MINUTE: Duration = Duration::from_secs(60);

const HOUR: Duration = Duration::from_secs(3600);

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
    } else if chance.pick(&[true, false]) {
        Condition::Down(error)
    } else {
        Condition::Failed(error)
    }
}

/// How the caller runs botwatch next.
fn choose_call(chance: &mut Chance) -> Call {
    let quiet_timeout = chance.pick(&[MINUTE / 2, 5 * MINUTE, 20 * MINUTE, HOUR, 6 * HOUR]);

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

/// Checks that `wakes`, one source's, are at most two for each time it broke, and that a wake
/// comes an hour or more after the one before it, unless it repeats that one in a later run,
/// which happens once.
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
        by_break.values().all(|count| *count <= 2),
        "seed {seed}: {wakes:?}"
    );
    assert!(
        !is_soon.windows(2).any(|pair| pair[0] && pair[1]),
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

/// Checks that the caller still hears of the source `key` once a run has seen it work and it
/// breaks as `condition` says: within an hour of when it's news, whatever came before.
async fn check_heard(seed: u64, world: &mut World, key: &'static str, condition: Condition) {
    let is_down = matches!(condition, Condition::Down(_));
    let call = Call::default();

    for key in KEYS {
        world.set(key, Condition::Works);
    }

    // What an earlier run left to replay may end the first.
    for _ in 0..3 {
        world.run(call).await;
    }

    world.set(key, condition);

    let broken_at = world.now();
    let left = world.run(call).await;
    let woken: Vec<Duration> = left
        .records
        .iter()
        .filter(|record| record.wake && record.source == key)
        .map(|record| world.issued_at(record))
        .collect();

    let news_after = if is_down {
        OUTAGE + 2 * POLL_INTERVAL
    } else {
        Duration::ZERO
    };

    assert_eq!(woken.len(), 1, "seed {seed}: {left:?}");
    assert!(
        woken[0] - broken_at <= news_after.max(WAKE_EVERY),
        "seed {seed}: {left:?}"
    );
}

/// Runs the case of `seed`, and returns how often sources broke, and how often they woke the
/// caller.
async fn check_case(seed: u64) -> (u64, usize) {
    let mut chance = Chance(seed);
    let mut world = World::new(&KEYS);
    let mut breaks = Breaks::new();
    let mut working: BTreeMap<&str, bool> = KEYS.into_iter().map(|key| (key, true)).collect();
    let mut wakes: BTreeMap<&'static str, Vec<Wake>> = BTreeMap::new();

    for run in 0..RUNS {
        let call = choose_call(&mut chance);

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

    let last = if seed.is_multiple_of(2) {
        Condition::Failed("the last break".to_owned())
    } else {
        Condition::Down("the last break".to_owned())
    };

    check_heard(seed, &mut world, KEYS[0], last).await;

    (breaks.values().sum(), wakes.values().map(Vec::len).sum())
}

#[tokio::test(start_paused = true)]
async fn run_wakes_for_a_broken_source_at_most_twice_each_time_it_breaks() {
    let mut broken = 0;
    let mut woken = 0;

    for seed in 0..CASES {
        let (breaks, wakes) = check_case(seed).await;

        broken += breaks;
        woken += wakes;
    }

    // The cases do break sources, and tell the caller of them.
    assert!(broken > 300, "{broken}");
    assert!(woken > 300, "{woken}");
}
