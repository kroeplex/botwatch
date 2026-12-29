//! The design spec "a wait prints what a caller's loop would", as a property test: the same
//! events, outages and interruptions, at random, meet a wait, and a loop of runs that ends once
//! one leaves its caller something to read. Both must print the same, but that the wait says
//! only once that a source is broken, when that isn't news. Meanwhile an agent that reads what a
//! wait has printed before it waits again with `--ack last`, or whose session ends before it
//! has, must miss nothing. It's all in virtual time, and each case follows from its seed.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::health::testing::Call;
use crate::health::testing::Condition;
use crate::health::testing::Kill;
use crate::health::testing::Left;
use crate::health::testing::Reading;
use crate::health::testing::World;
use crate::process::Process;
use crate::record;
use crate::record::Record;
use crate::spec::chance::Chance;
use crate::spec::failures::KEYS;
use crate::spec::failures::choose_condition;
use crate::spec::failures::choose_reading;
use crate::wait::Wait;

/// How many cases there are, each from its own seed.
const CASES: u64 = 25;

/// How many waits there are in a case.
const WAITS: usize = 25;

const HALF_SECOND: Duration = Duration::from_millis(500);

const MINUTE: Duration = Duration::from_secs(60);

const HOUR: Duration = Duration::from_secs(3600);

/// What a source comes to while a round goes on.
#[derive(Clone, Debug)]
struct Change {
    key: &'static str,

    /// How long after the round begins.
    after: Duration,

    /// What reading it comes to from then on, or that something happens there.
    condition: Option<Condition>,
}

/// A round of a wait, or a run of a caller's loop.
#[derive(Clone, Debug)]
struct Turn {
    /// How long it waits: its quiet timeout, or in a round that something cuts short, up to
    /// then.
    length: Duration,

    /// Whether it's cut short.
    is_cut: bool,

    linger: Duration,

    changes: Vec<Change>,
}

/// What comes of a wait, or of a caller's loop, once it's over.
#[derive(Clone, Copy, Debug, PartialEq)]
enum After {
    /// The agent reads what it printed.
    Read,

    /// The agent's session ends before it does, and another begins.
    Unread,
}

/// A wait, or a caller's loop, and what happens meanwhile.
#[derive(Clone, Debug)]
struct Script {
    /// Its rounds, each used only if it's still going on by then.
    turns: Vec<Turn>,

    /// What kills it in the last of them.
    kill: Kill,

    after: After,

    /// How long until the next.
    pause: Duration,
}

/// What a wait, or a caller's loop, printed.
#[derive(Debug)]
struct Printed {
    records: Vec<Record>,

    is_killed: bool,

    /// Whether it ended with something to read, or was killed once it had saved that it had.
    is_over: bool,
}

/// What happens at each source while a round of `length` goes on, with how often each has
/// broken in `numbers`, and whether it works in `working`.
fn choose_changes(
    chance: &mut Chance,
    length: Duration,
    numbers: &mut BTreeMap<&str, (u64, bool)>,
) -> Vec<Change> {
    let mut changes = Vec::new();

    for key in KEYS {
        let (number, is_working) = numbers.entry(key).or_insert((0, true));

        if chance.next().is_multiple_of(4) {
            changes.push(Change {
                key,
                after: chance.within(length),
                condition: Some(choose_condition(chance, number, is_working)),
            });
        }

        if chance.next().is_multiple_of(12) {
            changes.push(Change {
                key,
                after: chance.within(length),
                condition: None,
            });
        }
    }

    changes
}

/// A wait and what happens in it, as `chance` has it.
fn choose_script(chance: &mut Chance, numbers: &mut BTreeMap<&str, (u64, bool)>) -> Script {
    let rounds = 1 + chance.next() % 8;
    let linger = chance.pick(&[Duration::ZERO, MINUTE / 2, 5 * MINUTE]);

    let turns: Vec<Turn> = (0..rounds)
        .map(|_round| {
            let quiet_timeout = chance.pick(&[MINUTE / 2, 5 * MINUTE, 20 * MINUTE, 2 * HOUR]);
            let is_cut = chance.next().is_multiple_of(4);

            // Off the second, so that nothing else happens just as it's cut.
            let length = if is_cut {
                chance.within(quiet_timeout) + HALF_SECOND
            } else {
                quiet_timeout
            };

            Turn {
                length,
                is_cut,
                linger,
                changes: choose_changes(chance, quiet_timeout, numbers),
            }
        })
        .collect();

    let kill = match chance.next() % 3 {
        0 => Kill::At(chance.within(20 * MINUTE)),
        1 => Kill::AsSaved(chance.pick(&[1, 2, 3])),
        _ => Kill::AfterSaved(chance.pick(&[1, 2, 3])),
    };

    Script {
        turns,
        kill,
        after: chance.pick(&[After::Read, After::Read, After::Unread]),
        pause: chance.pick(&[Duration::ZERO, MINUTE, 3 * HOUR]),
    }
}

impl Script {
    /// How the turn `number` of it runs botwatch, waiting up to `quiet_timeout`.
    fn call(&self, number: usize, quiet_timeout: Duration, is_acking: bool) -> Call {
        let is_last = number + 1 == self.turns.len();

        Call {
            quiet_timeout,
            linger: self.turns[number].linger,
            is_acking,
            kill: is_last.then_some(self.kill),
            ..Call::default()
        }
    }
}

/// Has `turn`'s changes come to `world`, once their time has.
fn plan_changes(world: &mut World, turn: &Turn) {
    for change in &turn.changes {
        match &change.condition {
            Some(condition) => world.set_after(change.key, change.after, condition.clone()),
            None => world.happen_after(change.key, change.after),
        }
    }
}

/// Runs `script` in `world` as a wait for `owner`, which first acknowledges, as `--ack last`
/// does.
async fn wait(world: &mut World, script: &Script, owner: &Process) -> Printed {
    let mut wait = Wait::new(Some(owner.clone()));
    let mut records = Vec::new();
    let mut is_killed = false;

    world.runner.read = world.state().last_for(owner).unwrap_or_default();

    for (number, turn) in script.turns.iter().enumerate() {
        // A cut round would last long past the cut.
        let quiet_timeout = turn.length + if turn.is_cut { HOUR } else { Duration::ZERO };
        let call = script.call(number, quiet_timeout, number == 0);

        plan_changes(world, turn);
        wait.cut = CancellationToken::new();

        let cutting = turn.is_cut.then(|| {
            let cut = wait.cut.clone();
            let length = turn.length;

            tokio::spawn(async move {
                tokio::time::sleep(length).await;
                cut.cancel();
            })
        });

        let left = world.run_round(call, &mut wait).await;

        if let Some(cutting) = cutting {
            cutting.abort();
        }

        world.settle().await;
        records.extend(left.records);
        is_killed = left.is_killed;

        if wait.is_over() || is_killed {
            break;
        }
    }

    // Killed between its last save and its exit, it had written all it had to.
    let last = records.last().map(|record| record.seq);
    let is_saved = world.state().last_for(owner) == last;

    Printed {
        records,
        is_killed,
        is_over: wait.is_over() && (!is_killed || is_saved),
    }
}

/// Whether a caller's loop gives the agent `record`, rather than keeping it back: not that a
/// source is broken, unless that's news, or hasn't been acknowledged.
fn is_given(record: &Record) -> bool {
    record.wake || record.replay || !record::is_failure(&record.event)
}

/// Runs `script` in `world` as a caller's loop does, which first acknowledges up to `read`, and
/// then what each run left that had nothing for the agent.
async fn run_loop(world: &mut World, script: &Script, read: u64) -> Printed {
    let mut records: Vec<Record> = Vec::new();
    let mut is_killed = false;

    world.runner.read = read;

    for (number, turn) in script.turns.iter().enumerate() {
        plan_changes(world, turn);

        let call = script.call(number, turn.length, true);
        let left: Left = world.run(call).await;

        world.settle().await;
        is_killed = left.is_killed;
        records.extend(left.records);

        if is_killed || records.iter().any(is_given) {
            break;
        }
    }

    let is_over = !is_killed && records.iter().any(is_given);

    Printed {
        records,
        is_killed,
        is_over,
    }
}

/// What a record says: its source and type, which event it is or how the source is broken, and
/// whether it repeats something and wakes the caller.
type Said = (String, String, String, bool, bool);

fn say(record: &Record) -> Said {
    let text = |field: &str| record.event[field].as_str().unwrap_or_default().to_owned();

    let what = if record::is_failure(&record.event) {
        text("error")
    } else {
        text("id")
    };

    (
        record.source.clone(),
        text("type"),
        what,
        record.replay,
        record.wake,
    )
}

/// What `records` say, less each that only says again that a source is broken in the same way.
fn drop_repeats(records: &[Record]) -> Vec<Said> {
    let mut told = BTreeSet::new();

    records
        .iter()
        .map(|record| (is_given(record), say(record)))
        .filter(|(is_given, said)| told.insert((said.0.clone(), said.1.clone())) || *is_given)
        .map(|(_is_given, said)| said)
        .collect()
}

/// The `number`th session of the agent, a process of its own.
fn session(number: u64) -> Process {
    Process {
        pid: 812,
        started: number.to_string(),
        name: "claude".to_owned(),
    }
}

/// The events of `records`, each by its source and ID.
fn events(records: &[Record]) -> impl Iterator<Item = (String, String)> {
    records
        .iter()
        .filter(|record| !record::is_failure(&record.event))
        .map(|record| {
            let (source, _kind, id, ..) = say(record);

            (source, id)
        })
}

/// Mends every source, and has the agent wait and read until there's nothing left, noting in
/// `read` the events it reads.
async fn catch_up(world: &mut World, owner: &Process, read: &mut BTreeSet<(String, String)>) {
    for key in KEYS {
        world.set(key, Condition::Works);
    }

    // The first may have only a failure to tell of.
    for _ in 0..3 {
        let turn = Turn {
            length: 48 * HOUR,
            is_cut: false,
            linger: Duration::ZERO,
            changes: Vec::new(),
        };
        let script = Script {
            turns: vec![turn.clone(), turn],
            kill: Kill::At(48 * HOUR),
            after: After::Read,
            pause: Duration::ZERO,
        };

        let printed = wait(world, &script, owner).await;

        if printed.is_over {
            read.extend(events(&printed.records));
        }
    }
}

/// Runs the case of `seed`, and returns how many waits ended with something to read, and how
/// many failures they were spared.
async fn check_case(seed: u64) -> (usize, usize) {
    let mut chance = Chance::new(seed);
    let sources: [(&str, Reading); 3] = KEYS.map(|key| (key, choose_reading(&mut chance, key)));
    let mut numbers = BTreeMap::new();

    let mut waiting = World::reading(&sources);
    let mut looping = World::reading(&sources);

    // What the agent behind the loop passes as `--ack`: the last `seq` it has read.
    let mut looped_read = 0;
    let mut sessions = 0;

    let mut read: BTreeSet<(String, String)> = BTreeSet::new();
    let mut over = 0;
    let mut spared = 0;

    for number in 0..WAITS {
        let script = choose_script(&mut chance, &mut numbers);
        let owner = session(sessions);

        // At once, since how long ago something was told decides whether it's news.
        let (waited, looped) = tokio::join!(
            wait(&mut waiting, &script, &owner),
            run_loop(&mut looping, &script, looped_read),
        );

        let said: Vec<Said> = waited.records.iter().map(say).collect();

        assert_eq!(
            said,
            drop_repeats(&looped.records),
            "seed {seed}, wait {number}: {script:?}"
        );
        assert_eq!(
            waited.is_killed, looped.is_killed,
            "seed {seed}, wait {number}"
        );
        assert!(
            waited.is_killed || waited.is_over == looped.is_over,
            "seed {seed}, wait {number}"
        );

        over += usize::from(waited.is_over);
        spared += looped.records.len() - waited.records.len();

        match script.after {
            After::Read if waited.is_over => {
                read.extend(events(&waited.records));
                looped_read = looped.records.last().map_or(looped_read, |last| last.seq);
            }
            After::Read => {}
            After::Unread => {
                sessions += 1;
                looped_read = 0;
            }
        }

        tokio::time::sleep(script.pause).await;
    }

    catch_up(&mut waiting, &session(sessions), &mut read).await;

    let missed: Vec<(String, String)> = waiting
        .happened()
        .into_iter()
        .flat_map(|(key, count)| (0..count).map(move |id| (key.clone(), id.to_string())))
        .filter(|event| !read.contains(event))
        .collect();

    assert!(missed.is_empty(), "seed {seed}: missed {missed:?}");

    (over, spared)
}

#[tokio::test(start_paused = true)]
async fn run_round_prints_what_a_callers_loop_would_and_an_agent_misses_nothing() {
    let mut over = 0;
    let mut spared = 0;

    for seed in 0..CASES {
        let (ended, dropped) = check_case(seed).await;

        over += ended;
        spared += dropped;
    }

    // The cases do have waits that end with something to read, and failures to repeat.
    assert!(over > 300, "{over}");
    assert!(spared > 200, "{spared}");
}
