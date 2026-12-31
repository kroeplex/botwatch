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
mod checks;
pub mod state;
pub mod follow;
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
use crate::slack::follow::FollowThreads;
use crate::slack::follow::Following;
use crate::slack::poller::Watch;
use crate::slack::state::SlackState;
use crate::slack::threads::Discovery;
use crate::slack::threads::Records;
use crate::slack::ts::Ts;
use crate::slack::web::WebApi;
use crate::source;
use crate::time::Time;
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

/// The key of a source on `conversation`'s top level, `slack:<conversation>`, or for a
/// thread, `slack:<conversation>/<thread_ts>`.
pub fn key(conversation: &str, thread_ts: Option<Ts>) -> String {
    match thread_ts {
        Some(thread_ts) => format!("{TYPE}:{conversation}/{thread_ts}"),
        None => format!("{TYPE}:{conversation}"),
    }
}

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

    /// For a top level: also watch each of the conversation's threads that gets a reply and
    /// has no source of its own, until it goes quiet.
    #[serde(
        default,
        deserialize_with = "follow::deserialize_given",
        skip_serializing_if = "Option::is_none"
    )]
    pub follow_threads: Option<FollowThreads>,

    /// How long it can go without events before it's reported as `botwatch.source_quiet`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_after: Option<Span>,
}

/// The conversation and the thread that `key` names, if it's a thread source's.
fn parse_thread_key(key: &str) -> Option<(String, Ts)> {
    let captures = THREAD_KEY.captures(key)?;
    let thread_ts = Ts::parse(&captures[2]).ok()?;

    Some((captures[1].to_owned(), thread_ts))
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

    fn key(&self) -> String {
        key(&self.conversation, self.thread_ts)
    }

    /// How long it can go quiet before it's reported, if ever.
    fn quiet_after(&self) -> Option<Duration> {
        self.quiet_after.map(|Span(duration)| duration)
    }

    /// Checks the settings serde can't: a conversation ID, positive poll intervals, a
    /// `quiet_after` in range, and only on a top level, either thread discovery or following.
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

        if self.thread_ts.is_some() && self.follow_threads.is_some() {
            return Err(InvalidSetting(
                "only a conversation's top level follows threads".to_owned(),
            ));
        }

        if self.follow_threads.is_some() && self.discover_threads == Some(true) {
            return Err(InvalidSetting(
                "set discover_threads or follow_threads, not both: a source that follows threads \
                 announces none"
                    .to_owned(),
            ));
        }

        if let Some(follow_threads) = &self.follow_threads {
            follow_threads.check()?;
        }

        settings::check_positive("poll_interval", self.poll_interval)?;
        settings::check_positive("active_poll_interval", self.active_poll_interval)?;
        settings::check_quiet_after(self.quiet_after)
    }

    /// This source as it runs: with the default exclude rules ahead of its own, and each other
    /// setting it leaves unset that `defaults` gives. A default `discover_threads` applies to
    /// top levels only, but for those that follow threads, and a default `quiet_after` to
    /// threads only.
    fn resolve(&self, defaults: &SlackDefaults) -> Self {
        let is_thread = self.thread_ts.is_some();
        let may_discover = !is_thread && self.follow_threads.is_none();

        Self {
            poll_interval: self.poll_interval.or(defaults.poll_interval),
            active_poll_interval: self.active_poll_interval.or(defaults.active_poll_interval),
            active_window: self.active_window.or(defaults.active_window),
            edit_window: self.edit_window.or(defaults.edit_window),
            exclude: chain_rules(defaults.exclude.as_ref(), self.exclude.as_ref()),
            discover_threads: self
                .discover_threads
                .or(defaults.discover_threads.filter(|_| may_discover)),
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

    /// Whether it's a top level that follows threads, `key` being one of its conversation's.
    pub fn follows(&self, key: &str) -> bool {
        let is_own = parse_thread_key(key)
            .is_some_and(|(conversation, _thread_ts)| conversation == self.conversation);

        self.follow_threads.is_some() && is_own
    }

    /// Whether it's a top level that finds replies in threads no source watches, to announce
    /// or to follow.
    pub fn finds_threads(&self) -> bool {
        self.discovers_threads() || self.follow_threads.is_some()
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

/// The stored state of a thread that no configured source watches: one removed from the
/// config, whose position seeds its conversation's discovering top level, or one followed,
/// which its conversation's top level goes on following.
#[derive(Clone)]
struct Unconfigured {
    key: String,
    conversation: String,
    thread_ts: Ts,
    state: SlackState,
}

/// The threads in `stored` that `configured` doesn't have, with their states.
fn find_unconfigured(
    stored: &BTreeMap<String, Value>,
    configured: &BTreeSet<String>,
) -> Vec<Unconfigured> {
    stored
        .iter()
        .filter(|(key, _state)| !configured.contains(*key))
        .filter_map(|(key, state)| {
            let (conversation, thread_ts) = parse_thread_key(key)?;
            let state: SlackState = source::untag_state(TYPE, Some(state)).ok()??;

            Some(Unconfigured {
                key: key.clone(),
                conversation,
                thread_ts,
                state,
            })
        })
        .collect()
}

/// The thread discovery of `config`, a top level that announces or follows threads, among
/// `configs`: the threads with sources of their own on its conversation, and as seeds,
/// `dropped`, threads whose sources are gone.
fn discovery(config: &SlackConfig, configs: &[SlackConfig], dropped: &[Unconfigured]) -> Discovery {
    let watched = configs
        .iter()
        .filter(|other| other.conversation == config.conversation)
        .filter_map(|other| other.thread_ts)
        .collect();

    let seeds: Records = dropped
        .iter()
        .map(|dropped| (dropped.thread_ts, dropped.state.after))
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
    /// peek. Each listens on `doorbell`, if given, for its view. A top level that discovers or
    /// follows threads skips its conversation's watched threads. One that follows them goes on
    /// with each thread no longer configured, or followed before, that isn't quiet yet. From
    /// every other, or all of them if it only discovers, it takes the position to look for
    /// replies after. All their states are kept until it has saved its starting checkpoint.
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
        let unconfigured = find_unconfigured(stored, &configured);
        let now = Time::now();
        let mut built = Built::default();

        for config in configs {
            let key = config.key();

            let own: Vec<Unconfigured> = unconfigured
                .iter()
                .filter(|thread| {
                    config.finds_threads() && thread.conversation == config.conversation
                })
                .cloned()
                .collect();

            built
                .keep
                .extend(own.iter().map(|thread| (thread.key.clone(), key.clone())));

            let (followed, dropped): (Vec<Unconfigured>, Vec<Unconfigured>) =
                own.into_iter().partition(|thread| {
                    config
                        .follow_threads
                        .as_ref()
                        .is_some_and(|follow| !follow.is_quiet(thread.state.after, now))
                });

            let discovery = config
                .finds_threads()
                .then(|| discovery(config, configs, &dropped));

            let following = config
                .follow_threads
                .as_ref()
                .map(|follow| Arc::new(Following::new(follow, doorbell.cloned())));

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
                    config.finds_threads(),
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
                following,
                followed: followed
                    .into_iter()
                    .map(|thread| (thread.thread_ts, thread.state))
                    .collect(),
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

    type State = SlackState;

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

    use crate::slack::testing;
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
    fn check_refuses_follow_threads_on_a_thread_beside_discovery_or_out_of_range() {
        let following = |follow_threads: serde_json::Value| {
            config(serde_json::json!({
                "conversation": "C0123456789",
                "follow_threads": follow_threads,
            }))
        };
        let thread = config(serde_json::json!({
            "conversation": "C0123456789",
            "thread_ts": "1785600000.000200",
            "follow_threads": {},
        }));
        let both = config(serde_json::json!({
            "conversation": "C0123456789",
            "discover_threads": true,
            "follow_threads": {},
        }));

        let error = both.check().unwrap_err().to_string();

        assert!(error.contains("discover_threads"), "{error}");
        assert!(error.contains("follow_threads"), "{error}");
        assert!(thread.check().is_err());
        assert!(
            following(serde_json::json!({"quiet_after": "0s"}))
                .check()
                .is_err()
        );
        assert!(following(serde_json::json!({"limit": 0})).check().is_err());
        assert!(
            following(serde_json::json!({"exclude": [{"unless": {"top_level": false}}]}))
                .check()
                .is_err()
        );
        assert!(following(serde_json::json!({})).check().is_ok());
        assert!(
            following(serde_json::json!({"quiet_after": "7d", "limit": 1}))
                .check()
                .is_ok()
        );
    }

    #[test]
    fn resolve_leaves_default_discovery_out_of_a_source_that_follows_threads() {
        let defaults: SlackDefaults =
            serde_json::from_value(serde_json::json!({"discover_threads": true})).unwrap();
        let top = config(serde_json::json!({
            "conversation": "C0123456789",
            "follow_threads": {},
        }));

        let running = top.resolve(&defaults);

        assert!(running.check().is_ok());
        assert!(!running.discovers_threads());
    }

    #[test]
    fn deserialize_refuses_follow_threads_without_a_mapping_saying_what_to_write() {
        for written in [
            serde_json::json!(null),
            serde_json::json!(true),
            serde_json::json!(false),
        ] {
            let given: Result<SlackConfig, _> = serde_json::from_value(serde_json::json!({
                "conversation": "C0123456789",
                "follow_threads": written,
            }));

            let error = given.unwrap_err().to_string();

            assert!(error.contains("`follow_threads: {}`"), "{error}");
        }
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

    #[tokio::test]
    async fn build_sources_goes_on_following_threads_but_for_the_quiet_and_the_configured() {
        let top = config(serde_json::json!({
            "conversation": "C0123456789",
            "follow_threads": {"quiet_after": "1d"},
        }));
        let configured_ts = testing::ago(3 * 86_400);
        let (lively_ts, lively_after) = (testing::ago(2 * 86_400), testing::ago(3600));
        let (quiet_ts, quiet_after) = (testing::ago(4 * 86_400), testing::ago(2 * 86_400));
        let configured = config(serde_json::json!({
            "conversation": "C0123456789",
            "thread_ts": configured_ts,
        }));
        let state = |after: Ts| serde_json::json!({"type": "slack", "after": after});
        let stored = BTreeMap::from([
            ("slack:C0123456789".to_owned(), state(lively_ts)),
            (key("C0123456789", Some(configured_ts)), state(lively_after)),
            (key("C0123456789", Some(lively_ts)), state(lively_after)),
            (key("C0123456789", Some(quiet_ts)), state(quiet_after)),
        ]);

        let mut built = SlackType::sources(
            fake_api(),
            &[top, configured],
            &stored,
            Policy::Run {
                has_state_file: true,
            },
            None,
        )
        .unwrap();
        let (_key, top) = &mut built.sources[0];
        let start = top.next().await.unwrap();
        let started = top.changes().started;

        let keys: Vec<&str> = started.iter().map(|started| started.key.as_str()).collect();
        assert_eq!(built.sources.len(), 2);
        assert_eq!(
            built.keep.keys().cloned().collect::<BTreeSet<String>>(),
            BTreeSet::from([
                key("C0123456789", Some(lively_ts)),
                key("C0123456789", Some(quiet_ts)),
            ])
        );
        assert_eq!(keys, [key("C0123456789", Some(lively_ts))]);
        assert_eq!(started[0].state, state(lively_after));
        assert_eq!(
            start,
            Step::Update(Update::checkpoint(serde_json::json!({
                "type": "slack",
                "after": lively_ts,
                "threads": {quiet_ts.to_string(): quiet_after},
                "unchecked": [quiet_ts],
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
