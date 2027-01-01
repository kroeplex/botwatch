//! A config's plain scalars, read by YAML 1.2's rules: one that only YAML 1.1 reads as
//! another type, such as `no`, `0777`, `1:30` or `1_000`, is a string, quoted or not. A merge
//! key, `<<`, takes an anchored mapping's settings.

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

/// The lines of a `json` command poll named `ids` that prints the records in `ids`, a file,
/// and starts knowing the ids `start_after` gives, as YAML.
fn ids_after(ids: &Path, start_after: &str) -> Vec<String> {
    vec![
        "type: command".to_owned(),
        "name: ids".to_owned(),
        "format: json".to_owned(),
        format!("poll_interval: {}", config::POLL),
        format!("start_after: {start_after}"),
        format!("argv: [cat, {}]", config::quoted(ids)),
    ]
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
fn config_reads_a_yaml_1_1_only_scalar_as_a_string_quoted_or_not() {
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
            "{answer: yes}",
            "{answer: 'no'}",
            "{answer: on}",
            "{answer: off}",
            "{mode: 0755}",
            "{duration: 1:30}",
        ];
        let source = file_including(&log, &rules);

        harness.write(CONFIG, &config::as_yaml(config::AWAKE, &source));

        let reported = reported(harness);

        assert_eq!(reported, matching);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn config_reads_a_yaml_1_2_typed_pattern_as_its_json_text() {
    Harness::test(|harness| {
        let matching = [
            serde_json::json!({"answer": false}),
            serde_json::json!({"answer": "false"}),
            serde_json::json!({"mode": 15}),
            serde_json::json!({"mode": "15"}),
        ];
        let others = [
            serde_json::json!({"answer": "no"}),
            serde_json::json!({"mode": "0o17"}),
            serde_json::json!({"mode": 17}),
        ];
        let lines = transcript::lines(&[&others[..], &matching[..]].concat());
        let log = harness.write("log.jsonl", &lines);
        let source = file_including(&log, &["{answer: false}", "{mode: 0o17}"]);

        harness.write(CONFIG, &config::as_yaml(config::AWAKE, &source));

        let reported = reported(harness);

        assert_eq!(reported, matching);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn config_refuses_an_integer_setting_written_with_underscores() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turns(1..=2));
        let mut source = file_including(&log, &["{turn: '[0-9]+'}"]);

        source.push("max_line: 1_048_576".to_owned());
        harness.write(CONFIG, &config::as_yaml(config::AWAKE, &source));

        let finished = harness.watch(&[]);

        finished.assert_code(2);
        assert_eq!(finished.records(), []);
        assert!(finished.stderr.contains("1_048_576"), "{}", finished.stderr);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn config_reads_unquoted_start_after_ids_by_yaml_1_2() {
    Harness::test(|harness| {
        let records = [
            serde_json::json!({"id": "1e3"}),
            serde_json::json!({"id": 1000}),
            serde_json::json!({"id": "1000"}),
            serde_json::json!({"id": "1_000"}),
            serde_json::json!({"id": 1001}),
        ];
        let ids = harness.write("ids.jsonl", &transcript::lines(&records));
        let source = ids_after(&ids, "[1_000, 0x3e8]");
        harness.write(CONFIG, &config::as_yaml(config::AWAKE, &source));

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(
            record::kinds_and_ids(&records),
            [("command.record", "1:1e3"), ("command.record", "1:1001")],
        );

        let acknowledged = records[1].seq().to_string();

        harness.write(CONFIG, &config::as_yaml(config::ASLEEP, &source));
        let again = harness.watch(&["--ack", &acknowledged]);

        again.assert_code(0);
        assert_eq!(again.records(), []);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn config_refuses_an_unquoted_start_after_id_that_yaml_1_2_reads_as_a_float() {
    Harness::test(|harness| {
        let ids = harness.write(
            "ids.jsonl",
            &transcript::lines(&[serde_json::json!({"id": "a1"})]),
        );
        harness.write(
            CONFIG,
            &config::as_yaml(config::AWAKE, &ids_after(&ids, "[1e3]")),
        );

        let finished = harness.watch(&[]);

        finished.assert_code(2);
        assert_eq!(finished.records(), []);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn config_applies_a_merge_key_under_the_mappings_own_settings() {
    Harness::test(|harness| {
        let first = harness.write("first.jsonl", &transcript::turns(1..=2));
        let second = harness.write("second.jsonl", &transcript::turns(1..=2));
        let source = [
            "&file".to_owned(),
            "type: file".to_owned(),
            format!("path: {}", config::quoted(&first)),
            "start_after: 0".to_owned(),
            format!("poll_interval: {}", config::POLL),
            "include: [{turn: '1'}]".to_owned(),
        ];
        let merged = format!("  - <<: *file\n    path: {}\n", config::quoted(&second));

        // A linger long enough for both sources' polls to land in the run.
        let config = config::as_yaml(config::AWAKE, &source)
            .replace(&format!("linger: {}", config::LINGER), "linger: 2s");

        harness.write(CONFIG, &(config + &merged));

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let mut sources: Vec<(String, serde_json::Value)> = finished
            .records()
            .into_iter()
            .map(|record| (record.source, record.event["record"].clone()))
            .collect();
        sources.sort_by(|left, right| left.0.cmp(&right.0));

        assert_eq!(
            sources,
            [
                (
                    harness.file_key("first.jsonl"),
                    serde_json::json!({"turn": 1})
                ),
                (
                    harness.file_key("second.jsonl"),
                    serde_json::json!({"turn": 1})
                ),
            ]
        );
    });
}
