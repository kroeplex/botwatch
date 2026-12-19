//! YAML 1.1-only scalars, such as `no` and `0777`, which 0.x reads through YAML 1.1: written
//! unquoted, they read as YAML 1.1 reads them, and quoted, as strings.

use std::path::Path;

use botwatch_conformance::config;
use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::record;
use botwatch_conformance::transcript;

/// The lines of a file source on `log`, read from its start, with the include `rules`, each
/// a YAML flow mapping written as given.
fn file_including(log: &Path, rules: &[&str]) -> Vec<String> {
    let header = [
        "type: file".to_owned(),
        format!("path: {}", config::quoted(log)),
        "start_after: 0".to_owned(),
        format!("poll_interval: {}", config::POLL),
        "include:".to_owned(),
    ];
    let rules = rules.iter().map(|rule| format!("  - {rule}"));

    header.into_iter().chain(rules).collect()
}

/// The `record` of each record a run reports from a file source.
fn reported(harness: &Harness) -> Vec<serde_json::Value> {
    let finished = harness.watch(&[]);

    finished.assert_code(0);

    finished
        .records()
        .into_iter()
        .map(|record| record.event["record"].clone())
        .collect()
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn config_reads_a_quoted_yaml_1_1_only_scalar_as_a_string() {
    Harness::test(|harness| {
        let matching = [
            serde_json::json!({"answer": "yes"}),
            serde_json::json!({"answer": "no"}),
            serde_json::json!({"answer": "on"}),
            serde_json::json!({"answer": "off"}),
            serde_json::json!({"mode": "0755"}),
            serde_json::json!({"duration": "1:30"}),
        ];
        let others = [
            serde_json::json!({"answer": true}),
            serde_json::json!({"answer": false}),
            serde_json::json!({"mode": 493}),
            serde_json::json!({"duration": 90}),
        ];
        let lines = transcript::lines(&[&others[..], &matching[..]].concat());
        let log = harness.write("log.jsonl", &lines);
        let rules = [
            "{answer: 'yes'}",
            "{answer: 'no'}",
            "{answer: 'on'}",
            "{answer: 'off'}",
            "{mode: '0755'}",
            "{duration: '1:30'}",
        ];
        let source = file_including(&log, &rules);

        harness.write(CONFIG, &config::as_yaml(config::AWAKE, &source));

        let reported = reported(harness);

        assert_eq!(reported, matching);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn config_reads_an_unquoted_include_pattern_as_yaml_1_1_does() {
    Harness::test(|harness| {
        let matching = [
            serde_json::json!({"answer": false}),
            serde_json::json!({"answer": true}),
            serde_json::json!({"answer": "false"}),
            serde_json::json!({"mode": 511}),
            serde_json::json!({"mode": "511"}),
            serde_json::json!({"duration": 90}),
            serde_json::json!({"duration": "90"}),
            serde_json::json!({"mode": "0o17"}),
        ];
        let others = [
            serde_json::json!({"answer": "no"}),
            serde_json::json!({"answer": "yes"}),
            serde_json::json!({"answer": "on"}),
            serde_json::json!({"answer": "off"}),
            serde_json::json!({"mode": "0777"}),
            serde_json::json!({"mode": 777}),
            serde_json::json!({"duration": "1:30"}),
            serde_json::json!({"mode": 15}),
        ];
        let lines = transcript::lines(&[&others[..], &matching[..]].concat());
        let log = harness.write("log.jsonl", &lines);
        let rules = [
            "{answer: no}",
            "{answer: yes}",
            "{answer: on}",
            "{answer: off}",
            "{mode: 0777}",
            "{duration: 1:30}",
            "{mode: 0o17}",
        ];
        let source = file_including(&log, &rules);

        harness.write(CONFIG, &config::as_yaml(config::AWAKE, &source));

        let reported = reported(harness);

        assert_eq!(reported, matching);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn config_reads_an_unquoted_typed_setting_as_yaml_1_1_does() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turns(1..=2));
        let mut source = file_including(&log, &["{turn: '[0-9]+'}"]);

        source.push("max_line: 1_048_576".to_owned());
        harness.write(CONFIG, &config::as_yaml(config::AWAKE, &source));

        let reported = reported(harness);

        assert_eq!(
            reported,
            [
                serde_json::json!({"turn": 1}),
                serde_json::json!({"turn": 2})
            ],
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn config_reads_unquoted_start_after_ids_as_yaml_1_1_does() {
    Harness::test(|harness| {
        let records = [
            serde_json::json!({"id": "1e3"}),
            serde_json::json!({"id": 1000}),
            serde_json::json!({"id": "1000"}),
            serde_json::json!({"id": "1_000"}),
            serde_json::json!({"id": 1001}),
        ];
        let ids = harness.write("ids.jsonl", &transcript::lines(&records));
        let source = [
            "type: command".to_owned(),
            "name: ids".to_owned(),
            "format: json".to_owned(),
            format!("poll_interval: {}", config::POLL),
            "start_after: [1e3, 1_000]".to_owned(),
            format!("argv: [cat, {}]", config::quoted(&ids)),
        ];
        harness.write(CONFIG, &config::as_yaml(config::AWAKE, &source));

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(
            record::kinds_and_ids(&records),
            [("command.record", "1:1_000"), ("command.record", "1:1001")],
        );

        let acknowledged = records[1].seq().to_string();

        harness.write(CONFIG, &config::as_yaml(config::ASLEEP, &source));
        let again = harness.watch(&["--ack", &acknowledged]);

        again.assert_code(0);
        assert_eq!(again.records(), []);
    });
}
