//! The command source in stream mode: one long-running command printing JSON records,
//! resumed from `BOTWATCH_CURSOR`, restarted when it exits, and ended with the run, with
//! SIGTERM and a grace, or on Linux with a botwatch that's killed.

use botwatch_conformance::config;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::process;
use botwatch_conformance::record;
use botwatch_conformance::record::Record;
use botwatch_conformance::transcript;
#[cfg(target_os = "linux")]
use nix::sys::signal::Signal;

/// A stream that notes its cursor in `cursors.txt`, prints the record at it again, as a
/// command that resumes inclusively does, then prints `new.jsonl` and stays up, for at most
/// 30s.
const RESUMING: &str = r#"
if [ -n "$BOTWATCH_CURSOR" ]; then
    echo "$BOTWATCH_CURSOR" >> cursors.txt
    printf '{"id": "%s"}\n' "$BOTWATCH_CURSOR"
fi
cat new.jsonl
exec sleep 30
"#;

/// A stream that prints one record, numbered for its start, and exits.
const EXITING: &str = r#"
count=$(cat starts.txt 2>/dev/null || echo 0)
count=$((count + 1))
echo "$count" > starts.txt
printf '{"id": "start-%s"}\n' "$count"
"#;

/// A stream that prints one record and stays up, for at most 90s, until it's sent SIGTERM,
/// when it writes `stopped.txt` and exits.
const GRACEFUL: &str = r#"
trap 'echo stopped > stopped.txt; exit 0' TERM
printf '{"id": "a"}\n'
i=0
while [ "$i" -lt 90 ]; do
    sleep 1
    i=$((i + 1))
done
"#;

/// A stream that ignores SIGTERM, notes its PID in `stream.pid`, prints one record, and stays
/// up, for at most 90s.
const STUBBORN: &str = r#"
trap '' TERM
echo $$ > stream.pid
printf '{"id": "a"}\n'
i=0
while [ "$i" -lt 90 ]; do
    sleep 1
    i=$((i + 1))
done
"#;

/// A stream that notes its PID in `stream.pid` and stays up printing nothing, for at most 90s.
#[cfg(target_os = "linux")]
const SILENT: &str = r#"
echo $$ > stream.pid
exec sleep 90
"#;

/// A stream source named `log` running `script` with `sh`, from the scratch directory.
fn stream(harness: &Harness, script: &str) -> serde_json::Value {
    let path = harness.write("stream.sh", script);
    let path = path.to_str().expect("the path is UTF-8");
    let mut source = config::command("log", &["sh", path]);

    source["mode"] = serde_json::json!("stream");
    source
        .as_object_mut()
        .expect("a source is a mapping")
        .remove("poll_interval");

    source
}

/// Configures `source` alone, lingering `linger` after its first event, and runs it with
/// `extra` arguments to its end, expecting it to end normally.
fn report(
    harness: &Harness,
    source: &serde_json::Value,
    linger: &str,
    extra: &[&str],
) -> Vec<Record> {
    let mut watching = config::watching(std::slice::from_ref(source), config::AWAKE);

    watching["linger"] = serde_json::json!(linger);
    harness.configure(&watching);

    let finished = harness.watch(extra);

    finished.assert_code(0);

    finished.records()
}

/// Milliseconds from `earlier`'s event time to `later`'s.
fn gap(earlier: &Record, later: &Record) -> i64 {
    (later.time() - earlier.time()).num_milliseconds()
}

/// The cursors a [`RESUMING`] stream was started from, one to a line.
fn cursors(harness: &Harness) -> String {
    std::fs::read_to_string(harness.path("cursors.txt")).expect("the stream noted its cursor")
}

/// The PID a stream noted in `stream.pid`, once it has.
fn noted_pid(harness: &Harness) -> Option<i32> {
    std::fs::read_to_string(harness.path("stream.pid"))
        .ok()
        .and_then(|pid| pid.trim().parse().ok())
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn stream_reports_each_record_under_its_own_id() {
    Harness::test(|harness| {
        let lines = [
            serde_json::json!({"id": "a", "level": "error"}),
            serde_json::json!({"id": 7, "level": "warning"}),
        ];

        harness.write("new.jsonl", &transcript::lines(&lines));

        let records = report(harness, &stream(harness, RESUMING), config::LINGER, &[]);

        assert_eq!(
            record::kinds_and_ids(&records),
            [("command.record", "a"), ("command.record", "7")],
        );
        assert_eq!(records[0].source, "command:log");
        assert_eq!(records[0].event["record"], lines[0]);
        assert_eq!(records[1].event["record"], lines[1]);
        assert!(records.iter().all(|record| record.wake));
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn stream_resumes_from_its_cursor_dropping_an_inclusive_first_line() {
    Harness::test(|harness| {
        let source = stream(harness, RESUMING);

        harness.write(
            "new.jsonl",
            &transcript::lines(&[serde_json::json!({"id": "a"})]),
        );
        let first = report(harness, &source, config::LINGER, &[]);
        let acknowledged = first[0].seq().to_string();

        harness.write(
            "new.jsonl",
            &transcript::lines(&[serde_json::json!({"id": "b"})]),
        );

        let records = report(harness, &source, config::LINGER, &["--ack", &acknowledged]);

        assert_eq!(record::kinds_and_ids(&records), [("command.record", "b")]);
        assert_eq!(cursors(harness), "a\n");
        assert_eq!(harness.source_state("command:log")["cursor"], "b");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn stream_resumes_from_an_integer_id_dropping_the_string_that_repeats_it() {
    Harness::test(|harness| {
        let source = stream(harness, RESUMING);

        harness.write(
            "new.jsonl",
            &transcript::lines(&[serde_json::json!({"id": 7})]),
        );
        let first = report(harness, &source, config::LINGER, &[]);
        let acknowledged = first[0].seq().to_string();

        harness.write(
            "new.jsonl",
            &transcript::lines(&[serde_json::json!({"id": 8})]),
        );

        let records = report(harness, &source, config::LINGER, &["--ack", &acknowledged]);

        assert_eq!(record::kinds_and_ids(&records), [("command.record", "8")]);
        assert_eq!(cursors(harness), "7\n");
        assert_eq!(harness.source_state("command:log")["cursor"], "8");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn stream_starts_from_start_after_as_its_first_cursor() {
    Harness::test(|harness| {
        let mut source = stream(harness, RESUMING);
        source["start_after"] = serde_json::json!("a");

        harness.write(
            "new.jsonl",
            &transcript::lines(&[serde_json::json!({"id": "b"})]),
        );

        let records = report(harness, &source, config::LINGER, &[]);

        assert_eq!(record::kinds_and_ids(&records), [("command.record", "b")]);
        assert_eq!(cursors(harness), "a\n");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn stream_that_exits_is_started_again_after_a_backoff_that_doubles() {
    Harness::test(|harness| {
        let source = stream(harness, EXITING);

        let records = report(harness, &source, "5s", &[]);

        let ids: Vec<_> = records.iter().map(Record::id).collect();

        assert!(ids.len() >= 2, "a restart within the linger: {ids:?}");
        assert_eq!(ids[..2], ["start-1", "start-2"]);
        assert!(gap(&records[0], &records[1]) >= 1000);

        if let Some(third) = records.get(2) {
            assert_eq!(third.id(), "start-3");
            assert!(gap(&records[1], third) >= 2000);
        }
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn stream_is_sent_sigterm_and_given_a_grace_to_exit_as_the_run_ends() {
    Harness::test(|harness| {
        let source = stream(harness, GRACEFUL);

        let records = report(harness, &source, config::LINGER, &[]);

        let stopped = std::fs::read_to_string(harness.path("stopped.txt"))
            .expect("the stream wrote its marker as it stopped");
        assert_eq!(record::kinds_and_ids(&records), [("command.record", "a")]);
        assert_eq!(stopped, "stopped\n");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn stream_that_ignores_sigterm_is_still_ended_with_the_run() {
    Harness::test(|harness| {
        let source = stream(harness, STUBBORN);

        let records = report(harness, &source, config::LINGER, &[]);

        assert_eq!(record::kinds_and_ids(&records), [("command.record", "a")]);
        let pid = noted_pid(harness).expect("the stream noted its PID");

        process::wait_for("the stream to be gone", || !process::is_running(pid));
    });
}

/// The stream outlives `process::wait_for`'s bound unless the kernel sends it its parent-death
/// signal.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn stream_is_sent_sigterm_when_botwatch_is_killed() {
    Harness::test(|harness| {
        harness.configure(&config::watching(&[stream(harness, SILENT)], config::AWAKE));
        let running = harness.start_watch(&[]);

        process::wait_for("the stream to start", || noted_pid(harness).is_some());
        let pid = noted_pid(harness).expect("the stream noted its PID");
        running.signal(Signal::SIGKILL);

        running.wait().assert_code(137);
        process::wait_for("the stream to be gone", || !process::is_running(pid));
    });
}
