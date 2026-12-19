//! The command source in poll mode: a `text` output's changes, a `json` output's new records
//! by id, and the failures it reports.

use botwatch_conformance::config;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::process::Finished;
use botwatch_conformance::record::Record;
use serde_json::Value;
use serde_json::json;

/// The key of the command source each test watches.
const KEY: &str = "command:status";

/// Configures `source` alone, waiting up to `quiet_timeout` for it, and runs it to its end,
/// expecting it to end normally.
fn run_alone(harness: &Harness, source: Value, quiet_timeout: &str) -> Finished {
    harness.configure(&config::watching(&[source], quiet_timeout));

    let finished = harness.watch(&[]);

    finished.assert_code(0);
    finished
}

/// A source named `status` printing the file `name` in the scratch directory.
fn printing(harness: &Harness, name: &str) -> Value {
    let path = harness.path(name);

    config::command(
        "status",
        &["cat", path.to_str().expect("the path is UTF-8")],
    )
}

/// Each record's event type and id.
fn kinds_and_ids(records: &[Record]) -> Vec<(String, String)> {
    records
        .iter()
        .map(|record| (record.kind().to_owned(), record.id().to_owned()))
        .collect()
}

/// The source's saved state.
fn saved(harness: &Harness) -> Value {
    harness.state()["sources"][KEY].clone()
}

/// The JSON lines of `records`.
fn lines(records: &[Value]) -> String {
    records.iter().map(|record| format!("{record}\n")).collect()
}

#[test]
fn command_text_makes_its_first_poll_a_silent_baseline() {
    Harness::test(|harness| {
        harness.write("status.txt", "pending\n");

        let finished = run_alone(harness, printing(harness, "status.txt"), config::ASLEEP);

        assert_eq!(finished.records(), []);
        assert_eq!(saved(harness)["type"], "command");
        assert_eq!(saved(harness)["changes"], 0);
        assert!(saved(harness)["output"].is_string());
    });
}

#[test]
fn command_text_reports_a_changed_output_with_trailing_newlines_removed() {
    Harness::test(|harness| {
        harness.write("status.txt", "pending\n");
        run_alone(harness, printing(harness, "status.txt"), config::ASLEEP);
        harness.write("status.txt", "approved\n\n");

        let finished = run_alone(harness, printing(harness, "status.txt"), config::AWAKE);

        let records = finished.records();
        assert_eq!(
            kinds_and_ids(&records),
            [("command.changed".to_owned(), "changed:1".to_owned())]
        );
        assert_eq!(records[0].source, KEY);
        assert!(records[0].wake);
        assert_eq!(records[0].event["output"], "approved");
        assert!(records[0].event["time"].is_string());
        assert_eq!(saved(harness)["changes"], 1);
    });
}

#[test]
fn command_text_start_after_of_nothing_reports_the_first_poll() {
    Harness::test(|harness| {
        harness.write("status.txt", "pending\n");
        let mut source = printing(harness, "status.txt");
        source["start_after"] = json!("");

        let finished = run_alone(harness, source, config::AWAKE);

        let records = finished.records();
        assert_eq!(
            kinds_and_ids(&records),
            [("command.changed".to_owned(), "changed:1".to_owned())]
        );
        assert_eq!(records[0].event["output"], "pending");
    });
}

#[test]
fn command_text_start_after_of_the_output_known_reports_nothing() {
    Harness::test(|harness| {
        harness.write("status.txt", "pending\n");
        let mut source = printing(harness, "status.txt");
        source["start_after"] = json!("pending");

        let finished = run_alone(harness, source, config::ASLEEP);

        assert_eq!(finished.records(), []);
    });
}

#[test]
fn command_runs_with_its_env_merged_over_botwatchs() {
    Harness::test(|harness| {
        let mut source = config::command(
            "status",
            &["sh", "-c", "echo \"$GREETING\"; test -n \"$PATH\""],
        );
        source["env"] = json!({"GREETING": "hello"});
        source["start_after"] = json!("");

        let finished = run_alone(harness, source, config::AWAKE);

        let records = finished.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].event["output"], "hello");
    });
}

#[test]
fn command_json_makes_its_first_poll_a_silent_baseline_of_ids() {
    Harness::test(|harness| {
        harness.write(
            "runs.jsonl",
            &lines(&[json!({"id": "a", "v": 1}), json!({"id": 7, "v": 2})]),
        );
        let mut source = printing(harness, "runs.jsonl");
        source["format"] = json!("json");

        let finished = run_alone(harness, source, config::ASLEEP);

        assert_eq!(finished.records(), []);
        assert_eq!(saved(harness)["ids"], json!(["7", "a"]));
    });
}

#[test]
fn command_json_reports_each_record_whose_id_is_new() {
    Harness::test(|harness| {
        let first = [json!({"id": "a", "v": 1}), json!({"id": 7, "v": 2})];
        harness.write("runs.jsonl", &lines(&first));
        let mut source = printing(harness, "runs.jsonl");
        source["format"] = json!("json");
        source["start_after"] = json!([]);
        let reported = run_alone(harness, source.clone(), config::AWAKE).records();
        let acknowledged = reported[1].seq().to_string();
        let second = [json!({"id": 7, "v": 2}), json!({"id": "b", "v": 3})];
        harness.write("runs.jsonl", &lines(&second));

        let finished = harness.watch(&["--ack", &acknowledged]);

        finished.assert_code(0);
        let records = finished.records();
        assert_eq!(
            kinds_and_ids(&reported),
            [
                ("command.record".to_owned(), "1:a".to_owned()),
                ("command.record".to_owned(), "1:7".to_owned()),
            ],
        );
        assert_eq!(reported[0].event["record"], first[0]);
        assert_eq!(reported[1].event["record"], first[1]);
        assert_eq!(
            kinds_and_ids(&records),
            [("command.record".to_owned(), "2:b".to_owned())]
        );
        assert_eq!(records[0].event["record"], second[1]);
    });
}

#[test]
fn command_json_reads_ids_at_id_field_and_cuts_records_to_include_and_fields() {
    Harness::test(|harness| {
        let runs = [
            json!({"run": {"id": 42, "attempt": 1}, "status": "failed"}),
            json!({"run": {"id": 43, "attempt": 1}, "status": "passed"}),
            json!({"status": "failed"}),
        ];
        harness.write("runs.jsonl", &lines(&runs));
        let mut source = printing(harness, "runs.jsonl");
        source["format"] = json!("json");
        source["start_after"] = json!([]);
        source["id_field"] = json!("run.id");
        source["include"] = json!([{"status": "failed"}]);
        source["fields"] = json!(["run.id"]);

        let finished = run_alone(harness, source, config::AWAKE);

        let records = finished.records();
        assert_eq!(
            kinds_and_ids(&records),
            [("command.record".to_owned(), "1:42".to_owned())]
        );
        assert_eq!(records[0].event["record"], json!({"run": {"id": 42}}));
    });
}

#[test]
fn command_reports_its_third_failed_run_in_a_row_once_as_source_down() {
    Harness::test(|harness| {
        let source = config::command(
            "status",
            &["sh", "-c", "echo 'service unavailable' >&2; exit 3"],
        );

        let finished = run_alone(harness, source, "5s");

        let records = finished.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind(), "botwatch.source_down");
        assert_eq!(records[0].source, KEY);
        assert!(!records[0].wake);
        assert!(!records[0].replay);
        assert!(records[0].seq.is_some());
        assert!(records[0].event["error"].is_string());
        assert_eq!(
            harness.state()["buffer"]
                .as_array()
                .map(Vec::len)
                .unwrap_or_default(),
            0
        );
    });
}

#[test]
fn command_fails_its_source_when_its_program_is_missing() {
    Harness::test(|harness| {
        let missing = harness.path("no-such-program");
        let source = config::command("status", &[missing.to_str().expect("the path is UTF-8")]);
        run_alone(harness, source, config::ASLEEP);

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind(), "botwatch.source_failed");
        assert_eq!(records[0].source, KEY);
        assert!(!records[0].wake);
        assert!(!records[0].replay);
        assert!(records[0].event["error"].is_string());
    });
}

#[test]
fn command_whose_argv_changes_starts_afresh_keeping_its_count_of_changes() {
    Harness::test(|harness| {
        let path = harness.write("status.txt", "pending\n");
        let path = path.to_str().expect("the path is UTF-8");
        let mut source = printing(harness, "status.txt");
        source["start_after"] = json!("");
        let reported = run_alone(harness, source, config::AWAKE).records();
        let acknowledged = reported[0].seq().to_string();
        harness.write("status.txt", "approved\n");
        let edited = config::command("status", &["cat", "--", path]);
        harness.configure(&config::watching(&[edited.clone()], config::ASLEEP));
        let afresh = harness.watch(&["--ack", &acknowledged]);
        harness.write("status.txt", "merged\n");

        let finished = run_alone(harness, edited, config::AWAKE);

        afresh.assert_code(0);
        assert_eq!(afresh.records(), []);
        let records = finished.records();
        assert_eq!(
            kinds_and_ids(&records),
            [("command.changed".to_owned(), "changed:2".to_owned())]
        );
        assert_eq!(records[0].event["output"], "merged");
    });
}
