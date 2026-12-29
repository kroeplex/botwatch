//! The Pub/Sub engine: one per run, a service serving every Pub/Sub source in it, and the
//! doorbell's ring source. It opens or creates each subscription, pulls, keeps what it
//! pulled leased until it's acknowledged, hands back what wasn't as it closes, and notices
//! when a subscription is down, reporting it through its outages.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::gcp::MAX_AUTH_FAILURES;
use crate::network::Reach;
use crate::pubsub::api::NewSubscription;
use crate::pubsub::api::PubSubApi;
use crate::pubsub::api::PubSubError;
use crate::pubsub::api::ReceivedMessage;
use crate::pubsub::api::Subscription;
use crate::record;
use crate::record::RunEvent;
use crate::service::Needs;
use crate::service::Notice;
use crate::service::Reports;
use crate::service::Service;
use crate::service::ServiceType;
use crate::service::Services;
use crate::service::Started;
use crate::source::BoxError;
use crate::source::Fault;
use crate::time::Time;

/// How long a feed may take to open its subscription before it's down.
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// How long pulls may keep failing before a feed is down.
pub const DOWN_AFTER: Duration = Duration::from_secs(30);

/// The acknowledgement deadline set on each message pulled, renewed at half that while it's
/// held, so that a killed run's leases lapse within a minute.
pub const LEASE: Duration = Duration::from_secs(60);

/// How often a source's feed renews the leases it holds.
pub const RENEW_EVERY: Duration = Duration::from_secs(30);

/// The most messages a source's feed holds leased at once, and the most the ring source's
/// feed pulls at a time.
pub const MAX_OUTSTANDING: usize = 100;

/// The acknowledgement deadline of a subscription botwatch creates.
pub const ACK_DEADLINE: Duration = Duration::from_secs(60);

/// How long a subscription botwatch creates keeps a message, so that a feed that's quiet for
/// a week loses nothing.
pub const RETENTION: Duration = Duration::from_secs(7 * 86_400);

/// How long a subscription botwatch creates lasts without use.
pub const EXPIRE_AFTER: Duration = Duration::from_secs(31 * 86_400);

/// How long the ring source's subscription, if botwatch creates it, keeps a ring: long
/// enough to span a weekend with the caller's machine asleep.
pub const RING_RETENTION: Duration = Duration::from_secs(3 * 86_400);

/// How long the ring source's subscription, if botwatch creates it, lasts without use: a
/// day more than its retention, which Pub/Sub requires it to be at least.
pub const RING_EXPIRE_AFTER: Duration = Duration::from_secs(4 * 86_400);

/// How long closing waits for the acknowledgements and hand-backs in flight.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// HTTP statuses that trying again won't change.
const LASTING_STATUSES: [u16; 3] = [400, 403, 404];

/// How long to wait before trying a failed call again, while a feed is up or still opening.
const RETRY_PAUSE: Duration = Duration::from_secs(1);

/// How long a feed that's down first waits before reopening, doubling up to
/// [`MAX_BACKOFF`] until a pull succeeds.
const FIRST_BACKOFF: Duration = Duration::from_secs(1);

const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// A subscription that fails or has gone down, for the run to hear of as it happens.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Outage {
    /// A call for the source `key` failed, short of taking it down, or once it's down already.
    Failing { key: String, fault: Fault },

    /// The source `key` is down, reported as `botwatch.source_down`.
    Source { key: String, fault: Fault },

    /// The doorbell is, reported as `botwatch.doorbell_failed`: each time it goes down, and
    /// when it gives up for the run.
    Doorbell { error: String },
}

impl Outage {
    /// The key it's reported under, and what the run hears of it.
    pub fn into_notice(self) -> (String, Notice) {
        match self {
            Self::Failing { key, fault } => (key, Notice::Failing(fault)),
            Self::Source { key, fault } => (key, Notice::Down(fault)),
            Self::Doorbell { error } => (
                record::DOORBELL_KEY.to_owned(),
                Notice::Event(RunEvent::DoorbellFailed {
                    id: record::failure_id(),
                    time: Time::now(),
                    error,
                }),
            ),
        }
    }
}

/// The outages an engine reports, which the run drains beside its select.
pub type Outages = mpsc::UnboundedReceiver<Outage>;

/// How a feed pulls.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    /// A source's: on demand, at most [`MAX_OUTSTANDING`] leased, each lease renewed while
    /// it's held.
    Report,

    /// The ring source's: continuously, each batch's lease set once, as long as a ring takes
    /// to answer.
    Ring,
}

/// Logs a call that failed, as `failure`: Pub/Sub delivers its messages again.
fn log_failure(outcome: Result<(), PubSubError>, failure: &str) {
    if let Err(error) = outcome {
        tracing::warn!("{failure}: {error}");
    }
}

/// The engine's calls in flight, acknowledgements, leases and hand-backs, which closing
/// waits for, briefly, and then abandons, and its pulls, which it waits for too.
#[derive(Clone, Default)]
struct Calls {
    tracker: TaskTracker,
    abandon: CancellationToken,
}

impl Calls {
    /// Runs `call` in the background until it lands or closing abandons it. Without a
    /// runtime to run it on, it's dropped, and Pub/Sub delivers its messages again.
    fn spawn(&self, call: impl Future<Output = ()> + Send + 'static) {
        let abandon = self.abandon.clone();

        let tracked = self.tracker.track_future(async move {
            tokio::select! {
                () = abandon.cancelled() => {}
                () = call => {}
            }
        });

        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(tracked);
            }
            Err(error) => tracing::warn!("dropping a Pub/Sub call: {error}"),
        }
    }

    /// Spawns `pull`, which closing waits for, so that what a pull hands back as it finds its
    /// feed closed lands before closing ends. Closing its feed aborts it, so closing never
    /// abandons it.
    fn spawn_pull<T: Send + 'static>(
        &self,
        pull: impl Future<Output = T> + Send + 'static,
    ) -> JoinHandle<T> {
        self.tracker.spawn(pull)
    }

    /// Waits up to `timeout` for every call and pull in flight, then abandons the calls left.
    async fn drain(&self, timeout: Duration) {
        self.tracker.close();

        if tokio::time::timeout(timeout, self.tracker.wait())
            .await
            .is_err()
        {
            tracing::warn!("abandoning the Pub/Sub calls still in flight as it closes");
            self.abandon.cancel();
            self.tracker.wait().await;
        }
    }
}

/// How long calls have kept failing, to tell a blip from a subscription that's down.
#[derive(Default)]
struct Failing {
    since: Option<Instant>,
}

impl Failing {
    /// Notes a call that began at `started` and failed with `error`, and returns how long
    /// calls have been failing. A call that timed out, such as a pull that hung, was failing
    /// from when it began.
    fn fail(&mut self, error: &PubSubError, started: Instant) -> Duration {
        let now = Instant::now();
        let is_timeout = matches!(error, PubSubError::Timeout(_));
        let since = *self
            .since
            .get_or_insert(if is_timeout { started } else { now });

        now.duration_since(since)
    }

    /// Notes a call that succeeded.
    fn end(&mut self) {
        self.since = None;
    }
}

/// What a feed's handle, its pulls, its renewals and the engine change as they go.
#[derive(Default)]
struct FeedState {
    /// The ack IDs pulled and not yet acknowledged or handed back.
    leased: BTreeSet<String>,

    is_down: bool,
    next_backoff: Option<Duration>,

    /// How many 401s, or failures to find credentials, it has had in a row.
    unauthorized: u32,

    is_closed: bool,

    /// From when its source is owed word of the next pull that succeeds, even an empty one,
    /// if it is.
    followed_from: Option<Instant>,

    /// Whether that pull has succeeded, until the source asks.
    is_up: bool,

    /// Whether a pull request is in flight, as opposed to waiting to try again.
    is_requesting: bool,

    /// Whether closing it abandoned a pull request in flight, whose messages lapse with the
    /// subscription's own deadline.
    is_cut_off: bool,

    puller: Option<AbortHandle>,
    renewer: Option<AbortHandle>,
}

impl FeedState {
    /// Has its source told of the first pull to succeed from `from` on, or sooner if it's to
    /// be told sooner already.
    fn follow(&mut self, from: Instant) {
        let earlier = self.followed_from.unwrap_or(from);

        self.followed_from = Some(earlier.min(from));
    }

    /// Whether its source is owed word of a pull that succeeds now.
    fn is_followed(&self) -> bool {
        self.followed_from
            .is_some_and(|from| from <= Instant::now())
    }
}

/// What a feed calls as its calls fail, and as it goes down and comes back up.
pub(crate) struct Hooks {
    /// A call failed, short of taking the feed down, or once it's down already.
    pub(crate) on_failing: Box<dyn Fn(Fault) + Send + Sync>,

    /// It has gone down.
    pub(crate) on_down: Box<dyn Fn(Fault) + Send + Sync>,

    /// It has come back up after going down.
    pub(crate) on_up: Box<dyn Fn() + Send + Sync>,
}

/// One subscription, a source's or the ring source's, as its feed's handle and the tasks it
/// runs share it.
struct FeedShared {
    subscription: String,

    /// The key of the source it feeds; `None` for the ring source's.
    key: Option<String>,

    /// The topic to create the subscription on, if it's missing, and that it must be
    /// attached to; `None` to take it as it is.
    topic: Option<String>,

    mode: Mode,

    /// Whether it may create a missing subscription on its topic; a one-pass feed never does.
    may_create: bool,

    api: Arc<dyn PubSubApi>,
    calls: Calls,
    hooks: Hooks,

    /// The calls setting leases still in flight, which a hand-back waits for.
    leasing: TaskTracker,

    state: Mutex<FeedState>,
}

/// Marks a pull request in flight for as long as it lives, so that one dropped mid-request,
/// as a cancelled runner's is, no longer counts.
struct Requesting<'feed>(&'feed FeedShared);

impl Drop for Requesting<'_> {
    fn drop(&mut self) {
        self.0.lock().is_requesting = false;
    }
}

impl FeedShared {
    fn lock(&self) -> MutexGuard<'_, FeedState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `error` fails the feed, rather than being tried again, counting 401s and
    /// missing credentials in a row: after a 401 the client refreshes the credentials, and
    /// after missing ones they're looked for again, so only a few in a row do.
    fn is_lasting(&self, error: &PubSubError) -> bool {
        let is_unauthorized =
            error.status() == Some(401) || matches!(error, PubSubError::MissingCredentials(_));

        let mut state = self.lock();
        state.unauthorized = if is_unauthorized {
            state.unauthorized + 1
        } else {
            0
        };

        let is_lasting_kind = matches!(
            error,
            PubSubError::MissingSubscription(_)
                | PubSubError::WrongTopic(_)
                | PubSubError::DeadLetterPolicy(_)
                | PubSubError::Unsendable(_)
        );

        is_lasting_kind
            || error
                .status()
                .is_some_and(|status| LASTING_STATUSES.contains(&status))
            || state.unauthorized >= MAX_AUTH_FAILURES
    }

    /// Has a source's feed say when a pull next succeeds, now that a call has failed. The run
    /// can't ask it to while the source waits for a pull.
    fn follow_itself(&self) {
        if self.mode == Mode::Report {
            self.lock().follow(Instant::now());
        }
    }

    /// Says that a call failed with `error`, short of taking the feed down, or once it's down.
    fn note_failure(&self, error: &PubSubError) {
        self.follow_itself();
        (self.hooks.on_failing)(Fault::new(error.to_string(), error.reach()));
    }

    /// Goes down, as `fault` says.
    fn go_down(&self, fault: Fault) {
        tracing::warn!(
            "subscription {} is down: {}",
            self.subscription,
            fault.error
        );

        self.lock().is_down = true;
        self.follow_itself();
        (self.hooks.on_down)(fault);
    }

    /// What a subscription created on `topic` is created with.
    fn new_subscription(&self, topic: &str) -> NewSubscription {
        let (retention, expire_after) = match self.mode {
            Mode::Report => (RETENTION, EXPIRE_AFTER),
            Mode::Ring => (RING_RETENTION, RING_EXPIRE_AFTER),
        };

        NewSubscription {
            topic: topic.to_owned(),
            ack_deadline: ACK_DEADLINE,
            retention,
            expire_after,
        }
    }

    /// Finds the subscription, or creates it on its topic if it may: missing otherwise, and
    /// wrong if it's on another topic.
    async fn find(&self) -> Result<Subscription, PubSubError> {
        let found = self.api.subscription(self.subscription.clone()).await?;

        let subscription = match (found, &self.topic) {
            (Some(found), _) => found,
            (None, Some(topic)) if self.may_create => {
                self.api
                    .create_subscription(self.subscription.clone(), self.new_subscription(topic))
                    .await?
            }
            (None, _) => {
                let reason = if self.may_create {
                    "no topic is given to create it on"
                } else {
                    "a one-pass look never creates it"
                };

                return Err(PubSubError::MissingSubscription(format!(
                    "{} does not exist, and {reason}",
                    self.subscription
                )));
            }
        };

        if let Some(topic) = &self.topic
            && subscription.topic != *topic
        {
            return Err(PubSubError::WrongTopic(format!(
                "{} is attached to {}, not {topic}",
                self.subscription, subscription.topic
            )));
        }

        self.lock().unauthorized = 0;

        Ok(subscription)
    }

    /// Finds the subscription, returning Pub/Sub's clock as it answered, or the local clock
    /// without one.
    async fn open_once(&self) -> Result<Time, PubSubError> {
        let subscription = self.find().await?;

        Ok(subscription.date.unwrap_or_else(Time::now))
    }

    async fn wait_backoff(&self) {
        let wait = self.lock().next_backoff.unwrap_or(FIRST_BACKOFF);

        tokio::time::sleep(wait).await;

        self.lock().next_backoff = Some((wait * 2).min(MAX_BACKOFF));
    }

    /// Opens the subscription of a feed that's down, with backoff, and brings it back up.
    async fn reopen(&self) -> Result<Time, PubSubError> {
        let opened = loop {
            self.wait_backoff().await;

            match self.open_once().await {
                Ok(opened) => break opened,
                Err(error) if self.is_lasting(&error) => return Err(error),
                Err(error) => self.note_failure(&error),
            }
        };

        self.lock().is_down = false;
        (self.hooks.on_up)();

        Ok(opened)
    }

    /// Opens the subscription within [`OPEN_TIMEOUT`], trying again after failures that may
    /// pass, or else goes down, and keeps reopening, with backoff, until it opens.
    async fn open(&self) -> Result<Time, PubSubError> {
        let mut last_error = None;

        let attempts = async {
            loop {
                match self.open_once().await {
                    Ok(opened) => break Ok(opened),
                    Err(error) if self.is_lasting(&error) => break Err(error),
                    Err(error) => {
                        self.note_failure(&error);
                        last_error = Some(error);
                        tokio::time::sleep(RETRY_PAUSE).await;
                    }
                }
            }
        };

        let attempted = tokio::time::timeout(OPEN_TIMEOUT, attempts).await;

        match attempted {
            Ok(opened) => opened,
            Err(_elapsed) => {
                let (reason, reach) = last_error.map_or_else(
                    || ("no answer".to_owned(), Reach::Unknown),
                    |error| (error.to_string(), error.reach()),
                );

                let error = format!(
                    "{}: not open within {}s: {reason}",
                    self.subscription,
                    OPEN_TIMEOUT.as_secs()
                );

                self.go_down(Fault::new(error, reach));

                self.reopen().await
            }
        }
    }

    /// The subscription as it is, trying again after failures that may pass, for as long as
    /// it takes.
    async fn look_up(&self) -> Result<Subscription, PubSubError> {
        loop {
            match self.find().await {
                Ok(found) => break Ok(found),
                Err(error) if self.is_lasting(&error) => break Err(error),
                Err(_error) => tokio::time::sleep(RETRY_PAUSE).await,
            }
        }
    }

    /// One pull request. Without `until_any`, Pub/Sub answers at once, rather than holding
    /// the pull open until a message arrives.
    async fn request_pull(&self, until_any: bool) -> Result<Vec<ReceivedMessage>, PubSubError> {
        let max_messages = match self.mode {
            Mode::Ring => MAX_OUTSTANDING,
            Mode::Report => MAX_OUTSTANDING
                .saturating_sub(self.lock().leased.len())
                .max(1),
        };

        self.lock().is_requesting = true;
        let _requesting = Requesting(self);

        self.api
            .pull(self.subscription.clone(), max_messages, !until_any)
            .await
    }

    /// Sets the lease on `ack_ids` in the background, as a call that a hand-back waits for,
    /// so that none lands after it. It takes the feed's state so that it's started under its
    /// lock.
    fn set_lease(&self, _locked: &FeedState, ack_ids: Vec<String>, failure: &str) {
        let api = self.api.clone();
        let subscription = self.subscription.clone();
        let failure = format!("{subscription}: {failure}");

        let call = self.leasing.track_future(async move {
            let outcome = api.modify_ack_deadline(subscription, ack_ids, LEASE).await;

            log_failure(outcome, &failure);
        });

        self.calls.spawn(call);
    }

    /// Renews every lease held. It starts the call under the lock, so that closing either
    /// takes what's held first, or hands it back once the renewal has landed.
    fn renew_once(&self) {
        let state = self.lock();
        let leased: Vec<String> = state.leased.iter().cloned().collect();

        if !leased.is_empty() {
            self.set_lease(&state, leased, "cannot renew leases");
        }
    }

    /// Renews every lease held, every [`RENEW_EVERY`], until closing stops it.
    async fn renew(self: Arc<Self>) {
        loop {
            tokio::time::sleep(RENEW_EVERY).await;

            self.renew_once();
        }
    }

    /// Hands `ack_ids` back in the background, if there are any, with a deadline of 0, for
    /// Pub/Sub to deliver again at once, once the calls leasing them have landed, so that none
    /// lands after the hand-back.
    fn hand_back(&self, ack_ids: Vec<String>) {
        if !ack_ids.is_empty() {
            let api = self.api.clone();
            let subscription = self.subscription.clone();
            let leasing = self.leasing.clone();

            self.calls.spawn(async move {
                leasing.close();
                leasing.wait().await;

                let failure = format!("{subscription}: cannot hand back messages");
                let outcome = api
                    .modify_ack_deadline(subscription, ack_ids, Duration::ZERO)
                    .await;

                log_failure(outcome, &failure);
            });
        }
    }

    /// Leases `messages`, just pulled, and for a source's feed, keeps renewing them. Returns
    /// whether the feed is still open: a closed one hands them back, as closing it does what
    /// it leased.
    fn lease(self: &Arc<Self>, messages: &[ReceivedMessage]) -> bool {
        let ack_ids: Vec<String> = messages
            .iter()
            .map(|message| message.ack_id.clone())
            .collect();

        let mut state = self.lock();
        let is_open = !state.is_closed;

        if !is_open {
            self.hand_back(ack_ids);
        } else if !ack_ids.is_empty() {
            state.leased.extend(ack_ids.iter().cloned());
            self.set_lease(&state, ack_ids, "cannot lease messages");

            if self.mode == Mode::Report && state.renewer.is_none() {
                state.renewer = Some(tokio::spawn(self.clone().renew()).abort_handle());
            }
        }

        is_open
    }

    /// Pulls until a pull succeeds, and `until_any`, until it gets messages, and leases them.
    /// While up, a pull that fails is tried again, and once pulls have failed for
    /// [`DOWN_AFTER`], the feed is down, and reopens with backoff. A feed that's followed takes
    /// the first pull that succeeds, answered at once, so that its source hears of it.
    async fn pull_some(
        self: Arc<Self>,
        until_any: bool,
    ) -> Result<Vec<ReceivedMessage>, PubSubError> {
        let mut failing = Failing::default();

        let messages = loop {
            let is_down = self.lock().is_down;

            if is_down {
                self.reopen().await?;
                failing.end();
            }

            let started = Instant::now();
            let until_any = until_any && !self.lock().is_followed();

            match self.request_pull(until_any).await {
                Err(error) if self.is_lasting(&error) => return Err(error),
                Err(error) => {
                    if failing.fail(&error, started) <= DOWN_AFTER {
                        self.note_failure(&error);
                        tokio::time::sleep(RETRY_PAUSE).await;
                    } else {
                        self.go_down(Fault::new(error.to_string(), error.reach()));
                    }
                }
                Ok(messages) => {
                    let mut state = self.lock();
                    state.unauthorized = 0;
                    state.next_backoff = None;

                    let is_followed = state.is_followed();

                    if is_followed {
                        state.followed_from = None;
                        state.is_up = true;
                    }

                    drop(state);

                    failing.end();

                    if is_followed || !messages.is_empty() || !until_any {
                        break messages;
                    }
                }
            }
        };

        let is_open = self.lease(&messages);

        Ok(if is_open { messages } else { Vec::new() })
    }

    /// Acknowledges `ack_ids` in the background. It never waits, so a source can hand them
    /// over as it's told its update is saved; closing the engine waits, briefly, for it to
    /// land. A failure is logged, and Pub/Sub delivers the messages again.
    fn acknowledge(&self, ack_ids: Vec<String>) {
        let mut state = self.lock();

        for ack_id in &ack_ids {
            state.leased.remove(ack_id);
        }

        drop(state);

        if !ack_ids.is_empty() {
            let api = self.api.clone();
            let subscription = self.subscription.clone();

            self.calls.spawn(async move {
                let failure = format!("{subscription}: cannot acknowledge messages");
                let outcome = api.acknowledge(subscription, ack_ids).await;

                log_failure(outcome, &failure);
            });
        }
    }

    /// Stops pulling and renewing, and hands back every message leased and not acknowledged,
    /// for Pub/Sub to deliver again at once, once the calls leasing them have landed. A pull
    /// already answered hands back what it got as it finds the feed closed; a pull request
    /// still in flight is abandoned.
    fn close(&self) {
        let mut state = self.lock();

        if !state.is_closed {
            state.is_closed = true;
            state.is_cut_off = state.is_requesting;

            for task in [state.puller.take(), state.renewer.take()]
                .into_iter()
                .flatten()
            {
                task.abort();
            }

            let leased: Vec<String> = std::mem::take(&mut state.leased).into_iter().collect();

            self.hand_back(leased);
        }
    }
}

/// What acknowledges a feed's messages apart from the feed, as the ring source's listeners
/// do while its runner pulls.
#[derive(Clone)]
pub(crate) struct Acknowledger(Arc<FeedShared>);

impl Acknowledger {
    /// Acknowledges messages in the background, never waiting.
    pub(crate) fn acknowledge(&self, ack_ids: Vec<String>) {
        self.0.acknowledge(ack_ids);
    }
}

/// What a pull's task comes to.
type Pulling = JoinHandle<Result<Vec<ReceivedMessage>, PubSubError>>;

/// One subscription's feed, for one source or the ring source. Dropping it closes it.
pub struct Feed {
    shared: Arc<FeedShared>,

    /// The pull in flight, which a pull that stops waiting leaves for the next.
    pulling: Option<Pulling>,
}

impl Feed {
    pub fn subscription(&self) -> &str {
        &self.shared.subscription
    }

    /// Opens the subscription, creating it if it's missing and a topic is given, and returns
    /// Pub/Sub's clock as it answered. A feed that can't open within [`OPEN_TIMEOUT`] is
    /// down, and keeps reopening, with backoff, until it does. Fails for what trying again
    /// won't change.
    pub async fn open(&self) -> Result<Time, PubSubError> {
        self.shared.open().await
    }

    /// The subscription as it is, never created, trying again after failures that may pass,
    /// for as long as it takes. Fails for what trying again won't change.
    pub async fn look_up(&self) -> Result<Subscription, PubSubError> {
        self.shared.look_up().await
    }

    /// The messages pulled next, each leased until it's acknowledged, waiting up to `timeout`
    /// for them, or without one for as long as it takes; none if the wait runs out. Without
    /// `until_any`, it takes the first pull that succeeds, even an empty one. A pull still in
    /// flight then carries on, and its messages come with the next call. Fails for what
    /// trying again won't change.
    pub async fn pull(
        &mut self,
        timeout: Option<Duration>,
        until_any: bool,
    ) -> Result<Vec<ReceivedMessage>, PubSubError> {
        let shared = &self.shared;

        let pulling = self.pulling.get_or_insert_with(|| {
            let task = shared.calls.spawn_pull(shared.clone().pull_some(until_any));
            let mut state = shared.lock();

            // A pull on a feed already closed is stopped at once, as closing stops one, so that
            // closing ends every pull.
            if state.is_closed {
                task.abort();
            } else {
                state.puller = Some(task.abort_handle());
            }

            task
        });

        let joined = match timeout {
            Some(timeout) => tokio::time::timeout(timeout, pulling).await.ok(),
            None => Some(pulling.await),
        };

        let pulled = match joined {
            None => Vec::new(),
            Some(joined) => {
                self.pulling = None;

                joined.map_err(|error| {
                    PubSubError::Failed(format!(
                        "{}: pulling stopped: {error}",
                        self.subscription()
                    ))
                })??
            }
        };

        Ok(pulled)
    }

    /// Acknowledges messages in the background, never waiting.
    pub fn acknowledge(&self, ack_ids: Vec<String>) {
        self.shared.acknowledge(ack_ids);
    }

    /// Asks for word of the first pull that succeeds from `from` on, which [`Self::pull`] then
    /// returns with even if it's empty, and [`Self::take_up`] gives. A feed whose call fails
    /// asks by itself.
    pub fn follow(&self, from: Instant) {
        self.shared.lock().follow(from);
    }

    /// Whether the pull asked for with [`Self::follow`] has succeeded, saying so once.
    pub fn take_up(&self) -> bool {
        std::mem::take(&mut self.shared.lock().is_up)
    }

    /// Whether it holds as many messages leased as it may.
    pub fn is_full(&self) -> bool {
        self.shared.lock().leased.len() >= MAX_OUTSTANDING
    }

    /// What acknowledges its messages apart from it.
    pub(crate) fn acknowledger(&self) -> Acknowledger {
        Acknowledger(self.shared.clone())
    }
}

impl Drop for Feed {
    /// Closes it, which notes whether a pull request was in flight before it aborts it.
    fn drop(&mut self) {
        self.shared.close();
    }
}

/// What a new feed watches, and how.
pub(crate) struct FeedSpec<'spec> {
    /// The key of the source it feeds; `None` for the ring source's.
    pub(crate) key: Option<&'spec str>,

    pub(crate) subscription: &'spec str,
    pub(crate) topic: Option<&'spec str>,
    pub(crate) mode: Mode,
    pub(crate) may_create: bool,
}

/// Sends `outage` for the run to hear of, logging it if nothing drains them. A feed's report
/// holds only the sender, since one holding the engine would keep it from ever dropping.
fn report(outages: &mpsc::UnboundedSender<Outage>, outage: Outage) {
    if outages.send(outage).is_err() {
        tracing::warn!("an outage went unreported: nothing drains them");
    }
}

/// What the engine's handles share.
struct EngineShared {
    api: Arc<dyn PubSubApi>,
    calls: Calls,
    feeds: Mutex<Vec<Arc<FeedShared>>>,

    /// Tasks that run until it closes, such as the ring source's pulling.
    runners: Mutex<Vec<JoinHandle<()>>>,

    outages: mpsc::UnboundedSender<Outage>,
}

/// Serves every Pub/Sub source in a run, and the ring source. It's a service: started before
/// any source, and closed once they're all dropped. Clones share it.
#[derive(Clone)]
pub struct Engine {
    shared: Arc<EngineShared>,
}

impl Engine {
    /// An engine calling Pub/Sub through `api`, and the outages it reports.
    pub fn new(api: Arc<dyn PubSubApi>) -> (Self, Outages) {
        let (sender, outages) = mpsc::unbounded_channel();

        let shared = EngineShared {
            api,
            calls: Calls::default(),
            feeds: Mutex::new(Vec::new()),
            runners: Mutex::new(Vec::new()),
            outages: sender,
        };

        let engine = Self {
            shared: Arc::new(shared),
        };

        (engine, outages)
    }

    /// Reports an outage, as it happens.
    pub(crate) fn report(&self, outage: Outage) {
        report(&self.shared.outages, outage);
    }

    /// A new feed as `spec` has it, calling `hooks` as it goes.
    pub(crate) fn feed_with(&self, spec: FeedSpec<'_>, hooks: Hooks) -> Feed {
        let shared = Arc::new(FeedShared {
            subscription: spec.subscription.to_owned(),
            key: spec.key.map(str::to_owned),
            topic: spec.topic.map(str::to_owned),
            mode: spec.mode,
            may_create: spec.may_create,
            api: self.shared.api.clone(),
            calls: self.shared.calls.clone(),
            hooks,
            leasing: TaskTracker::new(),
            state: Mutex::new(FeedState::default()),
        });

        self.shared
            .feeds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(shared.clone());

        Feed {
            shared,
            pulling: None,
        }
    }

    /// A new feed for the source `key` on `subscription`, reporting it down under its key. A
    /// one-pass source's feed never creates the subscription, and has `may_create` false.
    pub fn feed(
        &self,
        key: &str,
        subscription: &str,
        topic: Option<&str>,
        may_create: bool,
    ) -> Feed {
        let failing = self.shared.outages.clone();
        let down = failing.clone();
        let failing_key = key.to_owned();
        let down_key = key.to_owned();

        let hooks = Hooks {
            on_failing: Box::new(move |fault| {
                let key = failing_key.clone();

                report(&failing, Outage::Failing { key, fault });
            }),
            on_down: Box::new(move |fault| {
                let key = down_key.clone();

                report(&down, Outage::Source { key, fault });
            }),
            on_up: Box::new(|| {}),
        };

        let spec = FeedSpec {
            key: Some(key),
            subscription,
            topic,
            mode: Mode::Report,
            may_create,
        };

        self.feed_with(spec, hooks)
    }

    /// Whether closing the feed of the source `key` abandoned a pull request in flight.
    pub fn is_cut_off(&self, key: &str) -> bool {
        self.shared
            .feeds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|feed| feed.key.as_deref() == Some(key) && feed.lock().is_cut_off)
    }

    /// Runs `runner` in the background until the engine closes, ahead of closing the feeds.
    pub(crate) fn run(&self, runner: impl Future<Output = ()> + Send + 'static) {
        let task = tokio::spawn(runner);

        self.shared
            .runners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(task);
    }

    /// Stops what it runs, closes every feed, and waits for the pulls they abort, and up to
    /// [`DRAIN_TIMEOUT`] for the acknowledgements and hand-backs in flight, abandoning any
    /// that outlast it.
    async fn shut(&self) {
        let runners = std::mem::take(
            &mut *self
                .shared
                .runners
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );

        for runner in &runners {
            runner.abort();
        }

        for runner in runners {
            if let Err(error) = runner.await
                && error.is_panic()
            {
                tracing::error!("a Pub/Sub runner panicked: {error}");
            }
        }

        let feeds = self
            .shared
            .feeds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();

        for feed in feeds {
            feed.close();
        }

        self.shared.calls.drain(DRAIN_TIMEOUT).await;
    }
}

impl Service for Engine {
    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move { self.shut().await })
    }
}

/// The name the Pub/Sub engine's service is started by.
pub const SERVICE: &str = "pubsub";

/// `outages`, as the reports a run takes in.
pub fn reports(outages: Outages) -> Reports {
    Box::pin(futures::stream::unfold(outages, |mut outages| async move {
        let outage = outages.recv().await?;

        Some((outage.into_notice(), outages))
    }))
}

/// The Pub/Sub engine, as a service, calling Pub/Sub through `api`, and reporting what goes
/// down to the run.
pub struct EngineType {
    api: Arc<dyn PubSubApi>,
}

impl EngineType {
    /// The engine calling Pub/Sub through `api`.
    pub fn new(api: Arc<dyn PubSubApi>) -> Self {
        Self { api }
    }
}

impl ServiceType for EngineType {
    fn name(&self) -> &'static str {
        SERVICE
    }

    fn needs(&self) -> Needs {
        Needs::new()
    }

    fn start<'a>(
        &'a self,
        _services: &'a Services,
        _stop: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Started, BoxError>> {
        let (engine, outages) = Engine::new(Arc::clone(&self.api));

        let started = Started {
            service: Box::new(engine),
            reports: Some(reports(outages)),
        };

        Box::pin(async { Ok(started) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use futures::FutureExt;

    use crate::pubsub::testing::FakePubSub;
    use crate::pubsub::testing::SUBSCRIPTION;
    use crate::pubsub::testing::TOPIC;
    use crate::pubsub::testing::Verb;

    const KEY: &str = "pubsub:projects/my-project/subscriptions/alerts";

    fn feed(engine: &Engine, topic: Option<&str>) -> Feed {
        engine.feed(KEY, SUBSCRIPTION, topic, true)
    }

    async fn close(engine: &Engine) {
        Box::new(engine.clone()).close().await;
    }

    /// Lets the calls spawned so far land.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    fn ack_ids(messages: &[ReceivedMessage]) -> Vec<String> {
        messages
            .iter()
            .map(|message| message.ack_id.clone())
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn open_returns_pubsubs_clock() {
        let fake = FakePubSub::new();
        let (engine, _outages) = Engine::new(fake.clone());

        let opened = feed(&engine, Some(TOPIC)).open().await.unwrap();

        assert_eq!(opened, Time::parse("2026-08-01T16:00:00Z").unwrap());
    }

    /// Why the source [`KEY`] is next down, among what `outages` holds, if it is.
    fn next_down(outages: &mut Outages) -> Option<Fault> {
        std::iter::from_fn(|| outages.try_recv().ok()).find_map(|outage| match outage {
            Outage::Source { key, fault } if key == KEY => Some(fault),
            _ => None,
        })
    }

    #[tokio::test(start_paused = true)]
    async fn open_creates_a_missing_subscription_on_its_topic() {
        let fake = FakePubSub::new();
        fake.state().subscriptions.clear();
        let (engine, _outages) = Engine::new(fake.clone());
        let spec = FeedSpec {
            key: None,
            subscription: "projects/my-project/subscriptions/botwatch-me",
            topic: Some("projects/app-project/topics/slack-doorbells"),
            mode: Mode::Ring,
            may_create: true,
        };
        let hooks = Hooks {
            on_failing: Box::new(|_fault| {}),
            on_down: Box::new(|_fault| {}),
            on_up: Box::new(|| {}),
        };
        let ring = engine.feed_with(spec, hooks);

        feed(&engine, Some(TOPIC)).open().await.unwrap();
        ring.open().await.unwrap();

        let created: Vec<NewSubscription> = fake
            .state()
            .created
            .iter()
            .map(|(_name, settings)| settings.clone())
            .collect();
        let expected = [
            NewSubscription {
                topic: TOPIC.to_owned(),
                ack_deadline: ACK_DEADLINE,
                retention: RETENTION,
                expire_after: EXPIRE_AFTER,
            },
            NewSubscription {
                topic: "projects/app-project/topics/slack-doorbells".to_owned(),
                ack_deadline: ACK_DEADLINE,
                retention: RING_RETENTION,
                expire_after: RING_EXPIRE_AFTER,
            },
        ];
        assert_eq!(created, expected);
    }

    #[tokio::test(start_paused = true)]
    async fn open_fails_on_lasting_errors() {
        let fake = FakePubSub::new();
        let (engine, _outages) = Engine::new(fake.clone());

        fake.state().subscriptions.clear();
        let missing = feed(&engine, None).open().await;
        let looked = engine
            .feed(KEY, SUBSCRIPTION, Some(TOPIC), false)
            .open()
            .await;
        fake.state().subscriptions.insert(
            SUBSCRIPTION.to_owned(),
            "projects/app-project/topics/other".to_owned(),
        );
        let wrong = feed(&engine, Some(TOPIC)).open().await;
        fake.state().failing = true;
        fake.state().failure = PubSubError::Status {
            status: 403,
            message: "HTTP 403: permission denied".to_owned(),
        };
        let denied = feed(&engine, Some(TOPIC)).open().await;

        assert!(matches!(missing, Err(PubSubError::MissingSubscription(_))));
        assert!(
            matches!(looked, Err(PubSubError::MissingSubscription(message)) if message.ends_with("a one-pass look never creates it"))
        );
        assert!(matches!(wrong, Err(PubSubError::WrongTopic(_))));
        assert_eq!(denied.unwrap_err().status(), Some(403));
    }

    #[tokio::test(start_paused = true)]
    async fn open_retries_a_create_another_caller_won() {
        let fake = FakePubSub::new();
        fake.state().subscriptions.clear();
        fake.state().fail_verbs = Some(vec![Verb::Create]);
        fake.state().fail_next = 1;
        fake.state().failure = PubSubError::Status {
            status: 409,
            message: "HTTP 409: Resource already exists".to_owned(),
        };
        let (engine, mut outages) = Engine::new(fake.clone());

        let opened = feed(&engine, Some(TOPIC)).open().await;

        assert!(opened.is_ok());
        assert_eq!(fake.state().created.len(), 1);
        assert_eq!(next_down(&mut outages), None);
    }

    #[tokio::test(start_paused = true)]
    async fn open_goes_down_and_keeps_trying() {
        let fake = FakePubSub::new();
        fake.state().failing = true;
        let (engine, mut outages) = Engine::new(fake.clone());
        let feed = feed(&engine, Some(TOPIC));

        let opening = tokio::spawn(async move { feed.open().await });
        tokio::time::sleep(OPEN_TIMEOUT + Duration::from_secs(1)).await;
        let outage = next_down(&mut outages);
        fake.state().failing = false;
        let opened = opening.await.unwrap();

        let Some(fault) = outage else {
            panic!("not down");
        };
        assert!(
            fault.error.contains("not open within 10s: HTTP 503: down"),
            "{fault:?}"
        );
        assert!(opened.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn open_retries_a_blip_without_going_down() {
        let fake = FakePubSub::new();
        fake.state().fail_next = 2;
        let (engine, mut outages) = Engine::new(fake.clone());

        let opened = feed(&engine, Some(TOPIC)).open().await;

        assert!(opened.is_ok());
        assert_eq!(next_down(&mut outages), None);
    }

    #[tokio::test(start_paused = true)]
    async fn open_fails_only_after_missing_credentials_a_few_times() {
        let fake = FakePubSub::new();
        fake.state().failure =
            PubSubError::MissingCredentials("credentials: none found".to_owned());
        fake.state().fail_next = 2;
        let (engine, _outages) = Engine::new(fake.clone());

        let recovered = feed(&engine, Some(TOPIC)).open().await;
        fake.state().failing = true;
        let failed = feed(&engine, Some(TOPIC)).open().await;

        assert!(recovered.is_ok());
        assert!(matches!(failed, Err(PubSubError::MissingCredentials(_))));
    }

    #[tokio::test(start_paused = true)]
    async fn pull_leases_what_it_pulls_and_renews_it() {
        let fake = FakePubSub::new();
        fake.publish(b"first", &[]);
        fake.publish(b"second", &[]);
        let (engine, _outages) = Engine::new(fake.clone());
        let mut feed = feed(&engine, Some(TOPIC));

        let pulled = feed.pull(None, true).await.unwrap();
        settle().await;
        let leased = fake.state().deadlines.clone();
        tokio::time::sleep(RENEW_EVERY).await;

        let expected = (ack_ids(&pulled), LEASE.as_secs());
        assert_eq!(leased, std::slice::from_ref(&expected));
        assert_eq!(fake.state().deadlines, [expected.clone(), expected]);
    }

    #[tokio::test(start_paused = true)]
    async fn pull_caps_what_it_holds() {
        let fake = FakePubSub::new();

        for number in 0..150 {
            fake.publish(format!("{number}").as_bytes(), &[]);
        }

        let (engine, _outages) = Engine::new(fake.clone());
        let mut feed = feed(&engine, Some(TOPIC));

        let first = feed.pull(None, true).await.unwrap();
        let is_full = feed.is_full();
        let second = feed.pull(None, true).await.unwrap();

        assert_eq!(first.len(), MAX_OUTSTANDING);
        assert!(is_full);
        assert_eq!(second.len(), 1);
        assert_eq!(fake.state().pulls, [(100, false), (1, false)]);
    }

    #[tokio::test(start_paused = true)]
    async fn pull_waits_no_longer_than_asked() {
        let fake = FakePubSub::new();
        let (engine, _outages) = Engine::new(fake.clone());
        let mut feed = feed(&engine, Some(TOPIC));

        let timed_out = feed
            .pull(Some(Duration::from_millis(10)), true)
            .await
            .unwrap();
        let message_id = fake.publish(b"late", &[]);
        let pulled = feed.pull(None, true).await.unwrap();

        assert_eq!(timed_out, []);
        assert_eq!(pulled[0].message_id, message_id);
    }

    #[tokio::test(start_paused = true)]
    async fn pull_goes_down_and_comes_back() {
        let fake = FakePubSub::new();
        let (engine, mut outages) = Engine::new(fake.clone());
        let mut feed = feed(&engine, Some(TOPIC));
        fake.state().failing = true;

        let pulling = tokio::spawn(async move { feed.pull(None, true).await });
        tokio::time::sleep(DOWN_AFTER + Duration::from_secs(2)).await;
        let outage = next_down(&mut outages);
        fake.state().failing = false;
        let message_id = fake.publish(b"back", &[]);
        let pulled = pulling.await.unwrap().unwrap();

        assert!(outage.is_some());
        assert_eq!(pulled[0].message_id, message_id);
    }

    /// Why a feed is down, if it is, by the time its first pull, held past [`DOWN_AFTER`], has
    /// failed with `failure`.
    async fn outage_after_a_held_pull(failure: PubSubError) -> Option<Fault> {
        let fake = FakePubSub::new();
        fake.state().hanging = true;
        fake.state().hold = DOWN_AFTER + Duration::from_secs(1);
        fake.state().failure = failure;
        let (engine, mut outages) = Engine::new(fake.clone());
        let mut feed = feed(&engine, Some(TOPIC));

        let _pulling = feed
            .pull(Some(DOWN_AFTER + Duration::from_secs(2)), true)
            .await;

        next_down(&mut outages)
    }

    #[tokio::test(start_paused = true)]
    async fn pull_counts_a_hung_pull_from_when_it_began() {
        let timeout =
            PubSubError::Timeout(format!("POST {SUBSCRIPTION}:pull: operation timed out"));

        let outage = outage_after_a_held_pull(timeout).await;

        assert!(outage.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn pull_retries_a_held_pull_the_network_fails_without_going_down() {
        let failed = PubSubError::Failed(format!(
            "POST {SUBSCRIPTION}:pull: connection error: Operation timed out (os error 60)"
        ));

        let outage = outage_after_a_held_pull(failed).await;

        assert_eq!(outage, None);
    }

    /// It reopens for five minutes, waiting at most one between tries.
    #[tokio::test(start_paused = true)]
    async fn pull_says_each_time_it_fails_to_reopen() {
        let fake = FakePubSub::new();
        fake.state().failing = true;
        fake.state().failure = PubSubError::Unconnected("connection refused".to_owned());
        let (engine, mut outages) = Engine::new(fake);
        let mut feed = feed(&engine, Some(TOPIC));
        let pulling = tokio::spawn(async move { feed.pull(None, true).await });
        tokio::time::sleep(DOWN_AFTER + Duration::from_secs(2)).await;
        next_down(&mut outages).unwrap();

        tokio::time::sleep(5 * MAX_BACKOFF).await;
        pulling.abort();

        let fault = Fault::new("connection refused".to_owned(), Reach::Unconnected);
        let said: Vec<Outage> = std::iter::from_fn(|| outages.try_recv().ok()).collect();
        assert!(said.len() >= 5, "{said:?}");
        assert!(said.iter().all(|outage| *outage
            == Outage::Failing {
                key: KEY.to_owned(),
                fault: fault.clone(),
            }));
    }

    #[tokio::test(start_paused = true)]
    async fn pull_stays_up_through_a_blip() {
        let fake = FakePubSub::new();
        fake.publish(b"after the blip", &[]);
        fake.state().fail_next = 3;
        let (engine, mut outages) = Engine::new(fake.clone());
        let mut feed = feed(&engine, Some(TOPIC));

        let pulled = feed.pull(None, true).await.unwrap();

        assert_eq!(pulled.len(), 1);
        assert_eq!(next_down(&mut outages), None);
    }

    #[tokio::test(start_paused = true)]
    async fn pull_fails_on_a_lasting_error() {
        let fake = FakePubSub::new();
        fake.state().failing = true;
        fake.state().failure = PubSubError::Status {
            status: 404,
            message: "HTTP 404: not found".to_owned(),
        };
        let (engine, _outages) = Engine::new(fake.clone());

        let pulled = feed(&engine, Some(TOPIC)).pull(None, true).await;

        assert_eq!(pulled.unwrap_err().status(), Some(404));
    }

    #[tokio::test(start_paused = true)]
    async fn pull_fails_only_after_a_few_401s_in_a_row() {
        let fake = FakePubSub::new();
        fake.publish(b"authorized", &[]);
        fake.state().failure = PubSubError::Status {
            status: 401,
            message: "HTTP 401: unauthenticated".to_owned(),
        };
        fake.state().fail_next = 2;
        let (engine, _outages) = Engine::new(fake.clone());
        let mut feed = feed(&engine, Some(TOPIC));

        let recovered = feed.pull(None, true).await;
        fake.state().failing = true;
        let failed = feed.pull(None, true).await;

        assert!(recovered.is_ok());
        assert_eq!(failed.unwrap_err().status(), Some(401));
    }

    #[tokio::test(start_paused = true)]
    async fn acknowledge_logs_a_failure_and_carries_on() {
        let fake = FakePubSub::new();
        fake.publish(b"unacknowledged", &[]);
        let (engine, _outages) = Engine::new(fake.clone());
        let mut feed = feed(&engine, Some(TOPIC));

        let pulled = feed.pull(None, true).await.unwrap();
        fake.state().fail_verbs = Some(vec![Verb::Acknowledge]);
        fake.state().failing = true;
        feed.acknowledge(ack_ids(&pulled));
        settle().await;

        assert_eq!(fake.state().acked, Vec::<String>::new());
        assert_eq!(fake.count_unacknowledged(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn close_drains_acknowledgements_and_hands_back_the_rest() {
        let fake = FakePubSub::new();
        fake.publish(b"acknowledged", &[]);
        fake.publish(b"handed back", &[]);
        let (engine, _outages) = Engine::new(fake.clone());
        let mut feed = feed(&engine, Some(TOPIC));

        let pulled = feed.pull(None, true).await.unwrap();
        feed.acknowledge(vec![pulled[0].ack_id.clone()]);
        close(&engine).await;

        let handed_back = fake.state().deadlines.last().cloned();
        assert_eq!(fake.state().acked, [pulled[0].ack_id.clone()]);
        assert_eq!(handed_back, Some((vec![pulled[1].ack_id.clone()], 0)));
    }

    #[tokio::test(start_paused = true)]
    async fn close_hands_back_after_a_lease_in_flight() {
        let fake = FakePubSub::new();
        fake.publish(b"slowly leased", &[]);
        fake.gate_leases(false);
        let (engine, _outages) = Engine::new(fake.clone());
        let mut feed = feed(&engine, Some(TOPIC));

        let pulled = feed.pull(None, true).await.unwrap();
        drop(feed);
        let closing = tokio::spawn({
            let engine = engine.clone();

            async move { close(&engine).await }
        });
        settle().await;
        let before = fake.state().deadlines.clone();
        fake.gate_leases(true);
        closing.await.unwrap();

        let ack_ids = ack_ids(&pulled);
        assert_eq!(before, []);
        assert_eq!(
            fake.state().deadlines,
            [(ack_ids.clone(), LEASE.as_secs()), (ack_ids, 0)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn close_notes_a_pull_request_it_cut_off() {
        let fake = FakePubSub::new();
        fake.state().hold = Duration::from_secs(3600);
        let (engine, _outages) = Engine::new(fake.clone());
        let mut feed = feed(&engine, Some(TOPIC));

        let _waited = feed.pull(Some(Duration::from_millis(10)), true).await;
        let before = engine.is_cut_off(KEY);
        drop(feed);

        assert!(!before);
        assert!(engine.is_cut_off(KEY));
    }

    #[tokio::test(start_paused = true)]
    async fn close_hands_back_what_a_pull_got_before_leasing_it() {
        let fake = FakePubSub::new();
        let (engine, _outages) = Engine::new(fake.clone());
        let mut feed = feed(&engine, Some(TOPIC));

        // The deadlines set by the time the engine has closed.
        let closing = {
            let engine = engine.clone();
            let fake = fake.clone();

            async move {
                close(&engine).await;
                fake.state().deadlines.clone()
            }
            .boxed()
            .shared()
        };

        let _waited = feed.pull(Some(Duration::from_millis(10)), true).await;
        fake.hook_next_delivery({
            let closing = closing.clone();

            // As another thread would: the source drops its feed, and the engine starts
            // closing, after Pub/Sub answers the pull and before the puller leases what it got.
            move || {
                drop(feed);
                let _started = closing.now_or_never();
            }
        });
        fake.publish(b"pulled as the run ends", &[]);
        settle().await;
        let closed = closing.await;

        assert_eq!(closed, [(vec!["ack-1".to_owned()], 0)]);
    }

    #[tokio::test(start_paused = true)]
    async fn pull_stops_at_once_on_a_feed_already_closed() {
        let fake = FakePubSub::new();
        fake.publish(b"slowly leased", &[]);
        fake.gate_leases(false);
        let (engine, _outages) = Engine::new(fake.clone());
        let mut feed = feed(&engine, Some(TOPIC));

        // The lease held back keeps the engine's drain waiting while the feed, closed, pulls.
        let _pulled = feed.pull(None, true).await.unwrap();
        let closing = tokio::spawn({
            let engine = engine.clone();

            async move { close(&engine).await }
        });
        settle().await;
        let pulled = feed.pull(Some(Duration::from_secs(1)), true).await;
        let closed = tokio::time::timeout(DRAIN_TIMEOUT * 2, closing).await;

        assert!(matches!(pulled, Err(PubSubError::Failed(_))), "{pulled:?}");
        assert!(closed.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn engine_drops_once_its_handles_and_feeds_are_gone() {
        let fake = FakePubSub::new();
        let (engine, _outages) = Engine::new(fake.clone());
        let feed = feed(&engine, Some(TOPIC));
        let shared = Arc::downgrade(&engine.shared);

        drop(feed);
        drop(engine);

        assert!(shared.upgrade().is_none());
    }
}
