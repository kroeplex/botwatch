//! The ring source: a Pub/Sub subscription whose messages ring Slack sources, as doorbells,
//! rather than being reported, so that they poll at once. Each Slack source hears the rings
//! for its view of a conversation through a [`Listener`], and acknowledges each once a poll
//! has answered it. Its config is the top-level `doorbell`.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::Weak;
use std::time::Duration;

use futures::FutureExt;
use futures::future::BoxFuture;
use regex::Regex;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::config::ConfigError;
use crate::duration::Span;
use crate::pubsub;
use crate::pubsub::api::PubSubError;
use crate::pubsub::api::ReceivedMessage;
use crate::pubsub::engine::Acknowledger;
use crate::pubsub::engine::Engine;
use crate::pubsub::engine::Feed;
use crate::pubsub::engine::FeedSpec;
use crate::pubsub::engine::Hooks;
use crate::pubsub::engine::Mode;
use crate::pubsub::engine::Outage;
use crate::registry::Registry;
use crate::service::Needs;
use crate::service::Service;
use crate::service::ServiceType;
use crate::service::Services;
use crate::service::Started;
use crate::settings;
use crate::settings::InvalidSetting;
use crate::slack::ts::Ts;
use crate::source::BoxError;
use crate::time::Time;

/// The doorbell contract's version, as its `botwatch` attribute carries it.
pub const CONTRACT_VERSION: &str = "1";

/// How often a rung source polls while the ring source is up, unless its config sets it.
pub const DEFAULT_SAFETY_NET: Duration = Duration::from_secs(5 * 60);

/// A Slack conversation's ID, such as `C0123456789`.
static CONVERSATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[A-Z0-9]+\z").unwrap());

/// The Slack timestamp in `text`, if given: `Some(None)` without it, and `None` for one
/// that isn't a timestamp.
fn parse_optional_ts(text: Option<&String>) -> Option<Option<Ts>> {
    match text {
        None => Some(None),
        Some(text) => Ts::parse(text).ok().map(Some),
    }
}

/// A doorbell for one view of a conversation, its top level or one thread: for a new
/// message, or for an edit to one.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Ring {
    pub conversation: String,

    /// The thread's parent `ts`, or `None` for the top level.
    pub thread_ts: Option<Ts>,

    /// The `ts` of the message that's new, or edited.
    pub ts: Ts,

    /// The edit's own `ts`, on an edit's ring.
    pub edited: Option<Ts>,
}

impl Ring {
    /// The ring a doorbell's attributes describe, or `None` for one of a version or type this
    /// botwatch doesn't know, or that's malformed. Attributes it doesn't know are ignored.
    pub fn parse(attributes: &BTreeMap<String, String>) -> Option<Self> {
        let attribute = |name: &str| attributes.get(name);

        let is_known = attribute("botwatch").map(String::as_str) == Some(CONTRACT_VERSION)
            && attribute("type").map(String::as_str) == Some("slack");

        let conversation = attribute("conversation")
            .filter(|conversation| is_known && CONVERSATION.is_match(conversation))?;

        Some(Self {
            conversation: conversation.clone(),
            thread_ts: parse_optional_ts(attribute("thread_ts"))?,
            ts: Ts::parse(attribute("ts")?).ok()?,
            edited: parse_optional_ts(attribute("edited"))?,
        })
    }

    /// Whether a source that reports only messages after `after`, and has recorded the
    /// edits shown in `reported`, by message `ts`, has answered this ring. A new message's
    /// ring is answered once `after` reaches it; an edit's, once a poll has shown its message
    /// at that edit or later, and at once for a message the source doesn't watch for edits
    /// that `after` has passed.
    pub fn is_answered(&self, after: Ts, reported: &BTreeMap<Ts, Option<Ts>>) -> bool {
        match (self.edited, reported.get(&self.ts)) {
            (Some(edited), Some(shown)) => shown.is_some_and(|shown| shown >= edited),
            _ => self.ts <= after,
        }
    }
}

/// A ring as a listener holds it, with its delivery's ack ID.
#[derive(Clone, Debug)]
struct Heard {
    ring: Ring,
    ack_id: String,

    /// When it arrived.
    heard_at: Instant,
}

/// Whether `heard` arrived before `heard_before`, if given.
fn is_heard_before(heard: &Heard, heard_before: Option<Instant>) -> bool {
    heard_before.is_none_or(|before| heard.heard_at < before)
}

/// What one listener has heard and not yet acknowledged.
#[derive(Default)]
struct HeardRings {
    heard: Vec<Heard>,

    /// Rings for threads no source watches, which nothing else here sees.
    thread_heard: Vec<Heard>,

    newest_heard: Option<Ts>,
}

/// Locks `mutex`, through a panic that poisoned it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether the ring source is up, and since when.
#[derive(Clone, Copy, Debug, Default)]
struct Status {
    is_up: bool,

    /// Whether it has gone down since it last came up, or since it started.
    is_down: bool,

    /// When it last came up, by the local clock.
    up_since: Option<Time>,

    /// When it last came up, by the runtime's clock.
    up_at: Option<Instant>,
}

/// A listener's rings, and the signal that wakes its source.
#[derive(Default)]
struct ListenerShared {
    rings: Mutex<HeardRings>,
    changed: Notify,
}

impl ListenerShared {
    fn lock(&self) -> MutexGuard<'_, HeardRings> {
        lock(&self.rings)
    }

    fn hear(&self, heard: Heard) {
        let mut rings = self.lock();

        let is_newest = rings
            .newest_heard
            .is_none_or(|newest| heard.ring.ts > newest);

        if is_newest {
            rings.newest_heard = Some(heard.ring.ts);
        }

        rings.heard.push(heard);
        drop(rings);

        self.changed.notify_one();
    }

    fn hear_thread(&self, heard: Heard) {
        self.lock().thread_heard.push(heard);
        self.changed.notify_one();
    }

    /// Takes the rings heard for `thread_ts`, a thread that had no listener.
    fn take_thread(&self, thread_ts: Option<Ts>) -> Vec<Heard> {
        let mut rings = self.lock();

        let (taken, kept): (Vec<Heard>, Vec<Heard>) = rings
            .thread_heard
            .drain(..)
            .partition(|heard| heard.ring.thread_ts == thread_ts);

        rings.thread_heard = kept;

        taken
    }
}

/// A view of a conversation: its ID, and a thread's parent `ts`, or `None` for its top
/// level.
type View = (String, Option<Ts>);

/// Each view's listener. Rings move between listeners only under one lock on all of them, so
/// that none goes to a listener that has just handed its rings on.
type Listeners = BTreeMap<View, Arc<ListenerShared>>;

/// What the ring source, its runner and its listeners share.
struct RingShared {
    subscription: String,
    poll_interval: Duration,
    engine: Engine,
    status: Mutex<Status>,
    listeners: Mutex<Listeners>,

    /// The conversations whose top-level listener hears unwatched threads.
    discovering: Mutex<BTreeSet<String>>,

    /// Set once it has come up or gone down for the first time.
    settled: watch::Sender<bool>,

    acknowledger: Mutex<Option<Acknowledger>>,
}

impl RingShared {
    fn status(&self) -> Status {
        *lock(&self.status)
    }

    fn set_up(&self, is_up: bool) {
        *lock(&self.status) = Status {
            is_up,
            is_down: !is_up,
            up_since: is_up.then(Time::now),
            up_at: is_up.then(Instant::now),
        };

        self.settled.send_replace(true);

        for listener in lock(&self.listeners).values() {
            listener.changed.notify_one();
        }
    }

    /// Reports it down, unless it already is.
    fn go_down(&self, error: String) {
        if !self.status().is_down {
            self.set_up(false);
            self.engine.report(Outage::Doorbell { error });
        }
    }

    /// Takes it down for the rest of the run, as when its runner fails, reporting it even if
    /// it's already down.
    fn give_up(&self, error: String) {
        tracing::warn!("ring source {} failed: {error}", self.subscription);

        self.set_up(false);
        self.engine.report(Outage::Doorbell { error });
    }

    fn acknowledge(&self, ack_ids: Vec<String>) {
        if let Some(acknowledger) = lock(&self.acknowledger).as_ref() {
            acknowledger.acknowledge(ack_ids);
        }
    }

    /// The top-level listener among `listeners` that hears `ring`, a ring for a thread with no
    /// listener of its own, if its conversation's top level discovers threads and `ring` is a
    /// new reply's.
    fn find_discoverer<'listeners>(
        &self,
        listeners: &'listeners Listeners,
        ring: &Ring,
    ) -> Option<&'listeners Arc<ListenerShared>> {
        let is_discovered = ring.thread_ts.is_some()
            && ring.edited.is_none()
            && lock(&self.discovering).contains(&ring.conversation);

        listeners
            .get(&(ring.conversation.clone(), None))
            .filter(|_top| is_discovered)
    }

    /// Hands `heard` to the one of `listeners` for its view, or else to the top level that
    /// discovers its thread, returning its ack ID if no listener wants it.
    fn hand(&self, listeners: &Listeners, heard: Heard) -> Option<String> {
        let view = (heard.ring.conversation.clone(), heard.ring.thread_ts);

        match (
            listeners.get(&view),
            self.find_discoverer(listeners, &heard.ring),
        ) {
            (Some(listener), _) => {
                listener.hear(heard);

                None
            }
            (None, Some(discoverer)) => {
                discoverer.hear_thread(heard);

                None
            }
            (None, None) => Some(heard.ack_id),
        }
    }

    /// Hands `message` to the listener for its view, returning its ack ID if no listener
    /// wants it.
    fn route(&self, message: ReceivedMessage, heard_at: Instant) -> Option<String> {
        match Ring::parse(&message.attributes) {
            Some(ring) => {
                let heard = Heard {
                    ring,
                    ack_id: message.ack_id,
                    heard_at,
                };

                self.hand(&lock(&self.listeners), heard)
            }
            None => Some(message.ack_id),
        }
    }

    /// Hands each of `messages` to the listener for its view, acknowledging at once those no
    /// listener wants.
    fn dispatch(&self, messages: Vec<ReceivedMessage>) {
        let heard_at = Instant::now();

        let unwanted = messages
            .into_iter()
            .filter_map(|message| self.route(message, heard_at))
            .collect();

        self.acknowledge(unwanted);
    }

    /// Opens the subscription, and then pulls continuously, the feed taking it down and back
    /// up as pulls fail and recover. Returns only for an error trying again won't change.
    async fn hear(&self, feed: &mut Feed) -> Result<(), PubSubError> {
        feed.open().await?;

        if !self.status().is_up {
            self.set_up(true);
        }

        loop {
            let messages = feed.pull(None, true).await?;
            self.dispatch(messages);
        }
    }
}

/// One Slack source's doorbell: the rings it has heard for its view of a conversation and not
/// yet acknowledged. It keeps an edit's ring apart from a new message's, by its message's
/// `ts` and its edit's, so `after` reaching its message never answers it. A top-level
/// listener that discovers threads keeps the rings it hears for unwatched threads apart from
/// its own.
pub struct Listener {
    shared: Arc<ListenerShared>,
    ring_source: Arc<RingShared>,
}

impl Listener {
    pub fn is_up(&self) -> bool {
        self.ring_source.status().is_up
    }

    /// When it last came up, by the local clock, while it's up.
    pub fn up_since(&self) -> Option<Time> {
        self.ring_source.status().up_since
    }

    /// When it last came up, by the runtime's clock, while it's up.
    pub fn up_at(&self) -> Option<Instant> {
        self.ring_source.status().up_at
    }

    /// The safety net: how often a rung source polls while it's up.
    pub fn poll_interval(&self) -> Duration {
        self.ring_source.poll_interval
    }

    /// The newest `ts` any ring has announced, if one has.
    pub fn newest_heard(&self) -> Option<Ts> {
        self.shared.lock().newest_heard
    }

    /// The `ts` of each message rung, as new or edited, and not yet reached by `after`, oldest
    /// first; given `heard_before`, only of those rung before then.
    pub fn announced(&self, after: Ts, heard_before: Option<Instant>) -> Vec<Ts> {
        let rings = self.shared.lock();

        let announced: BTreeSet<Ts> = rings
            .heard
            .iter()
            .filter(|heard| heard.ring.ts > after && is_heard_before(heard, heard_before))
            .map(|heard| heard.ring.ts)
            .collect();

        announced.into_iter().collect()
    }

    /// The `ts` of each message in `reported` with an edit rung that no poll has shown yet,
    /// oldest first; given `heard_before`, only of those rung before then.
    pub fn rung_edits(
        &self,
        after: Ts,
        reported: &BTreeMap<Ts, Option<Ts>>,
        heard_before: Option<Instant>,
    ) -> Vec<Ts> {
        let rings = self.shared.lock();

        let rung: BTreeSet<Ts> = rings
            .heard
            .iter()
            .filter(|heard| {
                heard.ring.edited.is_some()
                    && heard.ring.ts <= after
                    && !heard.ring.is_answered(after, reported)
                    && is_heard_before(heard, heard_before)
            })
            .map(|heard| heard.ring.ts)
            .collect();

        rung.into_iter().collect()
    }

    /// Acknowledges the rings that `after` and `reported` answer, as [`Ring::is_answered`]
    /// has it, and those heard before `heard_before`, as when a poll's retries have run out.
    pub fn acknowledge(
        &self,
        after: Ts,
        reported: &BTreeMap<Ts, Option<Ts>>,
        heard_before: Option<Instant>,
    ) {
        let mut rings = self.shared.lock();

        let is_done = |heard: &Heard| {
            heard.ring.is_answered(after, reported)
                || heard_before.is_some_and(|before| heard.heard_at < before)
        };

        let (answered, kept): (Vec<Heard>, Vec<Heard>) = rings.heard.drain(..).partition(is_done);
        rings.heard = kept;
        drop(rings);

        self.ring_source
            .acknowledge(answered.into_iter().map(|heard| heard.ack_id).collect());
    }

    /// Each ring heard for a new reply in a thread of the conversation that no source
    /// watches, not yet acknowledged, oldest `ts` first; given `heard_before`, only those
    /// rung before then. Only a top-level listener that discovers threads hears any.
    pub fn rung_threads(&self, heard_before: Option<Instant>) -> Vec<Ring> {
        let mut rung: Vec<Ring> = self
            .shared
            .lock()
            .thread_heard
            .iter()
            .filter(|heard| is_heard_before(heard, heard_before))
            .map(|heard| heard.ring.clone())
            .collect();

        rung.sort_by(|left, right| left.ts.cmp(&right.ts).then_with(|| left.cmp(right)));

        rung
    }

    /// Acknowledges the rings heard for unwatched threads that are among `rings`.
    pub fn acknowledge_threads(&self, rings: &[Ring]) {
        let mut heard = self.shared.lock();

        let (answered, kept): (Vec<Heard>, Vec<Heard>) = heard
            .thread_heard
            .drain(..)
            .partition(|heard| rings.contains(&heard.ring));

        heard.thread_heard = kept;
        drop(heard);

        self.ring_source
            .acknowledge(answered.into_iter().map(|heard| heard.ack_id).collect());
    }

    /// Acknowledges every ring heard for `thread_ts`, an unwatched thread.
    pub fn acknowledge_thread(&self, thread_ts: Ts) {
        let heard = self.shared.take_thread(Some(thread_ts));

        self.ring_source
            .acknowledge(heard.into_iter().map(|heard| heard.ack_id).collect());
    }

    /// Waits up to `timeout` for a ring, or for the doorbell to go up or down.
    pub async fn wait(&self, timeout: Duration) {
        let _woken = tokio::time::timeout(timeout, self.shared.changed.notified()).await;
    }
}

/// Keeps listening on `feed` until an error trying again won't change, or a panic, takes the
/// ring source down for the rest of the run.
async fn run(ring_source: Arc<RingShared>, mut feed: Feed) {
    let heard = AssertUnwindSafe(ring_source.hear(&mut feed))
        .catch_unwind()
        .await;

    let error = match heard {
        Ok(Ok(())) => "it stopped hearing".to_owned(),
        Ok(Err(error)) => error.to_string(),
        Err(_payload) => "its runner panicked".to_owned(),
    };

    ring_source.give_up(error);
}

/// A subscription of the caller's own whose messages are Slack doorbells, each ringing the
/// Slack sources it names, on the Pub/Sub engine, which closes it, handing back the rings
/// not yet acknowledged.
#[derive(Clone)]
pub struct RingSource {
    shared: Arc<RingShared>,

    /// Its feed, until it opens, when its runner takes it.
    feed: Arc<Mutex<Option<Feed>>>,
}

impl RingSource {
    /// A ring source on `subscription`, created on `topic` if it's missing, with its feed on
    /// `engine`, whose sources poll every `poll_interval` while it's up.
    pub fn new(engine: &Engine, subscription: &str, topic: &str, poll_interval: Duration) -> Self {
        let shared = Arc::new(RingShared {
            subscription: subscription.to_owned(),
            poll_interval,
            engine: engine.clone(),
            status: Mutex::new(Status::default()),
            listeners: Mutex::new(BTreeMap::new()),
            discovering: Mutex::new(BTreeSet::new()),
            settled: watch::Sender::new(false),
            acknowledger: Mutex::new(None),
        });

        let on_down: Weak<RingShared> = Arc::downgrade(&shared);
        let on_up = on_down.clone();

        let spec = FeedSpec {
            key: None,
            subscription,
            topic: Some(topic),
            mode: Mode::Ring,
            may_create: true,
        };

        let hooks = Hooks {
            on_failing: Box::new(|_fault| {}),
            on_down: Box::new(move |fault| {
                if let Some(shared) = on_down.upgrade() {
                    shared.go_down(fault.error);
                }
            }),
            on_up: Box::new(move || {
                if let Some(shared) = on_up.upgrade() {
                    shared.set_up(true);
                }
            }),
        };

        let feed = engine.feed_with(spec, hooks);

        *lock(&shared.acknowledger) = Some(feed.acknowledger());

        Self {
            shared,
            feed: Arc::new(Mutex::new(Some(feed))),
        }
    }

    /// The listener for a conversation's top level, or with `thread_ts`, one thread. A
    /// top-level listener that `discovers_threads` also hears new replies' rings for the
    /// conversation's threads that have no listener of their own. A thread's listener takes
    /// over those it has heard for that thread and not yet acknowledged.
    pub fn listen(
        &self,
        conversation: &str,
        thread_ts: Option<Ts>,
        discovers_threads: bool,
    ) -> Listener {
        if discovers_threads && thread_ts.is_none() {
            lock(&self.shared.discovering).insert(conversation.to_owned());
        }

        let view = (conversation.to_owned(), thread_ts);
        let mut listeners = lock(&self.shared.listeners);
        let listener = listeners.entry(view).or_default().clone();

        let top = listeners
            .get(&(conversation.to_owned(), None))
            .filter(|_top| thread_ts.is_some());

        let taken = top
            .map(|top| top.take_thread(thread_ts))
            .unwrap_or_default();

        for heard in taken {
            listener.hear(heard);
        }

        drop(listeners);

        Listener {
            shared: listener,
            ring_source: self.shared.clone(),
        }
    }

    /// Ends the listener for the thread `thread_ts` of `conversation`, whose source is over.
    /// Each ring it hasn't acknowledged is heard again as one for a thread with no listener:
    /// by the conversation's top level if that discovers threads and the ring is a new
    /// reply's, and otherwise acknowledged, as nothing wants it.
    pub fn stop_listening(&self, conversation: &str, thread_ts: Ts) {
        let view = (conversation.to_owned(), Some(thread_ts));
        let mut listeners = lock(&self.shared.listeners);

        let left = listeners
            .remove(&view)
            .map(|listener| std::mem::take(&mut listener.lock().heard))
            .unwrap_or_default();

        let unwanted = left
            .into_iter()
            .filter_map(|heard| self.shared.hand(&listeners, heard))
            .collect();

        drop(listeners);

        self.shared.acknowledge(unwanted);
    }

    pub fn is_up(&self) -> bool {
        self.shared.status().is_up
    }

    /// Opens the subscription, within the engine's open timeout, and starts hearing rings,
    /// returning once it's come up or gone down. One that can't open is down, and keeps
    /// trying, unless trying again won't help. Open it before any source starts, so that a
    /// message posted after a source's opening poll rings.
    pub async fn open(&self) {
        let feed = lock(&self.feed).take();

        if let Some(feed) = feed {
            self.shared.engine.run(run(self.shared.clone(), feed));
        }

        let mut settled = self.shared.settled.subscribe();
        settled.wait_for(|is_settled| *is_settled).await.ok();
    }
}

impl Service for RingSource {
    /// Opens the subscription, as [`RingSource::open`] does.
    fn open(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(RingSource::open(self))
    }

    /// Closes nothing of its own: the engine it's on stops its pulling and hands back its
    /// rings as it closes, after every service started after it.
    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

/// Where a doorbell hears its rings: the subscription, which is created on the topic the
/// publisher rings if it's missing.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DoorbellPubsub {
    #[serde(deserialize_with = "pubsub::deserialize_topic")]
    pub topic: String,

    #[serde(deserialize_with = "pubsub::deserialize_subscription")]
    pub subscription: String,
}

/// The `doorbell` a config sets: `pubsub` gives where it hears its rings, and `poll_interval`
/// its safety net, how often a rung source polls while it's up. It configures a service, not
/// a source in the select, so it has no key, state or activity, and `defaults.pubsub` doesn't
/// apply to it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DoorbellConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval: Option<Span>,

    pub pubsub: DoorbellPubsub,
}

impl DoorbellConfig {
    /// Checks what serde can't.
    pub fn check(&self) -> Result<(), InvalidSetting> {
        settings::check_positive("poll_interval", self.poll_interval)
    }

    /// How often a rung source polls while the doorbell is up.
    pub fn safety_net(&self) -> Duration {
        self.poll_interval
            .map_or(DEFAULT_SAFETY_NET, |Span(duration)| duration)
    }

    /// Its ring source, on `engine`.
    pub fn create(&self, engine: &Engine) -> RingSource {
        RingSource::new(
            engine,
            &self.pubsub.subscription,
            &self.pubsub.topic,
            self.safety_net(),
        )
    }
}

/// The name the doorbell's service is started by.
pub const SERVICE: &str = "doorbell";

/// The doorbell `config` sets, if any, checked.
pub fn doorbell(config: &Config) -> Result<Option<DoorbellConfig>, ConfigError> {
    let doorbell: Option<DoorbellConfig> = config
        .doorbell
        .clone()
        .map(serde_json::from_value)
        .transpose()?;

    if let Some(doorbell) = &doorbell {
        doorbell.check()?;
    }

    Ok(doorbell)
}

/// The doorbell, as a service: a config's ring source, on the run's Pub/Sub engine, which a
/// run starts once it sets one, whether or not a source type needs it.
pub struct DoorbellType {
    doorbell: DoorbellConfig,
}

impl DoorbellType {
    /// The doorbell `doorbell` sets.
    pub fn new(doorbell: DoorbellConfig) -> Self {
        Self { doorbell }
    }
}

impl ServiceType for DoorbellType {
    fn name(&self) -> &'static str {
        SERVICE
    }

    fn needs(&self) -> Needs {
        Needs::from([pubsub::engine::SERVICE])
    }

    fn is_wanted(&self) -> bool {
        true
    }

    fn start<'a>(
        &'a self,
        services: &'a Services,
        _stop: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Started, BoxError>> {
        Box::pin(async move {
            let engine: &Engine = services
                .get(pubsub::engine::SERVICE)
                .ok_or("the Pub/Sub engine isn't started")?;

            Ok(Started {
                service: Box::new(self.doorbell.create(engine)),
                reports: None,
            })
        })
    }
}

/// Registers the doorbell `config` sets, if any, as one of `registry`'s services, as a run
/// rings it.
pub fn register_doorbell(registry: &mut Registry, config: &Config) -> Result<(), ConfigError> {
    if let Some(doorbell) = doorbell(config)? {
        registry.register_service(Box::new(DoorbellType::new(doorbell)));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::pubsub::engine;
    use crate::pubsub::engine::Outages;
    use crate::pubsub::testing::FakePubSub;
    use crate::pubsub::testing::SUBSCRIPTION;
    use crate::pubsub::testing::TOPIC;
    use crate::pubsub::testing::Verb;

    const VECTORS: &str = include_str!("../../../../docs/doorbell-vectors.json");

    const CHANNEL: &str = "C0123456789";

    const THREAD: &str = "1785600000.000100";

    fn ts(text: &str) -> Ts {
        Ts::parse(text).unwrap()
    }

    const WAIT: Duration = Duration::from_secs(1);

    fn ring_source(fake: &Arc<FakePubSub>) -> (Engine, Outages, RingSource) {
        let (engine, outages) = Engine::new(fake.clone());
        let ring_source = RingSource::new(&engine, SUBSCRIPTION, TOPIC, DEFAULT_SAFETY_NET);

        (engine, outages, ring_source)
    }

    /// Publishes a doorbell for `ts`, in `thread_ts` if given, for an edit if `edited` is,
    /// returning the ack ID of its first delivery.
    fn ring(
        fake: &FakePubSub,
        conversation: &str,
        thread_ts: Option<&str>,
        ts: &str,
        edited: Option<&str>,
    ) -> String {
        let mut attributes = vec![
            ("botwatch", CONTRACT_VERSION),
            ("type", "slack"),
            ("conversation", conversation),
            ("ts", ts),
        ];

        attributes.extend(thread_ts.map(|thread_ts| ("thread_ts", thread_ts)));
        attributes.extend(edited.map(|edited| ("edited", edited)));

        let message_id = fake.publish(b"", &attributes);
        let number = message_id.parse::<u64>().unwrap() - 17_284_711_290_000;

        format!("ack-{number}")
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    /// Starts `ring_source`, and clears the wake its coming up leaves `listener`.
    async fn start(ring_source: &RingSource, listener: &Listener) {
        ring_source.open().await;
        listener.wait(Duration::ZERO).await;
    }

    fn acked(fake: &FakePubSub) -> Vec<String> {
        fake.state().acked.clone()
    }

    fn reported(entries: &[(&str, Option<&str>)]) -> BTreeMap<Ts, Option<Ts>> {
        entries
            .iter()
            .map(|(message, shown)| (ts(message), shown.map(ts)))
            .collect()
    }

    fn doorbells(outages: &mut Outages) -> Vec<String> {
        let mut errors = Vec::new();

        while let Ok(outage) = outages.try_recv() {
            if let Outage::Doorbell { error } = outage {
                errors.push(error);
            }
        }

        errors
    }

    #[tokio::test(start_paused = true)]
    async fn start_opens_its_subscription_and_comes_up() {
        let fake = FakePubSub::new();
        let (_engine, mut outages, ring_source) = ring_source(&fake);
        let listener = ring_source.listen(CHANNEL, None, false);

        ring_source.open().await;

        assert!(ring_source.is_up());
        assert!(listener.is_up());
        assert!(listener.up_since().is_some());
        assert_eq!(listener.poll_interval(), DEFAULT_SAFETY_NET);
        assert_eq!(doorbells(&mut outages), Vec::<String>::new());
    }

    #[tokio::test(start_paused = true)]
    async fn start_creates_a_missing_subscription_with_a_rings_retention() {
        let fake = FakePubSub::new();
        fake.state().subscriptions.clear();
        let (_engine, _outages, ring_source) = ring_source(&fake);

        ring_source.open().await;

        let created = fake.state().created[0].1.clone();
        assert!(ring_source.is_up());
        assert_eq!(created.retention, engine::RING_RETENTION);
        assert_eq!(created.expire_after, engine::RING_EXPIRE_AFTER);
    }

    #[tokio::test(start_paused = true)]
    async fn start_is_down_on_a_subscription_attached_to_another_topic() {
        let fake = FakePubSub::new();
        fake.state().subscriptions.insert(
            SUBSCRIPTION.to_owned(),
            "projects/app-project/topics/other".to_owned(),
        );
        let (_engine, mut outages, ring_source) = ring_source(&fake);

        ring_source.open().await;
        let wrong = doorbells(&mut outages);

        assert!(!ring_source.is_up());
        assert!(
            wrong[0].contains("is attached to projects/app-project/topics/other"),
            "{wrong:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dispatch_routes_rings_to_their_listeners() {
        let fake = FakePubSub::new();
        let (_engine, _outages, ring_source) = ring_source(&fake);
        let top_level = ring_source.listen(CHANNEL, None, false);
        let thread = ring_source.listen(CHANNEL, Some(ts(THREAD)), false);
        start(&ring_source, &top_level).await;

        ring(&fake, CHANNEL, None, "1785600001.000000", None);
        ring(&fake, CHANNEL, Some(THREAD), "1785600002.000000", None);
        let elsewhere = ring(&fake, "C9876543210", None, "1785600003.000000", None);
        let unknown = fake.publish(b"", &[("botwatch", "2"), ("type", "slack")]);
        top_level.wait(WAIT).await;
        settle().await;

        assert_eq!(
            top_level.announced(Ts::EPOCH, None),
            [ts("1785600001.000000")]
        );
        assert_eq!(top_level.newest_heard(), Some(ts("1785600001.000000")));
        assert_eq!(thread.announced(Ts::EPOCH, None), [ts("1785600002.000000")]);
        assert_eq!(acked(&fake).len(), 2);
        assert!(acked(&fake).contains(&elsewhere));
        assert!(!fake.state().messages_contain(&unknown));
    }

    #[tokio::test(start_paused = true)]
    async fn acknowledge_answers_rings_and_gives_up_on_those_heard_before() {
        let fake = FakePubSub::new();
        let (_engine, _outages, ring_source) = ring_source(&fake);
        let listener = ring_source.listen(CHANNEL, None, false);
        start(&ring_source, &listener).await;

        let first = ring(&fake, CHANNEL, None, "1785600001.000000", None);
        let second = ring(&fake, CHANNEL, None, "1785600002.000000", None);
        listener.wait(WAIT).await;
        settle().await;
        listener.acknowledge(ts("1785600001.000000"), &BTreeMap::new(), None);
        settle().await;
        let answered = acked(&fake);
        let left = listener.announced(ts("1785600001.000000"), None);
        listener.acknowledge(Ts::EPOCH, &BTreeMap::new(), Some(Instant::now()));
        settle().await;

        assert_eq!(answered, std::slice::from_ref(&first));
        assert_eq!(left, [ts("1785600002.000000")]);
        assert_eq!(acked(&fake), [first, second]);
    }

    #[tokio::test(start_paused = true)]
    async fn listener_keeps_edit_rings_apart() {
        let fake = FakePubSub::new();
        let (_engine, _outages, ring_source) = ring_source(&fake);
        let listener = ring_source.listen(CHANNEL, None, false);
        start(&ring_source, &listener).await;

        let edit = ring(
            &fake,
            CHANNEL,
            None,
            "1785600001.000000",
            Some("1785600009.000000"),
        );
        listener.wait(WAIT).await;
        let unshown = reported(&[("1785600001.000000", None)]);
        let rung = listener.rung_edits(ts("1785600005.000000"), &unshown, None);
        listener.acknowledge(ts("1785600005.000000"), &unshown, None);
        settle().await;
        let before = acked(&fake);
        let shown = reported(&[("1785600001.000000", Some("1785600009.000000"))]);
        listener.acknowledge(ts("1785600005.000000"), &shown, None);
        settle().await;

        assert_eq!(rung, [ts("1785600001.000000")]);
        assert_eq!(before, Vec::<String>::new());
        assert_eq!(acked(&fake), [edit]);
    }

    #[tokio::test(start_paused = true)]
    async fn listen_takes_over_a_threads_rings_and_stop_listening_hands_them_back() {
        let fake = FakePubSub::new();
        let (_engine, _outages, ring_source) = ring_source(&fake);
        let top_level = ring_source.listen(CHANNEL, None, true);
        start(&ring_source, &top_level).await;
        let reply = Ring {
            conversation: CHANNEL.to_owned(),
            thread_ts: Some(ts(THREAD)),
            ts: ts("1785600002.000000"),
            edited: None,
        };
        ring(&fake, CHANNEL, Some(THREAD), "1785600002.000000", None);
        let edit = ring(
            &fake,
            CHANNEL,
            Some(THREAD),
            "1785600002.000000",
            Some("1785600003.000000"),
        );
        top_level.wait(WAIT).await;
        settle().await;

        let thread = ring_source.listen(CHANNEL, Some(ts(THREAD)), false);
        let left = top_level.rung_threads(None);
        let taken = thread.announced(Ts::EPOCH, None);
        ring_source.stop_listening(CHANNEL, ts(THREAD));
        top_level.wait(Duration::ZERO).await;
        settle().await;

        assert_eq!(left, Vec::<Ring>::new());
        assert_eq!(taken, [reply.ts]);
        assert_eq!(top_level.rung_threads(None), [reply]);
        assert_eq!(acked(&fake), [edit]);
    }

    #[tokio::test(start_paused = true)]
    async fn dispatch_routes_unwatched_threads_to_a_discovering_top_level() {
        let fake = FakePubSub::new();
        let (_engine, _outages, ring_source) = ring_source(&fake);
        let top_level = ring_source.listen(CHANNEL, None, true);
        let other = ring_source.listen("C9876543210", None, false);
        start(&ring_source, &top_level).await;

        let reply = ring(&fake, CHANNEL, Some(THREAD), "1785600002.000000", None);
        let edit = ring(
            &fake,
            CHANNEL,
            Some(THREAD),
            "1785600002.000000",
            Some("1785600003.000000"),
        );
        let undiscovered = ring(
            &fake,
            "C9876543210",
            Some(THREAD),
            "1785600004.000000",
            None,
        );
        top_level.wait(WAIT).await;
        settle().await;
        let rung = top_level.rung_threads(None);
        let before = acked(&fake);
        top_level.acknowledge_threads(&rung);
        settle().await;

        let expected = Ring {
            conversation: CHANNEL.to_owned(),
            thread_ts: Some(ts(THREAD)),
            ts: ts("1785600002.000000"),
            edited: None,
        };
        assert_eq!(rung, [expected]);
        assert_eq!(top_level.announced(Ts::EPOCH, None), Vec::<Ts>::new());
        assert_eq!(other.rung_threads(None), []);
        assert_eq!(before, [edit.clone(), undiscovered.clone()]);
        assert_eq!(acked(&fake), [edit, undiscovered, reply]);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_wakes_on_a_ring() {
        let fake = FakePubSub::new();
        let (_engine, _outages, ring_source) = ring_source(&fake);
        let listener = ring_source.listen(CHANNEL, None, false);
        start(&ring_source, &listener).await;

        let started = Instant::now();
        ring(&fake, CHANNEL, None, "1785600001.000000", None);
        listener.wait(Duration::from_secs(3600)).await;

        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn ring_source_goes_down_and_comes_back() {
        let fake = FakePubSub::new();
        let (_engine, mut outages, ring_source) = ring_source(&fake);
        let listener = ring_source.listen(CHANNEL, None, false);
        ring_source.open().await;

        fake.state().fail_verbs = Some(vec![Verb::Pull]);
        fake.state().failing = true;
        tokio::time::sleep(engine::DOWN_AFTER + Duration::from_secs(2)).await;
        let is_down = !listener.is_up();
        let reported = doorbells(&mut outages);
        fake.state().failing = false;
        tokio::time::sleep(Duration::from_secs(70)).await;

        assert!(is_down);
        assert_eq!(reported.len(), 1);
        assert!(listener.is_up());
        assert_eq!(doorbells(&mut outages), Vec::<String>::new());
    }

    #[tokio::test(start_paused = true)]
    async fn ring_source_stays_up_through_a_blip() {
        let fake = FakePubSub::new();
        let (_engine, mut outages, ring_source) = ring_source(&fake);
        ring_source.open().await;

        fake.state().fail_next = 3;
        tokio::time::sleep(Duration::from_secs(10)).await;

        assert!(ring_source.is_up());
        assert_eq!(doorbells(&mut outages), Vec::<String>::new());
    }

    #[tokio::test(start_paused = true)]
    async fn ring_source_reports_going_down_once_and_then_giving_up() {
        let fake = FakePubSub::new();
        fake.state().failing = true;
        let (_engine, mut outages, ring_source) = ring_source(&fake);

        ring_source.open().await;
        let down = doorbells(&mut outages);
        fake.state().failure = PubSubError::Status {
            status: 403,
            message: "HTTP 403: permission denied".to_owned(),
        };
        tokio::time::sleep(Duration::from_secs(10)).await;

        assert!(down[0].contains("not open within 10s"), "{down:?}");
        assert_eq!(doorbells(&mut outages), ["HTTP 403: permission denied"]);
        assert!(!ring_source.is_up());
    }

    #[tokio::test(start_paused = true)]
    async fn ring_source_leases_each_batch_once_and_hands_back_as_it_closes() {
        let fake = FakePubSub::new();
        let (engine, _outages, ring_source) = ring_source(&fake);
        let listener = ring_source.listen(CHANNEL, None, false);
        start(&ring_source, &listener).await;

        let ack_id = ring(&fake, CHANNEL, None, "1785600001.000000", None);
        listener.wait(WAIT).await;
        tokio::time::sleep(engine::RENEW_EVERY + Duration::from_secs(1)).await;
        let leased = fake.state().deadlines.clone();
        Box::new(engine).close().await;

        assert_eq!(leased, [(vec![ack_id.clone()], engine::LEASE.as_secs())]);
        assert_eq!(
            fake.state().deadlines.last().cloned(),
            Some((vec![ack_id], 0))
        );
    }

    #[test]
    fn parse_reads_every_ring_in_the_contract_vectors() {
        let vectors: Vec<serde_json::Value> = serde_json::from_str(VECTORS).unwrap();

        let rings: Vec<BTreeMap<String, String>> = vectors
            .iter()
            .flat_map(|vector| vector["rings"].as_array().cloned().unwrap_or_default())
            .map(|ring| serde_json::from_value(ring).unwrap())
            .collect();

        for attributes in &rings {
            let ring = Ring::parse(attributes).unwrap();

            let text = |ts: Option<Ts>| ts.map(|ts| ts.to_string());

            assert_eq!(ring.conversation, attributes["conversation"]);
            assert_eq!(ring.ts.to_string(), attributes["ts"]);
            assert_eq!(text(ring.thread_ts).as_ref(), attributes.get("thread_ts"));
            assert_eq!(text(ring.edited).as_ref(), attributes.get("edited"));
        }

        assert!(!rings.is_empty());
    }

    #[test]
    fn parse_refuses_another_version_or_a_malformed_ring() {
        let attributes = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect()
        };

        let valid = [
            ("botwatch", "1"),
            ("type", "slack"),
            ("conversation", CHANNEL),
            ("ts", "1785600001.000000"),
        ];
        let later = [
            ("botwatch", "2"),
            ("type", "slack"),
            ("conversation", CHANNEL),
            ("ts", "1785600001.000000"),
        ];
        let lowercase = [
            ("botwatch", "1"),
            ("type", "slack"),
            ("conversation", "c0123"),
            ("ts", "1785600001.000000"),
        ];
        let short_ts = [
            ("botwatch", "1"),
            ("type", "slack"),
            ("conversation", CHANNEL),
            ("ts", "1785600001.1"),
        ];

        assert!(Ring::parse(&attributes(&valid)).is_some());
        assert!(Ring::parse(&attributes(&later)).is_none());
        assert!(Ring::parse(&attributes(&lowercase)).is_none());
        assert!(Ring::parse(&attributes(&short_ts)).is_none());
    }

    #[test]
    fn doorbell_config_needs_its_topic_and_defaults_its_safety_net() {
        let doorbell: DoorbellConfig = serde_json::from_value(serde_json::json!({
            "pubsub": {
                "topic": "projects/app-project/topics/slack-doorbells",
                "subscription": "projects/my-project/subscriptions/botwatch-me",
            },
        }))
        .unwrap();
        let topicless: Result<DoorbellConfig, _> = serde_json::from_value(serde_json::json!({
            "pubsub": {"subscription": "projects/my-project/subscriptions/botwatch-me"},
        }));
        let zero: DoorbellConfig = serde_json::from_value(serde_json::json!({
            "poll_interval": "0s",
            "pubsub": doorbell.pubsub,
        }))
        .unwrap();

        assert_eq!(doorbell.safety_net(), DEFAULT_SAFETY_NET);
        assert!(zero.check().is_err());
        assert!(topicless.is_err());
    }
}
