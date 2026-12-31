//! The state file: what a run saves in it, the generation check, and the lock that lets the
//! newest run on it end an older one.

use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use botwatch_conformance::config;
use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::harness::STATE;
use botwatch_conformance::process;
use botwatch_conformance::record::Record;
use botwatch_conformance::transcript;
use nix::sys::signal::Signal;

/// Configures a file source on an empty log, starting at its end, and waiting up to
/// `quiet_timeout`, returning the source's key.
fn configure_an_empty_log(harness: &Harness, quiet_timeout: &str) -> String {
    let log = harness.write("log.jsonl", "");

    harness.configure(&config::watching(&[config::file(&log)], quiet_timeout));

    harness.file_key("log.jsonl")
}

/// Sets the directory at `path`'s permission bits to `mode`.
fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, Permissions::from_mode(mode))
        .expect("setting a directory's permissions");
}

/// The `seq`, source and event of each entry in `buffer`, a state file's.
fn buffered(buffer: &[serde_json::Value]) -> Vec<serde_json::Value> {
    buffer
        .iter()
        .map(|entry| serde_json::json!([entry["seq"], entry["source"], entry["event"]]))
        .collect()
}

/// The `seq`, source and event of each of `records`, as [`buffered`] gives them.
fn written(records: &[Record]) -> Vec<serde_json::Value> {
    records
        .iter()
        .map(|record| serde_json::json!([record.seq, record.source, record.event]))
        .collect()
}

/// Each record's `replay`, `wake` and event id.
fn replays_wakes_and_ids(records: &[Record]) -> Vec<(bool, bool, serde_json::Value)> {
    records
        .iter()
        .map(|record| (record.replay, record.wake, record.event["id"].clone()))
        .collect()
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn state_records_each_sources_state_and_the_buffer() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turns(1..=2));
        let key = harness.file_key("log.jsonl");
        let source = config::file_from_start(&log);

        harness.configure(&config::watching(&[source], config::AWAKE));

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();
        let state = harness.state();

        assert_eq!(buffered(&harness.buffer()), written(&records));
        assert_eq!(state["sources"][&key]["type"], "file");
        assert_eq!(state["sources"][&key]["offset"], transcript::END);
        assert!(state["active"][&key]["at"].is_string());
        assert!(state["next_seq"].as_u64() > Some(records[1].seq()));
        assert!(!state["generation"].is_null());
    });
}

/// A botwatch from before the state file kept `failures` refuses a file that has it.
#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn state_keeps_failures_only_once_a_source_has_broken() {
    Harness::test(|harness| {
        let directory = harness.path("directory");
        let key = harness.file_key("directory");
        let source = config::file_from_start(&directory);
        harness.write("directory", &transcript::turn(1));

        harness.watch_alone(&source, config::AWAKE);
        let working = harness.state();
        std::fs::remove_file(&directory).expect("removing the log");
        std::fs::create_dir(&directory).expect("creating a directory");
        let told = harness.watch(&["--ack", &working["buffer"][0]["seq"].to_string()]);
        let broken = harness.state();

        assert!(working.get("failures").is_none());
        assert_eq!(broken["version"], working["version"]);
        assert_eq!(broken["failures"][&key]["told"], "failed");
        assert_eq!(
            broken["failures"][&key]["unacknowledged"],
            told.records()[0].seq()
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn state_lets_the_next_run_resume_where_the_last_left_off() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turns(1..=2));
        let source = config::file_from_start(&log);

        harness.configure(&config::watching(&[source], config::AWAKE));
        let first = harness.watch(&[]).records();
        let acknowledged = first[1].seq().to_string();

        harness.append("log.jsonl", &transcript::turn(3));

        let finished = harness.watch(&["--ack", &acknowledged]);

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].event["offset"], transcript::END);
        assert_eq!(records[0].event["record"], serde_json::json!({"turn": 3}));
    });
}

/// As when somebody goes back to this version from a later one, which has added to the file.
#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn run_goes_on_from_a_state_file_with_fields_it_doesnt_know() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turns(1..=2));
        let source = config::file_from_start(&log);
        let key = harness.file_key("log.jsonl");

        harness.configure(&config::watching(&[source], config::AWAKE));
        let first = harness.watch(&[]).records();
        let acknowledged = first[0].seq().to_string();

        let mut state = harness.state();
        state["added_later"] = serde_json::json!({"n": 1});
        state["sources"][&key]["added_later"] = serde_json::json!(1);
        state["active"][&key]["added_later"] = serde_json::json!(1);
        state["buffer"][1]["added_later"] = serde_json::json!(1);
        harness.replace_state(&state);
        harness.append("log.jsonl", &transcript::turn(3));

        let finished = harness.watch(&["--ack", &acknowledged]);

        finished.assert_code(0);
        assert_eq!(
            replays_wakes_and_ids(&finished.records()),
            [
                (true, true, first[1].event["id"].clone()),
                (
                    false,
                    true,
                    serde_json::json!(format!("0:{}", transcript::END))
                ),
            ]
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn run_without_a_state_file_starts_afresh_and_replays_nothing() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turns(1..=2));
        let source = config::file_from_start(&log);

        harness.configure(&config::watching(&[source], config::AWAKE));
        let arguments = ["run", "--config", CONFIG];

        let first = harness.run(&arguments);
        let second = harness.run(&arguments);

        first.assert_code(0);
        second.assert_code(0);
        let expected = [
            (false, true, serde_json::json!("0:0")),
            (false, true, serde_json::json!("0:12")),
        ];
        assert_eq!(replays_wakes_and_ids(&first.records()), expected);
        assert_eq!(replays_wakes_and_ids(&second.records()), expected);
        assert!(!harness.path(STATE).exists());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn run_exits_2_when_another_run_has_saved_the_state_file_since() {
    Harness::test(|harness| {
        let key = configure_an_empty_log(harness, config::AWAKE);
        let running = harness.start_watch(&[]);

        process::wait_for("the run to start", || harness.has_state_for(&key));
        let mut state = harness.state();
        state["generation"] = serde_json::json!("0123456789abcdef");
        harness.replace_state(&state);

        harness.append("log.jsonl", &transcript::turn(1));

        let finished = running.wait();

        finished.assert_code(2);
        assert_eq!(finished.records(), []);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn run_exits_2_on_a_state_file_that_does_not_parse() {
    Harness::test(|harness| {
        configure_an_empty_log(harness, config::ASLEEP);
        harness.write(STATE, "sources: [\n");

        let finished = harness.watch(&[]);

        finished.assert_code(2);
        assert_eq!(finished.records(), []);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn run_exits_2_on_a_state_file_in_a_directory_it_cannot_write() {
    Harness::test(|harness| {
        configure_an_empty_log(harness, config::ASLEEP);
        let locked = harness.path("locked");

        std::fs::create_dir(&locked).expect("creating a directory");
        set_mode(&locked, 0o555);
        let writable = std::fs::write(locked.join("probe"), "").is_ok();

        let finished = harness.run(&["run", "--config", CONFIG, "--state", "locked/state.yaml"]);

        set_mode(&locked, 0o755);

        if writable {
            println!("skipped: this user can write to a read-only directory");
        } else {
            finished.assert_code(2);
            assert_eq!(finished.records(), []);
        }
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn state_file_thats_empty_or_cut_short_ends_the_run_with_an_error() {
    Harness::test(|harness| {
        configure_an_empty_log(harness, config::ASLEEP);
        harness.watch(&[]).assert_code(0);
        let state = std::fs::read_to_string(harness.path(STATE)).expect("reading the state file");

        let (without_generation, _generation) =
            state.split_once("generation:").expect("a generation");

        for left in ["", without_generation] {
            harness.write(STATE, left);

            let finished = harness.watch(&[]);

            finished.assert_code(2);
            assert_eq!(finished.records(), []);
            assert!(
                finished.stderr.contains("bad state file"),
                "{}",
                finished.stderr
            );
            assert_eq!(
                std::fs::read_to_string(harness.path(STATE)).ok().as_deref(),
                Some(left)
            );
        }
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn newer_run_on_the_state_file_ends_an_older_one_which_exits_143() {
    Harness::test(|harness| {
        let key = configure_an_empty_log(harness, config::AWAKE);
        let older = harness.start_watch(&[]);

        process::wait_for("the older run to start", || harness.has_state_for(&key));
        configure_an_empty_log(harness, config::ASLEEP);

        let newer = harness.watch(&[]);

        newer.assert_code(0);
        older.wait().assert_code(143);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn lock_sidecar_names_its_holder_and_is_emptied_as_it_is_released() {
    Harness::test(|harness| {
        let key = configure_an_empty_log(harness, config::AWAKE);
        let sidecar = harness.path(&format!("{STATE}.lock"));
        let running = harness.start_watch(&[]);

        process::wait_for("the run to start", || harness.has_state_for(&key));

        let holder = std::fs::read_to_string(&sidecar).expect("reading the lock's sidecar");

        let fields: Vec<_> = holder
            .lines()
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .collect();

        assert_eq!(fields.len(), 2);
        assert_eq!(fields[1], running.pid().to_string());

        running.signal(Signal::SIGTERM);

        running.wait().assert_code(143);
        let released = std::fs::read_to_string(&sidecar).expect("the sidecar is never removed");

        assert_eq!(released, "");
    });
}
