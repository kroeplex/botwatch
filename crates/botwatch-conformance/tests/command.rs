//! The command source in poll mode: a `text` output's changes, a `json` output's new records
//! by id, and the failures it reports.

use botwatch_conformance::config;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::record;
use botwatch_conformance::transcript;

/// The key of the command source each test watches.
const KEY: &str = "command:status";

/// A source named `status` printing the file `name` in the scratch directory.
fn printing(harness: &Harness, name: &str) -> serde_json::Value {
    let path = harness.path(name);

    config::command(
        "status",
        &["cat", path.to_str().expect("the path is UTF-8")],
    )
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn command_text_makes_its_first_poll_a_silent_baseline() {
    Harness::test(|harness| {
        harness.write("status.txt", "pending\n");

        let finished = harness.watch_alone(&printing(harness, "status.txt"), config::ASLEEP);

        assert_eq!(finished.records(), []);
        assert_eq!(harness.source_state(KEY)["type"], "command");
        assert_eq!(harness.source_state(KEY)["changes"], 0);
        assert!(harness.source_state(KEY)["output"].is_string());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn command_text_reports_a_changed_output_with_trailing_newlines_removed() {
    Harness::test(|harness| {
        harness.write("status.txt", "pending\n");
        harness.watch_alone(&printing(harness, "status.txt"), config::ASLEEP);
        harness.write("status.txt", "approved\n\n");

        let finished = harness.watch_alone(&printing(harness, "status.txt"), config::AWAKE);

        let records = finished.records();

        assert_eq!(
            record::kinds_and_ids(&records),
            [("command.changed", "changed:1")]
        );
        assert_eq!(records[0].source, KEY);
        assert!(records[0].wake);
        assert_eq!(records[0].event["output"], "approved");
        assert!(records[0].event["time"].is_string());
        assert_eq!(harness.source_state(KEY)["changes"], 1);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn command_text_start_after_of_nothing_reports_the_first_poll() {
    Harness::test(|harness| {
        harness.write("status.txt", "pending\n");
        let mut source = printing(harness, "status.txt");
        source["start_after"] = serde_json::json!("");

        let finished = harness.watch_alone(&source, config::AWAKE);

        let records = finished.records();

        assert_eq!(
            record::kinds_and_ids(&records),
            [("command.changed", "changed:1")]
        );
        assert_eq!(records[0].event["output"], "pending");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn command_text_start_after_of_the_output_known_reports_nothing() {
    Harness::test(|harness| {
        harness.write("status.txt", "pending\n");
        let mut source = printing(harness, "status.txt");
        source["start_after"] = serde_json::json!("pending");

        let finished = harness.watch_alone(&source, config::ASLEEP);

        assert_eq!(finished.records(), []);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn command_runs_with_its_env_merged_over_botwatchs() {
    Harness::test(|harness| {
        let mut source = config::command(
            "status",
            &["sh", "-c", "echo \"$GREETING\"; test -n \"$PATH\""],
        );
        source["env"] = serde_json::json!({"GREETING": "hello"});
        source["start_after"] = serde_json::json!("");

        let finished = harness.watch_alone(&source, config::AWAKE);

        let records = finished.records();

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].event["output"], "hello");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn command_json_makes_its_first_poll_a_silent_baseline_of_ids() {
    Harness::test(|harness| {
        harness.write(
            "runs.jsonl",
            &transcript::lines(&[
                serde_json::json!({"id": "a", "v": 1}),
                serde_json::json!({"id": 7, "v": 2}),
            ]),
        );
        let mut source = printing(harness, "runs.jsonl");
        source["format"] = serde_json::json!("json");

        let finished = harness.watch_alone(&source, config::ASLEEP);

        assert_eq!(finished.records(), []);
        assert_eq!(
            harness.source_state(KEY)["ids"],
            serde_json::json!(["7", "a"])
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn command_json_reports_each_record_whose_id_is_new() {
    Harness::test(|harness| {
        let first = [
            serde_json::json!({"id": "a", "v": 1}),
            serde_json::json!({"id": 7, "v": 2}),
        ];
        harness.write("runs.jsonl", &transcript::lines(&first));
        let mut source = printing(harness, "runs.jsonl");
        source["format"] = serde_json::json!("json");
        source["start_after"] = serde_json::json!([]);

        let reported = harness.watch_alone(&source, config::AWAKE).records();

        assert_eq!(
            record::kinds_and_ids(&reported),
            [("command.record", "1:a"), ("command.record", "1:7")],
        );
        assert_eq!(reported[0].event["record"], first[0]);
        assert_eq!(reported[1].event["record"], first[1]);

        let acknowledged = reported[1].seq().to_string();
        let second = [
            serde_json::json!({"id": 7, "v": 2}),
            serde_json::json!({"id": "b", "v": 3}),
        ];
        harness.write("runs.jsonl", &transcript::lines(&second));
        let finished = harness.watch(&["--ack", &acknowledged]);

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(record::kinds_and_ids(&records), [("command.record", "2:b")]);
        assert_eq!(records[0].event["record"], second[1]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn command_json_reads_ids_at_id_field_and_cuts_records_to_include_and_fields() {
    Harness::test(|harness| {
        let runs = [
            serde_json::json!({"run": {"id": 42, "attempt": 1}, "status": "failed"}),
            serde_json::json!({"run": {"id": 43, "attempt": 1}, "status": "passed"}),
            serde_json::json!({"status": "failed"}),
        ];
        harness.write("runs.jsonl", &transcript::lines(&runs));
        let mut source = printing(harness, "runs.jsonl");
        source["format"] = serde_json::json!("json");
        source["start_after"] = serde_json::json!([]);
        source["id_field"] = serde_json::json!("run.id");
        source["include"] = serde_json::json!([{"status": "failed"}]);
        source["fields"] = serde_json::json!(["run.id"]);

        let finished = harness.watch_alone(&source, config::AWAKE);

        let records = finished.records();

        assert_eq!(
            record::kinds_and_ids(&records),
            [("command.record", "1:42")]
        );
        assert_eq!(
            records[0].event["record"],
            serde_json::json!({"run": {"id": 42}})
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn command_json_reports_all_but_the_records_its_unless_matches() {
    Harness::test(|harness| {
        let runs = [
            serde_json::json!({"id": 42, "status": "passed"}),
            serde_json::json!({"id": 43, "status": "failed"}),
            serde_json::json!({"id": 44}),
        ];
        harness.write("runs.jsonl", &transcript::lines(&runs));
        let mut source = printing(harness, "runs.jsonl");
        source["format"] = serde_json::json!("json");
        source["start_after"] = serde_json::json!([]);
        source["include"] = serde_json::json!([{"unless": {"status": "passed"}}]);

        let finished = harness.watch_alone(&source, config::AWAKE);

        assert_eq!(
            record::kinds_and_ids(&finished.records()),
            [("command.record", "1:43"), ("command.record", "1:44")]
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn command_reports_its_third_failed_run_in_a_row_once_as_source_down() {
    Harness::test(|harness| {
        let source = config::command(
            "status",
            &["sh", "-c", "echo 'service unavailable' >&2; exit 3"],
        );

        let finished = harness.watch_alone(&source, "5s");

        let records = finished.records();

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind(), "botwatch.source_down");
        assert_eq!(records[0].source, KEY);
        assert!(!records[0].wake);
        assert!(!records[0].replay);
        assert!(records[0].seq.is_some());
        assert!(records[0].event["error"].is_string());
        assert!(harness.buffer().is_empty());
    });
}

/// An earlier run saved that the command had been down for half an hour already.
#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn command_down_for_half_an_hour_over_several_runs_wakes_the_caller() {
    Harness::test(|harness| {
        let source = config::command("status", &["false"]);
        harness.watch_alone(&source, config::ASLEEP);
        let mut state = harness.state();
        assert!(state["failures"][KEY]["down_for"].is_string());
        state["failures"][KEY]["down_for"] = serde_json::json!("30m");
        harness.replace_state(&state);

        let woken = harness.watch_alone(&source, config::AWAKE);
        harness.configure(&config::watching(&[source], config::ASLEEP));
        let told = harness.watch(&["--ack", &woken.records()[0].seq().to_string()]);

        assert_eq!(
            record::kinds_and_sources(&woken.records()),
            [("botwatch.source_down", KEY)]
        );
        assert!(woken.records()[0].wake);
        assert!(told.records().iter().all(|record| !record.wake));
        assert!(told.elapsed >= config::ASLEEP_FOR);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn command_fails_its_source_when_its_program_is_missing() {
    Harness::test(|harness| {
        let missing = harness.path("no-such-program");
        let source = config::command("status", &[missing.to_str().expect("the path is UTF-8")]);

        let finished = harness.watch_alone(&source, config::AWAKE);

        let records = finished.records();

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind(), "botwatch.source_failed");
        assert_eq!(records[0].source, KEY);
        assert!(records[0].wake);
        assert!(!records[0].replay);

        let error = records[0].event["error"].as_str().expect("an error");
        let expected = format!("cannot start {}: No such file", missing.display());

        assert!(error.starts_with(&expected), "{error}");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn command_that_cannot_enter_its_directory_names_it() {
    Harness::test(|harness| {
        let file = harness.write("status.txt", "pending\n");

        for cwd in [harness.path("deleted"), file] {
            let mut source = printing(harness, "status.txt");
            source["cwd"] = serde_json::json!(cwd);

            let finished = harness.watch_alone(&source, config::AWAKE);

            let records = finished.records();
            let error = records[0].event["error"].as_str().expect("an error");

            assert_eq!(records[0].kind(), "botwatch.source_failed");
            assert!(error.contains(cwd.to_str().expect("UTF-8")), "{error}");
        }
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn command_whose_argv_changes_starts_afresh_keeping_its_count_of_changes() {
    Harness::test(|harness| {
        let path = harness.write("status.txt", "pending\n");
        let path = path.to_str().expect("the path is UTF-8");
        let mut source = printing(harness, "status.txt");
        source["start_after"] = serde_json::json!("");
        let reported = harness.watch_alone(&source, config::AWAKE).records();
        let acknowledged = reported[0].seq().to_string();
        let edited = config::command("status", &["cat", "--", path]);
        let watching = config::watching(std::slice::from_ref(&edited), config::ASLEEP);

        harness.configure(&watching);
        harness.write("status.txt", "approved\n");

        let afresh = harness.watch(&["--ack", &acknowledged]);

        afresh.assert_code(0);
        assert_eq!(afresh.records(), []);

        harness.write("status.txt", "merged\n");
        let finished = harness.watch_alone(&edited, config::AWAKE);

        let records = finished.records();

        assert_eq!(
            record::kinds_and_ids(&records),
            [("command.changed", "changed:2")]
        );
        assert_eq!(records[0].event["output"], "merged");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn command_counts_a_poll_past_its_timeout_as_a_failed_run() {
    Harness::test(|harness| {
        let mut source = config::command("status", &["sleep", "30"]);
        source["timeout"] = serde_json::json!("200ms");

        let finished = harness.watch_alone(&source, "5s");

        let records = finished.records();

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind(), "botwatch.source_down");
        assert_eq!(records[0].source, KEY);
    });
}
