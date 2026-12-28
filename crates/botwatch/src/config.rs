//! The config: the sources to watch, the run's two clocks, and what acknowledges its output.
//! It's read from YAML, or from JSON for a path ending in `.json`, and keeps just the
//! settings given, as written, so a config edited by a command is written back as it was.
//! Each source's settings, and each type's defaults, are its type's to read, through
//! [`crate::registry`]. Its YAML is read and written as [`crate::yaml`] has it.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde::de::DeserializeOwned;
use serde_json::Map;
use serde_json::Value;

use crate::duration::Span;
use crate::settings;
use crate::settings::InvalidSetting;
use crate::source::BoxError;
use crate::source::SourceError;
use crate::token;
use crate::token::TokenCommands;
use crate::yaml;
use crate::yaml::YamlError;

/// How long a run waits for its first event, unless the config sets it.
pub const DEFAULT_QUIET_TIMEOUT: Duration = Duration::from_secs(20 * 60);

/// How much longer a run collects events after its first, unless the config sets it.
pub const DEFAULT_LINGER: Duration = Duration::from_secs(5);

/// Why a config couldn't be read, written or built.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The file couldn't be read or written.
    #[error("{}", path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },

    /// It isn't YAML for a config.
    #[error(transparent)]
    Yaml(#[from] YamlError),

    /// It isn't JSON for a config, or a source's settings aren't its type's.
    #[error(transparent)]
    Json(#[from] serde_json::Error),

    /// A setting is outside the values it takes.
    #[error(transparent)]
    Invalid(#[from] InvalidSetting),

    /// No type is registered for a source's or a default's `type`.
    #[error("no source type {0} is registered")]
    Unregistered(String),

    /// A source couldn't be built, such as from a stored state its type can't read.
    #[error("{key}")]
    Source {
        key: String,

        #[source]
        error: SourceError,
    },

    /// A type couldn't build its sources, as its own error says, such as a client it couldn't
    /// create.
    #[error("building the {kind} sources")]
    Type {
        kind: String,

        #[source]
        error: BoxError,
    },
}

/// What acknowledges a run's output.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ack {
    /// The caller, naming the last record it handled as it starts its next run, with `--ack`.
    #[default]
    Explicit,

    /// The run's own normal end.
    Exit,
}

/// A source as a config writes it: an object tagged with its `type`, whose other settings
/// only its type reads.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceConfig {
    kind: String,
    settings: Map<String, Value>,
}

impl SourceConfig {
    /// A source of the type `kind`, with `settings`, less any `type` among them.
    pub fn new(kind: &str, mut settings: Map<String, Value>) -> Self {
        settings.remove("type");

        Self {
            kind: kind.to_owned(),
            settings,
        }
    }

    /// Its `type`.
    pub fn kind(&self) -> &str {
        &self.kind
    }

    /// Its settings, as written, without its `type`.
    pub fn settings(&self) -> &Map<String, Value> {
        &self.settings
    }

    /// Its `start_after`, as written, if it has one: null leaves it out.
    pub fn start_after(&self) -> Option<&Value> {
        self.settings
            .get("start_after")
            .filter(|start_after| !start_after.is_null())
    }

    /// Its settings read as `T`, as its type reads them.
    pub fn read<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_value(Value::Object(self.settings.clone()))
    }
}

impl Serialize for SourceConfig {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let kind = Value::String(self.kind.clone());

        let fields = std::iter::once(("type", &kind)).chain(
            self.settings
                .iter()
                .map(|(name, value)| (name.as_str(), value)),
        );

        serializer.collect_map(fields)
    }
}

impl<'de> Deserialize<'de> for SourceConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut settings: Map<String, Value> = Map::deserialize(deserializer)?;

        match settings.remove("type") {
            Some(Value::String(kind)) => Ok(Self { kind, settings }),
            _ => Err(serde::de::Error::custom(
                "a source needs its type, such as `type: file`",
            )),
        }
    }
}

/// The `type` that reads a config's `doorbell`: Pub/Sub's, whose engine the doorbell runs on.
pub const DOORBELL_TYPE: &str = "pubsub";

/// What one run watches, how long it waits, and what acknowledges its output. Each setting
/// is `None` unless given.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_timeout: Option<Span>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linger: Option<Span>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ack: Option<Ack>,

    /// The commands that print the types' tokens, by `type`, as written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Value>,

    /// Settings for every source of a type, by `type`, each as written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defaults: Option<Map<String, Value>>,

    /// The `doorbell`, as written, which the Pub/Sub type reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doorbell: Option<Value>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<SourceConfig>>,
}

/// Whether `path` names a JSON config rather than a YAML one.
pub(crate) fn is_json(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "json")
}

impl Config {
    /// How long a run waits for its first event.
    pub fn quiet_timeout(&self) -> Duration {
        self.quiet_timeout
            .map_or(DEFAULT_QUIET_TIMEOUT, |Span(duration)| duration)
    }

    /// How much longer a run collects events after its first.
    pub fn linger(&self) -> Duration {
        self.linger
            .map_or(DEFAULT_LINGER, |Span(duration)| duration)
    }

    /// What acknowledges a run's output.
    pub fn ack(&self) -> Ack {
        self.ack.unwrap_or_default()
    }

    /// The sources in the select.
    pub fn sources(&self) -> &[SourceConfig] {
        self.sources.as_deref().unwrap_or_default()
    }

    /// This config with its sources replaced by `sources`.
    pub(crate) fn with_sources(&self, sources: Vec<SourceConfig>) -> Self {
        Self {
            sources: Some(sources),
            ..self.clone()
        }
    }

    /// The commands that print the types' tokens, by `type`, for the types that have one.
    pub fn token_commands(&self) -> Result<TokenCommands, InvalidSetting> {
        self.tokens
            .as_ref()
            .map_or_else(|| Ok(TokenCommands::new()), token::read_commands)
    }

    /// The defaults the config gives every source of the type `kind`, as written, if any.
    pub fn defaults_of(&self, kind: &str) -> Option<&Value> {
        self.defaults.as_ref()?.get(kind)
    }

    /// This config with the defaults of the type `kind` replaced by `defaults`.
    pub fn with_defaults(&self, kind: &str, defaults: Value) -> Self {
        let mut by_type = self.defaults.clone().unwrap_or_default();
        by_type.insert(kind.to_owned(), defaults);

        Self {
            defaults: Some(by_type),
            ..self.clone()
        }
    }

    /// Parses a config, as JSON or YAML, and checks the settings that are its own, leaving
    /// its sources and defaults to their types.
    pub(crate) fn parse(text: &str, is_json: bool) -> Result<Self, ConfigError> {
        let config: Self = if is_json {
            serde_json::from_str(text)?
        } else {
            serde_json::from_value(yaml::parse_merged(text)?)?
        };

        settings::check_positive("quiet_timeout", config.quiet_timeout)?;

        Ok(config)
    }

    /// The config as YAML, or JSON, with just the settings that were given.
    pub(crate) fn to_text(&self, is_json: bool) -> Result<String, ConfigError> {
        let text = if is_json {
            serde_json::to_string_pretty(self)? + "\n"
        } else {
            yaml::to_string(self)?
        };

        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const YAML: &str = r#"
quiet_timeout: 55m
ack: exit
defaults:
  file:
    delay: 30s
sources:
  - type: file
    path: /home/me/.claude/projects/session.jsonl
    include:
      - type: assistant
        isSidechain: false
    fields: [message.role]
  - type: command
    name: ci-status
    argv: [gh, run, list, --limit, '1']
    poll_interval: 2m
"#;

    #[test]
    fn parse_reads_a_yaml_config() {
        let config = Config::parse(YAML, false).unwrap();

        let kinds: Vec<&str> = config.sources().iter().map(SourceConfig::kind).collect();
        assert_eq!(config.quiet_timeout(), Duration::from_secs(55 * 60));
        assert_eq!(config.linger(), DEFAULT_LINGER);
        assert_eq!(config.ack(), Ack::Exit);
        assert_eq!(kinds, ["file", "command"]);
        assert_eq!(
            config.defaults_of("file"),
            Some(&serde_json::json!({"delay": "30s"}))
        );
    }

    #[test]
    fn start_after_takes_null_as_left_out() {
        let config = Config::parse(
            "sources: [{start_after: null}, {start_after: ''}, {start_after: a}, {}]"
                .replace('{', "{type: file, path: /var/log/app.jsonl, ")
                .as_str(),
            false,
        )
        .unwrap();

        let starts: Vec<Option<&Value>> = config
            .sources()
            .iter()
            .map(SourceConfig::start_after)
            .collect();

        assert_eq!(
            starts,
            [
                None,
                Some(&serde_json::json!("")),
                Some(&serde_json::json!("a")),
                None
            ]
        );
    }

    #[test]
    fn to_text_writes_the_settings_as_they_were_written() {
        let config = Config::parse(YAML, false).unwrap();

        let text = config.to_text(true).unwrap();
        let document: Value = serde_json::from_str(&text).unwrap();

        let expected = serde_json::json!({
            "quiet_timeout": "55m",
            "ack": "exit",
            "defaults": {"file": {"delay": "30s"}},
            "sources": [
                {
                    "type": "file",
                    "path": "/home/me/.claude/projects/session.jsonl",
                    "include": [{"type": "assistant", "isSidechain": false}],
                    "fields": ["message.role"],
                },
                {
                    "type": "command",
                    "name": "ci-status",
                    "argv": ["gh", "run", "list", "--limit", "1"],
                    "poll_interval": "2m",
                },
            ],
        });
        assert_eq!(document, expected);
    }

    #[test]
    fn parse_refuses_an_untyped_source_an_unknown_setting_and_a_zero_quiet_timeout() {
        let untyped = r#"{"sources": [{"path": "/var/log/app.jsonl"}]}"#;
        let unknown = r#"{"quiet_timeout": "5m", "lingering": "5s"}"#;
        let zero = r#"{"quiet_timeout": "0s"}"#;

        assert!(Config::parse(untyped, true).is_err());
        assert!(Config::parse(unknown, true).is_err());
        assert!(Config::parse(zero, true).is_err());
    }

    #[test]
    fn source_config_reads_its_settings_without_its_type() {
        let settings = serde_json::json!({"type": "command", "name": "ci-status"});
        let Value::Object(settings) = settings else {
            panic!("not an object");
        };

        let source = SourceConfig::new("file", settings);
        let read: Map<String, Value> = source.read().unwrap();

        assert_eq!(source.kind(), "file");
        assert_eq!(read, *source.settings());
        assert_eq!(
            serde_json::to_value(&source).unwrap(),
            serde_json::json!({"type": "file", "name": "ci-status"})
        );
    }

    #[test]
    fn with_defaults_replaces_the_types_defaults_only() {
        let config = Config::parse(YAML, false).unwrap();

        let updated = config.with_defaults("command", serde_json::json!({"timeout": "10s"}));

        assert_eq!(
            updated.defaults,
            serde_json::from_value(serde_json::json!({
                "file": {"delay": "30s"},
                "command": {"timeout": "10s"},
            }))
            .unwrap()
        );
    }

    #[test]
    fn parse_keeps_the_doorbell_as_written() {
        let doorbell = r#"
doorbell:
  poll_interval: 10m
  pubsub:
    subscription: projects/my-project/subscriptions/botwatch-me
"#;

        let config = Config::parse(doorbell, false).unwrap();

        assert_eq!(config.doorbell.as_ref().unwrap()["poll_interval"], "10m");
        assert_eq!(config.sources(), []);
        assert_eq!(config.sources, None);
    }
}
