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

/// The `type` of the ring source, the doorbell, among a config's `sources`: a Pub/Sub entry
/// that rings, or sets its safety net, which only a ring source takes.
pub const RING_TYPE: &str = "pubsub";

/// The settings only a ring source takes, which make a Pub/Sub entry one.
const RING_SETTINGS: [&str; 2] = ["rings", "safety_net"];

/// The message for a config with more than one ring source.
const ONE_RING: &str =
    "more than one ring source, counting the doorbell key: a config has at most one";

/// Whether `source` is the ring source rather than a source in the select.
fn is_ring(source: &SourceConfig) -> bool {
    source.kind() == RING_TYPE
        && RING_SETTINGS
            .iter()
            .any(|setting| source.settings().contains_key(*setting))
}

/// A config as its file holds it, the ring source among its sources.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quiet_timeout: Option<Span>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    linger: Option<Span>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    ack: Option<Ack>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    defaults: Option<Map<String, Value>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    doorbell: Option<Value>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    sources: Option<Vec<SourceConfig>>,
}

/// The ring source's entry in `sources`, as written, and how many sources come before it, so
/// that a config writes it back where it was.
#[derive(Clone, Debug, PartialEq)]
pub struct RingEntry {
    pub position: usize,
    pub ring: SourceConfig,
}

/// What one run watches, how long it waits, and what acknowledges its output. Each setting
/// is `None` unless given.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(try_from = "ConfigFile", into = "ConfigFile")]
pub struct Config {
    pub quiet_timeout: Option<Span>,
    pub linger: Option<Span>,
    pub ack: Option<Ack>,

    /// Settings for every source of a type, by `type`, each as written.
    pub defaults: Option<Map<String, Value>>,

    /// The top-level `doorbell`, as written: shorthand for a ring source, which the Pub/Sub
    /// type reads.
    pub doorbell: Option<Value>,

    /// The sources in the select: every entry in `sources` but the ring source.
    pub sources: Option<Vec<SourceConfig>>,

    /// The ring source, if it's an entry in `sources`, which the Pub/Sub type reads.
    pub ring_entry: Option<RingEntry>,
}

impl TryFrom<ConfigFile> for Config {
    type Error = InvalidSetting;

    fn try_from(file: ConfigFile) -> Result<Self, InvalidSetting> {
        let mut sources = Vec::new();
        let mut rings = Vec::new();

        for source in file.sources.iter().flatten() {
            if is_ring(source) {
                rings.push(RingEntry {
                    position: sources.len(),
                    ring: source.clone(),
                });
            } else {
                sources.push(source.clone());
            }
        }

        if rings.len() + usize::from(file.doorbell.is_some()) > 1 {
            return Err(InvalidSetting(ONE_RING.to_owned()));
        }

        Ok(Self {
            quiet_timeout: file.quiet_timeout,
            linger: file.linger,
            ack: file.ack,
            defaults: file.defaults,
            doorbell: file.doorbell,
            sources: file.sources.map(|_entries| sources),
            ring_entry: rings.pop(),
        })
    }
}

impl From<Config> for ConfigFile {
    fn from(config: Config) -> Self {
        let is_listed = config.sources.is_some() || config.ring_entry.is_some();
        let mut entries = config.sources.unwrap_or_default();

        if let Some(entry) = config.ring_entry {
            let position = entry.position.min(entries.len());
            entries.insert(position, entry.ring);
        }

        Self {
            quiet_timeout: config.quiet_timeout,
            linger: config.linger,
            ack: config.ack,
            defaults: config.defaults,
            doorbell: config.doorbell,
            sources: is_listed.then_some(entries),
        }
    }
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

    /// This config with its sources replaced by `sources`, keeping the ring source where it
    /// was among those that stay: after as many of them as of the sources it came after,
    /// `kept_before`.
    pub(crate) fn with_sources(&self, sources: Vec<SourceConfig>, kept_before: usize) -> Self {
        let ring_entry = self.ring_entry.as_ref().map(|entry| RingEntry {
            position: kept_before,
            ring: entry.ring.clone(),
        });

        Self {
            sources: Some(sources),
            ring_entry,
            ..self.clone()
        }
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
            yaml::from_str(text)?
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
    fn parse_keeps_a_ring_entry_out_of_the_select_and_writes_it_back_in_place() {
        let yaml = r#"
sources:
  - type: file
    path: /var/log/app.jsonl
  - type: pubsub
    subscription: projects/my-project/subscriptions/botwatch-me
    rings: slack
  - type: file
    path: /var/log/other.jsonl
"#;

        let config = Config::parse(yaml, false).unwrap();
        let without_first = config.with_sources(config.sources()[1..].to_vec(), 0);

        let written: Value = serde_json::from_str(&without_first.to_text(true).unwrap()).unwrap();
        let kinds: Vec<&str> = config.sources().iter().map(SourceConfig::kind).collect();
        assert_eq!(kinds, ["file", "file"]);
        assert_eq!(config.ring_entry.map(|entry| entry.position), Some(1));
        assert_eq!(
            written["sources"],
            serde_json::json!([
                {"type": "pubsub", "subscription": "projects/my-project/subscriptions/botwatch-me", "rings": "slack"},
                {"type": "file", "path": "/var/log/other.jsonl"},
            ])
        );
    }

    #[test]
    fn parse_keeps_the_doorbell_key_and_refuses_two_ring_sources() {
        let doorbell = r#"
doorbell:
  poll_interval: 10m
  pubsub:
    subscription: projects/my-project/subscriptions/botwatch-me
"#;
        let two = format!(
            "{doorbell}sources:\n  - {{type: pubsub, subscription: projects/my-project/subscriptions/other, rings: slack}}\n"
        );

        let config = Config::parse(doorbell, false).unwrap();

        assert_eq!(config.doorbell.as_ref().unwrap()["poll_interval"], "10m");
        assert_eq!(config.sources(), []);
        assert!(Config::parse(&two, false).is_err());
    }
}
