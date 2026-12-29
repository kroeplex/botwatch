//! The Slack source: a conversation's top level, through `conversations.history`, or one
//! thread, through `conversations.replies`. A conversation's sources share its newest page,
//! and a top level that discovers threads announces replies in threads no source watches,
//! seeded from the threads just removed, so the type builds all its sources together.

pub mod ts;
pub mod events;
pub mod exclude;
pub mod api;
pub mod web;

#[cfg(test)]
pub(crate) mod testing;

mod pacing;
mod threads;
pub mod state;
mod poller;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::config::ConfigError;
use crate::delay::Delay;
use crate::driver::Active;
use crate::driver::Pacing;
use crate::duration::Span;
use crate::http::Budget;
use crate::pubsub::rings;
use crate::pubsub::rings::RingSource;
use crate::registry::Built;
use crate::registry::Configs;
use crate::registry::Policy;
use crate::registry::SourceSettings;
use crate::registry::Stored;
use crate::registry::TypedSourceType;
use crate::service::Needs;
use crate::service::Services;
use crate::settings;
use crate::settings::InvalidSetting;
use crate::slack::api::Client;
use crate::slack::api::SlackApi;
use crate::slack::exclude::ExcludeRule;
use crate::slack::poller::Watch;
use crate::slack::state::SlackState;
use crate::slack::threads::Discovery;
use crate::slack::threads::Records;
use crate::slack::ts::Ts;
use crate::slack::web::WebApi;
use crate::source;
use crate::token;
use crate::token::Tokens;

/// The source type, as a config's `type` and a state's.
pub const TYPE: &str = "slack";

/// How often a source polls while its conversation is quiet, unless it sets its own.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// How often a source polls while its conversation is active, unless it sets its own.
pub const DEFAULT_ACTIVE_POLL_INTERVAL: Duration = Duration::from_secs(10);

/// How long a conversation stays active after a message, unless a source sets its own.
pub const DEFAULT_ACTIVE_WINDOW: Duration = Duration::from_secs(10 * 60);

/// How long after a message's posting an edit to it is reported, unless a source sets its
/// own.
pub const DEFAULT_EDIT_WINDOW: Duration = Duration::from_secs(15 * 60);

/// A conversation's ID: a channel's, a private channel's, a DM's or a group DM's.
static CONVERSATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[A-Z0-9]+\z").unwrap());

/// A thread source's key, naming its conversation and its thread's first message.
static THREAD_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\Aslack:([A-Z0-9]+)/([0-9]{10}\.[0-9]{6})\z").unwrap());

/// Settings for every Slack source.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SlackDefaults {
    /// The poll interval of each source that doesn't set its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval: Option<Span>,

    /// Rules every source applies ahead of its own, such as one skipping the caller's own
    /// posts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude: Option<Vec<ExcludeRule>>,

    /// The active poll interval of each source that doesn't set its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_poll_interval: Option<Span>,

    /// The active window of each source that doesn't set its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_window: Option<Span>,

    /// The edit window of each source that doesn't set its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_window: Option<Span>,

    /// Whether each top level that doesn't set its own discovers threads. Thread sources
    /// never do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discover_threads: Option<bool>,

    /// The `quiet_after` of each thread source that doesn't set its own. Top levels never
    /// inherit it, since a discovering top level brings a removed thread back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_after: Option<Span>,
}

/// Watches a Slack conversation's top level, or with `thread_ts`, one thread.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SlackConfig {
    /// The conversation's ID, such as `C0123456789`.
    pub conversation: String,

    /// The thread's first message's `ts`, to watch that thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_ts: Option<Ts>,

    /// How often it polls while the conversation is quiet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval: Option<Span>,

    /// How often it polls while the conversation is active, if more often.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_poll_interval: Option<Span>,

    /// How long a conversation stays active after a message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_window: Option<Span>,

    /// How long after a message's posting an edit to it is reported; `0s` reports none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_window: Option<Span>,

    /// The messages to skip, posted or edited: those matching any of these rules, such as
    /// the caller's own. Skipped messages still advance the source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude: Option<Vec<ExcludeRule>>,

    /// Where the source starts while it has no saved state: after this `ts`, such as that of
    /// the newest message the caller has read there. Without it, the source starts from the
    /// run that first watches it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_after: Option<Ts>,

    /// For a top level: also announce a reply in any of the conversation's threads that no
    /// source watches, as `slack.thread_active`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discover_threads: Option<bool>,

    /// How long it can go without events before it's reported as `botwatch.source_quiet`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_after: Option<Span>,
}

/// The rules of `defaults` ahead of those of `own`, or `None` if neither has any.
fn chain_rules(
    defaults: Option<&Vec<ExcludeRule>>,
    own: Option<&Vec<ExcludeRule>>,
) -> Option<Vec<ExcludeRule>> {
    let is_given = defaults.is_some() || own.is_some();

    is_given.then(|| defaults.into_iter().chain(own).flatten().cloned().collect())
}

/// `span`'s duration, or `default` without one.
fn duration_or(span: Option<Span>, default: Duration) -> Duration {
    span.map_or(default, |Span(duration)| duration)
}

impl SourceSettings for SlackConfig {
    type Defaults = SlackDefaults;

    /// The source's key, `slack:<conversation>`, or for a thread,
    /// `slack:<conversation>/<thread_ts>`.
    fn key(&self) -> String {
        match self.thread_ts {
            Some(thread_ts) => format!("{TYPE}:{}/{thread_ts}", self.conversation),
            None => format!("{TYPE}:{}", self.conversation),
        }
    }

    /// How long it can go quiet before it's reported, if ever.
    fn quiet_after(&self) -> Option<Duration> {
        self.quiet_after.map(|Span(duration)| duration)
    }

    /// Checks the settings serde can't: a conversation ID, positive poll intervals, a
    /// `quiet_after` in range, and thread discovery only on a top level.
    fn check(&self) -> Result<(), InvalidSetting> {
        if !CONVERSATION.is_match(&self.conversation) {
            return Err(InvalidSetting(format!(
                "not a conversation ID such as C0123456789: {}",
                self.conversation
            )));
        }

        if self.thread_ts.is_some() && self.discover_threads == Some(true) {
            return Err(InvalidSetting(
                "only a conversation's top level discovers threads".to_owned(),
            ));
        }

        settings::check_positive("poll_interval", self.poll_interval)?;
        settings::check_positive("active_poll_interval", self.active_poll_interval)?;
        settings::check_quiet_after(self.quiet_after)
    }

    /// This source as it runs: with the default exclude rules ahead of its own, and each other
    /// setting it leaves unset that `defaults` gives. A default `discover_threads` applies to
    /// top levels only, and a default `quiet_after` to threads only.
    fn resolve(&self, defaults: &SlackDefaults) -> Self {
        let is_thread = self.thread_ts.is_some();

        Self {
            poll_interval: self.poll_interval.or(defaults.poll_interval),
            active_poll_interval: self.active_poll_interval.or(defaults.active_poll_interval),
            active_window: self.active_window.or(defaults.active_window),
            edit_window: self.edit_window.or(defaults.edit_window),
            exclude: chain_rules(defaults.exclude.as_ref(), self.exclude.as_ref()),
            discover_threads: self
                .discover_threads
                .or(defaults.discover_threads.filter(|_| !is_thread)),
            quiet_after: self
                .quiet_after
                .or(defaults.quiet_after.filter(|_| is_thread)),
            ..self.clone()
        }
    }
}

impl SlackConfig {
    /// Whether it's a top level that discovers threads.
    pub fn discovers_threads(&self) -> bool {
        self.thread_ts.is_none() && self.discover_threads == Some(true)
    }

    /// How its driver paces it.
    fn pacing(&self, once: bool) -> Pacing {
        Pacing {
            poll_interval: duration_or(self.poll_interval, DEFAULT_POLL_INTERVAL),
            active: Some(Active {
                poll_interval: duration_or(self.active_poll_interval, DEFAULT_ACTIVE_POLL_INTERVAL),
                window: duration_or(self.active_window, DEFAULT_ACTIVE_WINDOW),
            }),
            delay: Delay::default(),
            once,
        }
    }

    /// How often it polls at its fastest.
    fn fastest_poll_interval(&self) -> Duration {
        let pacing = self.pacing(false);

        pacing
            .active
            .map_or(pacing.poll_interval, |active| active.poll_interval)
            .min(pacing.poll_interval)
    }

    /// Where a source is up to, for people, from its stored state, if it's a Slack state.
    pub fn describe(stored: &Value) -> Option<String> {
        let state: Option<SlackState> = source::untag_state(TYPE, Some(stored)).ok().flatten();

        state.map(|state| state.describe())
    }
}

/// A removed thread source's stored position, which seeds its conversation's discovering
/// top level.
struct Removed {
    key: String,
    conversation: String,
    thread_ts: Ts,
    after: Ts,
}

/// The thread sources in `stored` that `configured` no longer has, with their positions.
fn find_removed(stored: &BTreeMap<String, Value>, configured: &BTreeSet<String>) -> Vec<Removed> {
    stored
        .iter()
        .filter(|(key, _state)| !configured.contains(*key))
        .filter_map(|(key, state)| {
            let captures = THREAD_KEY.captures(key)?;
            let thread_ts = Ts::parse(&captures[2]).ok()?;
            let state: SlackState = source::untag_state(TYPE, Some(state)).ok()??;

            Some(Removed {
                key: key.clone(),
                conversation: captures[1].to_owned(),
                thread_ts,
                after: state.after,
            })
        })
        .collect()
}

/// The thread discovery of `config`, a top level that discovers threads, among `configs`:
/// the threads with sources of their own on its conversation, and those just removed, as
/// seeds.
fn discovery(config: &SlackConfig, configs: &[SlackConfig], removed: &[Removed]) -> Discovery {
    let watched = configs
        .iter()
        .filter(|other| other.conversation == config.conversation)
        .filter_map(|other| other.thread_ts)
        .collect();

    let seeds: Records = removed
        .iter()
        .filter(|removed| removed.conversation == config.conversation)
        .map(|removed| (removed.thread_ts, removed.after))
        .collect();

    Discovery { watched, seeds }
}

/// How the Slack source type reaches Slack.
enum Access {
    /// Through this API.
    Given(Arc<dyn SlackApi>),

    /// Through the Web API at a base URL, or else Slack's own, with a token, unless the
    /// config names a command that prints one, each call retrying the API failing within
    /// a budget.
    Web {
        token: String,
        base_url: Option<String>,
        budget: Budget,
    },
}

/// The Slack source type, which builds all of a run's Slack sources together on one client,
/// and on the doorbell, if there's one.
pub struct SlackType {
    access: Access,
}

impl SlackType {
    /// The type, calling Slack through `api`.
    pub fn new(api: Arc<dyn SlackApi>) -> Self {
        Self {
            access: Access::Given(api),
        }
    }

    /// The type, calling the Web API at `base_url`, or else Slack's own, with `token`,
    /// unless the config names a command that prints one, each call retrying the API
    /// failing within `budget`.
    pub fn web(token: String, base_url: Option<String>, budget: Budget) -> Self {
        Self {
            access: Access::Web {
                token,
                base_url,
                budget,
            },
        }
    }

    /// The API that the sources `configs` give call.
    fn api(
        &self,
        configs: &Configs<SlackConfig>,
        services: &Services,
    ) -> Result<Arc<dyn SlackApi>, ConfigError> {
        let api: Arc<dyn SlackApi> = match &self.access {
            Access::Given(api) => Arc::clone(api),
            Access::Web {
                token,
                base_url,
                budget,
            } => {
                let intervals = configs
                    .sources
                    .iter()
                    .map(SlackConfig::fastest_poll_interval);

                let tokens = Tokens::of(
                    TYPE,
                    token,
                    configs,
                    intervals.min().unwrap_or_default(),
                    services,
                )?;

                let api = WebApi::new(tokens, base_url.as_deref(), *budget).map_err(|error| {
                    ConfigError::Type {
                        kind: TYPE.to_owned(),
                        error: Box::new(error),
                    }
                })?;

                Arc::new(api)
            }
        };

        Ok(api)
    }

    /// Builds the sources `configs` describe, each resolved, calling Slack through `api`,
    /// from `stored`, the stored Slack states by key, for `policy`: one look each for a
    /// peek. Each listens on `doorbell`, if given, for its view. A top level that
    /// discovers threads skips its conversation's watched threads, and starts from the
    /// positions of the threads just removed, whose states are kept until it has saved
    /// its starting checkpoint.
    fn sources(
        api: Arc<dyn SlackApi>,
        configs: &[SlackConfig],
        stored: &BTreeMap<String, Value>,
        policy: Policy,
        doorbell: Option<&RingSource>,
    ) -> Result<Built, ConfigError> {
        let once = policy == Policy::Peek;
        let client = Arc::new(Client::new(api));
        let configured: BTreeSet<String> = configs.iter().map(SlackConfig::key).collect();
        let removed = find_removed(stored, &configured);
        let mut built = Built::default();

        for config in configs {
            let key = config.key();

            let discovery = config
                .discovers_threads()
                .then(|| discovery(config, configs, &removed));

            if discovery.is_some() {
                built.keep.extend(
                    removed
                        .iter()
                        .filter(|removed| removed.conversation == config.conversation)
                        .map(|removed| (removed.key.clone(), key.clone())),
                );
            }

            let saved: Option<SlackState> =
                source::untag_state(TYPE, stored.get(&key)).map_err(|error| {
                    ConfigError::Source {
                        key: key.clone(),
                        error: error.into(),
                    }
                })?;

            let doorbell = doorbell.map(|ring_source| {
                ring_source.listen(
                    &config.conversation,
                    config.thread_ts,
                    config.discovers_threads(),
                )
            });

            let watch = Watch {
                doorbell,
                client: Arc::clone(&client),
                conversation: config.conversation.clone(),
                thread_ts: config.thread_ts,
                pacing: config.pacing(once),
                edit_window: duration_or(config.edit_window, DEFAULT_EDIT_WINDOW),
                exclude: config.exclude.clone().unwrap_or_default(),
                discovery,
            };

            let start = saved.or_else(|| config.start_after.map(SlackState::after));
            let source = poller::source(watch, start);

            built.sources.push((key, source::erase(TYPE, source)));
        }

        Ok(built)
    }
}

impl TypedSourceType for SlackType {
    type Settings = SlackConfig;

    const KIND: &'static str = TYPE;

    const USES_NETWORK: bool = true;

    fn reads_token(&self) -> bool {
        true
    }

    fn needs(&self, configs: &Configs<SlackConfig>) -> Needs {
        token::needs(configs)
    }

    fn build(
        &self,
        configs: Configs<SlackConfig>,
        stored: Stored,
        policy: Policy,
        services: &Services,
    ) -> Result<Built, ConfigError> {
        let doorbell: Option<&RingSource> = services.get(rings::SERVICE);

        let api = self.api(&configs, services)?;

        Self::sources(api, &configs.sources, &stored, policy, doorbell)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::slack::testing::FakeSlack;
    use crate::source::Step;
    use crate::source::Update;

    fn config(written: serde_json::Value) -> SlackConfig {
        serde_json::from_value(written).unwrap()
    }

    fn fake_api() -> Arc<dyn SlackApi> {
        Arc::new(FakeSlack::new(200))
    }

    #[test]
    fn key_names_the_conversation_and_any_thread() {
        let top = config(serde_json::json!({"conversation": "C0123456789"}));
        let thread = config(serde_json::json!({
            "conversation": "C0123456789",
            "thread_ts": "1785600000.000200",
        }));

        assert_eq!(top.key(), "slack:C0123456789");
        assert_eq!(thread.key(), "slack:C0123456789/1785600000.000200");
    }

    #[test]
    fn check_refuses_a_bad_conversation_discovery_on_a_thread_and_a_zero_interval() {
        let lowercase = config(serde_json::json!({"conversation": "general"}));
        let discovering_thread = config(serde_json::json!({
            "conversation": "C0123456789",
            "thread_ts": "1785600000.000200",
            "discover_threads": true,
        }));
        let zero =
            config(serde_json::json!({"conversation": "C0123456789", "poll_interval": "0s"}));
        let fine = config(serde_json::json!({
            "conversation": "C0123456789",
            "edit_window": "0s",
            "active_window": "0s",
        }));

        assert!(lowercase.check().is_err());
        assert!(discovering_thread.check().is_err());
        assert!(zero.check().is_err());
        assert!(fine.check().is_ok());
    }

    #[test]
    fn deserialize_refuses_an_unquoted_ts_and_an_unknown_setting() {
        let unquoted: Result<SlackConfig, _> = serde_json::from_value(serde_json::json!({
            "conversation": "C0123456789",
            "thread_ts": 1_785_600_000.000_2,
        }));
        let unknown: Result<SlackConfig, _> = serde_json::from_value(serde_json::json!({
            "conversation": "C0123456789",
            "channel": "C0123456789",
        }));

        assert!(unquoted.is_err());
        assert!(unknown.is_err());
    }

    #[test]
    fn deserialize_reads_discover_threads_only_as_a_boolean() {
        let set = config(serde_json::json!({
            "conversation": "C0123456789",
            "discover_threads": true,
        }));
        let unset = config(serde_json::json!({"conversation": "C0123456789"}));
        let refused: Vec<bool> = [serde_json::json!("yes"), serde_json::json!(1)]
            .into_iter()
            .map(|written| {
                serde_json::from_value::<SlackConfig>(serde_json::json!({
                    "conversation": "C0123456789",
                    "discover_threads": written,
                }))
                .is_err()
            })
            .collect();

        assert_eq!(set.discover_threads, Some(true));
        assert_eq!(unset.discover_threads, None);
        assert_eq!(refused, [true, true]);
    }

    #[test]
    fn resolve_puts_default_rules_first_and_splits_discovery_from_quiet_after() {
        let defaults: SlackDefaults = serde_json::from_value(serde_json::json!({
            "poll_interval": "1m",
            "exclude": [{"user": "U0123BOT"}],
            "discover_threads": true,
            "quiet_after": "3d",
        }))
        .unwrap();
        let top = config(serde_json::json!({
            "conversation": "C0123456789",
            "exclude": [{"text": "^\\[bot\\]"}],
        }));
        let thread = config(serde_json::json!({
            "conversation": "C0123456789",
            "thread_ts": "1785600000.000200",
            "poll_interval": "2m",
        }));

        let top = serde_json::to_value(top.resolve(&defaults)).unwrap();
        let thread = serde_json::to_value(thread.resolve(&defaults)).unwrap();

        assert_eq!(
            top,
            serde_json::json!({
                "conversation": "C0123456789",
                "poll_interval": "1m",
                "exclude": [{"user": "U0123BOT"}, {"text": "^\\[bot\\]"}],
                "discover_threads": true,
            })
        );
        assert_eq!(
            thread,
            serde_json::json!({
                "conversation": "C0123456789",
                "thread_ts": "1785600000.000200",
                "poll_interval": "2m",
                "exclude": [{"user": "U0123BOT"}],
                "quiet_after": "72h",
            })
        );
    }

    #[tokio::test]
    async fn build_sources_seeds_a_discovering_top_level_from_removed_threads() {
        let top = config(serde_json::json!({
            "conversation": "C0123456789",
            "discover_threads": true,
        }));
        let watched = config(serde_json::json!({
            "conversation": "C0123456789",
            "thread_ts": "1785600300.000000",
        }));
        let stored = BTreeMap::from([
            (
                "slack:C0123456789".to_owned(),
                serde_json::json!({"type": "slack", "after": "1785600400.000000"}),
            ),
            (
                "slack:C0123456789/1785600100.000000".to_owned(),
                serde_json::json!({"type": "slack", "after": "1785600150.000000"}),
            ),
            (
                "slack:C0999999999/1785600200.000000".to_owned(),
                serde_json::json!({"type": "slack", "after": "1785600250.000000"}),
            ),
        ]);

        let mut built = SlackType::sources(
            fake_api(),
            &[top, watched],
            &stored,
            Policy::Run {
                has_state_file: true,
            },
            None,
        )
        .unwrap();
        let (key, top) = &mut built.sources[0];
        let start = top.next().await.unwrap();

        assert_eq!(key, "slack:C0123456789");
        assert_eq!(
            built.keep,
            BTreeMap::from([(
                "slack:C0123456789/1785600100.000000".to_owned(),
                "slack:C0123456789".to_owned()
            )])
        );
        assert_eq!(
            start,
            Step::Update(Update::checkpoint(serde_json::json!({
                "type": "slack",
                "after": "1785600400.000000",
                "threads": {"1785600100.000000": "1785600150.000000"},
                "unchecked": ["1785600100.000000"],
            })))
        );
    }

    #[test]
    fn build_sources_keeps_nothing_without_a_discovering_top_level() {
        let top = config(serde_json::json!({"conversation": "C0123456789"}));
        let stored = BTreeMap::from([(
            "slack:C0123456789/1785600100.000000".to_owned(),
            serde_json::json!({"type": "slack", "after": "1785600150.000000"}),
        )]);

        let built = SlackType::sources(
            fake_api(),
            &[top],
            &stored,
            Policy::Run {
                has_state_file: true,
            },
            None,
        )
        .unwrap();

        assert!(built.keep.is_empty());
        assert_eq!(built.sources.len(), 1);
    }

    #[test]
    fn describe_says_where_a_source_is_up_to() {
        let stored = serde_json::json!({"type": "slack", "after": "1785600000.000200"});
        let fresh = serde_json::json!({"type": "slack", "after": "0000000000.000000"});

        assert_eq!(
            SlackConfig::describe(&stored),
            Some("after 2026-08-01 16:00:00 UTC".to_owned())
        );
        assert_eq!(
            SlackConfig::describe(&fresh),
            Some("from the beginning".to_owned())
        );
    }
}
