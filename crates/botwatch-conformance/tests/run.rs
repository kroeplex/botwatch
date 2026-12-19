//! The run: its records, replays before anything new, the quiet timeout and the linger, and
//! its exit statuses.

use std::time::Duration;

use botwatch_conformance::config;
use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::process;
use nix::sys::signal::Signal;
use serde_json::json;

/// Two records, the second starting at byte [`SECOND`].
const TWO_RECORDS: &str = "{\"turn\": 1}\n{\"turn\": 2}\n";

const SECOND: u64 = 12;

#[test]
fn run_prints_each_new_record_with_its_seq_source_and_event() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", TWO_RECORDS);
        let key = harness.file_key("log.jsonl");
        harness.configure(&config::watching(
            &[config::file_from_start(&log)],
            config::AWAKE,
        ));

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();
        let events: Vec<_> = records.iter().map(|record| &record.event).collect();
        assert_eq!(records.len(), 2);
        assert!(records[0].seq() < records[1].seq());

        for record in &records {
            assert!(!record.replay);
            assert!(record.wake);
            assert_eq!(record.source, key);
            assert_eq!(record.kind(), "file.record_appended");
            assert!(record.event["time"].is_string());
        }

        assert_eq!(
            [&events[0]["id"], &events[0]["offset"], &events[0]["record"]],
            [&json!("0:0"), &json!(0), &json!({"turn": 1})],
        );
        assert_eq!(
            [&events[1]["id"], &events[1]["offset"], &events[1]["record"]],
            [
                &json!(format!("0:{SECOND}")),
                &json!(SECOND),
                &json!({"turn": 2})
            ],
        );
    });
}

#[test]
fn run_is_the_default_command() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", TWO_RECORDS);
        harness.configure(&config::watching(
            &[config::file_from_start(&log)],
            config::AWAKE,
        ));

        let finished = harness.run(&["--config", CONFIG]);

        finished.assert_code(0);
        assert_eq!(finished.records().len(), 2);
    });
}

#[test]
fn run_replays_unacknowledged_records_before_anything_new() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", TWO_RECORDS);
        harness.configure(&config::watching(
            &[config::file_from_start(&log)],
            config::AWAKE,
        ));
        let first = harness.watch(&[]).records();
        harness.append("log.jsonl", "{\"turn\": 3}\n");

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();
        let replayed: Vec<_> = records[..2]
            .iter()
            .map(|record| (record.replay, record.seq, &record.source, &record.event))
            .collect();
        let expected: Vec<_> = first
            .iter()
            .map(|record| (true, record.seq, &record.source, &record.event))
            .collect();
        assert_eq!(replayed, expected);
        assert_eq!(records.len(), 3);
        assert!(!records[2].replay);
        assert!(records[2].wake);
        assert_eq!(records[2].event["record"], json!({"turn": 3}));
        assert!(records[2].seq() > first[1].seq());
    });
}

#[test]
fn run_ends_at_the_quiet_timeout_when_nothing_happens() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", TWO_RECORDS);
        harness.configure(&config::watching(&[config::file(&log)], "1500ms"));

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        assert_eq!(finished.records(), []);
        assert!(finished.elapsed >= Duration::from_millis(1500));
    });
}

#[test]
fn run_ends_at_the_quiet_timeout_when_every_source_has_failed() {
    Harness::test(|harness| {
        std::fs::create_dir(harness.path("directory")).expect("creating a directory");
        let source = config::file_from_start(&harness.path("directory"));
        harness.configure(&config::watching(&[source], "1500ms"));

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let kinds: Vec<_> = finished
            .records()
            .iter()
            .map(|record| record.kind().to_owned())
            .collect();
        assert_eq!(kinds, ["botwatch.source_failed"]);
        assert!(finished.elapsed >= Duration::from_millis(1500));
    });
}

#[test]
fn run_lingers_to_collect_what_follows_its_first_event() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", "{\"turn\": 1}\n");
        let mut config = config::watching(&[config::file_from_start(&log)], config::AWAKE);
        config["linger"] = json!("5s");
        harness.configure(&config);
        let mut running = harness.start_watch(&[]);
        let first = running.next_record();
        harness.append("log.jsonl", "{\"turn\": 2}\n");

        let finished = running.wait();

        finished.assert_code(0);
        let records = finished.records();
        assert_eq!(records[0], first);
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].event["record"], json!({"turn": 2}));
        assert!(records[1].wake);
    });
}

#[test]
fn run_exits_2_on_a_bad_config() {
    Harness::test(|harness| {
        harness.configure(&json!({"sources": [{"type": "no_such_type"}]}));

        let finished = harness.watch(&[]);

        finished.assert_code(2);
        assert_eq!(finished.records(), []);
    });
}

#[test]
fn run_exits_2_on_a_missing_config() {
    Harness::test(|harness| {
        let finished = harness.watch(&[]);

        finished.assert_code(2);
        assert_eq!(finished.records(), []);
    });
}

#[test]
fn run_exits_143_on_sigterm() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", "");
        let key = harness.file_key("log.jsonl");
        harness.configure(&config::watching(&[config::file(&log)], config::AWAKE));
        let running = harness.start_watch(&[]);
        process::eventually("the run to start", || harness.has_state_for(&key));

        running.signal(Signal::SIGTERM);

        running.wait().assert_code(143);
    });
}

#[test]
fn run_exits_130_on_sigint() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", "");
        let key = harness.file_key("log.jsonl");
        harness.configure(&config::watching(&[config::file(&log)], config::AWAKE));
        let running = harness.start_watch(&[]);
        process::eventually("the run to start", || harness.has_state_for(&key));

        running.signal(Signal::SIGINT);

        running.wait().assert_code(130);
    });
}

#[test]
fn run_exits_2_acknowledging_nothing_when_its_reader_has_gone() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", TWO_RECORDS);
        let mut config = config::watching(&[config::file_from_start(&log)], config::AWAKE);
        config["ack"] = json!("exit");
        harness.configure(&config);

        let finished = harness.watch_unread();

        finished.assert_code(2);
        let buffer = harness.state()["buffer"].clone();
        assert_eq!(buffer.as_array().map(Vec::len), Some(2));
    });
}
