//! The events a Slack source reports: a message posted, a reported message edited, and, from
//! a top level that discovers threads, a reply in a thread no source watches, or from one
//! that follows them, that it has dropped some.

use std::collections::BTreeSet;

use serde::Serialize;

use crate::slack::ts::Ts;
use crate::time::Time;

/// One message as it was read, as an event about it carries it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MessageFields {
    /// The conversation's ID, such as `C0123456789`.
    pub conversation: String,

    /// The message's `ts`, its ID within the conversation.
    pub ts: Ts,

    /// The thread's first message's `ts`, on a reply or on a first message with replies.
    pub thread_ts: Option<Ts>,

    /// The author's user ID. An app's bot user has one too.
    pub user: Option<String>,

    /// The app integration that posted it, if an app did.
    pub bot_id: Option<String>,

    /// The display name an app set when posting with `chat:write.customize`.
    pub username: Option<String>,

    /// Slack's message subtype, such as `thread_broadcast`, or `None` on an ordinary message.
    pub subtype: Option<String>,

    pub text: String,

    /// What the message has besides its text, such as a `table` or a `file`, each once.
    pub also_has: BTreeSet<String>,
}

/// A followed thread that was dropped.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DroppedThread {
    /// Its first message's `ts`.
    pub thread_ts: Ts,

    /// A position to pass as a new thread source's `start_after`: the newest message that its
    /// source had read.
    pub since: Ts,
}

/// An event a Slack source reports.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum SlackEvent {
    /// A message was posted to the conversation's top level, or to the thread. Its `id` is
    /// its `ts`, and its `time` is the `ts`'s.
    #[serde(rename = "slack.message_posted")]
    MessagePosted {
        id: String,
        time: Time,

        #[serde(flatten)]
        message: MessageFields,
    },

    /// A message the source reported was edited within its `edit_window`, carrying its text
    /// as of the edit. Its `id` is `<ts>@<edited_ts>`, and its `time` is the edit's.
    #[serde(rename = "slack.message_edited")]
    MessageEdited {
        id: String,
        time: Time,

        #[serde(flatten)]
        message: MessageFields,

        /// The edit's own `ts`, which Slack gives as `edited.ts`.
        edited_ts: Ts,
    },

    /// A thread no source watches has a reply the source hasn't announced. Its `id` is
    /// `<thread_ts>/<latest_reply>`, and its `time` is `latest_reply`'s. It carries the
    /// thread's first message, so the caller can judge the thread without a call of its own.
    #[serde(rename = "slack.thread_active")]
    ThreadActive {
        id: String,
        time: Time,
        conversation: String,
        thread_ts: Ts,

        /// A position to pass as a new thread source's `start_after`: every reply after it is
        /// one the caller hasn't been told about.
        since: Ts,

        /// The newest reply's `ts`, as the source saw it.
        latest_reply: Ts,

        /// The first message's author's user ID.
        user: Option<String>,

        /// The app integration that posted the first message, if an app did.
        bot_id: Option<String>,

        /// The display name an app set when posting the first message.
        username: Option<String>,

        /// The first message's text.
        text: String,

        /// What the first message has besides its text.
        also_has: BTreeSet<String>,
    },

    /// A top level that follows threads has dropped some to keep to its limit. Its `id` is the
    /// first one's `<thread_ts>/<since>`, and its `time` is when it dropped them.
    #[serde(rename = "slack.threads_dropped")]
    ThreadsDropped {
        id: String,
        time: Time,
        conversation: String,

        /// The limit: how many threads off the conversation's newest page it follows at once.
        limit: u32,

        /// The threads, the one quiet for longest first.
        threads: Vec<DroppedThread>,
    },
}

impl SlackEvent {
    /// The message a posted or edited event is about, as exclude rules match it; `None` for
    /// one about threads.
    pub fn message(&self) -> Option<&MessageFields> {
        match self {
            Self::MessagePosted { message, .. } | Self::MessageEdited { message, .. } => {
                Some(message)
            }
            Self::ThreadActive { .. } | Self::ThreadsDropped { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialize_writes_the_documented_fields() {
        let ts = Ts::parse("1785600000.000200").unwrap();
        let edited_ts = Ts::parse("1785600060.000000").unwrap();

        let event = SlackEvent::MessageEdited {
            id: format!("{ts}@{edited_ts}"),
            time: edited_ts.time(),
            message: MessageFields {
                conversation: "C0123456789".to_owned(),
                ts,
                thread_ts: None,
                user: Some("U0456ABC".to_owned()),
                bot_id: None,
                username: None,
                subtype: None,
                text: "edited hello".to_owned(),
                also_has: BTreeSet::from(["file".to_owned()]),
            },
            edited_ts,
        };

        let expected = serde_json::json!({
            "type": "slack.message_edited",
            "id": "1785600000.000200@1785600060.000000",
            "time": "2026-08-01T16:01:00.000Z",
            "conversation": "C0123456789",
            "ts": "1785600000.000200",
            "thread_ts": null,
            "user": "U0456ABC",
            "bot_id": null,
            "username": null,
            "subtype": null,
            "text": "edited hello",
            "also_has": ["file"],
            "edited_ts": "1785600060.000000",
        });
        assert_eq!(serde_json::to_value(&event).unwrap(), expected);
    }
}
