//! The `gcp_iam` source: the bindings that appear in and disappear from a Google Cloud
//! resource's IAM policy, such as an access request's grants landing and later being
//! removed. Each poll is one getIamPolicy call, and compares the policy's triples, each
//! (role, member, condition expression), with the state's.

pub mod api;
pub mod client;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use crate::command;
use crate::config::ConfigError;
use crate::delay::Delay;
use crate::delay::Held;
use crate::driver::Deferred;
use crate::driver::Pacing;
use crate::driver::PollError;
use crate::driver::Polled;
use crate::driver::Poller;
use crate::duration::Span;
use crate::gcp_iam::api::IamApi;
use crate::gcp_iam::api::IamError;
use crate::gcp_iam::api::Policy;
use crate::registry;
use crate::registry::Built;
use crate::registry::Configs;
use crate::registry::SourceSettings;
use crate::registry::Stored;
use crate::registry::TypedSourceType;
use crate::service::Services;
use crate::settings;
use crate::settings::InvalidSetting;
use crate::source;
use crate::source::BoxSource;
use crate::source::SourceError;
use crate::source::Update;
use crate::time::Time;

/// The config's and the state's `type`.
pub const TYPE: &str = "gcp_iam";

/// How often a source polls, unless it sets its own.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// The hex digits of a binding's digest in an event's `id`.
const DIGEST_LENGTH: usize = 16;

/// A resource whose policy a source reads: `projects/<project-id>` or `buckets/<bucket>`.
static RESOURCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\A(?:projects/(?:[a-z][-a-z0-9.]*[a-z0-9]:)?[a-z][-a-z0-9]{4,28}[a-z0-9]|buckets/[a-z0-9][-a-z0-9._]{1,220}[a-z0-9])\z",
    )
    .unwrap()
});

/// A principal as a policy writes it, such as `user:alice@example.com` or `allUsers`.
static MEMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A\S+\z").unwrap());

fn deserialize_resource<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let resource = String::deserialize(deserializer)?;

    if RESOURCE.is_match(&resource) {
        Ok(resource)
    } else {
        Err(serde::de::Error::custom(format!(
            "not projects/<project-id> or buckets/<bucket>: {resource}"
        )))
    }
}

/// A principal, where one is optional, null meaning none, as in 0.x.
fn deserialize_member<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let member: Option<String> = Option::deserialize(deserializer)?;

    let checked = member.map(|member| {
        if MEMBER.is_match(&member) {
            Ok(member)
        } else {
            Err(serde::de::Error::custom(format!(
                "not a principal such as user:alice@example.com: {member:?}"
            )))
        }
    });

    checked.transpose()
}

/// What limits when a binding applies. Its `expression` is what it is: a retitle alone isn't
/// a change.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Condition {
    pub title: String,

    /// A CEL expression, such as `request.time < timestamp('2027-06-01T00:00:00Z')`.
    pub expression: String,
}

/// What identifies a binding: its role, member and condition expression.
type Triple<'binding> = (&'binding str, &'binding str, Option<&'binding str>);

/// One principal's grant of one role, under one condition, if any: one of a policy's
/// triples, (role, member, condition expression).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Binding {
    pub role: String,
    pub member: String,

    /// Written as null when there's none, as 0.x writes it.
    #[serde(default)]
    pub condition: Option<Condition>,
}

impl Binding {
    fn triple(&self) -> Triple<'_> {
        (
            &self.role,
            &self.member,
            self.condition
                .as_ref()
                .map(|condition| condition.expression.as_str()),
        )
    }

    /// The first [`DIGEST_LENGTH`] hex digits of the SHA-256 of its triple, as the compact
    /// JSON array `[role, member, expression]` that Python's `json.dumps` writes.
    fn digest(&self) -> String {
        let (role, member, expression) = self.triple();
        let expression = expression.map_or_else(|| "null".to_owned(), command::python_json_string);

        let text = format!(
            "[{},{},{expression}]",
            command::python_json_string(role),
            command::python_json_string(member),
        );

        let digest = format!("{:x}", Sha256::digest(text.as_bytes()));

        digest[..DIGEST_LENGTH].to_owned()
    }

    /// The order bindings are kept in: by role and member, then unconditional first, then by
    /// expression and title, so that of two bindings with one triple, the first title wins.
    fn order(&self) -> (&str, &str, bool, &str, &str) {
        let (expression, title) = self.condition.as_ref().map_or(("", ""), |condition| {
            (condition.expression.as_str(), condition.title.as_str())
        });

        (
            &self.role,
            &self.member,
            self.condition.is_some(),
            expression,
            title,
        )
    }
}

/// `bindings`, or with `member` only that principal's, one per triple, sorted by role and
/// member.
pub fn select_bindings(bindings: &[Binding], member: Option<&str>) -> Vec<Binding> {
    let mut sorted: Vec<&Binding> = bindings
        .iter()
        .filter(|binding| member.is_none_or(|member| binding.member == member))
        .collect();

    sorted.sort_by(|left, right| left.order().cmp(&right.order()));

    let mut seen: BTreeSet<Triple<'_>> = BTreeSet::new();

    sorted
        .into_iter()
        .filter(|binding| seen.insert(binding.triple()))
        .cloned()
        .collect()
}

/// What a `gcp_iam` source has last reported or baselined: its resource's bindings, or with a
/// member only that principal's, and how many of its polls have found a change.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct IamState {
    /// One per triple, with its condition's title, sorted by role and member.
    #[serde(default)]
    pub bindings: Vec<Binding>,

    /// How many polls have found a change, which numbers each one's events, so that no `id`
    /// repeats, even for a binding removed and granted again.
    #[serde(default)]
    pub changes: u64,
}

impl IamState {
    /// Where the source is up to, for people.
    pub fn describe(&self) -> String {
        let noun = if self.bindings.len() == 1 {
            "binding"
        } else {
            "bindings"
        };

        format!("knowing {} {noun}", self.bindings.len())
    }
}

/// A binding that appeared in or disappeared from a policy. Its `id` is
/// `<added|removed>:<n>:<digest>`, `n` numbering the polls that have found a change, and its
/// `time` is when the poll that found it was answered.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct BindingChange {
    pub id: String,
    pub time: Time,
    pub resource: String,
    pub role: String,
    pub member: String,

    /// Null for an unconditional binding.
    pub condition: Option<Condition>,

    /// The policy's at the poll that found it, for information.
    pub etag: String,
}

/// A `gcp_iam` source's events.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum IamEvent {
    /// A role was granted to a member, under a condition if any.
    #[serde(rename = "gcp_iam.binding_added")]
    BindingAdded(BindingChange),

    /// A grant was removed from the policy, or had its condition's expression changed. A
    /// condition that lapses leaves the policy as it was, so it isn't one.
    #[serde(rename = "gcp_iam.binding_removed")]
    BindingRemoved(BindingChange),
}

/// The policy's triples, or with `member` only that principal's.
fn list_bindings(policy: &Policy, member: Option<&str>) -> Vec<Binding> {
    let bindings: Vec<Binding> = policy
        .bindings
        .iter()
        .flat_map(|binding| {
            binding.members.iter().map(|each_member| Binding {
                role: binding.role.clone(),
                member: each_member.clone(),
                condition: binding.condition.as_ref().map(|condition| Condition {
                    title: condition.title.clone(),
                    expression: condition.expression.clone(),
                }),
            })
        })
        .collect();

    select_bindings(&bindings, member)
}

/// What a poll found: the policy's bindings, and when and at which `etag` it was read.
struct Found<'policy> {
    resource: &'policy str,
    bindings: Vec<Binding>,
    etag: &'policy str,
    time: Time,
}

/// The change event of `binding`, found by the `number`th poll to find a change.
fn change(found: &Found<'_>, binding: &Binding, verb: &str, number: u64) -> BindingChange {
    BindingChange {
        id: format!("{verb}:{number}:{}", binding.digest()),
        time: found.time,
        resource: found.resource.to_owned(),
        role: binding.role.clone(),
        member: binding.member.clone(),
        condition: binding.condition.clone(),
        etag: found.etag.to_owned(),
    }
}

/// The update a poll that found `found` makes from `state`: each triple gone, then each one
/// new, each sorted by role and member, and the new bindings, with the change counted; or
/// `None` when no triple changed.
fn apply_poll(state: &IamState, found: Found<'_>) -> Option<Update<IamState, IamEvent>> {
    let number = state.changes + 1;
    let before: BTreeSet<Triple<'_>> = state.bindings.iter().map(Binding::triple).collect();
    let after: BTreeSet<Triple<'_>> = found.bindings.iter().map(Binding::triple).collect();

    let removed = state
        .bindings
        .iter()
        .filter(|binding| !after.contains(&binding.triple()))
        .map(|binding| IamEvent::BindingRemoved(change(&found, binding, "removed", number)));

    let added = found
        .bindings
        .iter()
        .filter(|binding| !before.contains(&binding.triple()))
        .map(|binding| IamEvent::BindingAdded(change(&found, binding, "added", number)));

    let events: Vec<IamEvent> = removed.chain(added).collect();

    (!events.is_empty()).then(|| Update {
        events,
        state: IamState {
            bindings: found.bindings.clone(),
            changes: number,
        },
    })
}

/// `error` as a failed poll's: the API down, or else an error that fails the source.
fn poll_error(error: IamError) -> PollError {
    match error {
        IamError::Unavailable { reach, .. } => PollError::Down {
            error: Box::new(error),
            reach,
        },
        IamError::Invalid(_) | IamError::Status { .. } => PollError::Refused(Box::new(error)),
        IamError::Credentials(_) | IamError::Unsendable(_) => PollError::Fatal(Box::new(error)),
    }
}

/// What a `gcp_iam` source reads: a resource's policy, or with a member, only that
/// principal's bindings in it.
#[derive(Clone)]
struct Reading {
    client: Arc<dyn IamApi>,
    resource: String,
    member: Option<String>,
}

impl Reading {
    /// The bindings it watches in its resource's policy now, and the policy.
    async fn read(&self) -> Result<(Vec<Binding>, Policy), IamError> {
        let policy = self.client.fetch_policy(self.resource.clone()).await?;

        Ok((list_bindings(&policy, self.member.as_deref()), policy))
    }

    /// The state a fresh source starts from: the policy's bindings as its first poll finds
    /// them, a silent baseline.
    async fn baseline(self) -> Result<IamState, PollError> {
        let (bindings, _policy) = self.read().await.map_err(poll_error)?;

        Ok(IamState {
            bindings,
            changes: 0,
        })
    }
}

impl Held for IamState {
    fn held_since(&self) -> Option<Time> {
        None
    }

    fn with_held_since(self, _held_since: Option<Time>) -> Self {
        self
    }
}

/// The poller of a `gcp_iam` source: one getIamPolicy call a poll, reporting each triple
/// gone or new.
struct IamPoller(Reading);

impl Poller for IamPoller {
    type State = IamState;

    type Event = IamEvent;

    async fn poll(&mut self, saved: &IamState) -> Result<Polled<IamState, IamEvent>, PollError> {
        let (bindings, policy) = self.0.read().await.map_err(poll_error)?;

        let found = Found {
            resource: &self.0.resource,
            bindings,
            etag: &policy.etag,
            time: policy.answered_at,
        };

        let polled = match apply_poll(saved, found) {
            Some(update) => Polled {
                state: update.state,
                events: update.events,
                active_at: None,
            },
            None => Polled {
                state: saved.clone(),
                events: Vec::new(),
                active_at: None,
            },
        };

        Ok(polled)
    }
}

/// A [`Condition`] as a config gives it, where a field that isn't known is a mistake.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GivenCondition {
    title: String,
    expression: String,
}

/// A [`Binding`] as a config gives it, likewise.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GivenBinding {
    role: String,
    member: String,

    #[serde(default)]
    condition: Option<GivenCondition>,
}

impl From<GivenBinding> for Binding {
    fn from(given: GivenBinding) -> Self {
        Self {
            role: given.role,
            member: given.member,
            condition: given.condition.map(|condition| Condition {
                title: condition.title,
                expression: condition.expression,
            }),
        }
    }
}

fn deserialize_given_bindings<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<Binding>>, D::Error> {
    let given: Option<Vec<GivenBinding>> = Option::deserialize(deserializer)?;

    Ok(given.map(|bindings| bindings.into_iter().map(Binding::from).collect()))
}

/// Settings for every `gcp_iam` source that doesn't set its own.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GcpIamDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval: Option<Span>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_after: Option<Span>,
}

/// A `gcp_iam` source's settings, as a config holds them, each `None` unless given.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GcpIamConfig {
    /// `projects/<project-id>` or `buckets/<bucket>`.
    #[serde(deserialize_with = "deserialize_resource")]
    pub resource: String,

    /// The one principal whose bindings it watches, as the policy writes it, matched exactly,
    /// which its key includes.
    #[serde(
        default,
        deserialize_with = "deserialize_member",
        skip_serializing_if = "Option::is_none"
    )]
    pub member: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval: Option<Span>,

    /// How long it can go without events before it's reported as `botwatch.source_quiet`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_after: Option<Span>,

    /// The bindings the caller already knows of, which it starts from while it has no saved
    /// state, so that its first poll reports the rest; `[]` reports every binding then.
    #[serde(
        default,
        deserialize_with = "deserialize_given_bindings",
        skip_serializing_if = "Option::is_none"
    )]
    pub start_after: Option<Vec<Binding>>,
}

impl SourceSettings for GcpIamConfig {
    type Defaults = GcpIamDefaults;

    /// The source's key, `gcp_iam:<resource>`, with `#<member>` when it watches one.
    fn key(&self) -> String {
        let member = self
            .member
            .as_ref()
            .map_or_else(String::new, |member| format!("#{member}"));

        format!("{TYPE}:{}{member}", self.resource)
    }

    /// How long it can go quiet before it's reported, if ever.
    fn quiet_after(&self) -> Option<Duration> {
        self.quiet_after.map(|Span(duration)| duration)
    }

    /// Checks what serde can't.
    fn check(&self) -> Result<(), InvalidSetting> {
        settings::check_positive("poll_interval", self.poll_interval)?;
        settings::check_quiet_after(self.quiet_after)
    }

    /// This source as it runs: each setting it leaves unset from `defaults`, if given there.
    fn resolve(&self, defaults: &GcpIamDefaults) -> GcpIamConfig {
        GcpIamConfig {
            poll_interval: self.poll_interval.or(defaults.poll_interval),
            quiet_after: self.quiet_after.or(defaults.quiet_after),
            ..self.clone()
        }
    }
}

impl GcpIamConfig {
    /// The state it starts from while it has no saved state, if not the policy as it finds
    /// it: the `start_after` bindings, or with a `member`, only that principal's.
    fn start_state(&self) -> Option<IamState> {
        self.start_after.as_ref().map(|bindings| IamState {
            bindings: select_bindings(bindings, self.member.as_deref()),
            changes: 0,
        })
    }

    /// Its source, reading through `client`, from `stored`, its saved state, or else its start
    /// state, or else the policy as its first poll finds it, reporting nothing. It first
    /// delivers that state as a checkpoint, then polls every `poll_interval`, at once first
    /// from a given state, and delivers an update for each poll that finds a triple gone or
    /// new. For a peek, it makes one call.
    pub fn watch(
        &self,
        client: Arc<dyn IamApi>,
        stored: Option<&Value>,
        policy: registry::Policy,
    ) -> Result<BoxSource, SourceError> {
        let saved: Option<IamState> = source::untag_state(TYPE, stored)?;

        let reading = Reading {
            client,
            resource: self.resource.clone(),
            member: self.member.clone(),
        };

        let pacing = Pacing {
            poll_interval: self
                .poll_interval
                .map_or(DEFAULT_POLL_INTERVAL, |Span(interval)| interval),
            active: None,
            delay: Delay::default(),
            once: policy.is_peek(),
        };

        let start = saved.or_else(|| self.start_state());
        let poller = IamPoller(reading.clone());

        let source = Deferred::found_as_poll(
            start,
            move || reading.clone().baseline(),
            move |_start: &IamState| poller,
            pacing,
        );

        Ok(source::erase(TYPE, source))
    }

    /// Where the source whose state is `stored` is up to, for people, if it's a `gcp_iam`
    /// source's.
    pub fn describe(stored: &Value) -> Option<String> {
        let state: Option<IamState> = source::untag_state(TYPE, Some(stored)).ok()?;

        state.map(|state| state.describe())
    }
}

/// The `gcp_iam` source type, whose sources read through the run's IAM client.
pub struct GcpIamType(pub Arc<dyn IamApi>);

impl TypedSourceType for GcpIamType {
    type Settings = GcpIamConfig;

    type State = IamState;

    const KIND: &'static str = TYPE;

    const USES_NETWORK: bool = true;

    fn build(
        &self,
        configs: Configs<GcpIamConfig>,
        stored: Stored,
        policy: registry::Policy,
        _services: &Services,
    ) -> Result<Built, ConfigError> {
        Built::of(&configs.sources, &stored, |config, state| {
            config.watch(Arc::clone(&self.0), state, policy)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::VecDeque;
    use std::sync::Mutex;

    use futures::future::BoxFuture;

    use crate::gcp_iam::api::PolicyBinding;
    use crate::gcp_iam::api::PolicyCondition;
    use crate::network::Reach;
    use crate::source::ErasedStep;
    use crate::source::Fault;
    use crate::source::Step;

    const ANSWERED: &str = "2026-08-01T16:00:00.000Z";

    const UNTIL_JUNE: &str = "request.time < timestamp('2027-06-01T00:00:00Z')";

    /// An API that answers each call with the next of its answers, and then never again.
    struct FakeIam {
        answers: Mutex<VecDeque<Result<Policy, IamError>>>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeIam {
        fn new(answers: Vec<Result<Policy, IamError>>) -> Arc<Self> {
            Arc::new(Self {
                answers: Mutex::new(answers.into()),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl IamApi for FakeIam {
        fn fetch_policy(&self, resource: String) -> BoxFuture<'_, Result<Policy, IamError>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push(resource);
                let answer = self.answers.lock().unwrap().pop_front();

                match answer {
                    Some(answer) => answer,
                    None => futures::future::pending().await,
                }
            })
        }
    }

    /// A binding as a test writes it: a role, its members, and its condition's title and
    /// expression, if any.
    type Written<'text> = (
        &'text str,
        &'text [&'text str],
        Option<(&'text str, &'text str)>,
    );

    /// A policy at `etag`, with `bindings`.
    fn policy(etag: &str, bindings: &[Written<'_>]) -> Result<Policy, IamError> {
        let bindings = bindings
            .iter()
            .map(|(role, members, condition)| PolicyBinding {
                role: (*role).to_owned(),
                members: members.iter().map(|member| (*member).to_owned()).collect(),
                condition: condition.map(|(title, expression)| PolicyCondition {
                    title: title.to_owned(),
                    expression: expression.to_owned(),
                }),
            })
            .collect();

        Ok(Policy {
            etag: etag.to_owned(),
            bindings,
            answered_at: Time::parse(ANSWERED).unwrap(),
        })
    }

    fn config(settings: Value) -> GcpIamConfig {
        let mut config = serde_json::json!({"resource": "projects/my-project"});

        if let (Value::Object(config), Value::Object(settings)) = (&mut config, settings) {
            config.extend(settings);
        }

        serde_json::from_value(config).unwrap()
    }

    fn update(step: ErasedStep) -> Update<Value, Value> {
        match step {
            Step::Update(update) => update,
            other => panic!("not an update: {other:?}"),
        }
    }

    fn ids(update: &Update<Value, Value>) -> Vec<String> {
        update
            .events
            .iter()
            .map(|event| event["id"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    fn binding(role: &str, member: &str, condition: Option<(&str, &str)>) -> Binding {
        Binding {
            role: role.to_owned(),
            member: member.to_owned(),
            condition: condition.map(|(title, expression)| Condition {
                title: title.to_owned(),
                expression: expression.to_owned(),
            }),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn watch_baselines_silently_then_reports_what_went_and_came() {
        let client = FakeIam::new(vec![
            policy(
                "BwYUo2lXcBc=",
                &[(
                    "roles/viewer",
                    &["user:bob@example.com", "user:alice@example.com"],
                    None,
                )],
            ),
            policy(
                "BwYUo2lXcBd=",
                &[
                    ("roles/viewer", &["user:alice@example.com"], None),
                    ("roles/editor", &["user:carol@example.com"], None),
                ],
            ),
        ]);
        let mut source = config(serde_json::json!({}))
            .watch(
                client.clone(),
                None,
                registry::Policy::Run {
                    has_state_file: true,
                },
            )
            .unwrap();

        let baseline = update(source.next().await.unwrap());
        let changed = update(source.next().await.unwrap());

        let viewers: Vec<&Value> = baseline.state["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|binding| &binding["member"])
            .collect();
        let removed = binding("roles/viewer", "user:bob@example.com", None).digest();
        let added = binding("roles/editor", "user:carol@example.com", None).digest();
        assert_eq!(baseline.events, Vec::<Value>::new());
        assert_eq!(viewers, ["user:alice@example.com", "user:bob@example.com"]);
        assert_eq!(
            ids(&changed),
            [format!("removed:1:{removed}"), format!("added:1:{added}")]
        );
        assert_eq!(
            changed.events[1],
            serde_json::json!({
                "type": "gcp_iam.binding_added",
                "id": format!("added:1:{added}"),
                "time": ANSWERED,
                "resource": "projects/my-project",
                "role": "roles/editor",
                "member": "user:carol@example.com",
                "condition": null,
                "etag": "BwYUo2lXcBd=",
            })
        );
        assert_eq!(changed.state["changes"], 1);
        assert_eq!(
            client.calls(),
            ["projects/my-project", "projects/my-project"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn watch_takes_a_new_expression_as_a_change_but_not_a_retitle() {
        let state = serde_json::json!({
            "type": TYPE,
            "bindings": [{"role": "roles/storage.admin", "member": "user:alice@example.com", "condition": {"title": "until June", "expression": UNTIL_JUNE}}],
            "changes": 4,
        });
        let until_july = "request.time < timestamp('2027-07-01T00:00:00Z')";
        let client = FakeIam::new(vec![
            policy(
                "BwYUo2lXcBc=",
                &[(
                    "roles/storage.admin",
                    &["user:alice@example.com"],
                    Some(("through spring", UNTIL_JUNE)),
                )],
            ),
            policy(
                "BwYUo2lXcBd=",
                &[(
                    "roles/storage.admin",
                    &["user:alice@example.com"],
                    Some(("through spring", until_july)),
                )],
            ),
        ]);
        let mut source = config(serde_json::json!({}))
            .watch(
                client,
                Some(&state),
                registry::Policy::Run {
                    has_state_file: true,
                },
            )
            .unwrap();

        source.next().await.unwrap();
        let changed = update(source.next().await.unwrap());

        let kinds: Vec<&Value> = changed.events.iter().map(|event| &event["type"]).collect();
        assert_eq!(kinds, ["gcp_iam.binding_removed", "gcp_iam.binding_added"]);
        assert_eq!(changed.events[0]["condition"]["title"], "until June");
        assert!(ids(&changed)[0].starts_with("removed:5:"));
        assert_eq!(
            changed.state["bindings"][0]["condition"]["title"],
            "through spring"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn watch_watches_only_its_member_and_starts_after_what_it_is_given() {
        let client = FakeIam::new(vec![policy(
            "BwYUo2lXcBc=",
            &[
                (
                    "roles/viewer",
                    &["user:alice@example.com", "user:bob@example.com"],
                    None,
                ),
                ("roles/editor", &["user:alice@example.com"], None),
            ],
        )]);
        let settings = serde_json::json!({
            "member": "user:alice@example.com",
            "start_after": [
                {"role": "roles/viewer", "member": "user:alice@example.com", "condition": null},
                {"role": "roles/owner", "member": "user:bob@example.com", "condition": null},
            ],
        });
        let mut source = config(settings)
            .watch(
                client,
                None,
                registry::Policy::Run {
                    has_state_file: true,
                },
            )
            .unwrap();

        let start = update(source.next().await.unwrap());
        let changed = update(source.next().await.unwrap());

        assert_eq!(start.state["bindings"].as_array().unwrap().len(), 1);
        assert_eq!(changed.events.len(), 1);
        assert_eq!(changed.events[0]["role"], "roles/editor");
    }

    #[tokio::test(start_paused = true)]
    async fn watch_once_baselines_or_polls_one_call_in_all() {
        let fresh_client = FakeIam::new(vec![policy("BwYUo2lXcBc=", &[])]);
        let given_client = FakeIam::new(vec![policy(
            "BwYUo2lXcBc=",
            &[("roles/viewer", &["allUsers"], None)],
        )]);
        let given = serde_json::json!({"type": TYPE, "bindings": [], "changes": 0});
        let mut fresh = config(serde_json::json!({}))
            .watch(fresh_client.clone(), None, registry::Policy::Peek)
            .unwrap();
        let mut looked = config(serde_json::json!({}))
            .watch(given_client.clone(), Some(&given), registry::Policy::Peek)
            .unwrap();

        fresh.next().await.unwrap();
        let fresh_ended = fresh.next().await.unwrap();
        looked.next().await.unwrap();
        let looked_found = update(looked.next().await.unwrap());
        let looked_ended = looked.next().await.unwrap();

        assert_eq!(fresh_ended, Step::Done);
        assert_eq!(fresh_client.calls().len(), 1);
        assert_eq!(looked_found.events.len(), 1);
        assert_eq!(looked_ended, Step::Done);
        assert_eq!(given_client.calls().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn watch_fails_for_a_lasting_error_saving_nothing() {
        let denied = IamError::Status {
            status: 403,
            message: "projects/my-project: HTTP 403: permission denied".to_owned(),
        };
        let client = FakeIam::new(vec![Err(denied.clone())]);
        let mut source = config(serde_json::json!({}))
            .watch(
                client,
                None,
                registry::Policy::Run {
                    has_state_file: true,
                },
            )
            .unwrap();

        let failed = source.next().await;

        let Err(SourceError::Refused(error)) = failed else {
            panic!("not failed: {failed:?}");
        };
        assert_eq!(error.downcast_ref::<IamError>(), Some(&denied));
    }

    #[tokio::test(start_paused = true)]
    async fn watch_goes_down_and_on_polling_while_the_api_is_unavailable() {
        let unavailable = IamError::Unavailable {
            message: "projects/my-project: HTTP 503, after 5 retries".to_owned(),
            reach: Reach::Reached,
        };
        let viewers = policy(
            "BwYUo2lXcBc=",
            &[("roles/viewer", &["user:alice@example.com"], None)],
        );
        let client = FakeIam::new(vec![
            Err(unavailable.clone()),
            viewers,
            Err(unavailable.clone()),
        ]);
        let mut source = config(serde_json::json!({}))
            .watch(
                client,
                None,
                registry::Policy::Run {
                    has_state_file: true,
                },
            )
            .unwrap();

        let unstarted = source.next().await.unwrap();
        let start = update(source.next().await.unwrap());
        source.saved();
        let down = source.next().await.unwrap();

        let fault = Fault::new(unavailable.to_string(), Reach::Reached);
        assert_eq!(unstarted, Step::Down(fault.clone()));
        assert_eq!(start.state["bindings"][0]["role"], "roles/viewer");
        assert_eq!(down, Step::Down(fault));
    }

    #[test]
    fn digest_matches_python() {
        let plain = binding("roles/viewer", "user:alice@example.com", None);
        let conditional = binding(
            "roles/storage.admin",
            "user:zoë@example.com",
            Some((
                "until June",
                r#"request.time < timestamp("2027-06-01T00:00:00Z")"#,
            )),
        );

        assert_eq!(plain.digest(), "d40b5b190abffb54");
        assert_eq!(conditional.digest(), "c67954e15507e6b0");
    }

    #[test]
    fn select_bindings_keeps_one_per_triple_with_the_first_title() {
        let bindings = [
            binding(
                "roles/viewer",
                "user:bob@example.com",
                Some(("zeta", UNTIL_JUNE)),
            ),
            binding(
                "roles/viewer",
                "user:bob@example.com",
                Some(("alpha", UNTIL_JUNE)),
            ),
            binding("roles/viewer", "user:bob@example.com", None),
            binding("roles/editor", "user:bob@example.com", None),
        ];

        let selected = select_bindings(&bindings, None);

        let expected = [
            binding("roles/editor", "user:bob@example.com", None),
            binding("roles/viewer", "user:bob@example.com", None),
            binding(
                "roles/viewer",
                "user:bob@example.com",
                Some(("alpha", UNTIL_JUNE)),
            ),
        ];
        assert_eq!(selected, expected);
    }

    #[test]
    fn state_writes_null_conditions_and_describes_itself() {
        let state = IamState {
            bindings: vec![binding("roles/viewer", "allUsers", None)],
            changes: 2,
        };

        let written = serde_json::to_value(&state).unwrap();

        let expected = serde_json::json!({
            "bindings": [{"role": "roles/viewer", "member": "allUsers", "condition": null}],
            "changes": 2,
        });
        assert_eq!(written, expected);
        assert_eq!(state.describe(), "knowing 1 binding");
    }

    #[test]
    fn config_keys_by_resource_and_member_and_refuses_junk() {
        let bucket = config(
            serde_json::json!({"resource": "buckets/my-bucket", "member": "user:alice@example.com"}),
        );
        let junk = |settings: Value| serde_json::from_value::<GcpIamConfig>(settings).is_err();
        let defaults = GcpIamDefaults {
            poll_interval: Some(Span(Duration::from_secs(300))),
            quiet_after: None,
        };

        assert_eq!(
            bucket.key(),
            "gcp_iam:buckets/my-bucket#user:alice@example.com"
        );
        assert_eq!(
            config(serde_json::json!({})).key(),
            "gcp_iam:projects/my-project"
        );
        assert!(junk(serde_json::json!({"resource": "folders/1234"})));
        assert!(junk(
            serde_json::json!({"resource": "projects/my-project", "member": "user: alice"})
        ));
        assert!(junk(serde_json::json!({
            "resource": "projects/my-project",
            "start_after": [{"role": "roles/viewer", "member": "allUsers", "titel": "a"}],
        })));
        assert!(junk(serde_json::json!({
            "resource": "projects/my-project",
            "start_after": [{
                "role": "roles/viewer",
                "member": "allUsers",
                "condition": {"title": "a", "expression": "true", "titel": "b"},
            }],
        })));
        assert_eq!(
            config(serde_json::json!({}))
                .resolve(&defaults)
                .poll_interval,
            defaults.poll_interval
        );
    }
}
