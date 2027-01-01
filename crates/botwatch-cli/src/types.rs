//! The source types this botwatch knows of: the closed set it registers with the library,
//! with the tokens they read from the environment, unless the config names a command that
//! prints one, and each source read as its type reads it, for the editing commands and
//! `show`.

use std::path::Path;

use anyhow::Context;
use anyhow::ensure;
use botwatch::command;
use botwatch::command::CommandConfig;
use botwatch::command::CommandType;
use botwatch::command::supervisor::SupervisorType;
use botwatch::config::Config;
use botwatch::config::ConfigError;
use botwatch::config::SourceConfig;
use botwatch::duration::Span;
use botwatch::file;
use botwatch::file::FileConfig;
use botwatch::file::FileType;
use botwatch::gcp_iam;
use botwatch::gcp_iam::GcpIamConfig;
use botwatch::gcp_iam::GcpIamType;
use botwatch::git;
use botwatch::git::GitConfig;
use botwatch::git::GitType;
use botwatch::github;
use botwatch::github::GitHubConfig;
use botwatch::github::GitHubType;
use botwatch::http::Budget;
use botwatch::pubsub;
use botwatch::pubsub::PubsubConfig;
use botwatch::pubsub::PubsubType;
use botwatch::pubsub::engine::EngineType;
use botwatch::registry::Registry;
use botwatch::registry::SourceSettings;
use botwatch::slack;
use botwatch::slack::SlackConfig;
use botwatch::slack::SlackType;
use serde_json::Value;

use crate::clients::Apis;

/// The source types botwatch knows of.
pub const SOURCE_TYPES: [&str; 7] = [
    "slack", "github", "file", "git", "pubsub", "gcp_iam", "command",
];

/// The variable GitHub sources read their token from.
const GITHUB_TOKEN: &str = "GITHUB_TOKEN";

/// A test setting: the GitHub REST API's base URL, in place of GitHub's.
const GITHUB_API_URL: &str = "BOTWATCH_GITHUB_API_URL";

/// The variable Slack sources read their token from.
const SLACK_TOKEN: &str = "SLACK_TOKEN";

/// The types whose sources read a token, each with the variable it's read from, unless the
/// config names a command that prints it.
pub const TOKENS: [(&str, &str); 2] = [(slack::TYPE, SLACK_TOKEN), (github::TYPE, GITHUB_TOKEN)];

/// A test setting: the Slack Web API's base URL, in place of Slack's.
const SLACK_API_URL: &str = "BOTWATCH_SLACK_API_URL";

/// A test setting: the wait before a Slack, GitHub or IAM call's first retry of the API
/// failing, in place of 1s.
const RETRY_BACKOFF: &str = "BOTWATCH_RETRY_BACKOFF";

/// The environment variable `name`, if it's set and not empty.
fn read_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// What a Slack, GitHub or IAM call may spend on retrying the API failing: the default, or
/// with the first wait `BOTWATCH_RETRY_BACKOFF` gives.
fn read_budget() -> anyhow::Result<Budget> {
    let budget = match read_env(RETRY_BACKOFF) {
        Some(text) => {
            let Span(backoff) = text
                .parse()
                .with_context(|| format!("reading {RETRY_BACKOFF}"))?;

            Budget { backoff }
        }
        None => Budget::default(),
    };

    Ok(budget)
}

/// The source types botwatch runs, each with the token it reads, if set, and as services
/// the Pub/Sub engine its Pub/Sub sources need and the process supervisor its command
/// sources and token commands need. The doorbell's service is a run's to register, once
/// its config sets one.
pub fn registry() -> anyhow::Result<Registry> {
    registry_beside(None)
}

/// The same source types, for a run or a peek on the state file at `state_path`, if it has
/// one, beside which its GitHub sources keep what they last read.
pub fn registry_beside(state_path: Option<&Path>) -> anyhow::Result<Registry> {
    let budget = read_budget()?;

    let github = GitHubType::new(
        read_env(GITHUB_TOKEN).unwrap_or_default(),
        read_env(GITHUB_API_URL),
        budget,
    );

    let github = match state_path {
        Some(state_path) => github.caching_beside(state_path),
        None => github,
    };

    let slack = SlackType::web(
        read_env(SLACK_TOKEN).unwrap_or_default(),
        read_env(SLACK_API_URL),
        budget,
    );

    let apis = Apis::new(budget)?;

    let mut registry = Registry::default();
    registry.register(Box::new(slack));
    registry.register(Box::new(github));
    registry.register(Box::new(FileType));
    registry.register(Box::new(GitType));
    registry.register(Box::new(PubsubType));
    registry.register(Box::new(GcpIamType(apis.iam)));
    registry.register(Box::new(CommandType));
    registry.register_service(Box::new(EngineType::new(apis.pubsub)));
    registry.register_service(Box::new(SupervisorType));

    Ok(registry)
}

/// Whether `config` watches a source of the type `kind`.
pub fn watches(config: &Config, kind: &str) -> bool {
    config.sources().iter().any(|source| source.kind() == kind)
}

/// Checks that the token each of `config`'s sources reads is set, or that a command
/// prints it, for a run or a peek.
pub fn check_tokens(config: &Config) -> anyhow::Result<()> {
    let commands = config.token_commands()?;

    for (kind, variable) in TOKENS {
        ensure!(
            commands.contains_key(kind) || read_env(variable).is_some() || !watches(config, kind),
            "set {variable}"
        );
    }

    Ok(())
}

/// A source, read as its type reads it.
#[derive(Clone, Debug, PartialEq)]
pub enum Typed {
    Slack(SlackConfig),
    File(FileConfig),
    Git(GitConfig),
    Pubsub(PubsubConfig),
    GcpIam(GcpIamConfig),
    Command(CommandConfig),
    GitHub(GitHubConfig),
}

impl Typed {
    /// `source` as its type reads it, checked, without its type's defaults.
    pub fn parse(source: &SourceConfig) -> Result<Self, ConfigError> {
        let typed = match source.kind() {
            slack::TYPE => Self::Slack(SlackConfig::parse(source)?),
            file::TYPE => Self::File(FileConfig::parse(source)?),
            git::TYPE => Self::Git(GitConfig::parse(source)?),
            pubsub::TYPE => Self::Pubsub(PubsubConfig::parse(source)?),
            gcp_iam::TYPE => Self::GcpIam(GcpIamConfig::parse(source)?),
            command::TYPE => Self::Command(CommandConfig::parse(source)?),
            github::TYPE => Self::GitHub(GitHubConfig::parse(source)?),
            other => return Err(ConfigError::Unregistered(other.to_owned())),
        };

        Ok(typed)
    }

    /// `source` as it runs, with its type's defaults in `config` applied.
    pub fn running(source: &SourceConfig, config: &Config) -> Result<Self, ConfigError> {
        let defaults = config.defaults_of(source.kind());

        let typed = match source.kind() {
            slack::TYPE => Self::Slack(SlackConfig::running(source, defaults)?),
            file::TYPE => Self::File(FileConfig::running(source, defaults)?),
            git::TYPE => Self::Git(GitConfig::running(source, defaults)?),
            pubsub::TYPE => Self::Pubsub(PubsubConfig::running(source, defaults)?),
            gcp_iam::TYPE => Self::GcpIam(GcpIamConfig::running(source, defaults)?),
            command::TYPE => Self::Command(CommandConfig::running(source, defaults)?),
            github::TYPE => Self::GitHub(GitHubConfig::running(source, defaults)?),
            other => return Err(ConfigError::Unregistered(other.to_owned())),
        };

        Ok(typed)
    }

    /// Its key.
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

    /// Whether it also keeps its place in threads that no source watches.
    pub fn finds_threads(&self) -> bool {
        matches!(self, Self::Slack(source) if source.finds_threads())
    }

    /// Its settings, as a config writes them, without its `type`.
    pub fn settings(&self) -> Result<Value, serde_json::Error> {
        match self {
            Self::Slack(source) => serde_json::to_value(source),
            Self::File(source) => serde_json::to_value(source),
            Self::Git(source) => serde_json::to_value(source),
            Self::Pubsub(source) => serde_json::to_value(source),
            Self::GcpIam(source) => serde_json::to_value(source),
            Self::Command(source) => serde_json::to_value(source),
            Self::GitHub(source) => serde_json::to_value(source),
        }
    }

    /// The source as a config writes it, each setting as its type writes it.
    pub fn to_config(&self) -> Result<SourceConfig, serde_json::Error> {
        let kind = match self {
            Self::Slack(_) => slack::TYPE,
            Self::File(_) => file::TYPE,
            Self::Git(_) => git::TYPE,
            Self::Pubsub(_) => pubsub::TYPE,
            Self::GcpIam(_) => gcp_iam::TYPE,
            Self::Command(_) => command::TYPE,
            Self::GitHub(_) => github::TYPE,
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

#[cfg(test)]
mod tests {
    use super::*;

    use botwatch::registry::Stored;

    const CONFIG: &str = r#"{"sources": [
        {"type": "slack", "conversation": "C0123456789"},
        {"type": "github", "repo": "octo-org/octo-repo", "pull": 26},
        {"type": "file", "path": "/var/log/app.jsonl"},
        {"type": "git", "repo": "/home/me/src", "ref": "refs/heads/main"},
        {"type": "pubsub", "subscription": "projects/p/subscriptions/s"},
        {"type": "gcp_iam", "resource": "projects/my-project"},
        {"type": "command", "name": "ci-status", "argv": ["gh", "run", "list"]}
    ]}"#;

    /// So that going back to this version works, whatever a later one has added to what a
    /// source keeps.
    #[test]
    fn check_stored_ignores_what_a_later_version_has_added_to_a_sources_place() {
        let registry = registry().unwrap();
        let config = registry.parse(CONFIG, true).unwrap();

        let stored: Stored = serde_json::from_value(serde_json::json!({
            "slack": {"type": "slack", "after": "1785600000.000200", "added_later": 1},
            "github": {
                "type": "github",
                "after": "2026-08-01T16:00:00.000Z",
                "checks": {
                    "head": "4d88fab44cdf154e2b1a0f6a3c9b7e5d1f2a3b4c",
                    "conclusion": "failure",
                    "failed": {"test": {
                        "started_at": "2026-08-01T16:00:00.000Z",
                        "finished_at": "2026-08-01T16:01:00.000Z",
                        "added_later": 1,
                    }},
                    "added_later": 1,
                },
                "added_later": 1,
            },
            "file": {
                "type": "file",
                "offset": 1834,
                "pending_rewind": {
                    "reason": "replaced",
                    "time": "2026-08-01T16:00:00.000Z",
                    "added_later": 1,
                },
                "added_later": 1,
            },
            "git": {"type": "git", "moves": 1, "added_later": 1},
            "pubsub": {"type": "pubsub", "started": "2026-08-01T16:00:00.000Z", "added_later": 1},
            "gcp_iam": {
                "type": "gcp_iam",
                "bindings": [{
                    "role": "roles/viewer",
                    "member": "user:alice@example.com",
                    "condition": {"title": "a", "expression": "true", "added_later": 1},
                    "added_later": 1,
                }],
                "added_later": 1,
            },
            "command": {"type": "command", "changes": 2, "added_later": 1},
        }))
        .unwrap();

        assert_eq!(stored.len(), SOURCE_TYPES.len());
        registry.check_stored(&config, &stored).unwrap();
    }
}
