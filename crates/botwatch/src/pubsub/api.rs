//! The parts of the Pub/Sub REST API that botwatch uses, as a trait its client implements:
//! reading and creating a subscription, pulling, acknowledging and setting acknowledgement
//! deadlines; and the JSON those calls send and receive.

use std::collections::BTreeMap;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::Value;

use crate::network::Reach;
use crate::time::Time;

/// The OAuth scope the client's credentials need.
pub const SCOPE: &str = "https://www.googleapis.com/auth/pubsub";

/// The REST API's base URL, unless a test setting names a fake's.
pub const DEFAULT_BASE_URL: &str = "https://pubsub.googleapis.com/v1/";

/// Why a call to Pub/Sub failed, or what was wrong with the subscription it found.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PubSubError {
    /// Pub/Sub answered with an error status.
    #[error("{message}")]
    Status { status: u16, message: String },

    /// A call outlasted its timeout, such as a pull that hung.
    #[error("{0}")]
    Timeout(String),

    /// No connection could be made, to Pub/Sub or for the credentials.
    #[error("{0}")]
    Unconnected(String),

    /// The network failed otherwise, or the credentials couldn't be refreshed.
    #[error("{0}")]
    Failed(String),

    /// Pub/Sub answered with nonsense.
    #[error("{0}")]
    Invalid(String),

    /// No credentials were found.
    #[error("{0}")]
    MissingCredentials(String),

    /// The request can't be sent, and trying again won't change that, as with a malformed
    /// URL.
    #[error("{0}")]
    Unsendable(String),

    /// The subscription doesn't exist, and no topic is given to create it on.
    #[error("{0}")]
    MissingSubscription(String),

    /// The subscription is attached to another topic than the one given.
    #[error("{0}")]
    WrongTopic(String),

    /// The subscription has a dead-letter policy, under which a message handed back counts
    /// as a delivery attempt, so a one-pass look doesn't pull it.
    #[error("{0}")]
    DeadLetterPolicy(String),
}

impl PubSubError {
    /// The HTTP status of an error response, if it was one.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Status { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// How far the call got on the network. Credentials that aren't there say nothing of it.
    pub fn reach(&self) -> Reach {
        match self {
            Self::Unconnected(_) => Reach::Unconnected,
            Self::MissingCredentials(_) | Self::Unsendable(_) => Reach::Unknown,
            Self::Status { .. }
            | Self::Timeout(_)
            | Self::Failed(_)
            | Self::Invalid(_)
            | Self::MissingSubscription(_)
            | Self::WrongTopic(_)
            | Self::DeadLetterPolicy(_) => Reach::Reached,
        }
    }
}

/// A subscription, reduced to what botwatch reads.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Subscription {
    pub name: String,
    pub topic: String,

    /// Whether it sends messages delivered too often elsewhere, under which every delivery,
    /// a message handed back included, counts as an attempt.
    pub has_dead_letter_policy: bool,

    /// Pub/Sub's clock as it answered, from the response's `Date` header, if it had one.
    pub date: Option<Time>,
}

/// A subscription to create, without a filter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NewSubscription {
    pub topic: String,
    pub ack_deadline: Duration,
    pub retention: Duration,

    /// How long it lasts without use.
    pub expire_after: Duration,
}

/// A message as a pull returns it, under the ack ID of this delivery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReceivedMessage {
    pub ack_id: String,
    pub message_id: String,
    pub publish_time: Time,

    /// The payload, decoded from base64.
    pub data: Vec<u8>,

    pub attributes: BTreeMap<String, String>,
}

/// The Pub/Sub REST API, as botwatch calls it. A client doesn't retry: its callers decide for
/// themselves how long to keep trying. After Pub/Sub rejects the credentials, with a 401,
/// its next call refreshes them first.
pub trait PubSubApi: Send + Sync {
    /// The subscription `name`, or `None` if it doesn't exist.
    fn subscription(
        &self,
        name: String,
    ) -> BoxFuture<'_, Result<Option<Subscription>, PubSubError>>;

    /// Creates the subscription `name`.
    fn create_subscription(
        &self,
        name: String,
        settings: NewSubscription,
    ) -> BoxFuture<'_, Result<Subscription, PubSubError>>;

    /// Up to `max_messages` of the messages waiting on the subscription, which Pub/Sub may
    /// hold the request open for until one arrives, unless told to `return_immediately`;
    /// possibly none.
    fn pull(
        &self,
        name: String,
        max_messages: usize,
        return_immediately: bool,
    ) -> BoxFuture<'_, Result<Vec<ReceivedMessage>, PubSubError>>;

    /// Acknowledges the deliveries `ack_ids`.
    fn acknowledge(
        &self,
        name: String,
        ack_ids: Vec<String>,
    ) -> BoxFuture<'_, Result<(), PubSubError>>;

    /// Sets the deliveries' acknowledgement deadline to `deadline` from now; zero hands them
    /// back for Pub/Sub to deliver again at once.
    fn modify_ack_deadline(
        &self,
        name: String,
        ack_ids: Vec<String>,
        deadline: Duration,
    ) -> BoxFuture<'_, Result<(), PubSubError>>;
}

/// A duration as the API writes one, in whole seconds, such as `604800s`.
fn to_seconds(duration: Duration) -> String {
    format!("{}s", duration.as_secs())
}

/// The body of a call creating a subscription.
pub fn create_body(settings: &NewSubscription) -> Value {
    serde_json::json!({
        "topic": settings.topic,
        "ackDeadlineSeconds": settings.ack_deadline.as_secs(),
        "messageRetentionDuration": to_seconds(settings.retention),
        "expirationPolicy": {"ttl": to_seconds(settings.expire_after)},
    })
}

/// The body of a pull.
pub fn pull_body(max_messages: usize, return_immediately: bool) -> Value {
    let mut body = serde_json::json!({"maxMessages": max_messages});

    if let (true, Value::Object(fields)) = (return_immediately, &mut body) {
        fields.insert("returnImmediately".to_owned(), Value::Bool(true));
    }

    body
}

/// The body of an acknowledgement.
pub fn acknowledge_body(ack_ids: &[String]) -> Value {
    serde_json::json!({"ackIds": ack_ids})
}

/// The body of a call setting acknowledgement deadlines.
pub fn modify_body(ack_ids: &[String], deadline: Duration) -> Value {
    serde_json::json!({"ackIds": ack_ids, "ackDeadlineSeconds": deadline.as_secs()})
}

#[derive(Deserialize)]
struct SubscriptionBody {
    name: String,
    topic: String,

    #[serde(default, rename = "deadLetterPolicy")]
    dead_letter_policy: Option<Value>,
}

/// The subscription the body of `call`'s response describes, with its `Date` header's time.
pub fn parse_subscription(
    call: &str,
    body: &[u8],
    date: Option<Time>,
) -> Result<Subscription, PubSubError> {
    let parsed: SubscriptionBody = serde_json::from_slice(body)
        .map_err(|error| PubSubError::Invalid(format!("{call}: {error}")))?;

    Ok(Subscription {
        name: parsed.name,
        topic: parsed.topic,
        has_dead_letter_policy: parsed.dead_letter_policy.is_some(),
        date,
    })
}

#[derive(Deserialize)]
struct MessageBody {
    #[serde(rename = "messageId")]
    message_id: String,

    #[serde(rename = "publishTime")]
    publish_time: Time,

    #[serde(default)]
    data: String,

    #[serde(default)]
    attributes: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct ReceivedBody {
    #[serde(rename = "ackId")]
    ack_id: String,

    message: MessageBody,
}

#[derive(Deserialize)]
struct PullBody {
    #[serde(default, rename = "receivedMessages")]
    received_messages: Vec<ReceivedBody>,
}

/// One received message, its payload decoded from base64.
fn decode_received(received: ReceivedBody) -> Result<ReceivedMessage, String> {
    let data = STANDARD
        .decode(&received.message.data)
        .map_err(|error| format!("message {}: {error}", received.message.message_id))?;

    Ok(ReceivedMessage {
        ack_id: received.ack_id,
        message_id: received.message.message_id,
        publish_time: received.message.publish_time,
        data,
        attributes: received.message.attributes,
    })
}

/// The messages the body of `call`'s response, a pull's, holds.
pub fn parse_pull(call: &str, body: &[u8]) -> Result<Vec<ReceivedMessage>, PubSubError> {
    let invalid = |error: String| PubSubError::Invalid(format!("{call}: {error}"));

    let parsed: PullBody =
        serde_json::from_slice(body).map_err(|error| invalid(error.to_string()))?;

    parsed
        .received_messages
        .into_iter()
        .map(|received| decode_received(received).map_err(invalid))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_body_writes_durations_in_seconds() {
        let settings = NewSubscription {
            topic: "projects/app-project/topics/alerts".to_owned(),
            ack_deadline: Duration::from_secs(60),
            retention: Duration::from_secs(7 * 86_400),
            expire_after: Duration::from_secs(31 * 86_400),
        };

        let expected = serde_json::json!({
            "topic": "projects/app-project/topics/alerts",
            "ackDeadlineSeconds": 60,
            "messageRetentionDuration": "604800s",
            "expirationPolicy": {"ttl": "2678400s"},
        });
        assert_eq!(create_body(&settings), expected);
    }

    #[test]
    fn pull_body_asks_to_return_immediately_only_when_told() {
        assert_eq!(
            pull_body(100, false),
            serde_json::json!({"maxMessages": 100})
        );
        assert_eq!(
            pull_body(7, true),
            serde_json::json!({"maxMessages": 7, "returnImmediately": true})
        );
    }

    #[test]
    fn parse_subscription_notes_a_dead_letter_policy() {
        let body = br#"{
            "name": "projects/my-project/subscriptions/alerts",
            "topic": "projects/app-project/topics/alerts",
            "deadLetterPolicy": {"deadLetterTopic": "projects/app-project/topics/dead", "maxDeliveryAttempts": 5},
            "ackDeadlineSeconds": 10
        }"#;
        let date = Time::parse("2026-08-01T16:00:00Z").ok();

        let subscription =
            parse_subscription("GET projects/my-project/subscriptions/alerts", body, date).unwrap();

        let expected = Subscription {
            name: "projects/my-project/subscriptions/alerts".to_owned(),
            topic: "projects/app-project/topics/alerts".to_owned(),
            has_dead_letter_policy: true,
            date,
        };
        assert_eq!(subscription, expected);
    }

    #[test]
    fn parse_pull_decodes_each_message() {
        let body = br#"{"receivedMessages": [
            {
                "ackId": "RkhRSU5PSzgwQ0pJRU",
                "message": {
                    "data": "eyJpbmNpZGVudCI6ICJvcGVuIn0=",
                    "attributes": {"type": "alert"},
                    "messageId": "17284711290031",
                    "publishTime": "2026-08-01T16:00:00.123456789Z"
                },
                "deliveryAttempt": 1
            },
            {
                "ackId": "RkhRSU5PSzgwQ0pJRV",
                "message": {"messageId": "17284711290032", "publishTime": "2026-08-01T16:00:01Z"}
            }
        ]}"#;

        let messages = parse_pull("POST pull", body).unwrap();

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].data, br#"{"incident": "open"}"#);
        assert_eq!(messages[0].attributes["type"], "alert");
        assert_eq!(
            messages[0].publish_time.to_string(),
            "2026-08-01T16:00:00.123Z"
        );
        assert_eq!(messages[1].data, b"");
        assert!(messages[1].attributes.is_empty());
        assert_eq!(parse_pull("POST pull", b"{}").unwrap(), []);
    }

    #[test]
    fn parse_pull_refuses_nonsense() {
        assert!(parse_pull("POST pull", br#"{"receivedMessages": [{"ackId": 1}]}"#).is_err());
        assert!(parse_pull("POST pull", b"<html>").is_err());
    }
}
