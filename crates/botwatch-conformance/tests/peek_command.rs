//! `peek` on command sources: a poll runs its command once, and a stream starts with
//! `BOTWATCH_ONCE=1`, so that it can print what's pending and exit.

use botwatch_conformance::config;
use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::harness::STATE;
use botwatch_conformance::process::Finished;
use botwatch_conformance::record;

/// A stream that notes `BOTWATCH_ONCE` in `once.txt`, prints one record, and stays up unless
/// it's set, for at most 30s.
const ONCE_AWARE: &str = r#"
echo "$BOTWATCH_ONCE" > once.txt
printf '{"id": "a"}\n'
[ -n "$BOTWATCH_ONCE" ] || exec sleep 30
"#;

/// Configures `source` alone, and peeks at it from the state file.
fn peek(harness: &Harness, source: serde_json::Value) -> Finished {
    harness.configure(&config::watching(&[source], config::AWAKE));

    harness.run(&["peek", "--config", CONFIG, "--state", STATE])
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn peek_runs_a_command_poll_once() {
    Harness::test(|harness| {
        let mut source = config::command(
            "status",
            &["sh", "-c", "echo run >> runs.txt; echo pending"],
        );
        source["start_after"] = serde_json::json!("");

        let finished = peek(harness, source);

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(
            record::kinds_and_ids(&records),
            [("command.changed", "changed:1")]
        );
        assert_eq!(records[0].seq, None);
        assert_eq!(records[0].event["output"], "pending");
        let runs = std::fs::read_to_string(harness.path("runs.txt")).expect("the command ran");

        assert_eq!(runs, "run\n");
        assert!(!harness.path(STATE).exists());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn peek_starts_a_stream_with_botwatch_once() {
    Harness::test(|harness| {
        let script = harness.write("stream.sh", ONCE_AWARE);
        let script = script.to_str().expect("the path is UTF-8");
        let mut source = config::command("log", &["sh", script]);
        source["mode"] = serde_json::json!("stream");
        source
            .as_object_mut()
            .expect("a source is a mapping")
            .remove("poll_interval");

        let finished = peek(harness, source);

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(record::kinds_and_ids(&records), [("command.record", "a")]);
        assert_eq!(records[0].seq, None);
        let once = std::fs::read_to_string(harness.path("once.txt")).expect("the stream started");

        assert_eq!(once, "1\n");
    });
}
