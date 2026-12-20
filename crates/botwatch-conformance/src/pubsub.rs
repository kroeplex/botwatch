//! A fake of Pub/Sub's REST API, holding each subscription a test serves and the messages
//! published to it, and leasing, acknowledging and handing them back as Pub/Sub does. A lease
//! lasts until it's acknowledged or handed back, or the test lets it lapse.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Duration;
use std::time::Instant;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::clock;
use crate::fake::Exchange;
use crate::fake::Fake;
use crate::fake::Request;
use crate::fake::Response;

/// How long a pull that isn't told to return at once is held open while there's nothing to
/// deliver, as Pub/Sub holds one, before it's answered empty.
const HOLD: Duration = Duration::from_secs(1);

/// The longest a stalled call is left hanging, so that none outlasts a test.
const STALL: Duration = Duration::from_secs(60);

/// How often a held or stalled call checks on the subscription.
const PACE: Duration = Duration::from_millis(20);

/// A message a test publishes.
#[derive(Clone, Debug)]
pub struct Message {
    id: String,
    published: u32,
    data: Vec<u8>,
    attributes: BTreeMap<String, String>,
}

impl Message {
    /// A message with the ID `id`, published `published` seconds into the fake's clock, whose
    /// payload is `data`.
    pub fn new(id: &str, published: u32, data: &[u8]) -> Self {
        Self {
            id: id.to_owned(),
            published,
            data: data.to_vec(),
            attributes: BTreeMap::new(),
        }
    }

    /// The message with the attribute `name` set to `value` too.
    pub fn with_attribute(mut self, name: &str, value: &str) -> Self {
        self.attributes.insert(name.to_owned(), value.to_owned());
        self
    }

    /// The message as a pull delivers it, under `ack_id`, leaving out `data` and `attributes`
    /// while they're empty, as Pub/Sub leaves out a field at its default.
    fn received(&self, ack_id: &str) -> serde_json::Value {
        let mut message = serde_json::json!({
            "messageId": self.id,
            "publishTime": clock::at(self.published),
        });

        if !self.data.is_empty() {
            message["data"] = serde_json::json!(STANDARD.encode(&self.data));
        }

        if !self.attributes.is_empty() {
            message["attributes"] = serde_json::json!(self.attributes);
        }

        serde_json::json!({"ackId": ack_id, "message": message})
    }
}

/// A call to a subscription, which a test can make fail or stall.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Call {
    Get,
    Create,
    Pull,
    Acknowledge,
    ModifyAckDeadline,
}

/// A failure a test scripted for a call: its status, the next `times` times, or every time.
#[derive(Clone, Copy, Debug)]
struct Failure {
    status: u16,
    times: Option<u32>,
}

/// A message published and not yet acknowledged, with the ack ID of its lease, if it's leased.
#[derive(Debug)]
struct Pending {
    message: Message,
    lease: Option<String>,
}

/// One subscription and its messages.
#[derive(Debug, Default)]
struct Subscription {
    topic: String,
    exists: bool,
    dead_letter: bool,
    pending: Vec<Pending>,
    deliveries: u64,
    acknowledged: Vec<String>,
    handed_back: Vec<String>,
    failures: BTreeMap<Call, Failure>,
    stalled: BTreeSet<Call>,
}

impl Subscription {
    /// The status a call fails with, using up one of its scripted failures, if it has one.
    fn fail(&mut self, call: Call) -> Option<u16> {
        let failure = self.failures.get(&call).copied();

        if let Some(Failure {
            status,
            times: Some(times),
        }) = failure
        {
            if times <= 1 {
                self.failures.remove(&call);
            } else {
                self.failures.insert(
                    call,
                    Failure {
                        status,
                        times: Some(times - 1),
                    },
                );
            }
        }

        failure.map(|failure| failure.status)
    }

    /// Leases up to `most` of the messages not leased, oldest first, each under a new ack ID,
    /// returning them as a pull delivers them.
    fn deliver(&mut self, name: &str, most: usize) -> Vec<serde_json::Value> {
        let mut delivered = Vec::new();
        let mut deliveries = self.deliveries;

        for pending in &mut self.pending {
            if delivered.len() < most && pending.lease.is_none() {
                deliveries += 1;

                let ack_id = format!("{name}/ack-{deliveries}");

                delivered.push(pending.message.received(&ack_id));
                pending.lease = Some(ack_id);
            }
        }

        self.deliveries = deliveries;

        delivered
    }

    /// Acknowledges the messages leased under `ack_ids`.
    fn acknowledge(&mut self, ack_ids: &BTreeSet<String>) {
        let (gone, kept): (Vec<Pending>, Vec<Pending>) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|pending| {
                pending
                    .lease
                    .as_ref()
                    .is_some_and(|lease| ack_ids.contains(lease))
            });

        self.pending = kept;
        self.acknowledged
            .extend(gone.into_iter().map(|pending| pending.message.id));
    }

    /// Hands back the messages leased under `ack_ids`, for delivery again at once.
    fn hand_back(&mut self, ack_ids: &BTreeSet<String>) {
        for pending in &mut self.pending {
            let is_handed_back = pending
                .lease
                .as_ref()
                .is_some_and(|lease| ack_ids.contains(lease));

            if is_handed_back {
                pending.lease = None;
                self.handed_back.push(pending.message.id.clone());
            }
        }
    }

    /// The subscription as Pub/Sub describes it.
    fn describe(&self, name: &str) -> serde_json::Value {
        let mut described = serde_json::json!({
            "name": name,
            "topic": self.topic,
            "ackDeadlineSeconds": 60,
            "messageRetentionDuration": "604800s",
        });

        if self.dead_letter {
            described["deadLetterPolicy"] = serde_json::json!({
                "deadLetterTopic": "projects/my-project/topics/dead-letters",
                "maxDeliveryAttempts": 5,
            });
        }

        described
    }
}

/// Every subscription the fake serves, and its clock.
#[derive(Debug, Default)]
struct Model {
    /// Pub/Sub's clock, in seconds after 2026-08-01T16:00:00Z.
    now: u32,

    subscriptions: BTreeMap<String, Subscription>,
}

/// The shared model, locked.
fn lock(model: &Mutex<Model>) -> MutexGuard<'_, Model> {
    model.lock().expect("the fake's model isn't poisoned")
}

/// A response from Pub/Sub, carrying its clock as its `Date`.
fn dated(model: &Mutex<Model>, body: &serde_json::Value) -> Response {
    let now = lock(model).now;

    Response::json(body).with_header("date", &clock::http_date(now))
}

/// An error response from Pub/Sub, with Google's error body.
fn error(model: &Mutex<Model>, status: u16) -> Response {
    let body = serde_json::json!({
        "error": {"code": status, "message": format!("a scripted HTTP {status}")},
    });

    dated(model, &body).with_status(status)
}

/// Waits until `ready` holds, checking every [`PACE`] for up to `limit`, and returns whether it
/// came to hold.
async fn wait_until(limit: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    let mut is_ready = ready();

    while !is_ready && Instant::now() < deadline {
        tokio::time::sleep(PACE).await;
        is_ready = ready();
    }

    is_ready
}

/// Leaves `call` to `name` hanging while it's stalled, for at most [`STALL`].
async fn wait_out_stall(model: &Mutex<Model>, name: &str, call: Call) {
    wait_until(STALL, || {
        !lock(model).subscriptions[name].stalled.contains(&call)
    })
    .await;
}

/// The ack IDs a request names.
fn ack_ids(request: &Request) -> BTreeSet<String> {
    request.json()["ackIds"]
        .as_array()
        .expect("a request on leases names ack IDs")
        .iter()
        .map(|ack_id| ack_id.as_str().expect("an ack ID is a string").to_owned())
        .collect()
}

/// The subscription `name` as a GET of it, or a PUT creating it on the topic `request` names,
/// finds it, or the status of the error it gets: 404 for a GET of one that doesn't exist, and
/// 409 for a PUT of one that does, which leaves it as it was.
fn look_up(
    subscription: &mut Subscription,
    name: &str,
    request: &Request,
) -> Result<serde_json::Value, u16> {
    let is_create = request.method == "PUT";
    let existed = subscription.exists;
    let failed = subscription.fail(if is_create { Call::Create } else { Call::Get });

    if failed.is_none() && is_create && !existed {
        subscription.exists = true;
        subscription.topic = request.json()["topic"]
            .as_str()
            .expect("a subscription is created on a topic")
            .to_owned();
    }

    match failed {
        Some(status) => Err(status),
        None if is_create && existed => Err(409),
        None if subscription.exists => Ok(subscription.describe(name)),
        None => Err(404),
    }
}

/// Answers a GET of the subscription, or a PUT that creates it.
async fn answer_subscription(model: Arc<Mutex<Model>>, name: String, request: Request) -> Response {
    let found = look_up(
        lock(&model)
            .subscriptions
            .get_mut(&name)
            .expect("the subscription is served"),
        &name,
        &request,
    );

    match found {
        Ok(described) => dated(&model, &described),
        Err(status) => error(&model, status),
    }
}

/// Answers a pull, holding it open for up to [`HOLD`] while there's nothing to deliver,
/// unless it asks to return at once.
async fn answer_pull(model: Arc<Mutex<Model>>, name: String, request: Request) -> Response {
    let body = request.json();
    let most = body["maxMessages"]
        .as_u64()
        .and_then(|most| usize::try_from(most).ok())
        .expect("a pull asks for a number of messages");
    let at_once = body["returnImmediately"].as_bool().unwrap_or(false);
    let failed = lock(&model)
        .subscriptions
        .get_mut(&name)
        .expect("the subscription is served")
        .fail(Call::Pull);

    wait_out_stall(&model, &name, Call::Pull).await;

    let mut delivered = Vec::new();
    let hold = if at_once { Duration::ZERO } else { HOLD };

    if failed.is_none() {
        wait_until(hold, || {
            delivered = lock(&model)
                .subscriptions
                .get_mut(&name)
                .expect("the subscription is served")
                .deliver(&name, most);

            !delivered.is_empty()
        })
        .await;
    }

    match failed {
        Some(status) => error(&model, status),
        None if delivered.is_empty() => dated(&model, &serde_json::json!({})),
        None => dated(&model, &serde_json::json!({"receivedMessages": delivered})),
    }
}

/// Answers an acknowledgement, or a change to the leases' deadlines, which hands them back
/// when it's 0s.
async fn answer_leases(
    model: Arc<Mutex<Model>>,
    name: String,
    call: Call,
    request: Request,
) -> Response {
    let failed = lock(&model)
        .subscriptions
        .get_mut(&name)
        .expect("the subscription is served")
        .fail(call);

    wait_out_stall(&model, &name, call).await;

    if failed.is_none() {
        let ack_ids = ack_ids(&request);
        let is_hand_back = request.json()["ackDeadlineSeconds"].as_u64() == Some(0);
        let mut locked = lock(&model);
        let subscription = locked
            .subscriptions
            .get_mut(&name)
            .expect("the subscription is served");

        match call {
            Call::Acknowledge => subscription.acknowledge(&ack_ids),
            _ if is_hand_back => subscription.hand_back(&ack_ids),
            _ => {}
        }
    }

    match failed {
        Some(status) => error(&model, status),
        None => dated(&model, &serde_json::json!({})),
    }
}

/// Answers `call` to the subscription `name`, or for `None` a GET or PUT of the subscription
/// itself.
async fn answer(
    model: Arc<Mutex<Model>>,
    name: String,
    call: Option<Call>,
    request: Request,
) -> Response {
    match call {
        None => answer_subscription(model, name, request).await,
        Some(Call::Pull) => answer_pull(model, name, request).await,
        Some(call) => answer_leases(model, name, call, request).await,
    }
}

/// A fake Pub/Sub, on a fake of its own, whose clock starts a minute after
/// 2026-08-01T16:00:00Z.
pub struct PubSub {
    fake: Fake,
    model: Arc<Mutex<Model>>,
}

impl PubSub {
    /// Starts a fake serving no subscription.
    pub fn start() -> Self {
        let model = Model {
            now: 60,
            ..Model::default()
        };

        Self {
            fake: Fake::start(),
            model: Arc::new(Mutex::new(model)),
        }
    }

    /// The base URL its paths are appended to.
    pub fn url(&self) -> &str {
        self.fake.url()
    }

    /// The requests it has answered, with the status of each answer, in the order it answered
    /// them.
    pub fn exchanges(&self) -> Vec<Exchange> {
        self.fake.exchanges()
    }

    /// The requests it has answered to `path` under the subscription `name`, such as `:pull`,
    /// or `""` for the subscription itself.
    pub fn requests_to(&self, name: &str, path: &str) -> Vec<Request> {
        let path = format!("/{name}{path}");

        self.fake
            .requests()
            .into_iter()
            .filter(|request| request.path == path)
            .collect()
    }

    /// Answers `call` to the subscription `name` at its path, `suffix` after the
    /// subscription's own, or for `None`, GETs and PUTs of the subscription itself.
    fn route(&self, name: &str, suffix: &str, call: Option<Call>) {
        let model = Arc::clone(&self.model);
        let owned = name.to_owned();

        self.fake
            .serve_with(&format!("/{name}{suffix}"), move |request| {
                answer(Arc::clone(&model), owned.clone(), call, request)
            });
    }

    /// Adds the subscription `name` on `topic`, existing or not, and answers its calls.
    fn add(&self, name: &str, topic: &str, exists: bool) {
        let subscription = Subscription {
            topic: topic.to_owned(),
            exists,
            ..Subscription::default()
        };

        lock(&self.model)
            .subscriptions
            .insert(name.to_owned(), subscription);
        self.route(name, "", None);
        self.route(name, ":pull", Some(Call::Pull));
        self.route(name, ":acknowledge", Some(Call::Acknowledge));
        self.route(name, ":modifyAckDeadline", Some(Call::ModifyAckDeadline));
    }

    /// Serves the subscription `name`, attached to `topic`.
    pub fn serve(&self, name: &str, topic: &str) {
        self.add(name, topic, true);
    }

    /// Serves the subscription `name` as missing until it's created.
    pub fn serve_missing(&self, name: &str) {
        self.add(name, "", false);
    }

    /// The body of each PUT of the subscription `name`, asking to create it, in order.
    pub fn creations(&self, name: &str) -> Vec<serde_json::Value> {
        self.requests_to(name, "")
            .into_iter()
            .filter(|request| request.method == "PUT")
            .map(|request| request.json())
            .collect()
    }

    /// Runs `change` on the subscription `name`.
    fn change(&self, name: &str, change: impl FnOnce(&mut Subscription)) {
        let mut model = lock(&self.model);

        change(
            model
                .subscriptions
                .get_mut(name)
                .expect("the subscription is served"),
        );
    }

    /// Gives the subscription `name` a dead-letter policy.
    pub fn add_dead_letter_policy(&self, name: &str) {
        self.change(name, |subscription| subscription.dead_letter = true);
    }

    /// Publishes `message` to the subscription `name`. It needs data or an attribute, as
    /// Pub/Sub publishes no message without either.
    pub fn publish(&self, name: &str, message: Message) {
        assert!(
            !message.data.is_empty() || !message.attributes.is_empty(),
            "Pub/Sub publishes a message only with data or an attribute",
        );

        self.change(name, |subscription| {
            subscription.pending.push(Pending {
                message,
                lease: None,
            });
        });
    }

    /// Fails `call` to the subscription `name` with `status`, the next `times` times, or every
    /// time until [`PubSub::recover`].
    pub fn fail(&self, name: &str, call: Call, status: u16, times: Option<u32>) {
        self.change(name, |subscription| {
            subscription
                .failures
                .insert(call, Failure { status, times });
        });
    }

    /// Stops failing `call` to the subscription `name`.
    pub fn recover(&self, name: &str, call: Call) {
        self.change(name, |subscription| {
            subscription.failures.remove(&call);
        });
    }

    /// Leaves each `call` to the subscription `name` hanging, until [`PubSub::release`].
    pub fn stall(&self, name: &str, call: Call) {
        self.change(name, |subscription| {
            subscription.stalled.insert(call);
        });
    }

    /// Lets the calls left hanging go on.
    pub fn release(&self, name: &str, call: Call) {
        self.change(name, |subscription| {
            subscription.stalled.remove(&call);
        });
    }

    /// Lets every lease on the subscription `name` lapse, as it does once its deadline passes,
    /// so that its messages are delivered again.
    pub fn lapse_leases(&self, name: &str) {
        self.change(name, |subscription| {
            for pending in &mut subscription.pending {
                pending.lease = None;
            }
        });
    }

    /// Sets Pub/Sub's clock to `seconds` after 2026-08-01T16:00:00Z.
    pub fn set_clock(&self, seconds: u32) {
        lock(&self.model).now = seconds;
    }

    /// The IDs of the messages acknowledged on the subscription `name`, sorted, since separate
    /// acknowledgements land in no set order.
    pub fn acknowledged(&self, name: &str) -> Vec<String> {
        let mut acknowledged = lock(&self.model).subscriptions[name].acknowledged.clone();

        acknowledged.sort_unstable();

        acknowledged
    }

    /// The IDs of the messages handed back on the subscription `name`, in order.
    pub fn handed_back(&self, name: &str) -> Vec<String> {
        lock(&self.model).subscriptions[name].handed_back.clone()
    }

    /// The IDs of the messages leased on the subscription `name` and not yet acknowledged or
    /// handed back.
    pub fn leased(&self, name: &str) -> Vec<String> {
        lock(&self.model).subscriptions[name]
            .pending
            .iter()
            .filter(|pending| pending.lease.is_some())
            .map(|pending| pending.message.id.clone())
            .collect()
    }
}
