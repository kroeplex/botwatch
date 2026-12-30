//! Editing and showing the watch set: `add`, `remove` and `show`, mostly for file and command
//! sources.

use botwatch_conformance::config;
use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::harness::STATE;
use botwatch_conformance::process::Finished;
use botwatch_conformance::transcript;

/// Each line `add` or `remove` printed, as its outcome, such as `added`, and the key.
fn outcomes(finished: &Finished) -> Vec<(&str, &str)> {
    finished.assert_code(0);

    finished
        .stdout
        .lines()
        .map(|line| line.split_once(' ').expect("an outcome, then a key"))
        .collect()
}

/// Runs `add` on the config with the arguments in `line`, split at whitespace.
fn add(harness: &Harness, line: &str) -> Finished {
    let arguments: Vec<_> = line.split_whitespace().collect();

    harness.run(&[&["add", "--config", CONFIG], &arguments[..]].concat())
}

/// Runs `show --json` on the config, and the state file if `with_state`, returning what it
/// printed.
fn show(harness: &Harness, with_state: bool) -> serde_json::Value {
    let state: &[&str] = if with_state { &["--state", STATE] } else { &[] };
    let finished = harness.run(&[&["show", "--config", CONFIG, "--json"], state].concat());

    finished.assert_code(0);

    serde_json::from_str(&finished.stdout).expect("show --json prints one JSON object")
}

/// The `field` of each source that `shown`, the output of `show --json`, lists.
fn source_fields(shown: &serde_json::Value, field: &str) -> Vec<serde_json::Value> {
    shown["sources"]
        .as_array()
        .expect("sources is a list")
        .iter()
        .map(|source| source[field].clone())
        .collect()
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn add_file_writes_its_path_absolute_with_its_settings() {
    Harness::test(|harness| {
        let finished = add(
            harness,
            concat!(
                "file logs/../session.jsonl --include type=assistant",
                " --include message.stop_reason=end_turn|stop=1 --field uuid --field message.role",
                " --max-line 4096 --delay 60s --poll-interval 2s --start-after 120",
            ),
        );

        assert_eq!(
            outcomes(&finished),
            [("added", harness.file_key("session.jsonl").as_str())]
        );
        assert_eq!(
            harness.yaml(CONFIG),
            serde_json::json!({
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
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn add_writes_start_after_as_the_type_its_source_needs() {
    Harness::test(|harness| {
        let slack = add(
            harness,
            "slack C0123456789 --start-after 1785600000.000300 --discover-threads",
        );
        let offset = add(harness, "file log.jsonl --start-after 1e3");

        assert_eq!(outcomes(&slack), [("added", "slack:C0123456789")]);
        offset.assert_code(2);
        assert_eq!(
            harness.yaml(CONFIG),
            serde_json::json!({
                "sources": [{
                    "type": "slack",
                    "conversation": "C0123456789",
                    "start_after": "1785600000.000300",
                    "discover_threads": true,
                }],
            }),
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn add_keeps_follow_threads_and_refuses_discovery_beside_it() {
    Harness::test(|harness| {
        let follow_threads = serde_json::json!({
            "limit": 5,
            "exclude": [{"user": "U0STANDUP"}],
        });
        harness.configure(&serde_json::json!({
            "sources": [{
                "type": "slack",
                "conversation": "C0123456789",
                "follow_threads": follow_threads,
            }],
        }));

        let updated = add(harness, "slack C0123456789 --poll-interval 1m");
        let refused = add(harness, "slack C0123456789 --discover-threads");

        assert_eq!(outcomes(&updated), [("updated", "slack:C0123456789")]);
        refused.assert_code(2);
        assert!(refused.stderr.contains("follow_threads"));
        assert_eq!(
            harness.yaml(CONFIG),
            serde_json::json!({
                "sources": [{
                    "type": "slack",
                    "conversation": "C0123456789",
                    "poll_interval": "1m",
                    "follow_threads": follow_threads,
                }],
            }),
        );
    });
}

/// The one source in the config.
fn source(harness: &Harness) -> serde_json::Value {
    harness.yaml(CONFIG)["sources"][0].clone()
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn add_has_a_channel_follow_threads_and_stop() {
    Harness::test(|harness| {
        let plain = serde_json::json!({"type": "slack", "conversation": "C0123456789"});
        let mut following = plain.clone();
        following["follow_threads"] = serde_json::json!({});

        add(harness, "slack C0123456789 --follow-threads").assert_code(0);
        assert_eq!(source(harness), following);

        add(harness, "slack C0123456789 --no-follow-threads").assert_code(0);
        assert_eq!(source(harness), plain);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn add_keeps_how_a_channel_follows_threads_already() {
    Harness::test(|harness| {
        harness.configure(&serde_json::json!({
            "sources": [{
                "type": "slack",
                "conversation": "C0123456789",
                "follow_threads": {"limit": 5},
            }],
        }));

        let finished = add(harness, "slack C0123456789 --follow-threads");

        assert_eq!(outcomes(&finished), [("unchanged", "slack:C0123456789")]);
        assert_eq!(source(harness)["follow_threads"]["limit"], 5);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn add_moves_a_channel_from_discovering_threads_to_following_them_only_if_told_to() {
    Harness::test(|harness| {
        add(harness, "slack C0123456789 --discover-threads").assert_code(0);

        let refused = add(harness, "slack C0123456789 --follow-threads");
        let kept = source(harness);
        let moved = add(
            harness,
            "slack C0123456789 --follow-threads --no-discover-threads",
        );

        refused.assert_code(2);
        assert!(
            refused.stderr.contains("discover_threads"),
            "{}",
            refused.stderr
        );
        assert_eq!(kept["discover_threads"], true);
        moved.assert_code(0);
        assert_eq!(source(harness)["discover_threads"], false);
        assert_eq!(source(harness)["follow_threads"], serde_json::json!({}));
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn add_refuses_to_follow_threads_on_anything_but_a_channel() {
    Harness::test(|harness| {
        for arguments in [
            "slack C0123456789 --thread 1785600000.000200 --follow-threads",
            "file log.jsonl --follow-threads",
            "file log.jsonl --no-follow-threads",
        ] {
            let refused = add(harness, arguments);

            refused.assert_code(2);
            assert_ne!(refused.stderr, "", "{arguments}");
            assert!(!harness.path(CONFIG).exists(), "{arguments}");
        }
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn add_updates_a_source_already_watched_keeping_the_settings_not_given() {
    Harness::test(|harness| {
        let key = harness.file_key("log.jsonl");

        add(harness, "file log.jsonl --field uuid").assert_code(0);

        let updated = add(harness, "file log.jsonl --poll-interval 5s");
        let unchanged = add(harness, "file log.jsonl --poll-interval 5s");

        assert_eq!(outcomes(&updated), [("updated", key.as_str())]);
        assert_eq!(outcomes(&unchanged), [("unchanged", key.as_str())]);
        assert_eq!(
            harness.yaml(CONFIG),
            serde_json::json!({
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
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn add_keeps_a_json_config_json() {
    Harness::test(|harness| {
        harness.write("watch.json", r#"{"sources": []}"#);

        let finished = harness.run(&["add", "--config", "watch.json", "file", "log.jsonl"]);

        let key = harness.file_key("log.jsonl");

        assert_eq!(outcomes(&finished), [("added", key.as_str())]);
        let text = std::fs::read_to_string(harness.path("watch.json")).expect("reading the config");
        let edited: serde_json::Value =
            serde_json::from_str(&text).expect("a .json config stays JSON");

        assert_eq!(
            edited,
            serde_json::json!({"sources": [{"type": "file", "path": harness.path("log.jsonl")}]}),
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn add_command_writes_its_argv_and_the_directory_it_runs_in() {
    Harness::test(|harness| {
        let finished = add(
            harness,
            concat!(
                "command repo-permission --format json --id-field run.id",
                " --env GH_HOST=github.com --env QUERY=a=b --poll-interval 2m --timeout 10s",
                " -- gh api repos/octo-org/octo-repo/collaborators/octocat/permission",
            ),
        );

        assert_eq!(outcomes(&finished), [("added", "command:repo-permission")]);
        assert_eq!(
            harness.yaml(CONFIG),
            serde_json::json!({
                "sources": [{
                    "type": "command",
                    "name": "repo-permission",
                    "format": "json",
                    "argv": [
                        "gh",
                        "api",
                        "repos/octo-org/octo-repo/collaborators/octocat/permission",
                    ],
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
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn add_command_needs_a_command_for_a_new_source() {
    Harness::test(|harness| {
        let finished = add(harness, "command repo-permission");

        finished.assert_code(2);
        assert!(!harness.path(CONFIG).exists());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn remove_stops_watching_a_source_and_reports_a_key_not_watched_on_stderr() {
    Harness::test(|harness| {
        let kept = harness.file_key("kept.jsonl");
        let removed = harness.file_key("removed.jsonl");

        add(harness, "file kept.jsonl").assert_code(0);
        add(harness, "file removed.jsonl").assert_code(0);

        let finished = harness.run(&[
            "remove",
            "--config",
            CONFIG,
            &removed,
            "command:no-such-source",
        ]);

        assert_eq!(outcomes(&finished), [("removed", removed.as_str())]);
        assert!(
            finished.stderr.contains("command:no-such-source"),
            "{}",
            finished.stderr
        );
        let keys = source_fields(&show(harness, false), "key");

        assert_eq!(keys, [serde_json::json!(kept)]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn remove_keeps_a_sources_events_until_they_are_acknowledged() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", &transcript::turn(1));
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
        assert!(!harness.has_state_for(&key));
        assert_eq!(show(harness, true)["buffered"], 1);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn show_json_lists_each_source_with_its_config_as_it_runs_and_its_state() {
    Harness::test(|harness| {
        harness.write("log.jsonl", &transcript::turn(1));
        harness.write("status.txt", "pending\n");
        let command = "command status --poll-interval 100ms -- cat status.txt";

        add(harness, "file log.jsonl").assert_code(0);
        add(harness, command).assert_code(0);
        let mut edited = harness.yaml(CONFIG);
        edited["quiet_timeout"] = serde_json::json!(config::ASLEEP);
        harness.configure(&edited);
        harness.watch(&[]).assert_code(0);

        let shown = show(harness, true);
        let unsaved = show(harness, false);

        assert_eq!(shown["quiet_timeout"], config::ASLEEP);
        assert_eq!(shown["ack"], "explicit");
        assert_eq!(shown["buffered"], 0);
        assert_eq!(shown["oldest_buffered"], serde_json::Value::Null);
        assert_eq!(shown["unconfigured_state"], serde_json::json!([]));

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
        assert_eq!(command["config"]["cwd"], serde_json::json!(harness.root()));
        assert_eq!(command["state"]["type"], "command");
        assert_eq!(command["state"]["changes"], 0);
        assert!(command["state"]["output"].is_string());

        let states = source_fields(&unsaved, "state");

        assert_eq!(states, [serde_json::Value::Null, serde_json::Value::Null]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn add_defaults_and_remove_write_each_rules_unless_back_as_it_was_given() {
    Harness::test(|harness| {
        let edit = |arguments: &[&str]| {
            let (command, rest) = arguments.split_first().expect("a command");

            harness
                .run(&[&[*command, "--config", CONFIG], rest].concat())
                .assert_code(0);
        };

        edit(&[
            "defaults",
            "slack",
            "--exclude",
            "{username: ci-bot, unless: {text: failed}}",
        ]);
        edit(&[
            "add",
            "slack",
            "C0123456789",
            "--exclude",
            "{unless: [{user: U0456ABC}, {user: U0789DEF}]}",
        ]);
        edit(&[
            "add",
            "github",
            "octo-org/octo-repo#26",
            "--exclude",
            "{user: octo-bot, unless: [{text: failed}]}",
        ]);

        let written = harness.yaml(CONFIG);

        assert_eq!(
            written,
            serde_json::json!({
                "defaults": {
                    "slack": {
                        "exclude": [{"username": "ci-bot", "unless": {"text": "failed"}}],
                    },
                },
                "sources": [
                    {
                        "type": "slack",
                        "conversation": "C0123456789",
                        "exclude": [{"unless": [{"user": "U0456ABC"}, {"user": "U0789DEF"}]}],
                    },
                    {
                        "type": "github",
                        "repo": "octo-org/octo-repo",
                        "pull": 26,
                        "exclude": [{"user": "octo-bot", "unless": [{"text": "failed"}]}],
                    },
                ],
            }),
        );

        // Editing a source rewrites its rules, and removing another rewrites the file.
        edit(&["add", "slack", "C0123456789", "--poll-interval", "1m"]);
        edit(&["remove", "github:octo-org/octo-repo#26"]);

        let rewritten = harness.yaml(CONFIG);

        assert_eq!(rewritten["defaults"], written["defaults"]);
        assert_eq!(
            rewritten["sources"],
            serde_json::json!([{
                "type": "slack",
                "conversation": "C0123456789",
                "poll_interval": "1m",
                "exclude": [{"unless": [{"user": "U0456ABC"}, {"user": "U0789DEF"}]}],
            }]),
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn add_keeps_the_unless_of_an_include_rule_written_by_hand() {
    Harness::test(|harness| {
        let log = harness.path("log.jsonl");
        let mut source = config::file(&log);
        source["include"] = serde_json::json!([
            {"unless": {"type": "heartbeat"}},
            {"type": "build", "unless": [{"status": "passed"}]},
        ]);
        harness.configure(&serde_json::json!({"sources": [source]}));

        add(harness, "file log.jsonl --delay 30s").assert_code(0);

        source["delay"] = serde_json::json!("30s");
        assert_eq!(
            harness.yaml(CONFIG),
            serde_json::json!({"sources": [source]})
        );
    });
}
