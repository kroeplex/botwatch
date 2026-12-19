//! `peek`: one look at every source from where the state file has it, saving nothing.

use botwatch_conformance::config;
use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::harness::STATE;
use botwatch_conformance::process;
use botwatch_conformance::process::Finished;
use botwatch_conformance::transcript;

/// Peeks at the config and the state file, with `extra` arguments.
fn peek(harness: &Harness, extra: &[&str]) -> Finished {
    harness.run(&[&["peek", "--config", CONFIG, "--state", STATE], extra].concat())
}

/// The state file's bytes.
fn saved(harness: &Harness) -> Vec<u8> {
    std::fs::read(harness.path(STATE)).expect("reading the state file")
}

/// Configures a file source on a log holding one record, starting at its end, and runs it
/// once, so that the state file has it there.
fn run_once_on_a_quiet_log(harness: &Harness) {
    let log = harness.write("log.jsonl", &transcript::turn(1));

    harness.configure(&config::watching(&[config::file(&log)], config::ASLEEP));
    harness.watch(&[]).assert_code(0);
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn peek_exits_1_without_a_state_file_when_a_fresh_source_finds_nothing() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turn(1));

        harness.configure(&config::watching(&[config::file(&log)], config::ASLEEP));

        let finished = peek(harness, &[]);

        finished.assert_code(1);
        assert_eq!(finished.records(), []);
        assert!(!harness.path(STATE).exists());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn peek_exits_1_when_every_source_finds_nothing_new() {
    Harness::test(|harness| {
        run_once_on_a_quiet_log(harness);
        let before = saved(harness);

        let finished = peek(harness, &[]);

        finished.assert_code(1);
        assert_eq!(finished.records(), []);
        assert_eq!(saved(harness), before);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn peek_prints_what_a_run_would_report_without_a_seq_or_saving() {
    Harness::test(|harness| {
        run_once_on_a_quiet_log(harness);
        harness.append("log.jsonl", &transcript::turn(2));
        let before = saved(harness);

        let finished = peek(harness, &[]);

        finished.assert_code(0);
        assert_eq!(saved(harness), before);
        let records = finished.records();

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].seq, None);
        assert!(!records[0].replay);
        assert!(records[0].wake);
        assert_eq!(records[0].source, harness.file_key("log.jsonl"));
        assert_eq!(records[0].id(), "0:12");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn peek_prints_unacknowledged_events_as_replays_marking_none_replayed() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turn(1));
        let source = config::file_from_start(&log);

        harness.configure(&config::watching(&[source], config::AWAKE));
        let written = harness.watch(&[]).records();
        let before = saved(harness);

        let finished = peek(harness, &[]);

        finished.assert_code(0);
        assert_eq!(saved(harness), before);
        let records = finished.records();

        assert_eq!(records.len(), 1);
        assert!(records[0].replay);
        assert!(records[0].wake);
        assert_eq!(records[0].seq, written[0].seq);

        let replayed = harness.watch(&[]).records();

        assert!(replayed[0].wake);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn peek_exits_3_while_a_run_holds_the_state_file_leaving_it_running() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", "");
        let key = harness.file_key("log.jsonl");

        harness.configure(&config::watching(&[config::file(&log)], config::AWAKE));
        let running = harness.start_watch(&[]);

        process::wait_for("the run to start", || harness.has_state_for(&key));

        let finished = peek(harness, &[]);

        finished.assert_code(3);
        assert_eq!(finished.records(), []);

        harness.append("log.jsonl", &transcript::turn(1));

        let run = running.wait();

        run.assert_code(0);
        assert_eq!(run.records().len(), 1);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn peek_exits_3_when_the_state_file_was_saved_within_its_idle() {
    Harness::test(|harness| {
        run_once_on_a_quiet_log(harness);
        harness.append("log.jsonl", &transcript::turn(2));

        let finished = peek(harness, &["--idle", "1h"]);

        finished.assert_code(3);
        assert_eq!(finished.records(), []);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn peek_exits_4_when_a_source_fails() {
    Harness::test(|harness| {
        let directory = harness.path("directory");

        std::fs::create_dir(&directory).expect("creating a directory");
        let source = config::file_from_start(&directory);

        harness.configure(&config::watching(&[source], config::ASLEEP));

        let finished = peek(harness, &[]);

        finished.assert_code(4);
        let records = finished.records();

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind(), "botwatch.source_failed");
        assert_eq!(records[0].seq, None);
        assert!(!records[0].wake);
    });
}
