//! In-memory Pub/Sub subscriptions behind the API trait, for tests. It delivers at least
//! once, as Pub/Sub does: a pulled message is leased until its deadline, set by the
//! subscription or by `modifyAckDeadline`, and is delivered again, under a new ack ID, once
//! that lapses or is set to zero.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::pubsub::api::NewSubscription;
use crate::pubsub::api::PubSubApi;
use crate::pubsub::api::PubSubError;
use crate::pubsub::api::ReceivedMessage;
use crate::pubsub::api::Subscription;
use crate::time::Time;

pub const TOPIC: &str = "projects/app-project/topics/alerts";

pub const SUBSCRIPTION: &str = "projects/my-project/subscriptions/alerts";

/// A message published and not yet acknowledged.
struct Stored {
    subscription: String,
    number: u64,
    message_id: String,
    publish_time: Time,
    data: Vec<u8>,
    attributes: BTreeMap<String, String>,

    /// The ack ID of each delivery so far, the latest last.
    ack_ids: Vec<String>,

    /// When its lease lapses; `None` while it's waiting to be delivered.
    leased_until: Option<Instant>,
}

impl Stored {
    fn is_waiting(&self, now: Instant) -> bool {
        self.leased_until.is_none_or(|until| until <= now)
    }
}

/// A call the fake was sent, by its verb.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Verb {
    Get,
    Create,
    Pull,
    Acknowledge,
    Modify,
}

/// What the fake holds, and how it misbehaves.
pub struct FakeState {
    /// Each subscription's topic, by name.
    pub subscriptions: BTreeMap<String, String>,

    /// The subscriptions with a dead-letter policy.
    pub dead_letters: BTreeSet<String>,

    /// How long a delivery is leased for, until `modifyAckDeadline` sets otherwise.
    pub ack_deadline: Duration,

    messages: Vec<Stored>,

    /// Each ack ID acknowledged, in order.
    pub acked: Vec<String>,

    /// Each `modifyAckDeadline`: its ack IDs, and its deadline in seconds.
    pub deadlines: Vec<(Vec<String>, u64)>,

    /// Each call, by verb, in order.
    pub calls: Vec<Verb>,

    /// Each pull's `maxMessages`, and whether it asked to return at once.
    pub pulls: Vec<(usize, bool)>,

    /// Each subscription created.
    pub created: Vec<(String, NewSubscription)>,

    /// Whether every call fails, as in an outage.
    pub failing: bool,

    /// How many of the next calls fail, as with a blip.
    pub fail_next: u32,

    /// What a failing call fails with.
    pub failure: PubSubError,

    /// The calls that fail, when failing; `None` for all of them.
    pub fail_verbs: Option<Vec<Verb>>,

    /// How long an empty pull is held open, unless it's told to return at once.
    pub hold: Duration,

    /// Whether a pull hangs for `hold` and then times out.
    pub hanging: bool,

    /// Pub/Sub's clock in its answers, or none, as without a `Date` header.
    pub date: Option<Time>,

    next_number: u64,
}

impl FakeState {
    /// Whether `message_id` is still waiting to be acknowledged.
    pub fn messages_contain(&self, message_id: &str) -> bool {
        self.messages
            .iter()
            .any(|stored| stored.message_id == message_id)
    }
}

/// What a test runs at a point in a call.
type Hook = Box<dyn FnOnce() + Send>;

/// In-memory subscriptions, served through [`PubSubApi`].
pub struct FakePubSub {
    state: Mutex<FakeState>,
    changed: Notify,

    /// Holds back each `modifyAckDeadline` that sets a lease, rather than handing messages
    /// back, while it's false, as a slow network would.
    lease_gate: watch::Sender<bool>,

    /// What runs once a pull next delivers messages, before it answers.
    on_delivery: Mutex<Option<Hook>>,
}

impl FakePubSub {
    /// A fake with `SUBSCRIPTION` on `TOPIC`.
    pub fn new() -> Arc<Self> {
        let state = FakeState {
            subscriptions: BTreeMap::from([(SUBSCRIPTION.to_owned(), TOPIC.to_owned())]),
            dead_letters: BTreeSet::new(),
            ack_deadline: Duration::from_secs(60),
            messages: Vec::new(),
            acked: Vec::new(),
            deadlines: Vec::new(),
            calls: Vec::new(),
            pulls: Vec::new(),
            created: Vec::new(),
            failing: false,
            fail_next: 0,
            failure: PubSubError::Status {
                status: 503,
                message: "HTTP 503: down".to_owned(),
            },
            fail_verbs: None,
            hold: Duration::from_millis(50),
            hanging: false,
            date: Some(Time::parse("2026-08-01T16:00:00Z").unwrap()),
            next_number: 0,
        };

        Arc::new(Self {
            state: Mutex::new(state),
            changed: Notify::new(),
            lease_gate: watch::Sender::new(true),
            on_delivery: Mutex::new(None),
        })
    }

    pub fn state(&self) -> MutexGuard<'_, FakeState> {
        self.state.lock().unwrap()
    }

    /// Opens or shuts the gate leases pass through.
    pub fn gate_leases(&self, is_open: bool) {
        self.lease_gate.send_replace(is_open);
    }

    /// Runs `hook` once a pull next delivers messages, just before it answers, where a call
    /// from another thread could land before the puller sees the answer.
    pub fn hook_next_delivery(&self, hook: impl FnOnce() + Send + 'static) {
        *self.on_delivery.lock().unwrap() = Some(Box::new(hook));
    }

    /// Adds a message for the next pull on `subscription`, published at `publish_time`, and
    /// returns its ID.
    pub fn publish_to(
        &self,
        subscription: &str,
        data: &[u8],
        attributes: &[(&str, &str)],
        publish_time: Time,
    ) -> String {
        let mut state = self.state();
        state.next_number += 1;

        let number = state.next_number;
        let message_id = format!("{}", 17_284_711_290_000 + number);

        state.messages.push(Stored {
            subscription: subscription.to_owned(),
            number,
            message_id: message_id.clone(),
            publish_time,
            data: data.to_vec(),
            attributes: attributes
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            ack_ids: Vec::new(),
            leased_until: None,
        });

        drop(state);
        self.changed.notify_waiters();

        message_id
    }

    /// Adds a message for the next pull on `SUBSCRIPTION`, published at `publish_time`, and
    /// returns its ID.
    pub fn publish_at(
        &self,
        data: &[u8],
        attributes: &[(&str, &str)],
        publish_time: Time,
    ) -> String {
        self.publish_to(SUBSCRIPTION, data, attributes, publish_time)
    }

    /// Adds a message published now.
    pub fn publish(&self, data: &[u8], attributes: &[(&str, &str)]) -> String {
        self.publish_at(data, attributes, Time::now())
    }

    /// Lapses every lease, as time would after a run that's killed.
    pub fn expire_leases(&self) {
        for stored in &mut self.state().messages {
            stored.leased_until = None;
        }

        self.changed.notify_waiters();
    }

    /// How many messages are not yet acknowledged.
    pub fn count_unacknowledged(&self) -> usize {
        self.state().messages.len()
    }

    /// How many messages on `subscription` are not yet acknowledged.
    pub fn count_unacknowledged_on(&self, subscription: &str) -> usize {
        self.state()
            .messages
            .iter()
            .filter(|stored| stored.subscription == subscription)
            .count()
    }

    /// Whether this call fails, counting a blip down.
    fn take_failure(&self, verb: Verb) -> Option<PubSubError> {
        let mut state = self.state();
        state.calls.push(verb);

        let is_verb = state
            .fail_verbs
            .as_ref()
            .is_none_or(|verbs| verbs.contains(&verb));

        let is_failing = (state.failing || state.fail_next > 0) && is_verb;

        if is_failing {
            state.fail_next = state.fail_next.saturating_sub(1);
        }

        is_failing.then(|| state.failure.clone())
    }

    fn deliver(&self, name: &str, max_messages: usize) -> Vec<ReceivedMessage> {
        let now = Instant::now();
        let mut state = self.state();
        let ack_deadline = state.ack_deadline;
        let mut delivered = Vec::new();

        for stored in &mut state.messages {
            if stored.subscription == name
                && delivered.len() < max_messages
                && stored.is_waiting(now)
            {
                let count = stored.ack_ids.len();
                let suffix = if count == 0 {
                    String::new()
                } else {
                    format!(".{count}")
                };

                stored
                    .ack_ids
                    .push(format!("ack-{}{suffix}", stored.number));
                stored.leased_until = Some(now + ack_deadline);

                delivered.push(ReceivedMessage {
                    ack_id: stored.ack_ids[count].clone(),
                    message_id: stored.message_id.clone(),
                    publish_time: stored.publish_time,
                    data: stored.data.clone(),
                    attributes: stored.attributes.clone(),
                });
            }
        }

        delivered
    }

    async fn pull_now(
        &self,
        name: String,
        max_messages: usize,
        return_immediately: bool,
    ) -> Result<Vec<ReceivedMessage>, PubSubError> {
        let (hold, is_hanging) = {
            let mut state = self.state();
            state.pulls.push((max_messages, return_immediately));

            (state.hold, state.hanging)
        };

        if is_hanging {
            tokio::time::sleep(hold).await;

            return Err(PubSubError::Timeout(format!("POST {name}:pull: timed out")));
        }

        let deadline = Instant::now()
            + if return_immediately {
                Duration::ZERO
            } else {
                hold
            };
        let mut delivered = self.deliver(&name, max_messages);

        while delivered.is_empty() && Instant::now() < deadline {
            let changed = self.changed.notified();
            let _timed_out = tokio::time::timeout_at(deadline, changed).await;

            delivered = self.deliver(&name, max_messages);
        }

        let hook = if delivered.is_empty() {
            None
        } else {
            self.on_delivery.lock().unwrap().take()
        };

        if let Some(hook) = hook {
            hook();
        }

        Ok(delivered)
    }

    fn acknowledge_now(&self, ack_ids: &[String]) {
        let mut state = self.state();
        state.acked.extend(ack_ids.iter().cloned());

        state
            .messages
            .retain(|stored| !stored.ack_ids.iter().any(|ack_id| ack_ids.contains(ack_id)));
    }

    async fn modify_now(&self, ack_ids: Vec<String>, deadline: Duration) {
        if !deadline.is_zero() {
            let mut gate = self.lease_gate.subscribe();
            gate.wait_for(|is_open| *is_open).await.ok();
        }

        let now = Instant::now();
        let mut state = self.state();
        state.deadlines.push((ack_ids.clone(), deadline.as_secs()));

        for stored in &mut state.messages {
            let is_latest = stored
                .ack_ids
                .last()
                .is_some_and(|ack_id| ack_ids.contains(ack_id));

            if is_latest {
                stored.leased_until = (!deadline.is_zero()).then(|| now + deadline);
            }
        }

        drop(state);
        self.changed.notify_waiters();
    }

    fn subscription(&self, name: &str) -> Option<Subscription> {
        let state = self.state();

        state.subscriptions.get(name).map(|topic| Subscription {
            name: name.to_owned(),
            topic: topic.clone(),
            has_dead_letter_policy: state.dead_letters.contains(name),
            date: state.date,
        })
    }
}

impl PubSubApi for FakePubSub {
    fn subscription(
        &self,
        name: String,
    ) -> BoxFuture<'_, Result<Option<Subscription>, PubSubError>> {
        Box::pin(async move {
            match self.take_failure(Verb::Get) {
                Some(error) => Err(error),
                None => Ok(self.subscription(&name)),
            }
        })
    }

    fn create_subscription(
        &self,
        name: String,
        settings: NewSubscription,
    ) -> BoxFuture<'_, Result<Subscription, PubSubError>> {
        Box::pin(async move {
            let failure = self.take_failure(Verb::Create);
            let exists = self.state().subscriptions.contains_key(&name);

            match failure {
                Some(error) => Err(error),
                None if exists => Err(PubSubError::Status {
                    status: 409,
                    message: "HTTP 409: Resource already exists".to_owned(),
                }),
                None => {
                    let mut state = self.state();
                    state
                        .subscriptions
                        .insert(name.clone(), settings.topic.clone());
                    state.created.push((name.clone(), settings));
                    drop(state);

                    Ok(self.subscription(&name).unwrap())
                }
            }
        })
    }

    fn pull(
        &self,
        name: String,
        max_messages: usize,
        return_immediately: bool,
    ) -> BoxFuture<'_, Result<Vec<ReceivedMessage>, PubSubError>> {
        Box::pin(async move {
            match self.take_failure(Verb::Pull) {
                Some(error) => Err(error),
                None => self.pull_now(name, max_messages, return_immediately).await,
            }
        })
    }

    fn acknowledge(
        &self,
        _name: String,
        ack_ids: Vec<String>,
    ) -> BoxFuture<'_, Result<(), PubSubError>> {
        Box::pin(async move {
            match self.take_failure(Verb::Acknowledge) {
                Some(error) => Err(error),
                None => {
                    self.acknowledge_now(&ack_ids);

                    Ok(())
                }
            }
        })
    }

    fn modify_ack_deadline(
        &self,
        _name: String,
        ack_ids: Vec<String>,
        deadline: Duration,
    ) -> BoxFuture<'_, Result<(), PubSubError>> {
        Box::pin(async move {
            match self.take_failure(Verb::Modify) {
                Some(error) => Err(error),
                None => {
                    self.modify_now(ack_ids, deadline).await;

                    Ok(())
                }
            }
        })
    }
}
