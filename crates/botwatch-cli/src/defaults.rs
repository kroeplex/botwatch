//! `botwatch defaults`: setting what every source of a type falls back on. It loads the
//! config, replaces the settings given in the type's defaults, keeping the rest, and writes it
//! back atomically under a lock on its directory.

use std::path::PathBuf;

use anyhow::Context;
use anyhow::bail;
use botwatch::config::Config;
use botwatch::config::Defaults;
use botwatch::files;
use botwatch::gcp_iam::GcpIamDefaults;
use botwatch::github::GitHubDefaults;
use botwatch::pubsub::PubsubDefaults;
use botwatch::yaml;
use serde_json::Map;
use serde_json::Value;

use crate::edit;

/// Set the defaults for every source of a type, unless a source sets its own. The options
/// given replace those settings, and the rest are kept.
#[derive(clap::Args, Debug)]
pub struct DefaultsArgs {
    /// A YAML (or JSON) file naming the sources to watch.
    #[arg(long)]
    config: PathBuf,

    /// The kind of source.
    #[arg(value_name = "TYPE", value_parser = edit::SOURCE_TYPES)]
    kind: String,

    /// Drop the type's defaults before applying the options given.
    #[arg(long)]
    reset: bool,

    /// How often to poll, e.g. 15s.
    #[arg(long, value_name = "DURATION")]
    poll_interval: Option<String>,

    /// Hold what a source finds, and report it this long after the first, e.g. 60s.
    #[arg(long, value_name = "DURATION")]
    delay: Option<String>,

    /// Command polls only: how long the command may run before it's stopped.
    #[arg(long, value_name = "DURATION")]
    timeout: Option<String>,

    /// Report a source that has had no events for this long, such as 3d.
    #[arg(long, value_name = "DURATION")]
    quiet_after: Option<String>,

    /// Pub/Sub only: the largest payload decoded.
    #[arg(long, value_name = "BYTES")]
    max_message: Option<u64>,

    /// Slack only: how often to poll while active.
    #[arg(long, value_name = "DURATION")]
    active_poll_interval: Option<String>,

    /// Slack only: how long a conversation stays active after a message.
    #[arg(long, value_name = "DURATION")]
    active_window: Option<String>,

    /// Slack only: how long after a message's posting an edit to it is reported.
    #[arg(long, value_name = "DURATION")]
    edit_window: Option<String>,

    /// Slack only: have each top level discover threads.
    #[arg(long, overrides_with = "no_discover_threads")]
    discover_threads: bool,

    /// Slack only: have no top level discover threads.
    #[arg(long, overrides_with = "discover_threads")]
    no_discover_threads: bool,

    /// Slack and GitHub only: skip matching events, as a YAML mapping; repeatable.
    #[arg(long, value_name = "RULE")]
    exclude: Vec<String>,
}

/// The settings the options give, by name.
fn given_settings(args: &DefaultsArgs) -> anyhow::Result<Map<String, Value>> {
    let mut settings = Map::new();

    let durations = [
        ("poll_interval", &args.poll_interval),
        ("delay", &args.delay),
        ("timeout", &args.timeout),
        ("active_poll_interval", &args.active_poll_interval),
        ("active_window", &args.active_window),
        ("edit_window", &args.edit_window),
        ("quiet_after", &args.quiet_after),
    ];

    for (name, value) in durations {
        if let Some(value) = value {
            settings.insert(name.to_owned(), Value::String(value.clone()));
        }
    }

    if let Some(max_message) = args.max_message {
        settings.insert("max_message".to_owned(), max_message.into());
    }

    if args.discover_threads || args.no_discover_threads {
        settings.insert(
            "discover_threads".to_owned(),
            Value::Bool(args.discover_threads),
        );
    }

    if !args.exclude.is_empty() {
        let rules: Result<Vec<Value>, yaml::YamlError> =
            args.exclude.iter().map(|rule| yaml::parse(rule)).collect();

        settings.insert("exclude".to_owned(), Value::Array(rules?));
    }

    Ok(settings)
}

/// `existing`'s settings, unless reset, with `given` over them.
fn merged(existing: &Value, given: Map<String, Value>, is_reset: bool) -> Value {
    let mut settings = match existing {
        Value::Object(settings) if !is_reset => settings.clone(),
        _ => Map::new(),
    };

    settings.extend(given);

    Value::Object(settings)
}

/// `defaults` with the type `kind`'s replaced by `settings`, which must fit it.
fn with_type_defaults(
    defaults: &Defaults,
    kind: &str,
    settings: Value,
) -> anyhow::Result<Defaults> {
    let updated = match kind {
        "slack" => Defaults {
            slack: Some(serde_json::from_value(settings)?),
            ..defaults.clone()
        },
        "file" => Defaults {
            file: Some(serde_json::from_value(settings)?),
            ..defaults.clone()
        },
        "git" => Defaults {
            git: Some(serde_json::from_value(settings)?),
            ..defaults.clone()
        },
        "command" => Defaults {
            command: Some(serde_json::from_value(settings)?),
            ..defaults.clone()
        },
        "github" => Defaults {
            github: Some(serde_json::from_value::<GitHubDefaults>(settings)?),
            ..defaults.clone()
        },
        "pubsub" => Defaults {
            pubsub: Some(serde_json::from_value::<PubsubDefaults>(settings)?),
            ..defaults.clone()
        },
        "gcp_iam" => Defaults {
            gcp_iam: Some(serde_json::from_value::<GcpIamDefaults>(settings)?),
            ..defaults.clone()
        },
        other => bail!("{other} sources aren't supported yet"),
    };

    Ok(updated)
}

/// The type `kind`'s defaults as a config writes them, `{}` for none.
fn written(defaults: &Defaults, kind: &str) -> anyhow::Result<Value> {
    let value = match kind {
        "slack" => serde_json::to_value(defaults.slack.clone().unwrap_or_default())?,
        "file" => serde_json::to_value(defaults.file.clone().unwrap_or_default())?,
        "git" => serde_json::to_value(defaults.git.clone().unwrap_or_default())?,
        "command" => serde_json::to_value(defaults.command.clone().unwrap_or_default())?,
        "github" => serde_json::to_value(defaults.github.clone().unwrap_or_default())?,
        "pubsub" => serde_json::to_value(defaults.pubsub.clone().unwrap_or_default())?,
        "gcp_iam" => serde_json::to_value(defaults.gcp_iam.clone().unwrap_or_default())?,
        other => bail!("{other} sources aren't supported yet"),
    };

    Ok(value)
}

/// Sets the defaults `args` give, and says whether that `updated` or left `unchanged` them.
fn set_defaults(args: &DefaultsArgs) -> anyhow::Result<&'static str> {
    let _lock = files::lock_directory(&args.config)
        .with_context(|| format!("locking the config {}", args.config.display()))?;

    let config = if args.config.exists() {
        Config::load(&args.config)
            .with_context(|| format!("bad config {}", args.config.display()))?
    } else {
        Config::default()
    };

    let defaults = config.defaults.clone().unwrap_or_default();
    let existing = written(&defaults, &args.kind)?;

    let settings = merged(&existing, given_settings(args)?, args.reset);
    let updated = with_type_defaults(&defaults, &args.kind, settings).context("bad defaults")?;

    let status = if written(&updated, &args.kind)? == existing {
        "unchanged"
    } else {
        let edited = Config {
            defaults: Some(updated),
            ..config
        };

        edited
            .save(&args.config)
            .with_context(|| format!("saving the config {}", args.config.display()))?;

        "updated"
    };

    Ok(status)
}

/// Runs `botwatch defaults`.
pub fn defaults(args: DefaultsArgs) -> anyhow::Result<()> {
    let status = set_defaults(&args)?;
    println!("{status} defaults for {}", args.kind);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use clap::Parser;

    #[derive(Parser)]
    struct Command {
        #[command(flatten)]
        args: DefaultsArgs,
    }

    fn args(config: &std::path::Path, line: &str) -> DefaultsArgs {
        let config = config.to_string_lossy().into_owned();
        let words = ["botwatch".to_owned(), "--config".to_owned(), config]
            .into_iter()
            .chain(line.split_whitespace().map(str::to_owned));

        Command::parse_from(words).args
    }

    #[test]
    fn set_defaults_keeps_those_not_given_and_reset_drops_them() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("watch.yaml");

        let set = set_defaults(&args(&config, "file --poll-interval 10s --delay 30s")).unwrap();
        let kept = set_defaults(&args(&config, "file --delay 30s")).unwrap();
        set_defaults(&args(&config, "file --reset --quiet-after 3d")).unwrap();

        let written = Config::load(&config)
            .unwrap()
            .defaults
            .unwrap()
            .file
            .unwrap();
        assert_eq!(set, "updated");
        assert_eq!(kept, "unchanged");
        assert_eq!(
            serde_json::to_value(written).unwrap(),
            serde_json::json!({"quiet_after": "72h"})
        );
    }

    #[test]
    fn set_defaults_sets_slacks_rules_and_thread_discovery() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("watch.yaml");

        let set = set_defaults(&args(
            &config,
            r#"slack --discover-threads --edit-window 5m --exclude {"user":"U0123BOT"}"#,
        ))
        .unwrap();

        let written = Config::load(&config)
            .unwrap()
            .defaults
            .unwrap()
            .slack
            .unwrap();

        assert_eq!(set, "updated");
        assert_eq!(
            serde_json::to_value(written).unwrap(),
            serde_json::json!({
                "exclude": [{"user": "U0123BOT"}],
                "edit_window": "5m",
                "discover_threads": true,
            })
        );
    }

    #[test]
    fn set_defaults_refuses_a_setting_its_type_does_not_take() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("watch.yaml");

        let refused = set_defaults(&args(&config, "command --max-message 1024"));

        assert!(refused.is_err());
        assert!(!config.exists());
    }
}
