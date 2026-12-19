//! The buffer and its acknowledgement: `--ack`, `ack: exit`, replays that wake once, and
//! `seq`s that are never issued twice.

use std::time::Duration;
use std::time::SystemTime;

use botwatch_conformance::config;
use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::record::Record;
use nix::sys::signal::Signal;
use serde_json::Value;
use serde_json::json;

const THREE_RECORDS: &str = "{\"turn\": 1}\n{\"turn\": 2}\n{\"turn\": 3}\n";

/// Configures a file source on a log holding [`THREE_RECORDS`], read from its start, and
/// returns the records of a first run on it.
fn report_three(harness: &Harness, quiet_timeout: &str) -> Vec<Record> {
    let log = harness.write("log.jsonl", THREE_RECORDS);
    harness.configure(&config::watching(
        &[config::file_from_start(&log)],
        quiet_timeout,
    ));

    let finished = harness.watch(&[]);

    finished.assert_code(0);
    finished.records()
}

/// The `seq`s of `records`.
fn seqs(records: &[Record]) -> Vec<u64> {
    records.iter().map(Record::seq).collect()
}

/// The `seq`s in the state file's buffer.
fn buffered_seqs(harness: &Harness) -> Vec<u64> {
    let state = harness.state();
    let buffer = state["buffer"].as_array().cloned().unwrap_or_default();

    buffer
        .iter()
        .map(|entry| entry["seq"].as_u64().expect("a buffered seq is an integer"))
        .collect()
}

/// Whether each event in the state file's buffer is marked `replayed`.
fn replayed_marks(harness: &Harness) -> Vec<bool> {
    let state = harness.state();
    let buffer = state["buffer"].as_array().cloned().unwrap_or_default();

    buffer
        .iter()
        .map(|entry| entry["replayed"] == Value::Bool(true))
        .collect()
}

/// Rewrites the config's quiet timeout, keeping the rest.
fn set_quiet_timeout(harness: &Harness, quiet_timeout: &str) {
    let mut config = harness.yaml(CONFIG);
    config["quiet_timeout"] = json!(quiet_timeout);
    harness.configure(&config);
}

#[test]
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
fn ack_of_the_last_seq_leaves_nothing_to_replay() {
    Harness::test(|harness| {
        let first = report_three(harness, config::AWAKE);
        let acknowledged = first[2].seq().to_string();
        set_quiet_timeout(harness, config::ASLEEP);

        let finished = harness.watch(&["--ack", &acknowledged]);

        finished.assert_code(0);
        assert_eq!(finished.records(), []);
        assert!(buffered_seqs(harness).is_empty());
    });
}

#[test]
fn ack_of_a_stale_seq_drops_nothing_more() {
    Harness::test(|harness| {
        let first = report_three(harness, config::AWAKE);
        let later = first[1].seq().to_string();
        let earlier = first[0].seq().to_string();
        harness.watch(&["--ack", &later]).assert_code(0);
        set_quiet_timeout(harness, config::ASLEEP);

        let finished = harness.watch(&["--ack", &earlier]);

        finished.assert_code(0);
        assert_eq!(seqs(&finished.records()), [first[2].seq()]);
    });
}

#[test]
fn ack_of_a_seq_never_issued_acknowledges_nothing_with_a_warning() {
    Harness::test(|harness| {
        let first = report_three(harness, config::AWAKE);
        let never_issued = (first[2].seq() + 1_000_000).to_string();

        let finished = harness.watch(&["--ack", &never_issued]);

        finished.assert_code(0);
        assert_eq!(seqs(&finished.records()), seqs(&first));
        assert!(!finished.stderr.trim().is_empty());
    });
}

#[test]
fn ack_needs_a_state_file() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", THREE_RECORDS);
        harness.configure(&config::watching(
            &[config::file_from_start(&log)],
            config::AWAKE,
        ));

        let finished = harness.run(&["run", "--config", CONFIG, "--ack", "1"]);

        finished.assert_code(2);
        assert_eq!(finished.records(), []);
    });
}

#[test]
fn ack_exit_acknowledges_everything_a_normal_run_wrote() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", THREE_RECORDS);
        let mut config = config::watching(&[config::file_from_start(&log)], config::AWAKE);
        config["ack"] = json!("exit");
        harness.configure(&config);
        harness.watch(&[]).assert_code(0);
        set_quiet_timeout(harness, config::ASLEEP);

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        assert_eq!(finished.records(), []);
        assert!(buffered_seqs(harness).is_empty());
    });
}

#[test]
fn ack_exit_leaves_what_a_stopped_run_wrote_to_be_replayed() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", "{\"turn\": 1}\n");
        let mut config = config::watching(&[config::file_from_start(&log)], config::AWAKE);
        config["ack"] = json!("exit");
        config["linger"] = json!("10m");
        harness.configure(&config);
        let mut running = harness.start_watch(&[]);
        let written = running.next_record();
        running.signal(Signal::SIGTERM);
        running.wait().assert_code(143);
        let mut config = harness.yaml(CONFIG);
        config["linger"] = json!(config::LINGER);
        harness.configure(&config);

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
fn replays_wake_once_then_ride_along() {
    Harness::test(|harness| {
        let first = report_three(harness, config::AWAKE);

        let waking = harness.watch(&[]);

        waking.assert_code(0);
        let wakes: Vec<_> = waking
            .records()
            .iter()
            .map(|record| (record.seq(), record.replay, record.wake))
            .collect();
        let expected: Vec<_> = seqs(&first)
            .into_iter()
            .map(|seq| (seq, true, true))
            .collect();
        assert_eq!(wakes, expected);
        assert_eq!(replayed_marks(harness), [true, true, true]);
        set_quiet_timeout(harness, "1500ms");

        let riding = harness.watch(&[]);

        riding.assert_code(0);
        let wakes: Vec<_> = riding
            .records()
            .iter()
            .map(|record| (record.seq(), record.replay, record.wake))
            .collect();
        let expected: Vec<_> = seqs(&first)
            .into_iter()
            .map(|seq| (seq, true, false))
            .collect();
        assert_eq!(wakes, expected);
        assert!(riding.elapsed >= Duration::from_millis(1500));
    });
}

#[test]
fn replays_riding_along_precede_a_new_event_that_wakes() {
    Harness::test(|harness| {
        let first = report_three(harness, config::AWAKE);
        harness.watch(&[]).assert_code(0);
        harness.append("log.jsonl", "{\"turn\": 4}\n");

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let wakes: Vec<_> = finished
            .records()
            .iter()
            .map(|record| (record.replay, record.wake))
            .collect();
        assert_eq!(
            wakes,
            [(true, false), (true, false), (true, false), (false, true)]
        );
        assert!(finished.records()[3].seq() > first[2].seq());
    });
}

#[test]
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
fn seq_is_never_issued_again_after_its_acknowledgement() {
    Harness::test(|harness| {
        let first = report_three(harness, config::AWAKE);
        let acknowledged = first[2].seq().to_string();
        harness.append("log.jsonl", "{\"turn\": 4}\n");

        let finished = harness.watch(&["--ack", &acknowledged]);

        finished.assert_code(0);
        let records = finished.records();
        assert_eq!(records.len(), 1);
        assert!(records[0].seq() > first[2].seq());
        assert!(harness.state()["next_seq"].as_u64() > Some(records[0].seq()));
    });
}

#[test]
fn seq_is_never_issued_again_after_the_state_file_is_deleted() {
    Harness::test(|harness| {
        let first = report_three(harness, config::AWAKE);
        std::fs::remove_file(harness.path("state.yaml")).expect("deleting the state file");

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();
        assert_eq!(records.len(), 3);
        assert!(records[0].seq() > first[2].seq());
    });
}
