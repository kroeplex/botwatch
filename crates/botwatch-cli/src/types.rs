//! The source types this botwatch knows of: the closed set it registers with the library,
//! and each source read as its type reads it, for the editing commands and `show`.

use botwatch::command;
use botwatch::command::CommandConfig;
use botwatch::command::CommandType;
use botwatch::config::Config;
use botwatch::config::ConfigError;
use botwatch::config::SourceConfig;
use botwatch::file;
use botwatch::file::FileConfig;
use botwatch::file::FileType;
use botwatch::git;
use botwatch::git::GitConfig;
use botwatch::git::GitType;
use botwatch::registry::Registry;
use serde_json::Value;

/// The source types botwatch knows of, ported or not.
pub const SOURCE_TYPES: [&str; 7] = [
    "slack", "github", "file", "git", "pubsub", "gcp_iam", "command",
];

/// The source types this botwatch runs, and so can add.
pub const PORTED_TYPES: [&str; 3] = [file::TYPE, git::TYPE, command::TYPE];

/// The source types botwatch runs.
pub fn registry() -> Registry {
    let mut registry = Registry::default();
    registry.register(Box::new(FileType));
    registry.register(Box::new(GitType));
    registry.register(Box::new(CommandType));

    registry
}

/// A source, read as its type reads it.
#[derive(Clone, Debug, PartialEq)]
pub enum Typed {
    File(FileConfig),
    Git(GitConfig),
    Command(CommandConfig),
}

impl Typed {
    /// `source` as its type reads it, checked, without its type's defaults.
    pub fn parse(source: &SourceConfig) -> Result<Self, ConfigError> {
        let typed = match source.kind() {
            file::TYPE => Self::File(FileConfig::parse(source)?),
            git::TYPE => Self::Git(GitConfig::parse(source)?),
            command::TYPE => Self::Command(CommandConfig::parse(source)?),
            other => return Err(ConfigError::Unregistered(other.to_owned())),
        };

        Ok(typed)
    }

    /// `source` as it runs, with its type's defaults in `config` applied.
    pub fn running(source: &SourceConfig, config: &Config) -> Result<Self, ConfigError> {
        let defaults = config.defaults_of(source.kind());

        let typed = match source.kind() {
            file::TYPE => Self::File(FileConfig::running(source, defaults)?),
            git::TYPE => Self::Git(GitConfig::running(source, defaults)?),
            command::TYPE => Self::Command(CommandConfig::running(source, defaults)?),
            other => return Err(ConfigError::Unregistered(other.to_owned())),
        };

        Ok(typed)
    }

    /// Its key.
    pub fn key(&self) -> String {
        match self {
            Self::File(source) => source.key(),
            Self::Git(source) => source.key(),
            Self::Command(source) => source.key(),
        }
    }

    /// Its settings, as a config writes them, without its `type`.
    pub fn settings(&self) -> Result<Value, serde_json::Error> {
        match self {
            Self::File(source) => serde_json::to_value(source),
            Self::Git(source) => serde_json::to_value(source),
            Self::Command(source) => serde_json::to_value(source),
        }
    }

    /// The source as a config writes it, each setting as its type writes it.
    pub fn to_config(&self) -> Result<SourceConfig, serde_json::Error> {
        let kind = match self {
            Self::File(_) => file::TYPE,
            Self::Git(_) => git::TYPE,
            Self::Command(_) => command::TYPE,
        };

        let settings = match self.settings()? {
            Value::Object(settings) => settings,
            _ => serde_json::Map::new(),
        };

        Ok(SourceConfig::new(kind, settings))
    }

    /// Where a stored state says the source is up to, for people.
    pub fn describe(&self, stored: &Value) -> Option<String> {
        match self {
            Self::File(_) => FileConfig::describe(stored),
            Self::Git(_) => GitConfig::describe(stored),
            Self::Command(_) => CommandConfig::describe(stored),
        }
    }
}
