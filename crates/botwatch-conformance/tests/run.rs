//! The run: its records, replays before anything new, the quiet timeout and the linger, and
//! its exit statuses.

use botwatch_conformance::config;
use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::process;
use botwatch_conformance::record::Record;
use botwatch_conformance::transcript;
use nix::sys::signal::Signal;

/// Each file record's id, offset and record.
fn ids_offsets_and_records(records: &[Record]) -> Vec<serde_json::Value> {
    records
        .iter()
        .map(|record| {
            serde_json::json!([record.id(), record.event["offset"], record.event["record"]])
        })
        .collect()
}

/// Each record's `seq`, source and event, which a replay keeps.
fn identities(records: &[Record]) -> Vec<(Option<u64>, &str, &serde_json::Value)> {
    records
        .iter()
        .map(|record| (record.seq, record.source.as_str(), &record.event))
        .collect()
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn run_prints_each_new_record_with_its_seq_source_and_event() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turns(1..=2));
        let key = harness.file_key("log.jsonl");
        let source = config::file_from_start(&log);

        harness.configure(&config::watching(&[source], config::AWAKE));

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();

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
            ids_offsets_and_records(&records),
            [
                serde_json::json!(["0:0", 0, {"turn": 1}]),
                serde_json::json!(["0:12", transcript::SECOND, {"turn": 2}])
            ],
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn run_is_the_default_command() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turns(1..=2));
        let source = config::file_from_start(&log);

        harness.configure(&config::watching(&[source], config::AWAKE));

        let finished = harness.run(&["--config", CONFIG]);

        finished.assert_code(0);
        assert_eq!(finished.records().len(), 2);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn run_replays_unacknowledged_records_before_anything_new() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turns(1..=2));
        let source = config::file_from_start(&log);

        harness.configure(&config::watching(&[source], config::AWAKE));
        let first = harness.watch(&[]).records();

        // The replays wake, so the second run's linger starts with its select: give it long
        // enough to read turn 3 on a loaded machine.
        let mut lingering = config::watching(&[config::file_from_start(&log)], config::AWAKE);
        lingering["linger"] = serde_json::json!("2s");
        harness.configure(&lingering);
        harness.append("log.jsonl", &transcript::turn(3));

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();

        assert!(records[..2].iter().all(|record| record.replay));
        assert_eq!(identities(&records[..2]), identities(&first));
        assert_eq!(records.len(), 3);
        assert!(!records[2].replay);
        assert!(records[2].wake);
        assert_eq!(records[2].event["record"], serde_json::json!({"turn": 3}));
        assert!(records[2].seq() > first[1].seq());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn run_ends_at_the_quiet_timeout_when_nothing_happens() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turns(1..=2));

        harness.configure(&config::watching(&[config::file(&log)], config::ASLEEP));

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        assert_eq!(finished.records(), []);
        assert!(finished.elapsed >= config::ASLEEP_FOR);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn run_ends_at_the_quiet_timeout_when_every_source_has_failed() {
    Harness::test(|harness| {
        std::fs::create_dir(harness.path("directory")).expect("creating a directory");
        let source = config::file_from_start(&harness.path("directory"));

        harness.configure(&config::watching(&[source], config::ASLEEP));

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let kinds: Vec<_> = finished
            .records()
            .iter()
            .map(|record| record.kind().to_owned())
            .collect();

        assert_eq!(kinds, ["botwatch.source_failed"]);
        assert!(finished.elapsed >= config::ASLEEP_FOR);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn run_lingers_to_collect_what_follows_its_first_event() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turn(1));
        let mut edited = config::watching(&[config::file_from_start(&log)], config::AWAKE);
        edited["linger"] = serde_json::json!("5s");
        harness.configure(&edited);
        let mut running = harness.start_watch(&[]);
        let first = running.next_record();

        harness.append("log.jsonl", &transcript::turn(2));

        let finished = running.wait();

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(records[0], first);
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].event["record"], serde_json::json!({"turn": 2}));
        assert!(records[1].wake);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn run_exits_2_on_a_bad_config() {
    Harness::test(|harness| {
        harness.configure(&serde_json::json!({"sources": [{"type": "no_such_type"}]}));

        let finished = harness.watch(&[]);

        finished.assert_code(2);
        assert_eq!(finished.records(), []);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn run_exits_2_on_a_missing_config() {
    Harness::test(|harness| {
        let finished = harness.watch(&[]);

        finished.assert_code(2);
        assert_eq!(finished.records(), []);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn run_exits_143_on_sigterm() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", "");
        let key = harness.file_key("log.jsonl");

        harness.configure(&config::watching(&[config::file(&log)], config::AWAKE));
        let running = harness.start_watch(&[]);

        process::wait_for("the run to start", || harness.has_state_for(&key));

        running.signal(Signal::SIGTERM);

        running.wait().assert_code(143);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn run_exits_130_on_sigint() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", "");
        let key = harness.file_key("log.jsonl");

        harness.configure(&config::watching(&[config::file(&log)], config::AWAKE));
        let running = harness.start_watch(&[]);

        process::wait_for("the run to start", || harness.has_state_for(&key));

        running.signal(Signal::SIGINT);

        running.wait().assert_code(130);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn run_exits_2_acknowledging_nothing_when_its_reader_has_gone() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turns(1..=2));
        let mut edited = config::watching(&[config::file_from_start(&log)], config::AWAKE);
        edited["ack"] = serde_json::json!("exit");
        harness.configure(&edited);

        let finished = harness.watch_with_stdout_closed();

        finished.assert_code(2);
        assert_eq!(harness.buffer().len(), 2);
    });
}
