//! An in-memory Slack conversation for tests, answering `conversations.history` and
//! `conversations.replies` as Slack does: history newest first, replies oldest first with the
//! first message atop every page, both in pages of `page_size`. It can be down for a while,
//! or for replies alone, and it can keep the calls for replies past a limit waiting, as a call
//! waits out Slack's rate limiting.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::Value;
use tokio::time::Instant;

use crate::http::HttpError;
use crate::network::Reach;
use crate::slack::api::Method;
use crate::slack::api::Params;
use crate::slack::api::SlackApi;
use crate::slack::api::SlackError;
use crate::slack::events::SlackEvent;
use crate::slack::ts::Ts;

/// The conversation the fake holds.
pub const CONVERSATION: &str = "C0123456789";

/// How long a call for replies takes to fail while those are down, as its retries run out.
const RETRYING_FOR: Duration = Duration::from_secs(31);

/// The span of time that the limit on calls for replies counts them over.
const LIMITED_OVER: Duration = Duration::from_secs(60);

/// The author of the fake's messages, unless a test names another.
pub const USER: &str = "U0456ABC";

/// A message the fake holds.
#[derive(Clone, Debug)]
struct Held {
    ts: Ts,
    thread_ts: Option<Ts>,
    user: String,
    text: String,
    edited: Option<Ts>,
}

/// A call the fake answered.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Call {
    pub method: Method,
    pub params: BTreeMap<String, String>,
}

impl Call {
    /// The value of the parameter `name`, if it was sent.
    pub fn param(&self, name: &str) -> Option<&str> {
        self.params.get(name).map(String::as_str)
    }
}

/// How the fake answers the calls for one thread's replies.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Answers {
    /// As it does any other.
    Usual,

    /// So long after it's asked.
    Late(Duration),

    /// As Slack being down for them does.
    Down,

    /// As Slack that can't be connected to for them does.
    Unreachable,

    /// With an error that's neither an outage nor says that the thread is gone.
    Refused,
}

#[derive(Debug, Default)]
struct Conversation {
    page_size: usize,

    /// Top-level messages, oldest first.
    history: Vec<Held>,

    /// Each thread's replies, oldest first, by its first message's `ts`.
    replies: BTreeMap<Ts, Vec<Held>>,

    calls: Vec<Call>,

    /// How many more calls fail as Slack being down does.
    failing: usize,

    /// How every call for replies is answered, if not as its thread's are.
    all_replies: Option<Answers>,

    /// How the calls for a thread's replies are answered, by its first message's `ts`, if not
    /// as usual.
    threads: BTreeMap<Ts, Answers>,

    /// How many calls for replies it answers a minute, if there's a limit.
    replies_limit: Option<usize>,

    /// When it answered those.
    replies_answered: Vec<Instant>,
}

/// `text` as a `ts`, for a test's literal.
pub fn ts(text: &str) -> Ts {
    Ts::parse(text).expect("a test's ts is well formed")
}

/// A `ts` `seconds` before now, so that it counts as recent or old by the local clock.
pub fn ago(seconds: u64) -> Ts {
    let now = u64::try_from(crate::time::Time::now().millis()).unwrap_or_default() * 1000;

    Ts::parse(&format!(
        "{:010}.{:06}",
        (now / 1_000_000).saturating_sub(seconds),
        now % 1_000_000,
    ))
    .expect("a ts from the clock is well formed")
}

/// Each event's `id`.
pub fn ids(events: &[SlackEvent]) -> Vec<String> {
    events
        .iter()
        .map(|event| match event {
            SlackEvent::MessagePosted { id, .. }
            | SlackEvent::MessageEdited { id, .. }
            | SlackEvent::ThreadActive { id, .. }
            | SlackEvent::ThreadsDropped { id, .. } => id.clone(),
        })
        .collect()
}

/// A message as Slack writes it.
fn to_json(message: &Held, latest_reply: Option<Ts>) -> Value {
    let mut json = serde_json::json!({
        "ts": message.ts,
        "user": message.user,
        "text": message.text,
    });

    if let Some(thread_ts) = message.thread_ts.or(latest_reply.map(|_| message.ts)) {
        json["thread_ts"] = Value::String(thread_ts.to_string());
    }

    if let Some(latest_reply) = latest_reply {
        json["latest_reply"] = Value::String(latest_reply.to_string());
    }

    if let Some(edited) = message.edited {
        json["edited"] = serde_json::json!({"user": message.user, "ts": edited});
    }

    json
}

/// The thread whose replies a call of `method` with `params` asks for, if it does.
fn find_thread(method: Method, params: &Params) -> Option<Ts> {
    params
        .iter()
        .find(|(name, _value)| *name == "ts" && method == Method::Replies)
        .and_then(|(_name, value)| Ts::parse(value).ok())
}

impl Conversation {
    /// The newest reply in the thread `thread_ts`, if it has any.
    fn latest_reply(&self, thread_ts: Ts) -> Option<Ts> {
        self.replies
            .get(&thread_ts)
            .and_then(|replies| replies.last())
            .map(|reply| reply.ts)
    }

    /// The messages a call matches, in the order Slack pages them, as JSON.
    fn matching(&self, method: Method, params: &BTreeMap<String, String>) -> Vec<Value> {
        let bound = |name: &str, default: Ts| {
            params
                .get(name)
                .map_or(default, |text| Ts::parse(text).unwrap_or(default))
        };

        let oldest = bound("oldest", Ts::EPOCH);
        let latest = bound("latest", ts("9999999999.999999"));
        let is_inclusive = params.get("inclusive").map(String::as_str) == Some("true");

        let is_between = |message: &&Held| {
            if is_inclusive {
                oldest <= message.ts && message.ts <= latest
            } else {
                oldest < message.ts && message.ts < latest
            }
        };

        match method {
            Method::History => self
                .history
                .iter()
                .rev()
                .filter(is_between)
                .map(|message| to_json(message, self.latest_reply(message.ts)))
                .collect(),
            Method::Replies => {
                let thread_ts = params.get("ts").and_then(|text| Ts::parse(text).ok());

                thread_ts
                    .and_then(|thread_ts| self.replies.get(&thread_ts))
                    .map(|replies| {
                        replies
                            .iter()
                            .filter(is_between)
                            .map(|reply| to_json(reply, None))
                            .collect()
                    })
                    .unwrap_or_default()
            }
        }
    }

    /// The first message of the thread `thread_ts`, as Slack puts it atop a replies page.
    fn first_message(&self, thread_ts: Ts) -> Option<Value> {
        self.history
            .iter()
            .find(|message| message.ts == thread_ts)
            .map(|message| to_json(message, self.latest_reply(thread_ts)))
    }

    /// One page of the messages a call matches, after any first message.
    fn page(
        &self,
        method: Method,
        params: &BTreeMap<String, String>,
        first: Option<Value>,
    ) -> Value {
        let matching = self.matching(method, params);

        let offset: usize = params
            .get("cursor")
            .and_then(|cursor| cursor.parse().ok())
            .unwrap_or_default();
        let limit: usize = params
            .get("limit")
            .and_then(|limit| limit.parse().ok())
            .unwrap_or(self.page_size);

        let end = (offset + self.page_size.min(limit)).min(matching.len());
        let has_more = end < matching.len();
        let next_cursor = if has_more {
            end.to_string()
        } else {
            String::new()
        };

        let messages: Vec<Value> = first
            .into_iter()
            .chain(
                matching
                    .into_iter()
                    .skip(offset)
                    .take(end.saturating_sub(offset)),
            )
            .collect();

        serde_json::json!({
            "ok": true,
            "messages": messages,
            "has_more": has_more,
            "response_metadata": {"next_cursor": next_cursor},
        })
    }

    /// How a call for the replies of `thread_ts` is answered, or one for the history without
    /// it.
    fn answers(&self, thread_ts: Option<Ts>) -> Answers {
        thread_ts
            .and_then(|thread_ts| {
                self.all_replies
                    .or_else(|| self.threads.get(&thread_ts).copied())
            })
            .unwrap_or(Answers::Usual)
    }

    /// How long a call of `method` made now waits before it's answered, or before it tries
    /// again to be: until there's room for it within the limit, taking its place if there is.
    fn wait_for_room(&mut self, method: Method) -> Duration {
        let now = Instant::now();
        let limit = self
            .replies_limit
            .filter(|_limit| method == Method::Replies);

        self.replies_answered
            .retain(|answered| now.duration_since(*answered) < LIMITED_OVER);

        match (limit, self.replies_answered.first()) {
            (Some(limit), Some(oldest)) if self.replies_answered.len() >= limit => {
                *oldest + LIMITED_OVER - now
            }
            (Some(_), _) => {
                self.replies_answered.push(now);

                Duration::ZERO
            }
            (None, _) => Duration::ZERO,
        }
    }

    /// The answer to a call, which it records: an outage, while it's failing.
    fn answer(&mut self, method: Method, params: Params) -> Result<Value, SlackError> {
        let thread_ts = find_thread(method, &params);

        let params: BTreeMap<String, String> = params
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect();

        self.calls.push(Call {
            method,
            params: params.clone(),
        });

        let first = thread_ts.and_then(|thread_ts| self.first_message(thread_ts));
        let answers = self.answers(thread_ts);

        let is_unreachable = answers == Answers::Unreachable;

        if self.failing > 0 || is_unreachable || answers == Answers::Down {
            self.failing = self.failing.saturating_sub(1);

            let (reason, reach) = if is_unreachable {
                ("connection refused", Reach::Unconnected)
            } else {
                ("HTTP 503", Reach::Reached)
            };

            Err(SlackError::Http {
                method: method.as_str(),
                error: HttpError::OutOfRetries {
                    reason: reason.to_owned(),
                    reach,
                },
            })
        } else if params.get("channel").map(String::as_str) != Some(CONVERSATION) {
            Ok(serde_json::json!({"ok": false, "error": "channel_not_found"}))
        } else if method == Method::Replies && first.is_none() {
            Ok(serde_json::json!({"ok": false, "error": "thread_not_found"}))
        } else if answers == Answers::Refused {
            Ok(serde_json::json!({"ok": false, "error": "access_denied"}))
        } else {
            Ok(self.page(method, &params, first))
        }
    }
}

/// One conversation's history and threads.
#[derive(Debug)]
pub struct FakeSlack(Mutex<Conversation>);

impl FakeSlack {
    /// An empty conversation, answering in pages of `page_size`.
    pub fn new(page_size: usize) -> Self {
        Self(Mutex::new(Conversation {
            page_size,
            ..Conversation::default()
        }))
    }

    fn conversation(&self) -> std::sync::MutexGuard<'_, Conversation> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Posts a message at `ts` to the top level, or to the thread `thread_ts`.
    pub fn post(&self, ts: Ts, thread_ts: Option<Ts>, user: &str, text: &str) {
        let message = Held {
            ts,
            thread_ts,
            user: user.to_owned(),
            text: text.to_owned(),
            edited: None,
        };

        let mut conversation = self.conversation();

        match thread_ts {
            Some(thread_ts) => conversation
                .replies
                .entry(thread_ts)
                .or_default()
                .push(message),
            None => conversation.history.push(message),
        }
    }

    /// Edits the message at `ts`, as of `edited_ts`, to `edited at <edited_ts>`.
    pub fn edit(&self, ts: Ts, thread_ts: Option<Ts>, edited_ts: Ts) {
        let mut conversation = self.conversation();

        let messages = match thread_ts {
            Some(thread_ts) => conversation.replies.entry(thread_ts).or_default(),
            None => &mut conversation.history,
        };

        if let Some(message) = messages.iter_mut().find(|message| message.ts == ts) {
            message.text = format!("edited at {edited_ts}");
            message.edited = Some(edited_ts);
        }
    }

    /// Deletes the thread that the message at `thread_ts` starts, replies and all.
    pub fn delete_thread(&self, thread_ts: Ts) {
        let mut conversation = self.conversation();

        conversation
            .history
            .retain(|message| message.ts != thread_ts);
        conversation.replies.remove(&thread_ts);
    }

    /// Fails the next `calls` calls as a call does once Slack has been down through its
    /// retries.
    pub fn fail(&self, calls: usize) {
        self.conversation().failing = calls;
    }

    /// Answers every call for replies as `answers` says from now on, or if that's as usual, as
    /// its thread's are.
    pub fn answer_replies(&self, answers: Answers) {
        self.conversation().all_replies = Some(answers).filter(|all| *all != Answers::Usual);
    }

    /// Answers calls for the replies of `thread_ts` as `answers` says from now on.
    pub fn answer_thread(&self, thread_ts: Ts, answers: Answers) {
        self.conversation().threads.insert(thread_ts, answers);
    }

    /// Answers no more than `calls` calls for replies a minute.
    pub fn limit_replies(&self, calls: usize) {
        self.conversation().replies_limit = Some(calls);
    }

    /// The calls answered so far, and forgets them.
    pub fn take_calls(&self) -> Vec<Call> {
        std::mem::take(&mut self.conversation().calls)
    }
}

impl SlackApi for FakeSlack {
    fn call(&self, method: Method, params: Params) -> BoxFuture<'_, Result<Value, SlackError>> {
        Box::pin(async move {
            let thread_ts = find_thread(method, &params);
            let answers = self.conversation().answers(thread_ts);

            if let Answers::Late(late) = answers {
                tokio::time::sleep(late).await;
            }

            loop {
                let wait = self.conversation().wait_for_room(method);

                if wait.is_zero() {
                    break;
                }

                tokio::time::sleep(wait).await;
            }

            let answers = self.conversation().answers(thread_ts);

            if matches!(answers, Answers::Down | Answers::Unreachable) {
                tokio::time::sleep(RETRYING_FOR).await;
            }

            self.conversation().answer(method, params)
        })
    }
}
