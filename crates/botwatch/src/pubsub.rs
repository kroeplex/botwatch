//! Pub/Sub sources: each message on a subscription, reported once its update is saved and
//! only then acknowledged, through the run's Pub/Sub engine, which also serves the doorbell's
//! ring source. Its reads can't be repeated: once acknowledged, a message is gone. It holds
//! and filters inside the source, since what it holds is leased from Pub/Sub.

pub mod api;
pub mod client;
pub mod engine;
pub mod rings;

#[cfg(test)]
pub(crate) mod testing;

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde_json::Value;
use tokio::time::Instant;

use crate::config::Config;
use crate::config::ConfigError;
use crate::delay::Delay;
use crate::duration::Span;
use crate::filter::FieldPath;
use crate::filter::Filter;
use crate::filter::IncludeRule;
use crate::filter::Object;
use crate::network::Reach;
use crate::pubsub::api::PubSubError;
use crate::pubsub::api::ReceivedMessage;
use crate::pubsub::engine::Engine;
use crate::pubsub::engine::Feed;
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
use crate::source;
use crate::source::BoxSource;
use crate::source::Next;
use crate::source::Source;
use crate::source::SourceError;
use crate::source::Step;
use crate::source::Update;
use crate::time::Time;

/// The config's and the state's `type`.
pub const TYPE: &str = "pubsub";

/// The largest payload reported, in bytes, unless a source sets its own: 1 MiB.
pub const DEFAULT_MAX_MESSAGE: u64 = 1 << 20;

/// How long a source remembers a message it reported, to drop a redelivery.
pub const SEEN_WINDOW: Duration = Duration::from_secs(10 * 60);

/// The most messages a source remembers.
pub const MAX_SEEN: usize = 10_000;

/// A Pub/Sub topic's full name, such as `projects/app-project/topics/alerts`.
static TOPIC_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\Aprojects/[^/]+/topics/[^/]+\z").unwrap());

/// A Pub/Sub subscription's full name, such as `projects/my-project/subscriptions/alerts`.
static SUBSCRIPTION_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\Aprojects/[^/]+/subscriptions/[^/]+\z").unwrap());

/// `name`, if `pattern` matches it in full, or else what it should look like.
fn check_name<E: serde::de::Error>(
    name: String,
    pattern: &Regex,
    example: &str,
) -> Result<String, E> {
    if pattern.is_match(&name) {
        Ok(name)
    } else {
        Err(E::custom(format!(
            "not a full name such as {example}: {name}"
        )))
    }
}

/// A name that `pattern` matches in full.
fn deserialize_name<'de, D: Deserializer<'de>>(
    deserializer: D,
    pattern: &Regex,
    example: &str,
) -> Result<String, D::Error> {
    check_name(String::deserialize(deserializer)?, pattern, example)
}

/// A subscription's full name.
pub fn deserialize_subscription<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    deserialize_name(
        deserializer,
        &SUBSCRIPTION_NAME,
        "projects/my-project/subscriptions/alerts",
    )
}

/// A topic's full name.
pub fn deserialize_topic<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    deserialize_name(
        deserializer,
        &TOPIC_NAME,
        "projects/app-project/topics/alerts",
    )
}

/// A topic's full name, where one is optional, null meaning none, as in 0.x.
pub fn deserialize_optional_topic<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let topic: Option<String> = Option::deserialize(deserializer)?;

    topic
        .map(|topic| check_name(topic, &TOPIC_NAME, "projects/app-project/topics/alerts"))
        .transpose()
}

/// The key of the Pub/Sub source on `subscription`.
pub fn key(subscription: &str) -> String {
    format!("{TYPE}:{subscription}")
}

/// Settings for every Pub/Sub source that doesn't set its own. It has no rules, since
/// `include` rules are OR'd, and a default rule would widen each source.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PubsubDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<Span>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_message: Option<NonZeroU64>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_after: Option<Span>,
}

/// A Pub/Sub source's settings, as a config holds them, each `None` unless given, so that a
/// config writes back just what was given.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PubsubConfig {
    /// The caller's own subscription, which its key is made from.
    #[serde(deserialize_with = "deserialize_subscription")]
    pub subscription: String,

    /// The topic to create the subscription on if it's missing, which it must then be
    /// attached to; without it, a missing subscription fails the source.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_topic",
        skip_serializing_if = "Option::is_none"
    )]
    pub topic: Option<String>,

    /// The messages to report: those whose view, `{"attributes": …, "data": …}`, matches any
    /// rule, or every message without any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include: Option<Vec<IncludeRule>>,

    /// The field paths of the view to keep in each message reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<Vec<FieldPath>>,

    /// The largest payload decoded, in bytes; a larger one is reported with an `error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_message: Option<NonZeroU64>,

    /// How long after it pulls a message it reports, with those pulled meanwhile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<Span>,

    /// How long it can go without events before it's reported as `botwatch.source_quiet`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_after: Option<Span>,

    /// When it starts while it has no saved state, such as before now, reaching back only to
    /// what the subscription still holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_after: Option<Time>,
}

/// How far a Pub/Sub source has got. The subscription is its cursor, so this holds only when
/// it started, what it's holding back, and what it has reported lately.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PubsubState {
    /// When it started, by Pub/Sub's clock; messages published before then are dropped.
    pub started: Time,

    /// When it first held the messages it's holding back, under its `delay`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_since: Option<Time>,

    /// Each message it has reported lately, by message ID, with when it reported it, so that
    /// a redelivery is dropped.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub seen: BTreeMap<String, Time>,
}

impl PubsubState {
    /// A state from `started`, holding nothing and having seen nothing.
    pub fn new(started: Time) -> Self {
        Self {
            started,
            held_since: None,
            seen: BTreeMap::new(),
        }
    }

    /// Where the source is up to, for people.
    pub fn describe(&self) -> String {
        let held = self.held_since.map_or_else(String::new, |since| {
            format!(", holding since {} UTC", since.to_seconds_text())
        });

        let seen = if self.seen.is_empty() {
            String::new()
        } else {
            format!(", {} seen lately", self.seen.len())
        };

        format!("from {} UTC{held}{seen}", self.started.to_seconds_text())
    }
}

/// A Pub/Sub source's events.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum PubsubEvent {
    /// A message arrived on the subscription. Its `id` is the message's ID, and its `time`
    /// when it was published.
    #[serde(rename = "pubsub.message_received")]
    MessageReceived {
        id: String,
        time: Time,

        /// The message's attributes, cut to the source's `fields`.
        attributes: Object,

        /// The payload, decoded as UTF-8 JSON, or as a string if it isn't JSON, cut to the
        /// source's `fields`; null when it can't be reported, or is cut away.
        data: Value,

        /// Why the payload can't be reported, if it can't.
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

/// What a source reports of its messages.
#[derive(Clone, Debug)]
struct Settings {
    filter: Filter,
    max_message: u64,
}

/// What a serde_json error means for a payload that's JSON botwatch can't write back out,
/// if that's why it failed, rather than it not being JSON at all. serde_json reports a
/// leading surrogate escape with no trailing one after it as an unexpected end of a hex
/// escape, and a trailing one alone as a lone leading surrogate.
fn unreportable(error: &serde_json::Error) -> Option<String> {
    let message = error.to_string();

    let is_lone_surrogate = message.starts_with("lone leading surrogate")
        || message.starts_with("unexpected end of hex escape");

    let reason = if message.starts_with("recursion limit exceeded") {
        Some("nested too deeply".to_owned())
    } else if is_lone_surrogate {
        Some("a lone surrogate escape".to_owned())
    } else if message.starts_with("number out of range") {
        Some(message)
    } else {
        None
    };

    reason.map(|reason| format!("cannot be reported: {reason}"))
}

/// A payload as JSON, or as a string if it isn't JSON, or null with why it can't be
/// reported: it's over `max_message`, isn't UTF-8, or is JSON that can't be written back out.
fn decode(data: &[u8], max_message: u64) -> (Value, Option<String>) {
    let length = data.len() as u64;

    if length > max_message {
        (
            Value::Null,
            Some(format!("{length} bytes, more than {max_message}")),
        )
    } else {
        match std::str::from_utf8(data) {
            Err(error) => (Value::Null, Some(format!("cannot be reported: {error}"))),
            Ok(text) => match serde_json::from_str::<Value>(text) {
                Ok(value) => (value, None),
                Err(error) => match unreportable(&error) {
                    Some(reason) => (Value::Null, Some(reason)),
                    None => (Value::String(text.to_owned()), None),
                },
            },
        }
    }
}

/// The event for `message`, if it's reported: if its view matches the include rules, or its
/// payload can't be reported, whatever they say.
fn to_event(message: &ReceivedMessage, settings: &Settings) -> Option<PubsubEvent> {
    let (data, error) = decode(&message.data, settings.max_message);

    let attributes: Object = message
        .attributes
        .iter()
        .map(|(name, value)| (name.clone(), Value::String(value.clone())))
        .collect();

    let mut view = Object::new();
    view.insert("attributes".to_owned(), Value::Object(attributes));
    view.insert("data".to_owned(), data);

    let is_reported = error.is_some() || settings.filter.includes(&view);

    is_reported.then(|| {
        let mut kept = settings.filter.cut(&view);

        let attributes = match kept.remove("attributes") {
            Some(Value::Object(attributes)) => attributes,
            _ => Object::new(),
        };

        PubsubEvent::MessageReceived {
            id: message.message_id.clone(),
            time: message.publish_time,
            attributes,
            data: kept.remove("data").unwrap_or(Value::Null),
            error,
        }
    })
}

/// `seen` without the messages reported more than [`SEEN_WINDOW`] before `now`, and only the
/// newest [`MAX_SEEN`] of the rest. A message's window starts no earlier than `opened`, when
/// this run opened the subscription, since a redelivery comes back only while a run is
/// pulling, however long ago the message was reported.
pub fn prune_seen(
    seen: &BTreeMap<String, Time>,
    now: Time,
    opened: Time,
) -> BTreeMap<String, Time> {
    let mut kept: Vec<(&String, &Time)> = seen
        .iter()
        .filter(|(_message_id, reported)| now.since((**reported).max(opened)) < SEEN_WINDOW)
        .collect();

    kept.sort_by(|left, right| left.1.cmp(right.1).then_with(|| left.0.cmp(right.0)));

    let skipped = kept.len().saturating_sub(MAX_SEEN);

    kept.into_iter()
        .skip(skipped)
        .map(|(message_id, reported)| (message_id.clone(), *reported))
        .collect()
}

/// A message held until it's reported, with the ack ID of each delivery of it.
struct Held {
    message_id: String,
    event: PubsubEvent,
    ack_ids: Vec<String>,
}

/// Adds the messages to report to `held`, and returns the ack IDs of those to drop:
/// published before the source started, reported already, or not included. A message
/// already held keeps the ack ID of each delivery of it, to acknowledge once it's saved.
fn hold(
    messages: Vec<ReceivedMessage>,
    saved: &PubsubState,
    held: &mut Vec<Held>,
    settings: &Settings,
) -> Vec<String> {
    let mut dropped = Vec::new();

    for message in messages {
        let holding = held
            .iter_mut()
            .find(|entry| entry.message_id == message.message_id);

        let is_new =
            message.publish_time >= saved.started && !saved.seen.contains_key(&message.message_id);

        match holding {
            Some(entry) => entry.ack_ids.push(message.ack_id),
            None => match to_event(&message, settings).filter(|_event| is_new) {
                Some(event) => held.push(Held {
                    message_id: message.message_id,
                    event,
                    ack_ids: vec![message.ack_id],
                }),
                None => dropped.push(message.ack_id),
            },
        }
    }

    dropped
}

/// When a source chooses what to deliver.
struct Moment {
    now: Time,
    opened: Time,
    delay: Delay,
    is_full: bool,
}

/// What the source delivers, from the state last delivered, `saved`, and the messages it
/// holds: their report, without a delay, once due, or once the feed is full; the checkpoint
/// that starts holding them; or nothing. Each update prunes `seen`.
fn choose_update(
    saved: &PubsubState,
    held: &[Held],
    moment: &Moment,
) -> Option<Update<PubsubState, PubsubEvent>> {
    let is_due = !moment.delay.is_on()
        || moment.is_full
        || moment.delay.is_due(saved.held_since, moment.now);

    if held.is_empty() {
        None
    } else if is_due {
        let mut seen = saved.seen.clone();
        seen.extend(
            held.iter()
                .map(|entry| (entry.message_id.clone(), moment.now)),
        );

        Some(Update {
            events: held.iter().map(|entry| entry.event.clone()).collect(),
            state: PubsubState {
                started: saved.started,
                held_since: None,
                seen: prune_seen(&seen, moment.now, moment.opened),
            },
        })
    } else if saved.held_since.is_none() {
        Some(Update::checkpoint(PubsubState {
            started: saved.started,
            held_since: Some(moment.now),
            seen: prune_seen(&saved.seen, moment.now, moment.opened),
        }))
    } else {
        None
    }
}

/// How long to wait for more messages: until the messages held fall due, or, holding none,
/// for as long as it takes.
fn find_wait(saved: &PubsubState, held: &[Held], delay: Delay, now: Time) -> Option<Duration> {
    saved
        .held_since
        .filter(|_since| !held.is_empty())
        .map(|since| delay.wait(Some(since), delay.0, now))
}

/// Where a source is in its life.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    /// It delivers its start state, opening the subscription first for a fresh one.
    Starting,

    /// It has delivered the start state it was given, and opens the subscription.
    Opening,

    /// It pulls, forever, or for one look.
    Pulling,

    /// Its look is done.
    Ended,
}

/// A failed call, as the source's failure.
fn fail(error: PubSubError) -> SourceError {
    if error.reach() == Reach::Reached {
        SourceError::Refused(Box::new(error))
    } else {
        SourceError::Failed(Box::new(error))
    }
}

/// A Pub/Sub source, as [`PubsubConfig::watch`] describes it.
struct PubsubSource {
    feed: Feed,
    settings: Settings,
    delay: Delay,
    once: bool,
    phase: Phase,

    /// The state last delivered, or the one it starts from; `None` for a fresh source until
    /// it has opened its subscription.
    saved: Option<PubsubState>,

    /// When this run opened the subscription.
    opened: Time,

    held: Vec<Held>,

    /// What the pull that showed the subscription working again found, to deliver next.
    ready: Option<Update<PubsubState, PubsubEvent>>,

    /// The ack IDs of the messages last reported, acknowledged once the run saves them.
    owed: Vec<String>,
}

impl PubsubSource {
    /// Records `update` as delivered, and wraps it. What it reports stays leased until the
    /// run saves it.
    fn deliver(
        &mut self,
        update: Update<PubsubState, PubsubEvent>,
    ) -> Step<PubsubState, PubsubEvent> {
        if !update.events.is_empty() {
            self.owed = self
                .held
                .drain(..)
                .flat_map(|entry| entry.ack_ids)
                .collect();
        }

        self.saved = Some(update.state.clone());

        Step::Update(update)
    }

    fn moment(&self) -> Moment {
        Moment {
            now: Time::now(),
            opened: self.opened,
            delay: self.delay,
            is_full: self.feed.is_full(),
        }
    }

    /// Takes in `messages`, acknowledging at once what it drops, and returns what to deliver,
    /// if anything.
    fn take(
        &mut self,
        messages: Vec<ReceivedMessage>,
        saved: &PubsubState,
    ) -> Option<Update<PubsubState, PubsubEvent>> {
        let dropped = hold(messages, saved, &mut self.held, &self.settings);
        self.feed.acknowledge(dropped);

        choose_update(saved, &self.held, &self.moment())
    }

    /// Pulls until there's something to deliver.
    async fn pull_until_update(&mut self, saved: PubsubState) -> Next<PubsubState, PubsubEvent> {
        loop {
            let wait = find_wait(&saved, &self.held, self.delay, Time::now());
            let messages = self.feed.pull(wait, true).await.map_err(fail)?;
            let update = self.take(messages, &saved);

            if self.feed.take_up() {
                self.ready = update;

                break Ok(Step::Up);
            }

            if let Some(update) = update {
                break Ok(self.deliver(update));
            }
        }
    }

    /// Pulls, each pull answered at once, until a pull returns something to report, or
    /// nothing, and delivers what it holds, if anything, ending the look.
    async fn look(&mut self, saved: PubsubState) -> Next<PubsubState, PubsubEvent> {
        let update = loop {
            let messages = self.feed.pull(None, false).await.map_err(fail)?;
            let is_empty = messages.is_empty();
            let update = self.take(messages, &saved);

            if is_empty || !self.held.is_empty() {
                break update;
            }
        };

        self.phase = Phase::Ended;

        Ok(update.map_or(Step::Done, |update| self.deliver(update)))
    }

    /// Delivers the start state: a fresh source's from now, by Pub/Sub's clock as it opens
    /// the subscription, or for one look, as it reads it, refusing one with a dead-letter
    /// policy.
    async fn start(&mut self) -> Next<PubsubState, PubsubEvent> {
        let start = match (self.saved.clone(), self.once) {
            (Some(saved), false) => {
                self.phase = Phase::Opening;

                saved
            }
            (saved, true) => {
                let found = self.feed.look_up().await.map_err(fail)?;

                if found.has_dead_letter_policy {
                    return Err(fail(PubSubError::DeadLetterPolicy(format!(
                        "{} has a dead-letter policy, under which handing messages back \
                         counts as a delivery attempt",
                        self.feed.subscription()
                    ))));
                }

                self.opened = Time::now();
                self.phase = Phase::Pulling;

                saved.unwrap_or_else(|| PubsubState::new(found.date.unwrap_or_else(Time::now)))
            }
            (None, false) => {
                let started = self.feed.open().await.map_err(fail)?;

                self.opened = Time::now();
                self.phase = Phase::Pulling;

                PubsubState::new(started)
            }
        };

        self.saved = Some(start.clone());

        Ok(Step::Update(Update::checkpoint(start)))
    }

    async fn step(&mut self) -> Next<PubsubState, PubsubEvent> {
        match (self.ready.take(), self.phase, self.saved.clone()) {
            (Some(update), _, _) => Ok(self.deliver(update)),
            (None, Phase::Starting, _) | (None, _, None) => self.start().await,
            (None, Phase::Opening, Some(saved)) => {
                self.feed.open().await.map_err(fail)?;
                self.opened = Time::now();
                self.phase = Phase::Pulling;

                self.pull_until_update(saved).await
            }
            (None, Phase::Pulling, Some(saved)) if self.once => self.look(saved).await,
            (None, Phase::Pulling, Some(saved)) => self.pull_until_update(saved).await,
            (None, Phase::Ended, Some(_saved)) => Ok(Step::Done),
        }
    }
}

impl Source for PubsubSource {
    type State = PubsubState;

    type Event = PubsubEvent;

    async fn next(&mut self) -> Next<PubsubState, PubsubEvent> {
        self.step().await
    }

    /// Acknowledges what the update just saved reported, before anything can stop the
    /// source, so the handoff survives a run that departs at once.
    fn saved(&mut self) {
        let owed = std::mem::take(&mut self.owed);

        self.feed.acknowledge(owed);
    }

    fn follow(&mut self, from: Instant) {
        self.feed.follow(from);
    }
}

impl SourceSettings for PubsubConfig {
    type Defaults = PubsubDefaults;

    /// The source's key, `pubsub:<subscription>`.
    fn key(&self) -> String {
        key(&self.subscription)
    }

    /// How long it can go quiet before it's reported, if ever.
    fn quiet_after(&self) -> Option<Duration> {
        self.quiet_after.map(|Span(duration)| duration)
    }

    /// Checks what serde can't.
    fn check(&self) -> Result<(), InvalidSetting> {
        settings::check_quiet_after(self.quiet_after)
    }

    /// This source as it runs: each setting it leaves unset from `defaults`, if given there.
    fn resolve(&self, defaults: &PubsubDefaults) -> PubsubConfig {
        PubsubConfig {
            delay: self.delay.or(defaults.delay),
            max_message: self.max_message.or(defaults.max_message),
            quiet_after: self.quiet_after.or(defaults.quiet_after),
            ..self.clone()
        }
    }
}

impl PubsubConfig {
    /// Its source on `engine`, from `stored`, its saved state, or else its start state, or
    /// else from now, by Pub/Sub's clock. It first delivers that state as a checkpoint, and
    /// then reports each message published since it started, acknowledging it once the run
    /// has saved the update that reports it, and dropping others at once. For a peek, it
    /// makes one look, never creating its subscription or acknowledging what it reports, and
    /// holds nothing back.
    pub fn watch(
        &self,
        engine: &Engine,
        stored: Option<&Value>,
        policy: Policy,
    ) -> Result<BoxSource, SourceError> {
        let once = policy.is_peek();
        let saved: Option<PubsubState> = source::untag_state(TYPE, stored)?;
        let start = saved.or_else(|| self.start_after.map(PubsubState::new));

        let feed = engine.feed(
            &self.key(),
            &self.subscription,
            self.topic.as_deref(),
            !once,
        );

        let source = PubsubSource {
            feed,
            settings: Settings {
                filter: Filter {
                    include: self.include.clone().unwrap_or_default(),
                    fields: self.fields.clone(),
                },
                max_message: self
                    .max_message
                    .map_or(DEFAULT_MAX_MESSAGE, NonZeroU64::get),
            },
            delay: policy.delay(self.delay),
            once,
            phase: Phase::Starting,
            saved: start,
            opened: Time::now(),
            held: Vec::new(),
            ready: None,
            owed: Vec::new(),
        };

        Ok(source::erase(TYPE, source))
    }

    /// Where the source whose state is `stored` is up to, for people, if it's a Pub/Sub
    /// source's.
    pub fn describe(stored: &Value) -> Option<String> {
        let state: Option<PubsubState> = source::untag_state(TYPE, Some(stored)).ok()?;

        state.map(|state| state.describe())
    }
}

/// Why a run of Pub/Sub sources needs a state file.
const NEEDS_STATE: &str = "a Pub/Sub source needs --state: it consumes the messages it reports, so it \
                           needs a durable record of them";

/// The Pub/Sub source type, whose sources take their feeds from the run's engine. It reads
/// the config's doorbell, too, which the doorbell's service runs.
pub struct PubsubType;

impl TypedSourceType for PubsubType {
    type Settings = PubsubConfig;

    type State = PubsubState;

    const KIND: &'static str = TYPE;

    const USES_NETWORK: bool = true;

    /// Checks the doorbell, and that no source shares its subscription, since they'd split its
    /// messages.
    fn check_config(&self, config: &Config) -> Result<(), ConfigError> {
        let doorbell = rings::doorbell(config)?;
        let doorbell_key = doorbell
            .as_ref()
            .map(|doorbell| key(&doorbell.pubsub.subscription));

        let is_shared = config
            .sources()
            .iter()
            .filter(|source| source.kind() == TYPE)
            .filter_map(|source| PubsubConfig::parse(source).ok())
            .any(|source| Some(source.key()) == doorbell_key);

        match doorbell {
            Some(doorbell) if is_shared => Err(InvalidSetting(format!(
                "{} is both the doorbell and a source: each needs a subscription of its own",
                doorbell.pubsub.subscription
            ))
            .into()),
            _ => Ok(()),
        }
    }

    fn needs(&self, _configs: &Configs<PubsubConfig>) -> Needs {
        Needs::from([engine::SERVICE])
    }

    fn build(
        &self,
        configs: Configs<PubsubConfig>,
        stored: Stored,
        policy: Policy,
        services: &Services,
    ) -> Result<Built, ConfigError> {
        if policy
            == (Policy::Run {
                has_state_file: false,
            })
        {
            return Err(InvalidSetting(NEEDS_STATE.to_owned()).into());
        }

        let engine: &Engine = services
            .get(engine::SERVICE)
            .ok_or_else(|| ConfigError::Type {
                kind: TYPE.to_owned(),
                error: "the Pub/Sub engine isn't started".into(),
            })?;

        Built::of(&configs.sources, &stored, |config, state| {
            config.watch(engine, state, policy)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;

    use crate::pubsub::engine::Outage;
    use crate::pubsub::testing::FakePubSub;
    use crate::pubsub::testing::SUBSCRIPTION;
    use crate::pubsub::testing::TOPIC;
    use crate::pubsub::testing::Verb;
    use crate::registry::Registry;
    use crate::service::Service;
    use crate::source::ErasedStep;

    const STARTED: &str = "2026-08-01T16:00:00.000Z";

    /// A peek's policy with `once`, and otherwise a run's, with its state file.
    fn policy(once: bool) -> Policy {
        if once {
            Policy::Peek
        } else {
            Policy::Run {
                has_state_file: true,
            }
        }
    }

    fn config(settings: Value) -> PubsubConfig {
        let mut config = serde_json::json!({"subscription": SUBSCRIPTION, "topic": TOPIC});

        if let (Value::Object(config), Value::Object(settings)) = (&mut config, settings) {
            config.extend(settings);
        }

        serde_json::from_value(config).unwrap()
    }

    fn source(
        fake: &Arc<FakePubSub>,
        settings: Value,
        stored: Option<Value>,
        once: bool,
    ) -> (Engine, BoxSource) {
        let (engine, _outages) = Engine::new(fake.clone());
        let source = config(settings)
            .watch(&engine, stored.as_ref(), policy(once))
            .unwrap();

        (engine, source)
    }

    async fn step(source: &mut BoxSource) -> ErasedStep {
        source.next().await.unwrap()
    }

    fn update(step: ErasedStep) -> Update<Value, Value> {
        match step {
            Step::Update(update) => update,
            other => panic!("not an update: {other:?}"),
        }
    }

    fn failure(outcome: Result<ErasedStep, SourceError>) -> PubSubError {
        match outcome {
            Err(SourceError::Failed(error) | SourceError::Refused(error)) => {
                error.downcast_ref::<PubSubError>().unwrap().clone()
            }
            other => panic!("not a Pub/Sub failure: {other:?}"),
        }
    }

    fn data(events: &[Value]) -> Vec<Value> {
        events.iter().map(|event| event["data"].clone()).collect()
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    fn stored(state: Value) -> Option<Value> {
        let mut stored = serde_json::json!({"type": TYPE});

        if let (Value::Object(stored), Value::Object(state)) = (&mut stored, state) {
            stored.extend(state);
        }

        Some(stored)
    }

    #[tokio::test(start_paused = true)]
    async fn watch_starts_from_now_by_pubsubs_clock() {
        let fake = FakePubSub::new();
        let (_engine, mut source) = source(&fake, serde_json::json!({}), None, false);

        let start = update(step(&mut source).await);

        assert_eq!(start.events, Vec::<Value>::new());
        assert_eq!(
            start.state,
            serde_json::json!({"type": "pubsub", "started": STARTED})
        );
    }

    #[tokio::test(start_paused = true)]
    async fn watch_reports_attributes_and_decoded_data() {
        let fake = FakePubSub::new();
        let message_id = fake.publish(br#"{"incident": {"state": "open"}}"#, &[("type", "alert")]);
        fake.publish(b"123", &[]);
        fake.publish(b"", &[]);
        fake.publish(b"disk almost full", &[]);
        let (_engine, mut source) = source(&fake, serde_json::json!({}), None, false);

        step(&mut source).await;
        let reported = update(step(&mut source).await);

        let first = &reported.events[0];
        assert_eq!(first["type"], "pubsub.message_received");
        assert_eq!(first["id"], message_id);
        assert_eq!(first["attributes"], serde_json::json!({"type": "alert"}));
        assert!(first.get("error").is_none());
        assert_eq!(
            data(&reported.events),
            [
                serde_json::json!({"incident": {"state": "open"}}),
                serde_json::json!(123),
                serde_json::json!(""),
                serde_json::json!("disk almost full"),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn watch_filters_and_cuts_messages_dropping_the_rest_at_once() {
        let fake = FakePubSub::new();
        fake.publish(
            br#"{"incident": "open", "policy": "cpu"}"#,
            &[("type", "alert")],
        );
        fake.publish(br#"{"incident": "noise"}"#, &[("type", "info")]);
        let (_engine, mut source) = source(
            &fake,
            serde_json::json!({"include": [{"attributes.type": "alert"}], "fields": ["data.incident"]}),
            None,
            false,
        );

        step(&mut source).await;
        let reported = update(step(&mut source).await);
        settle().await;

        assert_eq!(reported.events.len(), 1);
        assert_eq!(reported.events[0]["attributes"], serde_json::json!({}));
        assert_eq!(
            reported.events[0]["data"],
            serde_json::json!({"incident": "open"})
        );
        assert_eq!(fake.state().acked, ["ack-2"]);
    }

    #[tokio::test(start_paused = true)]
    async fn watch_reports_a_payload_it_cannot_whatever_include_says() {
        let fake = FakePubSub::new();
        fake.publish(b"\"too long\"", &[("type", "info"), ("region", "eu")]);
        fake.publish(b"\xff\xfe", &[("type", "info")]);
        fake.publish(&[b'['; 200], &[("type", "info")]);
        let (_engine, mut source) = source(
            &fake,
            serde_json::json!({
                "include": [{"attributes.type": "alert"}],
                "fields": ["attributes.type", "data"],
                "max_message": 8,
            }),
            None,
            false,
        );

        step(&mut source).await;
        let reported = update(step(&mut source).await);

        let errors: Vec<&Value> = reported
            .events
            .iter()
            .map(|event| &event["error"])
            .collect();
        assert_eq!(
            data(&reported.events),
            [Value::Null, Value::Null, Value::Null]
        );
        assert_eq!(errors[0], "10 bytes, more than 8");
        assert!(
            errors[1]
                .as_str()
                .unwrap()
                .starts_with("cannot be reported: invalid utf-8")
        );
        assert_eq!(errors[2], "200 bytes, more than 8");
        assert_eq!(
            reported.events[0]["attributes"],
            serde_json::json!({"type": "info"})
        );
    }

    #[test]
    fn decode_refuses_json_it_cannot_write_back_out() {
        let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));

        let (deep_data, deep_error) = decode(deep.as_bytes(), DEFAULT_MAX_MESSAGE);
        let (huge_data, huge_error) = decode(b"1e400", DEFAULT_MAX_MESSAGE);

        assert_eq!(deep_data, Value::Null);
        assert_eq!(deep_error.unwrap(), "cannot be reported: nested too deeply");
        assert_eq!(huge_data, Value::Null);
        assert!(
            huge_error
                .unwrap()
                .starts_with("cannot be reported: number out of range")
        );
    }

    #[test]
    fn decode_refuses_a_lone_surrogate_escape_but_reads_a_pair() {
        let lone = [r#""\ud800""#, r#""\ud800x""#, r#""\udc00""#];

        let decoded: Vec<(Value, Option<String>)> = lone
            .iter()
            .map(|payload| decode(payload.as_bytes(), DEFAULT_MAX_MESSAGE))
            .collect();
        let pair = decode(r#""\ud83d\ude00""#.as_bytes(), DEFAULT_MAX_MESSAGE);

        let refused = (
            Value::Null,
            Some("cannot be reported: a lone surrogate escape".to_owned()),
        );
        assert_eq!(decoded, [refused.clone(), refused.clone(), refused]);
        assert_eq!(pair, (Value::String("\u{1f600}".to_owned()), None));
    }

    #[tokio::test(start_paused = true)]
    async fn watch_acknowledges_only_once_saved() {
        let fake = FakePubSub::new();
        fake.publish(b"reported", &[]);
        let (_engine, mut source) = source(&fake, serde_json::json!({}), None, false);

        step(&mut source).await;
        source.saved();
        step(&mut source).await;
        settle().await;
        let before = fake.state().acked.clone();
        source.saved();
        settle().await;

        assert_eq!(before, Vec::<String>::new());
        assert_eq!(fake.state().acked, ["ack-1"]);
    }

    #[tokio::test(start_paused = true)]
    async fn watch_hands_back_a_report_never_saved() {
        let fake = FakePubSub::new();
        fake.publish(b"never saved", &[]);
        let (engine, mut source) = source(&fake, serde_json::json!({}), None, false);

        step(&mut source).await;
        step(&mut source).await;
        drop(source);
        Box::new(engine).close().await;

        assert_eq!(fake.state().acked, Vec::<String>::new());
        assert_eq!(
            fake.state().deadlines.last().cloned(),
            Some((vec!["ack-1".to_owned()], 0))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn watch_drops_what_it_has_seen_or_what_came_before_it_started() {
        let fake = FakePubSub::new();
        let early = Time::parse("2026-08-01T15:59:59Z").unwrap();
        let seen = fake.publish(b"reported in an earlier run", &[]);
        fake.publish_at(b"published before it started", &[], early);
        let new = fake.publish(b"new", &[]);
        let state = serde_json::json!({"started": STARTED, "seen": {seen.clone(): Time::now()}});
        let (_engine, mut source) = source(&fake, serde_json::json!({}), stored(state), false);

        step(&mut source).await;
        let reported = update(step(&mut source).await);
        settle().await;

        assert_eq!(reported.events.len(), 1);
        assert_eq!(reported.events[0]["id"], new);
        assert_eq!(fake.state().acked, ["ack-1", "ack-2"]);
        assert!(reported.state["seen"].get(&seen).is_some());
        assert!(reported.state["seen"].get(&new).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn watch_opens_after_delivering_a_saved_state() {
        let fake = FakePubSub::new();
        let state = serde_json::json!({"started": STARTED});
        let (_engine, mut source) =
            source(&fake, serde_json::json!({}), stored(state.clone()), false);

        let start = update(step(&mut source).await);
        let calls_at_start = fake.state().calls.clone();

        assert_eq!(start.state, stored(state).unwrap());
        assert_eq!(calls_at_start, []);
    }

    #[tokio::test]
    async fn watch_holds_and_reports_at_its_delay_with_what_came_meanwhile() {
        let fake = FakePubSub::new();
        fake.publish(b"first", &[]);
        let (_engine, mut source) =
            source(&fake, serde_json::json!({"delay": "300ms"}), None, false);

        step(&mut source).await;
        let holding = update(step(&mut source).await);
        fake.publish(b"second", &[]);
        let started = tokio::time::Instant::now();
        let reported = update(step(&mut source).await);

        assert_eq!(holding.events, Vec::<Value>::new());
        assert!(holding.state.get("held_since").is_some());
        assert_eq!(data(&reported.events), ["first", "second"]);
        assert!(reported.state.get("held_since").is_none());
        assert!(started.elapsed() >= Duration::from_millis(200));
    }

    #[tokio::test(start_paused = true)]
    async fn watch_reports_a_hold_that_fills_the_cap() {
        let fake = FakePubSub::new();

        for number in 0..engine::MAX_OUTSTANDING {
            fake.publish(format!("{number}").as_bytes(), &[]);
        }

        let (_engine, mut source) = source(&fake, serde_json::json!({"delay": "1h"}), None, false);

        step(&mut source).await;
        let reported = update(step(&mut source).await);

        assert_eq!(reported.events.len(), engine::MAX_OUTSTANDING);
    }

    #[tokio::test]
    async fn watch_keeps_a_due_hold_until_a_message_arrives() {
        let fake = FakePubSub::new();
        let an_hour_ago = Time::parse("2026-08-01T15:00:00Z").unwrap();
        let state =
            serde_json::json!({"started": "2026-08-01T14:00:00Z", "held_since": an_hour_ago});
        let (_engine, mut source) = source(
            &fake,
            serde_json::json!({"delay": "60s"}),
            stored(state),
            false,
        );

        step(&mut source).await;
        let waited = tokio::time::timeout(Duration::from_millis(100), source.next()).await;
        fake.publish(b"arrived", &[]);
        let reported = update(step(&mut source).await);

        assert!(waited.is_err());
        assert_eq!(data(&reported.events), ["arrived"]);
        assert!(reported.state.get("held_since").is_none());
    }

    #[tokio::test]
    async fn watch_reports_at_the_original_deadline() {
        let fake = FakePubSub::new();
        let held_since = Time::now();
        let state = serde_json::json!({"started": STARTED, "held_since": held_since});
        let (_engine, mut source) = source(
            &fake,
            serde_json::json!({"delay": "400ms"}),
            stored(state),
            false,
        );

        step(&mut source).await;
        fake.publish(b"held over", &[]);
        let reported = update(step(&mut source).await);

        assert_eq!(data(&reported.events), ["held over"]);
        assert!(Time::now().since(held_since) >= Duration::from_millis(400));
    }

    #[tokio::test]
    async fn watch_keeps_each_delivery_of_a_held_message() {
        let fake = FakePubSub::new();
        fake.publish(b"delivered twice", &[]);
        let (_engine, mut source) =
            source(&fake, serde_json::json!({"delay": "300ms"}), None, false);

        step(&mut source).await;
        source.saved();
        step(&mut source).await;
        source.saved();
        fake.expire_leases();
        let reported = update(step(&mut source).await);
        settle().await;
        let before = fake.state().acked.clone();
        source.saved();
        settle().await;

        assert_eq!(reported.events.len(), 1);
        assert_eq!(before, Vec::<String>::new());
        assert_eq!(fake.state().acked, ["ack-1", "ack-1.1"]);
    }

    #[tokio::test(start_paused = true)]
    async fn watch_says_a_followed_source_works_once_a_pull_succeeds_even_an_empty_one() {
        let fake = FakePubSub::new();
        let (_engine, mut quiet) = source(&fake, serde_json::json!({}), None, false);
        let (_other_engine, mut busy) = source(&fake, serde_json::json!({}), None, false);
        quiet.follow(Instant::now());
        busy.follow(Instant::now());

        update(step(&mut quiet).await);
        let empty = step(&mut quiet).await;
        drop(quiet);
        update(step(&mut busy).await);
        fake.publish(b"new", &[]);
        let full = step(&mut busy).await;
        let reported = update(step(&mut busy).await);

        assert_eq!(empty, Step::Up);
        assert_eq!(full, Step::Up);
        assert_eq!(data(&reported.events), ["new"]);
    }

    /// Pub/Sub holds each pull open until a message comes, or for a while.
    #[tokio::test(start_paused = true)]
    async fn watch_says_a_followed_source_works_no_sooner_than_asked() {
        let started = Instant::now();
        let from = Duration::from_secs(300);
        let fake = FakePubSub::new();
        let (_engine, mut source) = source(&fake, serde_json::json!({}), None, false);
        source.follow(started + from);
        update(step(&mut source).await);

        let up = step(&mut source).await;

        assert_eq!(up, Step::Up);
        assert!((from..2 * from).contains(&started.elapsed()));
    }

    /// The subscription opens, which doesn't show that it can be pulled from.
    #[tokio::test(start_paused = true)]
    async fn watch_never_says_a_source_works_that_cannot_be_pulled_from() {
        let fake = FakePubSub::new();
        let (_engine, mut source) = source(&fake, serde_json::json!({}), None, false);
        source.follow(Instant::now());
        update(step(&mut source).await);
        fake.state().failure = PubSubError::Status {
            status: 403,
            message: "HTTP 403: denied".to_owned(),
        };
        fake.state().fail_verbs = Some(vec![Verb::Pull]);
        fake.state().failing = true;

        let failed = failure(source.next().await);

        assert_eq!(failed.status(), Some(403));
    }

    #[tokio::test(start_paused = true)]
    async fn watch_says_a_source_works_after_it_went_down_unasked() {
        let fake = FakePubSub::new();
        let (engine, mut outages) = Engine::new(fake.clone());
        let mut source = config(serde_json::json!({}))
            .watch(&engine, None, policy(false))
            .unwrap();
        update(step(&mut source).await);
        fake.state().failing = true;

        let watching = tokio::spawn(async move { step(&mut source).await });
        tokio::time::sleep(engine::DOWN_AFTER + Duration::from_secs(5)).await;
        let outages: Vec<Outage> = std::iter::from_fn(|| outages.try_recv().ok()).collect();
        fake.state().failing = false;
        let recovered = watching.await.unwrap();

        assert!(
            outages
                .iter()
                .any(|outage| matches!(outage, Outage::Source { .. }))
        );
        assert_eq!(recovered, Step::Up);
    }

    #[tokio::test(start_paused = true)]
    async fn watch_once_looks_without_creating_and_hands_back_what_it_reports() {
        let fake = FakePubSub::new();
        fake.publish(br#"{"level": "debug"}"#, &[]);
        fake.publish(br#"{"level": "error"}"#, &[]);
        let (engine, mut source) = source(
            &fake,
            serde_json::json!({"include": [{"data.level": "error"}]}),
            None,
            true,
        );

        let start = update(step(&mut source).await);
        let reported = update(step(&mut source).await);
        let ended = step(&mut source).await;
        drop(source);
        Box::new(engine).close().await;

        assert_eq!(start.state["started"], STARTED);
        assert_eq!(
            data(&reported.events),
            [serde_json::json!({"level": "error"})]
        );
        assert_eq!(ended, Step::Done);
        assert_eq!(fake.state().pulls, [(100, true)]);
        assert_eq!(fake.state().acked, ["ack-1"]);
        assert_eq!(
            fake.state().deadlines.last().cloned(),
            Some((vec!["ack-2".to_owned()], 0))
        );
        assert!(!fake.state().calls.contains(&Verb::Create));
    }

    #[tokio::test(start_paused = true)]
    async fn watch_once_ends_after_an_empty_pull() {
        let fake = FakePubSub::new();
        let (_engine, mut source) = source(&fake, serde_json::json!({}), None, true);

        step(&mut source).await;
        let ended = step(&mut source).await;

        assert_eq!(ended, Step::Done);
    }

    #[tokio::test(start_paused = true)]
    async fn watch_once_refuses_a_missing_subscription_and_a_dead_letter_policy() {
        let fake = FakePubSub::new();
        fake.state().dead_letters.insert(SUBSCRIPTION.to_owned());
        let (_engine, mut lettered) = source(&fake, serde_json::json!({}), None, true);

        let dead_letter = failure(lettered.next().await);
        fake.state().subscriptions.clear();
        let (_engine, mut missing) = source(&fake, serde_json::json!({}), None, true);
        let missing = failure(missing.next().await);

        assert!(matches!(dead_letter, PubSubError::DeadLetterPolicy(_)));
        assert!(matches!(missing, PubSubError::MissingSubscription(_)));
        assert_eq!(fake.state().pulls, []);
    }

    #[test]
    fn prune_seen_keeps_ten_minutes_from_reporting_or_opening() {
        let now = Time::parse("2026-08-01T16:10:00Z").unwrap();
        let time = |text: &str| Time::parse(text).unwrap();
        let seen = BTreeMap::from([
            ("17284711290001".to_owned(), time("2026-08-01T15:59:00Z")),
            ("17284711290002".to_owned(), time("2026-08-01T16:00:01Z")),
        ]);

        let pruned = prune_seen(&seen, now, time("2026-08-01T15:00:00Z"));
        let kept_from_opening = prune_seen(&seen, now, time("2026-08-01T16:05:00Z"));

        assert_eq!(pruned.keys().collect::<Vec<_>>(), ["17284711290002"]);
        assert_eq!(kept_from_opening.len(), 2);
    }

    #[test]
    fn prune_seen_keeps_the_newest() {
        let now = Time::parse("2026-08-01T16:00:00Z").unwrap();
        let seen: BTreeMap<String, Time> = (0..MAX_SEEN + 5)
            .map(|number| {
                let millis = i64::try_from(number).unwrap();
                let reported = Time::of(
                    chrono::DateTime::from_timestamp_millis(now.millis() - millis).unwrap(),
                );

                (format!("{number:05}"), reported)
            })
            .collect();

        let pruned = prune_seen(&seen, now, now);

        assert_eq!(pruned.len(), MAX_SEEN);
        assert!(pruned.contains_key("00000"));
        assert!(!pruned.contains_key(&format!("{:05}", MAX_SEEN + 4)));
    }

    /// The message `message_id`, held under its first delivery.
    fn held_message(message_id: &str) -> Held {
        Held {
            message_id: message_id.to_owned(),
            event: PubsubEvent::MessageReceived {
                id: message_id.to_owned(),
                time: Time::parse(STARTED).unwrap(),
                attributes: Object::new(),
                data: Value::String("disk almost full".to_owned()),
                error: None,
            },
            ack_ids: vec!["ack-3".to_owned()],
        }
    }

    #[test]
    fn choose_update_records_a_report_as_made_now_and_prunes_seen_as_it_reports_or_holds() {
        let time = |text: &str| Time::parse(text).unwrap();
        let now = time("2026-08-01T16:30:00Z");
        let recent = ("17284711290002".to_owned(), time("2026-08-01T16:25:00Z"));
        let saved = PubsubState {
            started: time(STARTED),
            held_since: None,
            seen: BTreeMap::from([
                ("17284711290001".to_owned(), time("2026-08-01T16:19:00Z")),
                recent.clone(),
            ]),
        };
        let held = [held_message("17284711290003")];

        // A run that opened its subscription 15 minutes ago, without a delay or with one.
        let moment = |delay: Duration| Moment {
            now,
            opened: time("2026-08-01T16:15:00Z"),
            delay: Delay(delay),
            is_full: false,
        };

        let reported = choose_update(&saved, &held, &moment(Duration::ZERO)).unwrap();
        let holding = choose_update(&saved, &held, &moment(Duration::from_secs(60))).unwrap();

        assert_eq!(reported.events.len(), 1);
        assert_eq!(
            reported.state.seen,
            BTreeMap::from([recent.clone(), ("17284711290003".to_owned(), now)])
        );
        assert_eq!(holding.events, Vec::<PubsubEvent>::new());
        assert_eq!(holding.state.held_since, Some(now));
        assert_eq!(holding.state.seen, BTreeMap::from([recent]));
    }

    #[test]
    fn state_leaves_out_what_is_empty_and_describes_itself() {
        let mut state = PubsubState::new(Time::parse(STARTED).unwrap());

        let written = serde_json::to_value(&state).unwrap();
        state.held_since = Time::parse("2026-08-01T16:05:00Z").ok();
        state
            .seen
            .insert("17284711290001".to_owned(), Time::parse(STARTED).unwrap());

        assert_eq!(written, serde_json::json!({"started": STARTED}));
        assert_eq!(
            state.describe(),
            "from 2026-08-01 16:00:00 UTC, holding since 2026-08-01 16:05:00 UTC, 1 seen lately"
        );
    }

    #[test]
    fn config_takes_full_names_and_its_defaults() {
        let bad: Result<PubsubConfig, _> =
            serde_json::from_value(serde_json::json!({"subscription": "alerts"}));
        let wrong_topic: Result<PubsubConfig, _> = serde_json::from_value(
            serde_json::json!({"subscription": SUBSCRIPTION, "topic": "alerts"}),
        );
        let defaults = PubsubDefaults {
            delay: Some(Span(Duration::from_secs(30))),
            max_message: NonZeroU64::new(4096),
            quiet_after: None,
        };

        let resolved = config(serde_json::json!({"max_message": 1024})).resolve(&defaults);

        assert!(bad.is_err());
        assert!(wrong_topic.is_err());
        assert_eq!(
            config(serde_json::json!({})).key(),
            "pubsub:projects/my-project/subscriptions/alerts"
        );
        assert_eq!(resolved.delay, Some(Span(Duration::from_secs(30))));
        assert_eq!(resolved.max_message, NonZeroU64::new(1024));
    }

    fn registry() -> Registry {
        let mut registry = Registry::default();
        registry.register(Box::new(PubsubType));

        registry
    }

    const DOORBELL: &str = r#"
doorbell:
  poll_interval: 10m
  pubsub:
    topic: projects/app-project/topics/slack-doorbells
    subscription: projects/my-project/subscriptions/botwatch-me
"#;

    #[test]
    fn check_config_reads_the_doorbell_and_refuses_one_sharing_a_sources_subscription() {
        let shared = format!(
            "{DOORBELL}sources:\n  - {{type: pubsub, subscription: projects/my-project/subscriptions/botwatch-me}}\n"
        );
        let ring_entry = r#"{"sources": [{"type": "pubsub", "subscription": "projects/my-project/subscriptions/botwatch-me", "rings": "slack"}]}"#;

        let config = registry().parse(DOORBELL, false).unwrap();
        let doorbell = rings::doorbell(&config).unwrap().unwrap();

        assert_eq!(
            doorbell.pubsub.topic,
            "projects/app-project/topics/slack-doorbells"
        );
        assert_eq!(doorbell.safety_net(), Duration::from_secs(600));
        assert!(registry().parse(&shared, false).is_err());
        assert!(registry().parse(ring_entry, true).is_err());
    }

    #[test]
    fn build_refuses_a_run_without_a_state_file_or_the_engine() {
        let configs = || Configs {
            sources: vec![config(serde_json::json!({}))],
            defaults: None,
            token_command: None,
            directory: "/home/me".into(),
        };
        let build = |policy| {
            TypedSourceType::build(
                &PubsubType,
                configs(),
                Stored::new(),
                policy,
                &Services::default(),
            )
        };

        let stateless = build(Policy::Run {
            has_state_file: false,
        });
        let unserved = build(Policy::Run {
            has_state_file: true,
        });

        assert!(matches!(stateless, Err(ConfigError::Invalid(_))));
        assert!(matches!(unserved, Err(ConfigError::Type { kind, .. }) if kind == TYPE));
    }
}
