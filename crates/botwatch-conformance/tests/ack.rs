//! The buffer and its acknowledgement: `--ack`, `ack: exit`, replays that wake once, and
//! `seq`s that are never issued twice.

use std::time::SystemTime;

use botwatch_conformance::config;
use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::harness::STATE;
use botwatch_conformance::record;
use botwatch_conformance::record::Record;
use botwatch_conformance::transcript;
use nix::sys::signal::Signal;

/// A seq below any a new state file issues, as its `next_seq` starts from the clock: one
/// that can't be told from a seq issued and since acknowledged.
const STALE: &str = "4242";

/// Configures a file source on a log of three turns, read from its start, and returns the
/// records of a first run on it.
fn report_three(harness: &Harness, quiet_timeout: &str) -> Vec<Record> {
    let log = harness.write("log.jsonl", &transcript::turns(1..=3));
    let source = config::file_from_start(&log);

    harness.watch_alone(&source, quiet_timeout).records()
}

/// The `seq`s of `records`.
fn seqs(records: &[Record]) -> Vec<u64> {
    records.iter().map(Record::seq).collect()
}

/// The `seq`s in the state file's buffer.
fn buffered_seqs(harness: &Harness) -> Vec<u64> {
    harness
        .buffer()
        .iter()
        .map(|entry| entry["seq"].as_u64().expect("a buffered seq is an integer"))
        .collect()
}

/// Each buffered event's `replayed` mark.
fn replayed_marks(harness: &Harness) -> Vec<bool> {
    harness
        .buffer()
        .iter()
        .map(|entry| entry["replayed"] == serde_json::Value::Bool(true))
        .collect()
}

/// Rewrites the config's `key` as `value`, keeping the rest.
fn set(harness: &Harness, key: &str, value: &str) {
    let mut edited = harness.yaml(CONFIG);

    edited[key] = serde_json::json!(value);
    harness.configure(&edited);
}

/// What [`record::wakes`] should be for replays of `first` with `wake`.
fn replays_of(first: &[Record], wake: bool) -> Vec<(u64, bool, bool)> {
    seqs(first)
        .into_iter()
        .map(|seq| (seq, true, wake))
        .collect()
}

/// Each record's `replay` and `wake`.
fn replays_and_wakes(records: &[Record]) -> Vec<(bool, bool)> {
    records
        .iter()
        .map(|record| (record.replay, record.wake))
        .collect()
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn ack_zero_acknowledges_nothing() {
    Harness::test(|harness| {
        let first = report_three(harness, config::AWAKE);

        let finished = harness.watch(&["--ack", "0"]);

        finished.assert_code(0);
        assert_eq!(seqs(&finished.records()), seqs(&first));
        assert_eq!(buffered_seqs(harness), seqs(&first));
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn ack_drops_the_buffer_up_to_and_including_its_seq() {
    Harness::test(|harness| {
        let first = report_three(harness, config::AWAKE);
        let acknowledged = first[1].seq().to_string();

        let finished = harness.watch(&["--ack", &acknowledged]);

        finished.assert_code(0);
        assert_eq!(seqs(&finished.records()), [first[2].seq()]);
        assert_eq!(buffered_seqs(harness), [first[2].seq()]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn ack_of_the_last_seq_leaves_nothing_to_replay() {
    Harness::test(|harness| {
        let first = report_three(harness, config::AWAKE);
        let acknowledged = first[2].seq().to_string();

        set(harness, "quiet_timeout", config::ASLEEP);

        let finished = harness.watch(&["--ack", &acknowledged]);

        finished.assert_code(0);
        assert_eq!(finished.records(), []);
        assert!(buffered_seqs(harness).is_empty());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn ack_of_a_stale_seq_drops_nothing_more() {
    Harness::test(|harness| {
        let first = report_three(harness, config::AWAKE);
        let later = first[1].seq().to_string();
        let earlier = first[0].seq().to_string();

        harness.watch(&["--ack", &later]).assert_code(0);
        set(harness, "quiet_timeout", config::ASLEEP);

        let finished = harness.watch(&["--ack", &earlier]);

        finished.assert_code(0);
        assert_eq!(seqs(&finished.records()), [first[2].seq()]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn ack_of_a_seq_never_issued_acknowledges_nothing_with_a_warning() {
    Harness::test(|harness| {
        let first = report_three(harness, config::AWAKE);
        let next_seq = harness.state()["next_seq"]
            .as_u64()
            .expect("next_seq is an integer");
        let never_issued = next_seq.to_string();

        let finished = harness.watch(&["--ack", &never_issued]);

        finished.assert_code(0);
        assert_eq!(seqs(&finished.records()), seqs(&first));
        assert!(
            finished.stderr.contains(&never_issued),
            "{}",
            finished.stderr
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn ack_below_next_seq_is_stale_dropping_nothing_without_a_warning() {
    Harness::test(|harness| {
        let first = report_three(harness, config::AWAKE);

        let finished = harness.watch(&["--ack", STALE]);

        finished.assert_code(0);
        assert_eq!(seqs(&finished.records()), seqs(&first));
        assert_eq!(buffered_seqs(harness), seqs(&first));
        assert!(!finished.stderr.contains(STALE), "{}", finished.stderr);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn ack_needs_a_state_file() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turns(1..=3));
        let source = config::file_from_start(&log);

        harness.configure(&config::watching(&[source], config::AWAKE));

        let finished = harness.run(&["run", "--config", CONFIG, "--ack", "1"]);

        finished.assert_code(2);
        assert_eq!(finished.records(), []);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn ack_exit_acknowledges_everything_a_normal_run_wrote() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turns(1..=3));
        let mut edited = config::watching(&[config::file_from_start(&log)], config::AWAKE);
        edited["ack"] = serde_json::json!("exit");
        harness.configure(&edited);
        harness.watch(&[]).assert_code(0);
        set(harness, "quiet_timeout", config::ASLEEP);

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        assert_eq!(finished.records(), []);
        assert!(buffered_seqs(harness).is_empty());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn ack_exit_leaves_what_a_stopped_run_wrote_to_be_replayed() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turn(1));
        let mut edited = config::watching(&[config::file_from_start(&log)], config::AWAKE);
        edited["ack"] = serde_json::json!("exit");
        edited["linger"] = serde_json::json!("10m");
        harness.configure(&edited);
        let mut running = harness.start_watch(&[]);
        let written = running.next_record();

        running.signal(Signal::SIGTERM);

        running.wait().assert_code(143);

        set(harness, "linger", config::LINGER);
        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(records.len(), 1);
        assert!(records[0].replay);
        assert!(records[0].wake);
        assert_eq!(records[0].seq, written.seq);
        assert_eq!(records[0].event, written.event);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn replays_wake_once_then_ride_along() {
    Harness::test(|harness| {
        let first = report_three(harness, config::AWAKE);

        let waking = harness.watch(&[]);

        waking.assert_code(0);
        assert_eq!(record::wakes(&waking.records()), replays_of(&first, true));
        assert_eq!(replayed_marks(harness), [true, true, true]);

        set(harness, "quiet_timeout", config::ASLEEP);
        let riding = harness.watch(&[]);

        riding.assert_code(0);
        assert_eq!(record::wakes(&riding.records()), replays_of(&first, false));
        assert!(riding.elapsed >= config::ASLEEP_FOR);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn replays_riding_along_precede_a_new_event_that_wakes() {
    Harness::test(|harness| {
        let first = report_three(harness, config::AWAKE);

        harness.watch(&[]).assert_code(0);
        harness.append("log.jsonl", &transcript::turn(4));

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(
            replays_and_wakes(&records),
            [(true, false), (true, false), (true, false), (false, true)]
        );
        assert!(records[3].seq() > first[2].seq());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn seq_of_a_new_state_file_starts_from_the_clock() {
    Harness::test(|harness| {
        let before = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("the clock is past the epoch");

        let first = report_three(harness, config::AWAKE);

        let before = u64::try_from(before.as_millis()).expect("milliseconds fit a u64");

        assert!(first[0].seq() >= before);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn seq_is_never_issued_again_after_its_acknowledgement() {
    Harness::test(|harness| {
        let first = report_three(harness, config::AWAKE);
        let acknowledged = first[2].seq().to_string();

        harness.append("log.jsonl", &transcript::turn(4));

        let finished = harness.watch(&["--ack", &acknowledged]);

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(records.len(), 1);
        assert!(records[0].seq() > first[2].seq());
        assert!(harness.state()["next_seq"].as_u64() > Some(records[0].seq()));
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn seq_is_never_issued_again_after_the_state_file_is_deleted() {
    Harness::test(|harness| {
        let first = report_three(harness, config::AWAKE);

        std::fs::remove_file(harness.path(STATE)).expect("deleting the state file");

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(records.len(), 3);
        assert!(records[0].seq() > first[2].seq());
    });
}
