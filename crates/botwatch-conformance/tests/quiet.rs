//! Quiet reports: a source quiet for its `quiet_after` is reported, but only beside a record
//! that wakes the caller.

use botwatch_conformance::config;
use botwatch_conformance::harness::Harness;
use serde_json::json;

#[test]
fn quiet_report_rides_along_with_a_wake_after_the_new_events() {
    Harness::test(|harness| {
        let quiet = harness.write("quiet.jsonl", "");
        let busy = harness.write("busy.jsonl", "");
        let quiet_key = harness.file_key("quiet.jsonl");
        let mut quiet_source = config::file(&quiet);
        quiet_source["quiet_after"] = json!("1s");
        let sources = [quiet_source, config::file(&busy)];
        harness.configure(&config::watching(&sources, config::ASLEEP));
        let asleep = harness.watch(&[]);
        let quiet_since = harness.state()["active"][&quiet_key]["at"].clone();
        harness.configure(&config::watching(&sources, config::AWAKE));
        harness.append("busy.jsonl", "{\"turn\": 1}\n");

        let finished = harness.watch(&[]);

        asleep.assert_code(0);
        assert_eq!(asleep.records(), []);
        finished.assert_code(0);
        let records = finished.records();
        let kinds: Vec<_> = records.iter().map(|record| record.kind()).collect();
        assert_eq!(kinds, ["file.record_appended", "botwatch.source_quiet"]);
        let report = &records[1];
        assert_eq!(report.source, quiet_key);
        assert!(!report.wake);
        assert!(!report.replay);
        assert!(report.seq() > records[0].seq());
        assert!(quiet_since.is_string());
        assert_eq!(report.event["quiet_since"], quiet_since);
        assert!(report.event["due"].is_string());
        assert_eq!(report.event["id"], report.event["due"]);
        assert_eq!(report.event["time"], report.event["due"]);
        let state = harness.state();
        assert!(state["active"][&quiet_key]["reported"].is_string());
        assert_eq!(state["buffer"][1]["event"], report.event);
    });
}

#[test]
fn quiet_report_never_wakes_when_it_is_replayed() {
    Harness::test(|harness| {
        let quiet = harness.write("quiet.jsonl", "");
        let busy = harness.write("busy.jsonl", "{\"turn\": 1}\n");
        let mut quiet_source = config::file(&quiet);
        quiet_source["quiet_after"] = json!("1s");
        let sources = [quiet_source, config::file(&busy)];
        harness.configure(&config::watching(&sources, config::ASLEEP));
        harness.watch(&[]).assert_code(0);
        harness.configure(&config::watching(&sources, config::AWAKE));
        harness.append("busy.jsonl", "{\"turn\": 2}\n");
        let reported = harness.watch(&[]).records();
        let acknowledged = reported[0].seq().to_string();
        harness.configure(&config::watching(&sources, "1500ms"));

        let finished = harness.watch(&["--ack", &acknowledged]);

        finished.assert_code(0);
        let records = finished.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind(), "botwatch.source_quiet");
        assert!(records[0].replay);
        assert!(!records[0].wake);
        assert!(finished.elapsed >= std::time::Duration::from_millis(1500));
    });
}
