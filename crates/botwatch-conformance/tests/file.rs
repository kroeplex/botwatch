//! The file source: the records appended to a JSON-lines file, cut by `include` and
//! `fields`, and the rewinds it reports.

use std::time::Duration;

use botwatch_conformance::config;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::process;
use botwatch_conformance::record::Record;
use serde_json::Value;
use serde_json::json;

const TWO_RECORDS: &str = "{\"turn\": 1}\n{\"turn\": 2}\n";

/// Where the second of [`TWO_RECORDS`] starts.
const SECOND: u64 = 12;

/// Configures `source` alone, run on a log, waiting up to [`config::AWAKE`] for it, and runs
/// it to its end, returning its records.
fn report(harness: &Harness, source: Value) -> Vec<Record> {
    harness.configure(&config::watching(&[source], config::AWAKE));

    let finished = harness.watch(&[]);

    finished.assert_code(0);
    finished.records()
}

/// Each record's `record`.
fn reported(records: &[Record]) -> Vec<Value> {
    records
        .iter()
        .map(|record| record.event["record"].clone())
        .collect()
}

/// Each record's event type and id.
fn kinds_and_ids(records: &[Record]) -> Vec<(String, String)> {
    records
        .iter()
        .map(|record| (record.kind().to_owned(), record.id().to_owned()))
        .collect()
}

/// Runs a log of [`TWO_RECORDS`] from its start, acknowledging both, so that a next run
/// reports only what has changed.
fn report_and_acknowledge_two(harness: &Harness) -> String {
    let log = harness.write("log.jsonl", TWO_RECORDS);
    let records = report(harness, config::file_from_start(&log));

    records[1].seq().to_string()
}

#[test]
fn file_starts_at_the_end_of_an_existing_file() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", "{\"turn\": 1}\n");
        let key = harness.file_key("log.jsonl");
        harness.configure(&config::watching(&[config::file(&log)], config::AWAKE));
        let running = harness.start_watch(&[]);
        process::eventually("the source to start", || harness.has_state_for(&key));

        harness.append("log.jsonl", "{\"turn\": 2}\n");

        let finished = running.wait();
        finished.assert_code(0);
        let records = finished.records();
        assert_eq!(
            kinds_and_ids(&records),
            [("file.record_appended".to_owned(), "0:12".to_owned())]
        );
        assert_eq!(records[0].event["offset"], SECOND);
        assert_eq!(reported(&records), [json!({"turn": 2})]);
    });
}

#[test]
fn file_starts_at_the_beginning_of_a_file_that_appears() {
    Harness::test(|harness| {
        let log = harness.path("log.jsonl");
        let key = harness.file_key("log.jsonl");
        harness.configure(&config::watching(&[config::file(&log)], config::AWAKE));
        let running = harness.start_watch(&[]);
        process::eventually("the source to start", || harness.has_state_for(&key));

        harness.write("log.jsonl", "{\"turn\": 1}\n");

        let finished = running.wait();
        finished.assert_code(0);
        let records = finished.records();
        assert_eq!(records[0].event["offset"], 0);
        assert_eq!(reported(&records), [json!({"turn": 1})]);
    });
}

#[test]
fn file_reads_a_line_only_once_it_ends() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", "{\"turn\": 1}\n{\"turn\": 2");
        let first = report(harness, config::file_from_start(&log));
        let acknowledged = first[0].seq().to_string();
        harness.append("log.jsonl", "}\n");

        let finished = harness.watch(&["--ack", &acknowledged]);

        finished.assert_code(0);
        let second = finished.records();
        assert_eq!(reported(&first), [json!({"turn": 1})]);
        assert_eq!(reported(&second), [json!({"turn": 2})]);
        assert_eq!(second[0].event["offset"], SECOND);
    });
}

#[test]
fn file_moves_a_start_after_inside_a_line_to_the_next_line() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", TWO_RECORDS);
        let mut source = config::file_from_start(&log);
        source["start_after"] = json!(5);

        let records = report(harness, source);

        assert_eq!(reported(&records), [json!({"turn": 2})]);
        assert_eq!(records[0].event["offset"], SECOND);
    });
}

#[test]
fn file_skips_a_line_that_is_not_a_json_object() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", "[1, 2]\nnot json\n\"text\"\n{\"turn\": 3}\n");

        let records = report(harness, config::file_from_start(&log));

        assert_eq!(reported(&records), [json!({"turn": 3})]);
        assert_eq!(records[0].event["offset"], 23);
    });
}

#[test]
fn file_include_reports_a_record_matching_any_rule_in_full() {
    Harness::test(|harness| {
        let lines = [
            json!({"type": "assistant", "message": {"stop_reason": "end_turn"}}),
            json!({"type": "assistant", "message": {"stop_reason": "tool_use"}}),
            json!({"type": "user"}),
            json!({"type": "use"}),
            json!({"type": "assistant"}),
        ];
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let log = harness.write("log.jsonl", &text);
        let mut source = config::file_from_start(&log);
        source["include"] = json!([
            {"type": "assistant", "message.stop_reason": "end_turn"},
            {"type": "use"},
        ]);

        let records = report(harness, source);

        assert_eq!(reported(&records), [lines[0].clone(), lines[3].clone()]);
    });
}

#[test]
fn file_include_matches_a_non_string_value_as_its_json_text() {
    Harness::test(|harness| {
        let lines = [
            json!({"isSidechain": false, "turn": 1}),
            json!({"isSidechain": "false", "turn": 2}),
            json!({"isSidechain": true, "turn": 3}),
            json!({"isSidechain": {"value": false}, "turn": 4}),
        ];
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let log = harness.write("log.jsonl", &text);
        let mut source = config::file_from_start(&log);
        source["include"] = json!([{"isSidechain": false}]);

        let records = report(harness, source);

        assert_eq!(reported(&records), [lines[0].clone(), lines[1].clone()]);
    });
}

#[test]
fn file_fields_keep_just_the_paths_given_nested_as_they_were() {
    Harness::test(|harness| {
        let line = json!({
            "uuid": "9b2f4c1e-7d3a-4e8b-a1c6-2f5d8e0b3a7c",
            "message": {"role": "assistant", "content": "Done."},
            "list": [{"inner": 1}],
            "timestamp": "2026-12-19T12:00:00Z",
        });
        let log = harness.write("log.jsonl", &format!("{line}\n"));
        let mut source = config::file_from_start(&log);
        source["fields"] = json!(["uuid", "message.role", "missing", "list.inner"]);

        let records = report(harness, source);

        assert_eq!(
            reported(&records),
            [json!({
                "uuid": "9b2f4c1e-7d3a-4e8b-a1c6-2f5d8e0b3a7c",
                "message": {"role": "assistant"},
            })],
        );
    });
}

#[test]
fn file_reports_a_truncation_before_the_next_record() {
    Harness::test(|harness| {
        let acknowledged = report_and_acknowledge_two(harness);
        harness.write("log.jsonl", "{\"turn\": 9}\n");

        let finished = harness.watch(&["--ack", &acknowledged]);

        finished.assert_code(0);
        let records = finished.records();
        assert_eq!(
            kinds_and_ids(&records),
            [
                ("file.rewound".to_owned(), "rewound:1".to_owned()),
                ("file.record_appended".to_owned(), "1:0".to_owned()),
            ],
        );
        assert_eq!(records[0].event["reason"], "truncated");
        assert_eq!(records[1].event["record"], json!({"turn": 9}));
        assert!(records.iter().all(|record| record.wake));
    });
}

#[test]
fn file_reports_a_replacement_before_the_next_record() {
    Harness::test(|harness| {
        let acknowledged = report_and_acknowledge_two(harness);
        let replacement = harness.write(
            "replacement.jsonl",
            "{\"turn\": 1}\n{\"turn\": 2}\n{\"turn\": 3}\n",
        );
        std::fs::rename(replacement, harness.path("log.jsonl")).expect("replacing the log");

        let finished = harness.watch(&["--ack", &acknowledged]);

        finished.assert_code(0);
        let records = finished.records();
        assert_eq!(records[0].kind(), "file.rewound");
        assert_eq!(records[0].event["reason"], "replaced");
        assert_eq!(
            reported(&records[1..]),
            [json!({"turn": 1}), json!({"turn": 2}), json!({"turn": 3})],
        );
        assert_eq!(records[1].id(), "1:0");
    });
}

#[test]
fn file_fails_on_a_directory_reporting_it_once() {
    Harness::test(|harness| {
        let directory = harness.path("directory");
        std::fs::create_dir(&directory).expect("creating a directory");
        let source = config::file_from_start(&directory);
        harness.configure(&config::watching(&[source], config::ASLEEP));

        let first = harness.watch(&[]);
        let second = harness.watch(&[]);

        first.assert_code(0);
        let records = first.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind(), "botwatch.source_failed");
        assert_eq!(records[0].source, harness.file_key("directory"));
        assert!(!records[0].wake);
        assert!(!records[0].replay);
        assert!(records[0].seq.is_some());
        assert!(records[0].event["error"].is_string());
        let replayed: Vec<_> = second
            .records()
            .into_iter()
            .filter(|record| record.replay)
            .collect();
        assert_eq!(replayed, []);
    });
}

#[test]
fn file_delay_holds_what_it_finds_to_report_it_with_what_follows() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", "{\"turn\": 1}\n");
        let key = harness.file_key("log.jsonl");
        let mut source = config::file_from_start(&log);
        source["delay"] = json!("3s");
        harness.configure(&config::watching(&[source], config::AWAKE));
        let running = harness.start_watch(&[]);
        process::eventually("the source to hold its record", || {
            harness.source_state(&key)["held_since"].is_string()
        });

        harness.append("log.jsonl", "{\"turn\": 2}\n");

        let finished = running.wait();
        finished.assert_code(0);
        let records = finished.records();
        assert_eq!(reported(&records), [json!({"turn": 1}), json!({"turn": 2})]);
        assert!(records.iter().all(|record| record.wake));
        assert!(finished.elapsed >= Duration::from_secs(3));
        assert!(harness.source_state(&key)["held_since"].is_null());
    });
}
