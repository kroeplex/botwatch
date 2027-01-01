//! `defaults` for the file and command types: setting, keeping, applying and resetting
//! them.

use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::process::Finished;

/// Runs `botwatch` on the config with the arguments in `line`, split at whitespace, after
/// `command`.
fn edit(harness: &Harness, command: &str, line: &str) -> Finished {
    let arguments: Vec<_> = line.split_whitespace().collect();

    harness.run(&[&[command, "--config", CONFIG], &arguments[..]].concat())
}

/// What `defaults` printed, expecting it to succeed.
fn printed(finished: &Finished) -> &str {
    finished.assert_code(0);

    finished.stdout.trim_end()
}

/// The config of each source `show --json` lists, its type's defaults applied.
fn shown_configs(harness: &Harness) -> Vec<serde_json::Value> {
    let finished = harness.run(&["show", "--config", CONFIG, "--json"]);

    finished.assert_code(0);

    let shown: serde_json::Value =
        serde_json::from_str(&finished.stdout).expect("show --json prints one JSON object");

    shown["sources"]
        .as_array()
        .expect("sources is a list")
        .iter()
        .map(|source| source["config"].clone())
        .collect()
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn defaults_sets_a_file_types_settings() {
    Harness::test(|harness| {
        let finished = edit(
            harness,
            "defaults",
            "file --delay 30s --poll-interval 10s --quiet-after 3d",
        );

        assert_eq!(printed(&finished), "updated defaults for file");
        assert_eq!(
            harness.yaml(CONFIG),
            serde_json::json!({
                "defaults": {
                    "file": {"poll_interval": "10s", "delay": "30s", "quiet_after": "72h"},
                },
            }),
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn defaults_sets_a_command_types_settings_keeping_those_not_given() {
    Harness::test(|harness| {
        edit(
            harness,
            "defaults",
            "command --poll-interval 2m --timeout 10s",
        )
        .assert_code(0);

        let updated = edit(harness, "defaults", "command --delay 5s --quiet-after 1h");
        let unchanged = edit(harness, "defaults", "command --delay 5s");

        assert_eq!(printed(&updated), "updated defaults for command");
        assert_eq!(printed(&unchanged), "unchanged defaults for command");
        assert_eq!(
            harness.yaml(CONFIG)["defaults"]["command"],
            serde_json::json!({
                "poll_interval": "2m",
                "timeout": "10s",
                "delay": "5s",
                "quiet_after": "1h",
            }),
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn defaults_apply_to_each_source_that_sets_none_of_its_own() {
    Harness::test(|harness| {
        edit(harness, "add", "file plain.jsonl").assert_code(0);
        edit(harness, "add", "file own.jsonl --poll-interval 2s").assert_code(0);
        edit(harness, "add", "command status -- cat status.txt").assert_code(0);
        edit(harness, "defaults", "file --poll-interval 10s --delay 30s").assert_code(0);
        edit(
            harness,
            "defaults",
            "command --poll-interval 2m --timeout 10s",
        )
        .assert_code(0);

        let configs = shown_configs(harness);

        let settings: Vec<_> = configs
            .iter()
            .map(|config| [config["poll_interval"].clone(), config["delay"].clone()])
            .collect();

        assert_eq!(
            settings,
            [
                [serde_json::json!("10s"), serde_json::json!("30s")],
                [serde_json::json!("2s"), serde_json::json!("30s")],
                [serde_json::json!("2m"), serde_json::json!("0s")],
            ],
        );
        assert_eq!(configs[2]["timeout"], "10s");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn defaults_reset_drops_the_types_defaults_first() {
    Harness::test(|harness| {
        edit(harness, "defaults", "file --poll-interval 10s --delay 30s").assert_code(0);
        edit(harness, "defaults", "command --timeout 10s").assert_code(0);

        let reset = edit(harness, "defaults", "file --reset --delay 5s");

        assert_eq!(printed(&reset), "updated defaults for file");
        let defaults = harness.yaml(CONFIG)["defaults"].clone();

        assert_eq!(defaults["file"], serde_json::json!({"delay": "5s"}));
        assert_eq!(defaults["command"], serde_json::json!({"timeout": "10s"}));
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn defaults_refuses_a_setting_its_type_does_not_take() {
    Harness::test(|harness| {
        let file = harness.run(&[
            "defaults",
            "--config",
            CONFIG,
            "file",
            "--exclude",
            "{user: U0123BOT}",
        ]);
        let command = edit(harness, "defaults", "command --max-message 1024");

        file.assert_code(2);
        command.assert_code(2);
        assert!(!harness.path(CONFIG).exists());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn defaults_and_add_refuse_a_rule_that_repeats_a_key() {
    Harness::test(|harness| {
        for command in [
            ["defaults", "--config", CONFIG, "slack"].as_slice(),
            &["add", "--config", CONFIG, "slack", "C0123456789"],
        ] {
            let rule = "{username: ci-bot, unless: {text: failed}, unless: {text: deploy}}";
            let finished = harness.run(&[command, &["--exclude", rule]].concat());

            finished.assert_code(2);
            assert!(finished.stderr.contains("unless"), "{}", finished.stderr);
            assert!(!harness.path(CONFIG).exists());
        }
    });
}
