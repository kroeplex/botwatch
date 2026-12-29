//! The file source: the records appended to a JSON-lines file, cut by `include` and
//! `fields`, and the rewinds it reports.

use std::time::Duration;

use botwatch_conformance::config;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::process;
use botwatch_conformance::record;
use botwatch_conformance::record::Record;
use botwatch_conformance::transcript;

/// The delay of a file source that holds what it finds.
const DELAY: &str = "3s";

/// How long [`DELAY`] is.
const DELAY_FOR: Duration = Duration::from_secs(3);

/// Configures `source` alone, run on a log, waiting up to [`config::AWAKE`] for it, and runs
/// it to its end, returning its records.
fn report(harness: &Harness, source: serde_json::Value) -> Vec<Record> {
    harness.watch_alone(&source, config::AWAKE).records()
}

/// Each record's `record`.
fn reported(records: &[Record]) -> Vec<serde_json::Value> {
    records
        .iter()
        .map(|record| record.event["record"].clone())
        .collect()
}

/// Reports a log of two turns, read from its start, returning the `seq` that acknowledges
/// both, so that a next run given it reports only what has changed since.
fn report_and_acknowledge_two(harness: &Harness) -> String {
    let log = harness.write("log.jsonl", &transcript::turns(1..=2));
    let records = report(harness, config::file_from_start(&log));

    records[1].seq().to_string()
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn file_starts_at_the_end_of_an_existing_file() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turn(1));
        let key = harness.file_key("log.jsonl");

        harness.configure(&config::watching(&[config::file(&log)], config::AWAKE));
        let running = harness.start_watch(&[]);

        process::wait_for("the source to start", || harness.has_state_for(&key));

        harness.append("log.jsonl", &transcript::turn(2));

        let finished = running.wait();

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(
            record::kinds_and_ids(&records),
            [("file.record_appended", "0:12")]
        );
        assert_eq!(records[0].event["offset"], transcript::SECOND);
        assert_eq!(reported(&records), [serde_json::json!({"turn": 2})]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn file_starts_at_the_beginning_of_a_file_that_appears() {
    Harness::test(|harness| {
        let log = harness.path("log.jsonl");
        let key = harness.file_key("log.jsonl");

        harness.configure(&config::watching(&[config::file(&log)], config::AWAKE));
        let running = harness.start_watch(&[]);

        process::wait_for("the source to start", || harness.has_state_for(&key));

        harness.write("log.jsonl", &transcript::turn(1));

        let finished = running.wait();

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(records[0].event["offset"], 0);
        assert_eq!(reported(&records), [serde_json::json!({"turn": 1})]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn file_reads_a_line_only_once_it_ends() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &(transcript::turn(1) + r#"{"turn": 2"#));

        let first = report(harness, config::file_from_start(&log));

        assert_eq!(reported(&first), [serde_json::json!({"turn": 1})]);

        let acknowledged = first[0].seq().to_string();

        harness.append("log.jsonl", "}\n");
        let finished = harness.watch(&["--ack", &acknowledged]);

        finished.assert_code(0);
        let second = finished.records();

        assert_eq!(reported(&second), [serde_json::json!({"turn": 2})]);
        assert_eq!(second[0].event["offset"], transcript::SECOND);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn file_moves_a_start_after_inside_a_line_to_the_next_line() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turns(1..=2));
        let mut source = config::file_from_start(&log);
        source["start_after"] = serde_json::json!(5);

        let records = report(harness, source);

        assert_eq!(reported(&records), [serde_json::json!({"turn": 2})]);
        assert_eq!(records[0].event["offset"], transcript::SECOND);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn file_skips_a_line_that_is_not_a_json_object() {
    Harness::test(|harness| {
        let lines = ["[1, 2]", "not json", r#""text""#, r#"{"turn": 3}"#];
        let log = harness.write("log.jsonl", &(lines.join("\n") + "\n"));

        let records = report(harness, config::file_from_start(&log));

        assert_eq!(reported(&records), [serde_json::json!({"turn": 3})]);
        assert_eq!(records[0].event["offset"], 23);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn file_include_reports_a_record_matching_any_rule_in_full() {
    Harness::test(|harness| {
        let lines = [
            serde_json::json!({"type": "assistant", "message": {"stop_reason": "end_turn"}}),
            serde_json::json!({"type": "assistant", "message": {"stop_reason": "tool_use"}}),
            serde_json::json!({"type": "user"}),
            serde_json::json!({"type": "use"}),
            serde_json::json!({"type": "assistant"}),
        ];
        let text = transcript::lines(&lines);
        let log = harness.write("log.jsonl", &text);
        let mut source = config::file_from_start(&log);
        source["include"] = serde_json::json!([
            {"type": "assistant", "message.stop_reason": "end_turn"},
            {"type": "use"},
        ]);

        let records = report(harness, source);

        assert_eq!(reported(&records), [lines[0].clone(), lines[3].clone()]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn file_include_matches_a_non_string_value_as_its_json_text() {
    Harness::test(|harness| {
        let lines = [
            serde_json::json!({"isSidechain": false, "turn": 1}),
            serde_json::json!({"isSidechain": "false", "turn": 2}),
            serde_json::json!({"isSidechain": true, "turn": 3}),
            serde_json::json!({"isSidechain": {"value": false}, "turn": 4}),
        ];
        let text = transcript::lines(&lines);
        let log = harness.write("log.jsonl", &text);
        let mut source = config::file_from_start(&log);
        source["include"] = serde_json::json!([{"isSidechain": false}]);

        let records = report(harness, source);

        assert_eq!(reported(&records), [lines[0].clone(), lines[1].clone()]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn file_include_refuses_a_lookaround_or_a_backreference_saying_so() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turns(1..=2));

        for (pattern, feature) in [
            ("(?!progress).*", "lookarounds"),
            (r"(\w+)-\1", "backreferences"),
        ] {
            let mut source = config::file_from_start(&log);
            source["include"] = serde_json::json!([{"type": pattern}]);
            harness.configure(&config::watching(&[source], config::AWAKE));

            let finished = harness.watch(&[]);

            finished.assert_code(2);
            assert_eq!(finished.records(), []);
            assert!(
                finished
                    .stderr
                    .contains(&format!("{feature} aren't supported")),
                "{}",
                finished.stderr
            );
        }
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn file_include_reports_all_but_the_records_its_unless_matches() {
    Harness::test(|harness| {
        let lines = [
            serde_json::json!({"type": "heartbeat", "turn": 1}),
            serde_json::json!({"type": "error", "turn": 2}),
            serde_json::json!({"type": "progress", "turn": 3}),
            serde_json::json!({"turn": 4}),
        ];
        let log = harness.write("log.jsonl", &transcript::lines(&lines));
        let mut source = config::file_from_start(&log);
        source["include"] =
            serde_json::json!([{"unless": [{"type": "heartbeat"}, {"type": "progress"}]}]);

        let records = report(harness, source);

        assert_eq!(reported(&records), [lines[1].clone(), lines[3].clone()]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn file_include_refuses_a_pattern_as_an_unless_saying_what_it_takes() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turns(1..=2));
        let mut source = config::file_from_start(&log);
        source["include"] = serde_json::json!([{"type": "build", "unless": "failed"}]);
        harness.configure(&config::watching(&[source], config::AWAKE));

        let finished = harness.watch(&[]);

        finished.assert_code(2);
        assert_eq!(finished.records(), []);
        assert!(
            finished.stderr.contains(
                r#"in the `unless` of {"type":"build","unless":"failed"}: it takes a mapping of fields"#
            ),
            "{}",
            finished.stderr
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn file_fields_keep_just_the_paths_given_nested_as_they_were() {
    Harness::test(|harness| {
        let line = serde_json::json!({
            "uuid": "9b2f4c1e-7d3a-4e8b-a1c6-2f5d8e0b3a7c",
            "message": {"role": "assistant", "content": "Done."},
            "list": [{"inner": 1}],
            "timestamp": "2026-12-19T12:00:00Z",
        });
        let log = harness.write("log.jsonl", &format!("{line}\n"));
        let mut source = config::file_from_start(&log);
        source["fields"] = serde_json::json!(["uuid", "message.role", "missing", "list.inner"]);

        let records = report(harness, source);

        assert_eq!(
            reported(&records),
            [serde_json::json!({
                "uuid": "9b2f4c1e-7d3a-4e8b-a1c6-2f5d8e0b3a7c",
                "message": {"role": "assistant"},
            })],
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn file_reports_a_truncation_before_the_next_record() {
    Harness::test(|harness| {
        let acknowledged = report_and_acknowledge_two(harness);

        harness.write("log.jsonl", &transcript::turn(9));

        let finished = harness.watch(&["--ack", &acknowledged]);

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(
            record::kinds_and_ids(&records),
            [
                ("file.rewound", "rewound:1"),
                ("file.record_appended", "1:0"),
            ],
        );
        assert_eq!(records[0].event["reason"], "truncated");
        assert_eq!(records[1].event["record"], serde_json::json!({"turn": 9}));
        assert!(records.iter().all(|record| record.wake));
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn file_reports_a_replacement_before_the_next_record() {
    Harness::test(|harness| {
        let acknowledged = report_and_acknowledge_two(harness);
        let replacement = harness.write("replacement.jsonl", &transcript::turns(1..=3));

        std::fs::rename(replacement, harness.path("log.jsonl")).expect("replacing the log");

        let finished = harness.watch(&["--ack", &acknowledged]);

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(records[0].kind(), "file.rewound");
        assert_eq!(records[0].event["reason"], "replaced");
        assert_eq!(
            reported(&records[1..]),
            [
                serde_json::json!({"turn": 1}),
                serde_json::json!({"turn": 2}),
                serde_json::json!({"turn": 3})
            ],
        );
        assert_eq!(records[1].id(), "1:0");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn file_fails_on_a_directory_anew_in_each_run() {
    Harness::test(|harness| {
        let directory = harness.path("directory");

        std::fs::create_dir(&directory).expect("creating a directory");
        let source = config::file_from_start(&directory);

        harness.configure(&config::watching(&[source], config::ASLEEP));

        let first = harness.watch(&[]);
        let buffer = harness.buffer();
        let second = harness.watch(&[]).records();

        first.assert_code(0);
        let records = first.records();

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind(), "botwatch.source_failed");
        assert_eq!(records[0].source, harness.file_key("directory"));
        assert!(records[0].wake);
        assert!(!records[0].replay);
        assert!(records[0].seq.is_some());
        assert!(records[0].event["error"].is_string());

        assert!(buffer.is_empty());
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].kind(), "botwatch.source_failed");
        assert!(second[0].seq() > records[0].seq());
        assert_ne!(second[0].id(), records[0].id());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn file_delay_holds_what_it_finds_to_report_it_with_what_follows() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turn(1));
        let key = harness.file_key("log.jsonl");
        let mut source = config::file_from_start(&log);
        source["delay"] = serde_json::json!(DELAY);
        harness.configure(&config::watching(&[source], config::AWAKE));
        let running = harness.start_watch(&[]);

        process::wait_for("the source to hold its record", || {
            harness.source_state(&key)["held_since"].is_string()
        });

        harness.append("log.jsonl", &transcript::turn(2));

        let finished = running.wait();

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(
            reported(&records),
            [
                serde_json::json!({"turn": 1}),
                serde_json::json!({"turn": 2})
            ]
        );
        assert!(records.iter().all(|record| record.wake));
        assert!(finished.elapsed >= DELAY_FOR);
        assert!(harness.source_state(&key)["held_since"].is_null());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn file_follows_a_symlinked_path_keeping_it_in_its_key() {
    Harness::test(|harness| {
        let target = harness.write("target.jsonl", &transcript::turns(1..=2));
        let link = harness.path("link.jsonl");

        std::os::unix::fs::symlink(&target, &link).expect("linking the log");

        let records = report(harness, config::file_from_start(&link));

        assert_eq!(
            reported(&records),
            [
                serde_json::json!({"turn": 1}),
                serde_json::json!({"turn": 2})
            ],
        );
        assert!(
            records
                .iter()
                .all(|record| record.source == harness.file_key("link.jsonl"))
        );
    });
}
