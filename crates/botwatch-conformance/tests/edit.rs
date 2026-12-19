//! Editing and showing the watch set: `add`, `remove` and `show` for file and command
//! sources.

use botwatch_conformance::config;
use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::harness::STATE;
use botwatch_conformance::process::Finished;
use serde_json::Value;
use serde_json::json;

/// Each line `add` or `remove` printed, as its outcome, such as `added`, and the key.
fn outcomes(finished: &Finished) -> Vec<(String, String)> {
    finished.assert_code(0);

    finished
        .stdout
        .lines()
        .map(|line| {
            let (outcome, key) = line.split_once(' ').expect("an outcome, then a key");
            (outcome.to_owned(), key.to_owned())
        })
        .collect()
}

/// Runs `add` on the config with `arguments`.
fn add(harness: &Harness, arguments: &[&str]) -> Finished {
    harness.run(&[&["add", "--config", CONFIG], arguments].concat())
}

/// Runs `show --json` on the config, and the state file if `with_state`, returning what it
/// printed.
fn show(harness: &Harness, with_state: bool) -> Value {
    let state: &[&str] = if with_state { &["--state", STATE] } else { &[] };
    let finished = harness.run(&[&["show", "--config", CONFIG, "--json"], state].concat());

    finished.assert_code(0);
    serde_json::from_str(&finished.stdout).expect("show --json prints one JSON object")
}

/// The pair `add` or `remove` prints for `key`.
fn outcome(verb: &str, key: &str) -> (String, String) {
    (verb.to_owned(), key.to_owned())
}

#[test]
fn add_file_writes_its_path_absolute_with_its_settings() {
    Harness::test(|harness| {
        let finished = add(
            harness,
            &[
                "file",
                "logs/../session.jsonl",
                "--include",
                "type=assistant",
                "--include",
                "message.stop_reason=end_turn|stop=1",
                "--field",
                "uuid",
                "--field",
                "message.role",
                "--max-line",
                "4096",
                "--delay",
                "60s",
                "--poll-interval",
                "2s",
                "--start-after",
                "120",
            ],
        );

        assert_eq!(
            outcomes(&finished),
            [outcome("added", &harness.file_key("session.jsonl"))]
        );
        assert_eq!(
            harness.yaml(CONFIG),
            json!({
                "sources": [{
                    "type": "file",
                    "path": harness.path("session.jsonl"),
                    "poll_interval": "2s",
                    "delay": "1m",
                    "start_after": 120,
                    "include": [{"type": "assistant", "message.stop_reason": "end_turn|stop=1"}],
                    "fields": ["uuid", "message.role"],
                    "max_line": 4096,
                }],
            }),
        );
    });
}

#[test]
fn add_updates_a_source_already_watched_keeping_the_settings_not_given() {
    Harness::test(|harness| {
        let key = harness.file_key("log.jsonl");
        add(harness, &["file", "log.jsonl", "--field", "uuid"]).assert_code(0);

        let updated = add(harness, &["file", "log.jsonl", "--poll-interval", "5s"]);
        let unchanged = add(harness, &["file", "log.jsonl", "--poll-interval", "5s"]);

        assert_eq!(outcomes(&updated), [outcome("updated", &key)]);
        assert_eq!(outcomes(&unchanged), [outcome("unchanged", &key)]);
        assert_eq!(
            harness.yaml(CONFIG),
            json!({
                "sources": [{
                    "type": "file",
                    "path": harness.path("log.jsonl"),
                    "poll_interval": "5s",
                    "fields": ["uuid"],
                }],
            }),
        );
    });
}

#[test]
fn add_command_writes_its_argv_and_the_directory_it_runs_in() {
    Harness::test(|harness| {
        let finished = add(
            harness,
            &[
                "command",
                "repo-permission",
                "--format",
                "json",
                "--id-field",
                "run.id",
                "--env",
                "GH_HOST=github.com",
                "--env",
                "QUERY=a=b",
                "--poll-interval",
                "2m",
                "--timeout",
                "10s",
                "--",
                "gh",
                "api",
                "repos/octo-org/octo-repo/collaborators/octocat/permission",
            ],
        );

        assert_eq!(
            outcomes(&finished),
            [outcome("added", "command:repo-permission")]
        );
        assert_eq!(
            harness.yaml(CONFIG),
            json!({
                "sources": [{
                    "type": "command",
                    "name": "repo-permission",
                    "format": "json",
                    "argv": ["gh", "api", "repos/octo-org/octo-repo/collaborators/octocat/permission"],
                    "id_field": "run.id",
                    "cwd": harness.root(),
                    "env": {"GH_HOST": "github.com", "QUERY": "a=b"},
                    "poll_interval": "2m",
                    "timeout": "10s",
                }],
            }),
        );
    });
}

#[test]
fn add_command_needs_a_command_for_a_new_source() {
    Harness::test(|harness| {
        let finished = add(harness, &["command", "repo-permission"]);

        finished.assert_code(2);
        assert!(!harness.path(CONFIG).exists());
    });
}

#[test]
fn remove_stops_watching_a_source_and_reports_a_key_not_watched_on_stderr() {
    Harness::test(|harness| {
        let kept = harness.file_key("kept.jsonl");
        let removed = harness.file_key("removed.jsonl");
        add(harness, &["file", "kept.jsonl"]).assert_code(0);
        add(harness, &["file", "removed.jsonl"]).assert_code(0);

        let finished = harness.run(&[
            "remove",
            "--config",
            CONFIG,
            &removed,
            "command:no-such-source",
        ]);

        assert_eq!(outcomes(&finished), [outcome("removed", &removed)]);
        assert!(!finished.stderr.trim().is_empty());
        let keys: Vec<_> = show(harness, false)["sources"]
            .as_array()
            .expect("sources is a list")
            .iter()
            .map(|source| source["key"].clone())
            .collect();
        assert_eq!(keys, [json!(kept)]);
    });
}

#[test]
fn remove_keeps_a_sources_events_until_they_are_acknowledged() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", "{\"turn\": 1}\n");
        let key = harness.file_key("log.jsonl");
        let other = harness.write("other.jsonl", "");
        let sources = [config::file_from_start(&log), config::file(&other)];
        harness.configure(&config::watching(&sources, config::AWAKE));
        let written = harness.watch(&[]).records();
        harness
            .run(&["remove", "--config", CONFIG, &key])
            .assert_code(0);

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();
        assert_eq!(records.len(), 1);
        assert!(records[0].replay);
        assert_eq!(records[0].seq, written[0].seq);
        assert_eq!(records[0].source, key);
        assert!(harness.state()["sources"][&key].is_null());
        assert_eq!(show(harness, true)["buffered"], 1);
    });
}

#[test]
fn show_json_lists_each_source_with_its_config_as_it_runs_and_its_state() {
    Harness::test(|harness| {
        harness.write("log.jsonl", "{\"turn\": 1}\n");
        harness.write("status.txt", "pending\n");
        add(harness, &["file", "log.jsonl"]).assert_code(0);
        add(
            harness,
            &[
                "command",
                "status",
                "--poll-interval",
                "100ms",
                "--",
                "cat",
                "status.txt",
            ],
        )
        .assert_code(0);
        let mut edited = harness.yaml(CONFIG);
        edited["quiet_timeout"] = json!(config::ASLEEP);
        harness.configure(&edited);
        harness.watch(&[]).assert_code(0);

        let shown = show(harness, true);
        let unsaved = show(harness, false);

        assert_eq!(shown["quiet_timeout"], config::ASLEEP);
        assert_eq!(shown["ack"], "explicit");
        assert_eq!(shown["buffered"], 0);
        assert_eq!(shown["oldest_buffered"], Value::Null);
        assert_eq!(shown["unconfigured_state"], json!([]));
        let [file, command] = shown["sources"]
            .as_array()
            .cloned()
            .expect("sources is a list")
            .try_into()
            .expect("two sources are shown");
        assert_eq!(file["key"], harness.file_key("log.jsonl"));
        assert_eq!(file["config"]["poll_interval"], "1s");
        assert_eq!(file["config"]["delay"], "0s");
        assert_eq!(file["config"]["max_line"], 1_048_576);
        assert_eq!(file["state"]["type"], "file");
        assert_eq!(file["state"]["offset"], 12);
        assert!(file["active"]["at"].is_string());
        assert_eq!(command["key"], "command:status");
        assert_eq!(command["config"]["mode"], "poll");
        assert_eq!(command["config"]["format"], "text");
        assert_eq!(command["config"]["timeout"], "30s");
        assert_eq!(command["config"]["max_output"], 65_536);
        assert_eq!(command["config"]["cwd"], json!(harness.root()));
        assert_eq!(command["state"]["type"], "command");
        assert_eq!(command["state"]["changes"], 0);
        assert!(command["state"]["output"].is_string());
        let states: Vec<_> = unsaved["sources"]
            .as_array()
            .expect("sources is a list")
            .iter()
            .map(|source| source["state"].clone())
            .collect();
        assert_eq!(states, [Value::Null, Value::Null]);
    });
}
