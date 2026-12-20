//! The config: the sources to watch, the run's two clocks, and what acknowledges its output.
//! It's read from YAML, or from JSON for a path ending in `.json`, and keeps just the
//! settings given, so a config edited by a command is written back as it was written.
//! Its YAML is read and written as [`crate::yaml`] has it.

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde_json::Map;
use serde_json::Value;

use crate::command;
use crate::command::CommandConfig;
use crate::command::CommandDefaults;
use crate::duration::Span;
use crate::file;
use crate::file::FileConfig;
use crate::files;
use crate::gcp_iam;
use crate::gcp_iam::GcpIamConfig;
use crate::gcp_iam::GcpIamDefaults;
use crate::git;
use crate::git::GitConfig;
use crate::github;
use crate::github::GitHubConfig;
use crate::github::GitHubDefaults;
use crate::pubsub;
use crate::pubsub::PubsubConfig;
use crate::pubsub::PubsubDefaults;
use crate::pubsub::rings::DoorbellConfig;
use crate::pubsub::rings::RingConfig;
use crate::settings;
use crate::settings::InvalidSetting;
use crate::settings::LocalDefaults;
use crate::slack;
use crate::slack::SlackConfig;
use crate::slack::SlackDefaults;
use crate::source::BoxSource;
use crate::source::SourceError;
use crate::yaml;
use crate::yaml::YamlError;

/// How long a run waits for its first event, unless the config sets it.
pub const DEFAULT_QUIET_TIMEOUT: Duration = Duration::from_secs(20 * 60);

/// How much longer a run collects events after its first, unless the config sets it.
pub const DEFAULT_LINGER: Duration = Duration::from_secs(5);

/// Why a config couldn't be read or written.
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

    /// It isn't JSON for a config.
    #[error(transparent)]
    Json(#[from] serde_json::Error),

    /// A setting is outside the values it takes.
    #[error(transparent)]
    Invalid(#[from] InvalidSetting),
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

/// Settings for every source of each type. The types not yet ported are kept as written.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Defaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack: Option<SlackDefaults>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github: Option<GitHubDefaults>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<LocalDefaults>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<LocalDefaults>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pubsub: Option<PubsubDefaults>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gcp_iam: Option<GcpIamDefaults>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<CommandDefaults>,
}

/// A source in the select.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SourceConfig {
    /// A Slack conversation's top level, or one of its threads.
    Slack(SlackConfig),

    /// The records appended to a JSON-lines file.
    File(FileConfig),

    /// The commits that land on a ref of a local repository.
    Git(GitConfig),

    /// The messages on a Pub/Sub subscription.
    Pubsub(PubsubConfig),

    /// The bindings in a Google Cloud resource's IAM policy.
    GcpIam(GcpIamConfig),

    /// A command's output.
    Command(CommandConfig),

    /// A pull request's comments, reviews, head, state and checks.
    #[serde(rename = "github")]
    GitHub(GitHubConfig),
}

impl SourceConfig {
    /// Its key, derived from what it watches, such as `file:/home/me/session.jsonl`.
    pub fn key(&self) -> String {
        match self {
            Self::Slack(source) => source.key(),
            Self::File(source) => source.key(),
            Self::Git(source) => source.key(),
            Self::Pubsub(source) => source.key(),
            Self::GcpIam(source) => source.key(),
            Self::Command(source) => source.key(),
            Self::GitHub(source) => source.key(),
        }
    }

    /// Its `type`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Slack(_) => slack::TYPE,
            Self::File(_) => file::TYPE,
            Self::Git(_) => git::TYPE,
            Self::Pubsub(_) => pubsub::TYPE,
            Self::GcpIam(_) => gcp_iam::TYPE,
            Self::Command(_) => command::TYPE,
            Self::GitHub(_) => github::TYPE,
        }
    }

    /// How long it can go quiet before it's reported, if ever.
    pub fn quiet_after(&self) -> Option<Duration> {
        let quiet_after = match self {
            Self::Slack(source) => source.quiet_after,
            Self::File(source) => source.quiet_after,
            Self::Git(source) => source.quiet_after,
            Self::Pubsub(source) => source.quiet_after,
            Self::GcpIam(source) => source.quiet_after,
            Self::Command(source) => source.quiet_after,
            Self::GitHub(source) => source.quiet_after,
        };

        quiet_after.map(|Span(duration)| duration)
    }

    /// Checks the settings serde can't.
    pub fn check(&self) -> Result<(), InvalidSetting> {
        match self {
            Self::Slack(source) => source.check(),
            Self::File(source) => source.check(),
            Self::Git(source) => source.check(),
            Self::Pubsub(source) => source.check(),
            Self::GcpIam(source) => source.check(),
            Self::Command(source) => source.check(),
            Self::GitHub(source) => source.check(),
        }
    }

    /// The source as it runs, with its type's defaults applied to the settings it leaves
    /// unset.
    pub fn resolve(&self, defaults: &Defaults) -> Self {
        match self {
            Self::Slack(source) => {
                Self::Slack(source.resolve(&defaults.slack.clone().unwrap_or_default()))
            }
            Self::File(source) => {
                Self::File(source.resolve(&defaults.file.clone().unwrap_or_default()))
            }
            Self::Git(source) => {
                Self::Git(source.resolve(&defaults.git.clone().unwrap_or_default()))
            }
            Self::Pubsub(source) => {
                Self::Pubsub(source.resolve(&defaults.pubsub.clone().unwrap_or_default()))
            }
            Self::GcpIam(source) => {
                Self::GcpIam(source.resolve(&defaults.gcp_iam.clone().unwrap_or_default()))
            }
            Self::Command(source) => {
                Self::Command(source.resolve(&defaults.command.clone().unwrap_or_default()))
            }
            Self::GitHub(source) => {
                Self::GitHub(source.resolve(&defaults.github.clone().unwrap_or_default()))
            }
        }
    }

    /// Its source, from its stored state, or with `once`, for one look, for a type whose
    /// sources are each built on their own. A command runs in `config_directory` unless it
    /// sets its own. A Slack, GitHub, Pub/Sub or `gcp_iam` source is built by its type,
    /// [`slack::SlackType`], [`github::GitHubType`], [`pubsub::PubsubType`] or
    /// [`gcp_iam::GcpIamType`], with the rest of its type's sources and their client.
    pub fn watch(
        &self,
        stored: Option<&Value>,
        once: bool,
        config_directory: &Path,
    ) -> Result<BoxSource, SourceError> {
        match self {
            Self::Slack(_) => Err(SourceError::Failed(
                "a Slack source is built with the rest of its type".into(),
            )),
            Self::File(source) => source.watch(stored, once),
            Self::Git(source) => source.watch(stored, once),
            Self::Command(source) => source.watch(stored, once, config_directory),
            Self::GitHub(_) => Err(SourceError::Failed(
                "a GitHub source is built by its type, with its client".into(),
            )),
            Self::Pubsub(_) | Self::GcpIam(_) => Err(SourceError::Failed(
                format!(
                    "a {} source is built by its type, with its client",
                    self.kind()
                )
                .into(),
            )),
        }
    }

    /// Where a stored state says the source is up to, for people.
    pub fn describe(&self, stored: &Value) -> Option<String> {
        match self {
            Self::Slack(_) => SlackConfig::describe(stored),
            Self::File(_) => FileConfig::describe(stored),
            Self::Git(_) => GitConfig::describe(stored),
            Self::Pubsub(_) => PubsubConfig::describe(stored),
            Self::GcpIam(_) => GcpIamConfig::describe(stored),
            Self::Command(_) => CommandConfig::describe(stored),
            Self::GitHub(_) => GitHubConfig::describe(stored),
        }
    }
}

/// An entry in a config's `sources`: a source, or the ring source, a `pubsub` entry that
/// rings, or sets `safety_net`, which only a ring source takes.
#[derive(Clone, Debug, PartialEq)]
enum SourceEntry {
    Source(Box<SourceConfig>),
    Ring(RingConfig),
}

impl<'de> Deserialize<'de> for SourceEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;

        let is_ring = value.get("type").and_then(Value::as_str) == Some(pubsub::TYPE)
            && (value.get("rings").is_some() || value.get("safety_net").is_some());

        let entry = match value {
            Value::Object(mut fields) if is_ring => {
                fields.remove("type");

                serde_json::from_value(Value::Object(fields)).map(Self::Ring)
            }
            value => serde_json::from_value(value).map(|source| Self::Source(Box::new(source))),
        };

        entry.map_err(serde::de::Error::custom)
    }
}

impl Serialize for SourceEntry {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Source(source) => source.serialize(serializer),
            Self::Ring(ring) => {
                let mut fields = Map::new();
                fields.insert("type".to_owned(), Value::String(pubsub::TYPE.to_owned()));

                if let Value::Object(ring) =
                    serde_json::to_value(ring).map_err(serde::ser::Error::custom)?
                {
                    fields.extend(ring);
                }

                fields.serialize(serializer)
            }
        }
    }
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
    defaults: Option<Defaults>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    doorbell: Option<DoorbellConfig>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    sources: Option<Vec<SourceEntry>>,
}

/// The ring source's entry in `sources`, and how many sources come before it, so that a
/// config writes it back where it was.
#[derive(Clone, Debug, PartialEq)]
pub struct RingEntry {
    pub position: usize,
    pub ring: RingConfig,
}

/// What one run watches, how long it waits, and what acknowledges its output. Each setting
/// is `None` unless given.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(try_from = "ConfigFile", into = "ConfigFile")]
pub struct Config {
    pub quiet_timeout: Option<Span>,
    pub linger: Option<Span>,
    pub ack: Option<Ack>,
    pub defaults: Option<Defaults>,

    /// The top-level `doorbell`, shorthand for a ring source.
    pub doorbell: Option<DoorbellConfig>,

    /// The sources in the select: every entry in `sources` but the ring source.
    pub sources: Option<Vec<SourceConfig>>,

    /// The ring source, if it's an entry in `sources`.
    pub ring_entry: Option<RingEntry>,
}

/// The message for a config with more than one ring source.
const ONE_RING: &str =
    "more than one ring source, counting the doorbell key: a config has at most one";

impl TryFrom<ConfigFile> for Config {
    type Error = InvalidSetting;

    fn try_from(file: ConfigFile) -> Result<Self, InvalidSetting> {
        let mut sources = Vec::new();
        let mut rings = Vec::new();

        for entry in file.sources.iter().flatten() {
            match entry {
                SourceEntry::Source(source) => sources.push(source.as_ref().clone()),
                SourceEntry::Ring(ring) => rings.push(RingEntry {
                    position: sources.len(),
                    ring: ring.clone(),
                }),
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
        let mut entries: Vec<SourceEntry> = config
            .sources
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|source| SourceEntry::Source(Box::new(source)))
            .collect();

        if let Some(entry) = &config.ring_entry {
            let position = entry.position.min(entries.len());
            entries.insert(position, SourceEntry::Ring(entry.ring.clone()));
        }

        let is_listed = config.sources.is_some() || config.ring_entry.is_some();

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

/// The keys of `sources` that appear more than once, sorted.
fn duplicate_keys(sources: &[SourceConfig]) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut duplicates = BTreeSet::new();

    for key in sources.iter().map(SourceConfig::key) {
        if !seen.insert(key.clone()) {
            duplicates.insert(key);
        }
    }

    duplicates
}

/// Whether `path` names a JSON config rather than a YAML one.
fn is_json(path: &Path) -> bool {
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

    /// The ring source, the doorbell: the entry in `sources` that rings, or the one the
    /// `doorbell` key stands for, if either.
    pub fn ring(&self) -> Option<RingConfig> {
        let entry = self.ring_entry.as_ref().map(|entry| entry.ring.clone());

        entry.or_else(|| self.doorbell.as_ref().map(DoorbellConfig::to_ring))
    }

    /// Checks the ring source: its settings, and that no source shares its subscription,
    /// since they'd split its messages.
    fn check_ring(&self) -> Result<(), InvalidSetting> {
        if let Some(doorbell) = &self.doorbell {
            doorbell.check()?;
        }

        match self.ring() {
            Some(ring) if self.find(&pubsub::key(&ring.subscription)).is_some() => {
                Err(InvalidSetting(format!(
                    "{} is both the doorbell and a source: each needs a subscription of its own",
                    ring.subscription
                )))
            }
            Some(ring) => ring.check(),
            None => Ok(()),
        }
    }

    /// Checks what serde can't: positive timeouts, each source's settings, and no source
    /// watched twice.
    pub fn check(&self) -> Result<(), InvalidSetting> {
        settings::check_positive("quiet_timeout", self.quiet_timeout)?;
        self.check_ring()?;

        for source in self.sources() {
            source.check()?;
            source
                .resolve(&self.defaults.clone().unwrap_or_default())
                .check()?;
        }

        let duplicates = duplicate_keys(self.sources());

        if duplicates.is_empty() {
            Ok(())
        } else {
            let listed: Vec<String> = duplicates.into_iter().collect();

            Err(InvalidSetting(format!(
                "sources watched twice: {}",
                listed.join(", ")
            )))
        }
    }

    /// `source` as it runs, with its type's defaults applied.
    pub fn resolve(&self, source: &SourceConfig) -> SourceConfig {
        source.resolve(&self.defaults.clone().unwrap_or_default())
    }

    /// The source with `key`, if it's watched.
    pub fn find(&self, key: &str) -> Option<&SourceConfig> {
        self.sources().iter().find(|source| source.key() == key)
    }

    /// This config with `source` added, or replacing the one with its key in place.
    pub fn with_source(&self, source: SourceConfig) -> Self {
        let key = source.key();
        let mut sources = self.sources().to_vec();

        match sources.iter_mut().find(|existing| existing.key() == key) {
            Some(existing) => *existing = source,
            None => sources.push(source),
        }

        Self {
            sources: Some(sources),
            ..self.clone()
        }
    }

    /// This config without the sources whose keys are in `keys`. The ring source stays where
    /// it was among the sources left.
    pub fn without(&self, keys: &BTreeSet<String>) -> Self {
        let is_kept = |source: &&SourceConfig| !keys.contains(&source.key());

        let sources = self.sources().iter().filter(is_kept).cloned().collect();

        let ring_entry = self.ring_entry.as_ref().map(|entry| RingEntry {
            position: self.sources()[..entry.position.min(self.sources().len())]
                .iter()
                .filter(is_kept)
                .count(),
            ring: entry.ring.clone(),
        });

        Self {
            sources: Some(sources),
            ring_entry,
            ..self.clone()
        }
    }

    /// Parses and checks a config, as JSON or YAML.
    pub fn parse(text: &str, is_json: bool) -> Result<Self, ConfigError> {
        let config: Self = if is_json {
            serde_json::from_str(text)?
        } else {
            yaml::from_str(text)?
        };

        config.check()?;

        Ok(config)
    }

    /// The config as YAML, or JSON, with just the settings that were given.
    pub fn to_text(&self, is_json: bool) -> Result<String, ConfigError> {
        let text = if is_json {
            serde_json::to_string_pretty(self)? + "\n"
        } else {
            yaml::to_string(self)?
        };

        Ok(text)
    }

    /// Reads a config file: JSON when `path` ends in `.json`, and YAML otherwise.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;

        Self::parse(&text, is_json(path))
    }

    /// Writes the config atomically, as JSON when `path` ends in `.json` and as YAML
    /// otherwise, once it reads back as itself.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let text = self.to_text(is_json(path))?;
        Self::parse(&text, is_json(path))?;

        files::write_atomically(path, &text).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })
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

        let keys: Vec<String> = config.sources().iter().map(SourceConfig::key).collect();
        assert_eq!(config.quiet_timeout(), Duration::from_secs(55 * 60));
        assert_eq!(config.linger(), DEFAULT_LINGER);
        assert_eq!(config.ack(), Ack::Exit);
        assert_eq!(
            keys,
            [
                "file:/home/me/.claude/projects/session.jsonl",
                "command:ci-status"
            ]
        );
    }

    #[test]
    fn to_text_keeps_just_the_settings_given() {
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
                    "include": [{"isSidechain": "false", "type": "assistant"}],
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
    fn resolve_applies_the_type_defaults_to_unset_settings() {
        let config = Config::parse(YAML, false).unwrap();

        let resolved = config.resolve(&config.sources()[0]);

        let SourceConfig::File(resolved) = resolved else {
            panic!("not a file source");
        };
        assert_eq!(resolved.delay, Some(Span(Duration::from_secs(30))));
    }

    #[test]
    fn parse_refuses_a_source_watched_twice_and_an_unknown_setting() {
        let twice = r#"{"sources": [
            {"type": "file", "path": "/var/log/app.jsonl"},
            {"type": "file", "path": "/var/log//app.jsonl"}
        ]}"#;
        let unknown = r#"{"quiet_timeout": "5m", "lingering": "5s"}"#;

        assert!(Config::parse(twice, true).is_err());
        assert!(Config::parse(unknown, true).is_err());
    }

    #[test]
    fn with_source_replaces_in_place_and_without_removes() {
        let config = Config::parse(YAML, false).unwrap();
        let replacement: SourceConfig = serde_json::from_value(serde_json::json!({
            "type": "file",
            "path": "/home/me/.claude/projects/session.jsonl",
        }))
        .unwrap();

        let replaced = config.with_source(replacement.clone());
        let removed = config.without(&BTreeSet::from(["command:ci-status".to_owned()]));

        assert_eq!(replaced.sources()[0], replacement);
        assert_eq!(replaced.sources().len(), 2);
        assert_eq!(removed.sources().len(), 1);
    }

    const RINGING: &str = r#"
doorbell:
  poll_interval: 10m
  pubsub:
    topic: projects/app-project/topics/slack-doorbells
    subscription: projects/my-project/subscriptions/botwatch-me
"#;

    #[test]
    fn parse_reads_pubsub_and_gcp_iam_sources_with_their_defaults() {
        let yaml = r#"
defaults:
  pubsub: {delay: 30s}
  gcp_iam: {poll_interval: 5m}
sources:
  - type: pubsub
    subscription: projects/my-project/subscriptions/alerts
  - type: gcp_iam
    resource: buckets/my-bucket
    member: user:alice@example.com
"#;

        let config = Config::parse(yaml, false).unwrap();

        let keys: Vec<String> = config.sources().iter().map(SourceConfig::key).collect();
        let SourceConfig::Pubsub(pubsub) = config.resolve(&config.sources()[0]) else {
            panic!("not a Pub/Sub source");
        };
        assert_eq!(
            keys,
            [
                "pubsub:projects/my-project/subscriptions/alerts",
                "gcp_iam:buckets/my-bucket#user:alice@example.com"
            ]
        );
        assert_eq!(pubsub.delay, Some(Span(Duration::from_secs(30))));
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
        let without_first = config.without(&BTreeSet::from(["file:/var/log/app.jsonl".to_owned()]));

        let written: Value = serde_json::from_str(&without_first.to_text(true).unwrap()).unwrap();
        assert_eq!(config.sources().len(), 2);
        assert_eq!(
            config.ring().map(|ring| ring.subscription),
            Some("projects/my-project/subscriptions/botwatch-me".to_owned())
        );
        assert_eq!(
            written["sources"],
            serde_json::json!([
                {"type": "pubsub", "subscription": "projects/my-project/subscriptions/botwatch-me", "rings": "slack"},
                {"type": "file", "path": "/var/log/other.jsonl"},
            ])
        );
    }

    #[test]
    fn parse_takes_the_doorbell_key_as_the_ring_source() {
        let config = Config::parse(RINGING, false).unwrap();

        let ring = config.ring().unwrap();
        assert_eq!(
            ring.topic.as_deref(),
            Some("projects/app-project/topics/slack-doorbells")
        );
        assert_eq!(ring.safety_net, Some(Span(Duration::from_secs(600))));
        assert_eq!(config.sources(), []);
    }

    #[test]
    fn parse_refuses_two_ring_sources_and_a_shared_subscription() {
        let two = format!(
            "{RINGING}sources:\n  - {{type: pubsub, subscription: projects/my-project/subscriptions/other, rings: slack}}\n"
        );
        let shared = format!(
            "{RINGING}sources:\n  - {{type: pubsub, subscription: projects/my-project/subscriptions/botwatch-me}}\n"
        );

        assert!(Config::parse(&two, false).is_err());
        assert!(Config::parse(&shared, false).is_err());
    }

    #[test]
    fn parse_takes_a_null_topic_or_member_as_none() {
        let yaml = r#"
sources:
  - {type: pubsub, subscription: projects/my-project/subscriptions/alerts, topic: null}
  - {type: gcp_iam, resource: projects/my-project, member: null}
  - {type: pubsub, subscription: projects/my-project/subscriptions/botwatch-me, rings: slack, topic: null}
"#;

        let config = Config::parse(yaml, false).unwrap();

        let keys: Vec<String> = config.sources().iter().map(SourceConfig::key).collect();
        assert_eq!(
            keys,
            [
                "pubsub:projects/my-project/subscriptions/alerts",
                "gcp_iam:projects/my-project"
            ]
        );
        assert_eq!(config.ring().unwrap().topic, None);
    }
}
