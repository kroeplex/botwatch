//! The spec's IAM policy: a bucket's, read through a fake of the IAM API, whose bindings are
//! granted, revoked, retitled and changed over time, for the member watched and another.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::Value;

use crate::duration::Span;
use crate::gcp_iam::api::IamApi;
use crate::gcp_iam::api::IamError;
use crate::gcp_iam::api::Policy;
use crate::gcp_iam::api::PolicyBinding;
use crate::gcp_iam::api::PolicyCondition;
use crate::spec::activity;
use crate::spec::activity::STEPS;
use crate::spec::output;
use crate::time::Time;

/// The bucket whose policy the source reads.
const BUCKET: &str = "buckets/my-bucket";

/// The member the source watches.
const MEMBER: &str = "user:alice@example.com";

/// A member granted the same roles, whom the source ignores.
const OTHER: &str = "user:bob@example.com";

/// A role held from the start and revoked at the first step, so that a removal is reported
/// however polls fall.
const REVOKED: &str = "roles/custom.revoked";

/// A role granted under a condition that's retitled, and then has its expression changed.
const CONDITIONAL: &str = "roles/custom.conditional";

/// How often the source polls.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// A binding's role, member and condition expression, if any.
pub type Triple = (String, String, Option<String>);

fn role(number: u64) -> String {
    format!("roles/custom.role{number}")
}

/// The roles the bucket grants both members from the start.
fn starting_roles() -> [String; 2] {
    [role(0), REVOKED.to_owned()]
}

fn condition(title: &str, until: &str) -> PolicyCondition {
    PolicyCondition {
        title: title.to_owned(),
        expression: format!("request.time < timestamp('{until}T00:00:00Z')"),
    }
}

/// A bucket's policy: its bindings, and how many times it has been written, which its `etag`
/// encodes.
#[derive(Default)]
struct Bucket {
    bindings: Vec<PolicyBinding>,
    writes: u64,
}

impl Bucket {
    /// The index of the binding of `role` under `condition`, if any.
    fn find(&self, role: &str, condition: Option<&PolicyCondition>) -> Option<usize> {
        self.bindings
            .iter()
            .position(|binding| binding.role == role && binding.condition.as_ref() == condition)
    }

    fn grant(&mut self, role: &str, member: &str, condition: Option<PolicyCondition>) {
        let found = self.find(role, condition.as_ref());

        let index = found.unwrap_or_else(|| {
            self.bindings.push(PolicyBinding {
                role: role.to_owned(),
                members: Vec::new(),
                condition,
            });

            self.bindings.len() - 1
        });

        self.bindings[index].members.push(member.to_owned());
        self.writes += 1;
    }

    fn revoke(&mut self, role: &str, member: &str, condition: Option<&PolicyCondition>) {
        let index = self
            .find(role, condition)
            .expect("only a role that's granted is revoked");

        self.bindings[index].members.retain(|held| held != member);

        if self.bindings[index].members.is_empty() {
            self.bindings.remove(index);
        }

        self.writes += 1;
    }

    /// Gives `role`'s conditional binding a new title.
    fn retitle(&mut self, role: &str, title: &str) {
        let binding = self
            .bindings
            .iter_mut()
            .find(|binding| binding.role == role && binding.condition.is_some())
            .expect("only a conditional binding is retitled");

        if let Some(condition) = &mut binding.condition {
            condition.title = title.to_owned();
        }

        self.writes += 1;
    }

    /// Makes step `number`'s changes: grants both members a role, revoking it from the
    /// watched member three steps later, and changes the roles held from the start and the
    /// conditional one.
    fn change(&mut self, number: u64) {
        if number == 1 {
            self.revoke(REVOKED, MEMBER, None);
        }

        for member in [MEMBER, OTHER] {
            self.grant(&role(number), member, None);
        }

        if number > 3 {
            self.revoke(&role(number - 3), MEMBER, None);
        }

        if number == 2 {
            self.revoke(&role(0), MEMBER, None);
        }

        if number == 10 {
            self.grant(&role(0), MEMBER, None);
        }

        if number == 3 {
            self.grant(
                CONDITIONAL,
                MEMBER,
                Some(condition("until-june", "2027-06-01")),
            );
        }

        if number == 6 {
            self.retitle(CONDITIONAL, "renamed");
        }

        if number == 9 {
            let renamed = condition("renamed", "2027-06-01");

            self.revoke(CONDITIONAL, MEMBER, Some(&renamed));
            self.grant(
                CONDITIONAL,
                MEMBER,
                Some(condition("until-july", "2027-07-01")),
            );
        }
    }
}

/// A bucket's IAM policy, served as the IAM API serves it.
pub struct FakeIam(Mutex<Bucket>);

impl FakeIam {
    /// A fake whose bucket grants its starting roles to both members.
    pub fn new() -> Arc<Self> {
        let mut bucket = Bucket::default();

        for role in starting_roles() {
            for member in [MEMBER, OTHER] {
                bucket.grant(&role, member, None);
            }
        }

        Arc::new(Self(Mutex::new(bucket)))
    }

    fn bucket(&self) -> MutexGuard<'_, Bucket> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The watched member's triples in the bucket's policy.
    pub fn triples(&self) -> BTreeSet<Triple> {
        self.bucket()
            .bindings
            .iter()
            .filter(|binding| binding.members.iter().any(|member| member == MEMBER))
            .map(|binding| {
                let expression = binding
                    .condition
                    .as_ref()
                    .map(|condition| condition.expression.clone());

                (binding.role.clone(), MEMBER.to_owned(), expression)
            })
            .collect()
    }
}

impl IamApi for FakeIam {
    fn fetch_policy(&self, resource: String) -> BoxFuture<'_, Result<Policy, IamError>> {
        let bucket = self.bucket();

        let answer = if resource == BUCKET {
            Ok(Policy {
                etag: format!("policy-{}", bucket.writes),
                bindings: bucket.bindings.clone(),
                answered_at: Time::now(),
            })
        } else {
            Err(IamError::Status {
                status: 404,
                message: format!("HTTP 404: no such bucket {resource}"),
            })
        };

        Box::pin(async move { answer })
    }
}

/// The bindings the bucket starts with, for `members`, as a state or a `start_after` lists
/// them.
fn starting_bindings(members: &[&str]) -> Value {
    let bindings: Vec<Value> = starting_roles()
        .iter()
        .flat_map(|role| {
            members.iter().map(move |member| {
                serde_json::json!({"role": role, "member": member, "condition": null})
            })
        })
        .collect();

    Value::Array(bindings)
}

/// The source's key.
pub fn key() -> String {
    format!("gcp_iam:{BUCKET}#{MEMBER}")
}

/// The source, watching one member's bindings on the bucket, from `start_after` if it's
/// given: the bindings the bucket starts with, another member's among them, which it ignores.
pub fn source(is_started_after: bool) -> Value {
    let mut source = serde_json::json!({
        "type": "gcp_iam",
        "resource": BUCKET,
        "member": MEMBER,
        "poll_interval": Span(POLL_INTERVAL).to_string(),
    });

    if is_started_after {
        source["start_after"] = starting_bindings(&[MEMBER, OTHER]);
    }

    source
}

/// The state of a source that knows the watched member's starting bindings.
pub fn saved_state() -> Value {
    serde_json::json!({"type": "gcp_iam", "bindings": starting_bindings(&[MEMBER]), "changes": 0})
}

/// `binding`'s triple, from a state's binding or an event.
fn triple(binding: &Value) -> Triple {
    let expression = binding["condition"]["expression"]
        .as_str()
        .map(str::to_owned);

    (
        output::field(binding, "role").to_owned(),
        output::field(binding, "member").to_owned(),
        expression,
    )
}

/// The triples a stored state knows of.
pub fn stored_triples(stored: &Value) -> BTreeSet<Triple> {
    stored["bindings"]
        .as_array()
        .map(|bindings| bindings.iter().map(triple).collect())
        .unwrap_or_default()
}

/// Makes a step of [`Bucket::change`]'s changes every step.
pub async fn grant_over_time(iam: Arc<FakeIam>) {
    for number in 1..=STEPS {
        activity::step().await;
        iam.bucket().change(number);
    }
}

/// Applies `event` to `present`, the triples it says are in place, checking that it adds one
/// that isn't, or removes one that is.
fn apply(present: &mut BTreeSet<Triple>, event: &Value) {
    let triple = triple(event);
    let is_added = output::field(event, "type") == "gcp_iam.binding_added";

    assert_ne!(present.contains(&triple), is_added, "{event}");

    if !present.remove(&triple) {
        present.insert(triple);
    }
}

/// The events of a source watching the member on the bucket, replays included, while
/// [`grant_over_time`] ran: each change still in place at a poll, once, so that each triple's
/// events alternate between added and removed, from the starting roles to `last`, and only the
/// member's, with at least one removal.
pub fn check_iam_events(events: &[&Value], last: &BTreeSet<Triple>) {
    let mut present: BTreeSet<Triple> = starting_roles()
        .into_iter()
        .map(|role| (role, MEMBER.to_owned(), None))
        .collect();

    let mut seen = BTreeSet::new();
    let mut reported = BTreeSet::new();

    for event in events {
        if seen.insert(output::field(event, "id")) {
            apply(&mut present, event);
            reported.insert(output::field(event, "type"));
        }
    }

    let members: BTreeSet<&str> = events
        .iter()
        .map(|event| output::field(event, "member"))
        .collect();

    assert_eq!(&present, last);
    assert_eq!(members, BTreeSet::from([MEMBER]));
    assert_eq!(
        reported,
        BTreeSet::from(["gcp_iam.binding_added", "gcp_iam.binding_removed"])
    );
}
