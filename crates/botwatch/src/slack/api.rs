//! The parts of the Slack Web API botwatch reads, `conversations.history` and
//! `conversations.replies`, behind a trait a test can fake, and the client a run's Slack
//! sources share. The client follows pagination, and shares each conversation's newest page
//! among the sources watching it, and an outage of that page.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use futures::future::BoxFuture;
use serde::Deserialize;
use serde::Deserializer;
use serde_json::Value;
use tokio::time::Instant;

use crate::http::HttpError;
use crate::network::Reach;
use crate::slack::ts::Ts;
use crate::source;
use crate::time::Time;
use crate::token::TokenError;

/// The most messages a page asks for: as many as Slack gives.
const PAGE_SIZE: &str = "200";

/// A Web API method botwatch calls.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Method {
    /// `conversations.history`: a conversation's top-level messages, newest first.
    History,

    /// `conversations.replies`: a thread's messages, oldest first, its first message atop
    /// every page.
    Replies,
}

impl Method {
    /// Its name, as its URL ends.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::History => "conversations.history",
            Self::Replies => "conversations.replies",
        }
    }
}

/// A call's query parameters, in the order they're sent.
pub type Params = Vec<(&'static str, String)>;

/// Why a call to Slack failed.
#[derive(Debug, thiserror::Error)]
pub enum SlackError {
    /// Slack answered `"ok": false`, with an error such as `channel_not_found`.
    #[error("{method}: {error}")]
    Answered { method: &'static str, error: String },

    /// The answer isn't a page of messages.
    #[error("reading {method}'s answer")]
    Malformed {
        method: &'static str,

        #[source]
        error: serde_json::Error,
    },

    /// A thread's replies came back without its first message.
    #[error("{method}: no first message in thread {thread_ts}")]
    NoFirstMessage { method: &'static str, thread_ts: Ts },

    /// The call couldn't be made.
    #[error("calling {method}")]
    Http {
        method: &'static str,

        #[source]
        error: HttpError,
    },

    /// There's no token to call Slack with.
    #[error(transparent)]
    Token(#[from] TokenError),

    /// Slack answered with an error status that isn't retried, such as 404.
    #[error("{method}: HTTP {status}")]
    Status { method: &'static str, status: u16 },

    /// The conversation's newest page, which its sources share, can't be fetched: one
    /// outage, which the poll that found it reports. `reason` is why, as that poll found it.
    #[error("{reason}")]
    SharedOutage { reason: String, reach: Reach },
}

impl SlackError {
    /// Whether it says that the thread asked for is gone, as once it's deleted.
    pub fn is_thread_gone(&self) -> bool {
        matches!(self, Self::Answered { error, .. } if error == "thread_not_found")
    }

    /// Whether Slack is down, as a call whose retries ran out finds, or the command that
    /// prints its token is failing, so that a source polls again rather than failing.
    pub fn is_outage(&self) -> bool {
        match self {
            Self::Http {
                error: HttpError::OutOfRetries { .. },
                ..
            }
            | Self::SharedOutage { .. } => true,
            Self::Token(error) => error.is_outage(),
            _ => false,
        }
    }

    /// How far the call got on the network. A command that prints no token says nothing of
    /// it.
    pub fn reach(&self) -> Reach {
        match self {
            Self::Http { error, .. } => error.reach(),
            Self::SharedOutage { reach, .. } => *reach,
            Self::Token(_) => Reach::Unknown,
            Self::Answered { .. }
            | Self::Malformed { .. }
            | Self::NoFirstMessage { .. }
            | Self::Status { .. } => Reach::Reached,
        }
    }
}

/// Calls the Slack Web API, waiting out rate limiting and retrying the API failing, within a
/// budget.
pub trait SlackApi: Send + Sync {
    /// Calls `method` with `params`, and returns Slack's answer.
    fn call(&self, method: Method, params: Params) -> BoxFuture<'_, Result<Value, SlackError>>;
}

/// Slack's record of a message's last edit.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Edited {
    /// The edit's own `ts`.
    pub ts: Ts,
}

/// A message as `conversations.history` and `conversations.replies` return it, reduced to the
/// fields botwatch reads.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Message {
    pub ts: Ts,

    #[serde(default)]
    pub thread_ts: Option<Ts>,

    /// The `ts` of the thread's newest reply, on a first message with replies.
    #[serde(default)]
    pub latest_reply: Option<Ts>,

    #[serde(default)]
    pub user: Option<String>,

    #[serde(default)]
    pub bot_id: Option<String>,

    #[serde(default)]
    pub username: Option<String>,

    #[serde(default)]
    pub subtype: Option<String>,

    #[serde(default)]
    pub text: String,

    /// Its last edit, if it has been edited.
    #[serde(default)]
    pub edited: Option<Edited>,

    /// The types of its layout blocks, but for blank rich text.
    #[serde(default, deserialize_with = "block_types")]
    pub blocks: BTreeSet<String>,

    /// Whether it has a card that isn't a link's preview.
    #[serde(default, rename = "attachments", deserialize_with = "has_card")]
    pub has_attachment: bool,

    /// Whether it has a file that hasn't been deleted.
    #[serde(default, rename = "files", deserialize_with = "has_file")]
    pub has_file: bool,
}

/// The types in a message's `blocks`. This and the two below read what they know, and pass over
/// the rest, since a message's text is worth reporting whatever comes with it.
fn block_types<'de, D: Deserializer<'de>>(deserializer: D) -> Result<BTreeSet<String>, D::Error> {
    let blocks = Value::deserialize(deserializer)?;

    Ok(items(&blocks)
        .filter(|block| !is_blank(block))
        .filter_map(|block| block["type"].as_str())
        .map(str::to_owned)
        .collect())
}

/// Whether a block is rich text without any content, as a file posted without a comment has.
fn is_blank(block: &Value) -> bool {
    block["type"] == "rich_text"
        && items(&block["elements"]).all(|part| items(&part["elements"]).next().is_none())
}

/// Whether a message's `attachments` have an app's card, or a message that someone shared. The
/// rest are previews of links, which come and go by themselves.
fn has_card<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    let attachments = Value::deserialize(deserializer)?;

    Ok(items(&attachments).any(|card| !is_preview(card)))
}

/// Whether an attachment is a link's preview: Slack's own names the link in `from_url`, as a
/// shared message does, and an app's is marked `is_app_unfurl`.
fn is_preview(card: &Value) -> bool {
    card["is_share"] != true && (!card["from_url"].is_null() || card["is_app_unfurl"] == true)
}

/// Whether a message's `files` have one that's still there. A deleted one leaves a tombstone.
fn has_file<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    let files = Value::deserialize(deserializer)?;

    Ok(items(&files).any(|file| file["mode"] != "tombstone"))
}

/// A list's items, or none of anything else.
fn items(list: &Value) -> impl Iterator<Item = &Value> {
    list.as_array().into_iter().flatten()
}

impl Message {
    /// What it has besides its text, each kind once: a block by its type, an `attachment` or a
    /// `file`. Beside a text, rich text usually says the same, and a context block holds small
    /// print, such as the name of the app that sent it.
    pub fn also_has(&self) -> BTreeSet<String> {
        let blocks = self
            .blocks
            .iter()
            .map(String::as_str)
            .filter(|kind| match *kind {
                "rich_text" | "context" => self.text.is_empty(),
                "divider" => false,
                _ => true,
            });
        let attachment = self.has_attachment.then_some("attachment");
        let file = self.has_file.then_some("file");

        blocks
            .chain(attachment)
            .chain(file)
            .map(str::to_owned)
            .collect()
    }

    /// The `ts` of its last edit, if it has been edited.
    pub fn edited_ts(&self) -> Option<Ts> {
        self.edited.as_ref().map(|edited| edited.ts)
    }

    /// The `ts` of its thread's newest reply, or its own when it has none.
    pub fn latest_ts(&self) -> Ts {
        self.latest_reply.unwrap_or(self.ts)
    }
}

/// Where the next page starts.
#[derive(Debug, Default, Deserialize)]
struct Metadata {
    #[serde(default)]
    next_cursor: String,
}

/// Slack assumes more remain when it doesn't say, so a page is never mistaken for the whole
/// history.
fn assume_more() -> bool {
    true
}

/// One page of a `conversations.history` or `conversations.replies` answer.
#[derive(Debug, Deserialize)]
struct Page {
    ok: bool,

    #[serde(default)]
    error: String,

    #[serde(default)]
    messages: Vec<Message>,

    #[serde(default = "assume_more")]
    has_more: bool,

    #[serde(default)]
    response_metadata: Metadata,
}

/// A conversation's newest top-level messages, from one history page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecentHistory {
    /// Oldest first.
    pub messages: Vec<Message>,

    /// Whether these are all of the conversation's top-level messages.
    pub is_complete: bool,

    /// When its fetch began, by the local clock; `None` for one not fetched.
    pub fetched_at: Option<Time>,
}

impl RecentHistory {
    /// What a thread reads in place of the shared page once a page has shown its first
    /// message to be older than the page: nothing, so the thread reads its replies itself.
    pub const OUT_OF_VIEW: Self = Self {
        messages: Vec::new(),
        is_complete: false,
        fetched_at: None,
    };

    /// Whether every top-level message after `after` is here.
    pub fn covers(&self, after: Ts) -> bool {
        self.is_complete
            || self
                .messages
                .first()
                .is_some_and(|oldest| oldest.ts <= after)
    }

    /// The message with `ts`, if it's here.
    pub fn find(&self, ts: Ts) -> Option<&Message> {
        self.messages.iter().find(|message| message.ts == ts)
    }
}

/// A thread's first message, and the replies after a position that one
/// `conversations.replies` page shows.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ThreadStart {
    pub first: Message,

    /// Oldest first.
    pub replies: Vec<Message>,
}

/// What `conversations.replies` shows of a thread from a position on.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ThreadReplies {
    /// The thread's first message, which Slack puts atop every page.
    pub first: Option<Message>,

    /// Oldest first.
    pub replies: Vec<Message>,
}

/// A conversation's newest page, as last fetched.
struct Cached {
    /// When its fetch began.
    fetched_at: Instant,

    history: Arc<RecentHistory>,
}

/// A fetch of a conversation's newest page that an outage failed.
struct Failed {
    /// When it began.
    began: Instant,

    /// Why it failed.
    reason: String,

    /// How far it got on the network.
    reach: Reach,

    /// Whether a source that reports its outages has been told of this one.
    is_reported: bool,
}

impl Failed {
    /// The outage as every source but the one that found it hears of it.
    fn shared(&self) -> SlackError {
        SlackError::SharedOutage {
            reason: self.reason.clone(),
            reach: self.reach,
        }
    }
}

/// A conversation's newest page, as last fetched, and the fetch that an outage last failed,
/// while one still does: once a fetch has found the outage, every source reading the page
/// shares it, until a fetch succeeds.
#[derive(Default)]
struct Recent {
    cached: Option<Cached>,
    failed: Option<Failed>,
}

/// Each conversation's [`Recent`], behind a lock of its own, so that sources asking while
/// its page is fetched wait to share it.
type Pages = BTreeMap<String, Arc<tokio::sync::Mutex<Recent>>>;

/// Pages merged into one list, oldest first, without duplicates: Slack pages history newest
/// first, and a message can appear on both sides of a page boundary.
fn combine(pages: Vec<Vec<Message>>) -> Vec<Message> {
    let by_ts: BTreeMap<Ts, Message> = pages
        .into_iter()
        .flatten()
        .map(|message| (message.ts, message))
        .collect();

    by_ts.into_values().collect()
}

/// `params` with `name` set to `value` after them.
fn with(params: &Params, name: &'static str, value: String) -> Params {
    let mut extended = params.clone();
    extended.push((name, value));

    extended
}

/// The client a run's Slack sources share.
pub struct Client {
    api: Arc<dyn SlackApi>,
    pages: Mutex<Pages>,
}

impl Client {
    pub fn new(api: Arc<dyn SlackApi>) -> Self {
        Self {
            api,
            pages: Mutex::new(BTreeMap::new()),
        }
    }

    /// Calls `method` once, and parses its page.
    async fn fetch_page(&self, method: Method, params: Params) -> Result<Page, SlackError> {
        let answer = self.api.call(method, params).await?;

        let page: Page = serde_json::from_value(answer).map_err(|error| SlackError::Malformed {
            method: method.as_str(),
            error,
        })?;

        if !page.ok {
            return Err(SlackError::Answered {
                method: method.as_str(),
                error: page.error,
            });
        }

        Ok(page)
    }

    /// Calls a paged method, following its cursor to the end.
    async fn fetch_messages(
        &self,
        method: Method,
        params: Params,
    ) -> Result<Vec<Message>, SlackError> {
        let first_params = with(&params, "limit", PAGE_SIZE.to_owned());
        let mut page = self.fetch_page(method, first_params.clone()).await?;
        let mut pages = Vec::new();

        while !page.response_metadata.next_cursor.is_empty() {
            let cursor = std::mem::take(&mut page.response_metadata.next_cursor);
            let next = self
                .fetch_page(method, with(&first_params, "cursor", cursor))
                .await?;

            pages.push(std::mem::replace(&mut page, next).messages);
        }

        pages.push(page.messages);

        Ok(combine(pages))
    }

    /// A conversation's top-level messages after `oldest`, oldest first.
    pub async fn fetch_history(
        &self,
        conversation: &str,
        oldest: Ts,
    ) -> Result<Vec<Message>, SlackError> {
        let params = vec![
            ("channel", conversation.to_owned()),
            ("oldest", oldest.to_string()),
        ];

        self.fetch_messages(Method::History, params).await
    }

    /// A thread's replies after `oldest`, or from it when `is_inclusive`, and apart from
    /// them, its first message.
    pub async fn fetch_replies(
        &self,
        conversation: &str,
        thread_ts: Ts,
        oldest: Ts,
        is_inclusive: bool,
    ) -> Result<ThreadReplies, SlackError> {
        let mut params = vec![
            ("channel", conversation.to_owned()),
            ("ts", thread_ts.to_string()),
            ("oldest", oldest.to_string()),
        ];

        if is_inclusive {
            params.push(("inclusive", "true".to_owned()));
        }

        let messages = self.fetch_messages(Method::Replies, params).await?;

        let (firsts, replies): (Vec<Message>, Vec<Message>) = messages
            .into_iter()
            .partition(|message| message.ts == thread_ts);

        Ok(ThreadReplies {
            first: firsts.into_iter().next(),
            replies,
        })
    }

    /// A thread's first message and its replies after `oldest`, from one
    /// `conversations.replies` call, which is enough to confirm a reply, or `None` if the
    /// thread is gone.
    pub async fn fetch_thread_start(
        &self,
        conversation: &str,
        thread_ts: Ts,
        oldest: Ts,
    ) -> Result<Option<ThreadStart>, SlackError> {
        let params = vec![
            ("channel", conversation.to_owned()),
            ("ts", thread_ts.to_string()),
            ("oldest", oldest.to_string()),
            ("limit", PAGE_SIZE.to_owned()),
        ];

        let messages = match self.fetch_page(Method::Replies, params).await {
            Ok(page) => combine(vec![page.messages]),
            Err(error) if error.is_thread_gone() => Vec::new(),
            Err(error) => return Err(error),
        };

        let (firsts, rest): (Vec<Message>, Vec<Message>) = messages
            .into_iter()
            .partition(|message| message.ts == thread_ts);

        let start = firsts.into_iter().next().map(|first| ThreadStart {
            first,
            replies: rest
                .into_iter()
                .filter(|message| message.ts > oldest)
                .collect(),
        });

        Ok(start)
    }

    /// The conversation's newest page, fetched now.
    async fn fetch_recent_page(&self, conversation: &str) -> Result<Cached, SlackError> {
        let fetched_at = Instant::now();
        let fetched_at_locally = Time::now();

        let params = vec![
            ("channel", conversation.to_owned()),
            ("limit", PAGE_SIZE.to_owned()),
        ];

        let page = self.fetch_page(Method::History, params).await?;

        let history = RecentHistory {
            messages: combine(vec![page.messages]),
            is_complete: !page.has_more,
            fetched_at: Some(fetched_at_locally),
        };

        Ok(Cached {
            fetched_at,
            history: Arc::new(history),
        })
    }

    /// The lock on `conversation`'s newest page.
    fn recent_slot(&self, conversation: &str) -> Arc<tokio::sync::Mutex<Recent>> {
        let mut pages = self.pages.lock().unwrap_or_else(PoisonError::into_inner);

        Arc::clone(pages.entry(conversation.to_owned()).or_default())
    }

    /// Fetches `conversation`'s newest page into `recent`, which records an outage that
    /// fails it until a fetch succeeds. The outage is the news of the first caller to find
    /// it that `is_reporting`, and shared by every other.
    async fn refetch(
        &self,
        recent: &mut Recent,
        conversation: &str,
        is_reporting: bool,
    ) -> Result<Arc<RecentHistory>, SlackError> {
        let began = Instant::now();

        match self.fetch_recent_page(conversation).await {
            Ok(fetched) => {
                let history = Arc::clone(&fetched.history);

                recent.cached = Some(fetched);
                recent.failed = None;

                Ok(history)
            }
            Err(error) if error.is_outage() => {
                let was_reported = recent
                    .failed
                    .as_ref()
                    .is_some_and(|failed| failed.is_reported);

                let failed = Failed {
                    began,
                    reason: source::chain(&error),
                    reach: error.reach(),
                    is_reported: was_reported || is_reporting,
                };
                let shared = failed.shared();
                recent.failed = Some(failed);

                if is_reporting && !was_reported {
                    Err(error)
                } else {
                    Err(shared)
                }
            }
            Err(error) => Err(error),
        }
    }

    /// As [`Self::fetch_recent_history`], for a caller that reports the outages it finds if
    /// `is_reporting`. One that does shares no outage that nobody has reported: it tries for
    /// itself, and so finds it.
    async fn share_recent_history(
        &self,
        conversation: &str,
        max_age: Duration,
        fetched_after: Option<Instant>,
        is_reporting: bool,
    ) -> Result<Arc<RecentHistory>, SlackError> {
        // Judged from when the caller asked, so that callers queued behind a slow fetch share
        // it rather than each fetching again.
        let requested_at = Instant::now();

        let is_recent = |began: Instant| {
            requested_at.saturating_duration_since(began) <= max_age
                && fetched_after.is_none_or(|after| began >= after)
        };

        let slot = self.recent_slot(conversation);
        let mut recent = slot.lock().await;

        let fresh = recent
            .cached
            .as_ref()
            .filter(|cached| is_recent(cached.fetched_at))
            .map(|cached| Arc::clone(&cached.history));

        let failed = recent
            .failed
            .as_ref()
            .filter(|failed| failed.is_reported || !is_reporting)
            .filter(|failed| is_recent(failed.began))
            .map(Failed::shared);

        match (fresh, failed) {
            (Some(history), _) => Ok(history),
            (None, Some(shared)) => Err(shared),
            (None, None) => self.refetch(&mut recent, conversation, is_reporting).await,
        }
    }

    /// The conversation's newest top-level messages, fetched at most once per `max_age`
    /// however many sources ask, and, given `fetched_after`, by a fetch that began no
    /// earlier, as a doorbell's poll asks. The sources watching one conversation and its
    /// threads share this one call: a thread's first message carries `latest_reply`, so a
    /// thread with no new replies costs no call of its own. They share an outage of the page
    /// likewise: only the fetch that finds one fails with its own error, and every other
    /// caller, until a fetch succeeds, with [`SlackError::SharedOutage`].
    pub async fn fetch_recent_history(
        &self,
        conversation: &str,
        max_age: Duration,
        fetched_after: Option<Instant>,
    ) -> Result<Arc<RecentHistory>, SlackError> {
        self.share_recent_history(conversation, max_age, fetched_after, true)
            .await
    }

    /// As [`Self::fetch_recent_history`], for a source whose outages are another's to report:
    /// one it finds fails it with [`SlackError::SharedOutage`] too, and stays the news of the
    /// next caller that reports its own.
    pub async fn fetch_recent_history_unreported(
        &self,
        conversation: &str,
        max_age: Duration,
        fetched_after: Option<Instant>,
    ) -> Result<Arc<RecentHistory>, SlackError> {
        self.share_recent_history(conversation, max_age, fetched_after, false)
            .await
    }

    /// One top-level message, by its `ts`, or `None` if it's gone, as a doorbell's poll reads
    /// a rung edit's message that has scrolled off the shared page.
    pub async fn fetch_message(
        &self,
        conversation: &str,
        ts: Ts,
    ) -> Result<Option<Message>, SlackError> {
        let params = vec![
            ("channel", conversation.to_owned()),
            ("latest", ts.to_string()),
            ("inclusive", "true".to_owned()),
            ("limit", "1".to_owned()),
        ];

        let page = self.fetch_page(Method::History, params).await?;

        Ok(page.messages.into_iter().find(|message| message.ts == ts))
    }

    /// The `ts` of the conversation's newest top-level message, or [`Ts::EPOCH`] when it has
    /// none. Slack can return an empty page while more remain, so this follows the cursor
    /// until a page holds a message.
    pub async fn fetch_latest_ts(&self, conversation: &str) -> Result<Ts, SlackError> {
        let params = vec![
            ("channel", conversation.to_owned()),
            ("limit", PAGE_SIZE.to_owned()),
        ];

        let mut page = self.fetch_page(Method::History, params.clone()).await?;

        while page.messages.is_empty() && !page.response_metadata.next_cursor.is_empty() {
            let cursor = std::mem::take(&mut page.response_metadata.next_cursor);

            page = self
                .fetch_page(Method::History, with(&params, "cursor", cursor))
                .await?;
        }

        let latest = page.messages.iter().map(|message| message.ts).max();

        Ok(latest.unwrap_or(Ts::EPOCH))
    }

    /// The `ts` of a thread's newest reply, or its first message's when it has none.
    pub async fn fetch_latest_reply_ts(
        &self,
        conversation: &str,
        thread_ts: Ts,
    ) -> Result<Ts, SlackError> {
        let params = vec![
            ("channel", conversation.to_owned()),
            ("ts", thread_ts.to_string()),
            ("limit", "1".to_owned()),
        ];

        let page = self.fetch_page(Method::Replies, params).await?;

        page.messages
            .first()
            .map(Message::latest_ts)
            .ok_or(SlackError::NoFirstMessage {
                method: Method::Replies.as_str(),
                thread_ts,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::slack::testing;
    use crate::slack::testing::CONVERSATION;
    use crate::slack::testing::FakeSlack;
    use crate::slack::testing::USER;

    /// A client of a fake answering in pages of two, and the fake.
    fn client() -> (Client, Arc<FakeSlack>) {
        let fake = Arc::new(FakeSlack::new(2));
        let api: Arc<dyn SlackApi> = fake.clone();

        (Client::new(api), fake)
    }

    fn tss(messages: &[Message]) -> Vec<String> {
        messages
            .iter()
            .map(|message| message.ts.to_string())
            .collect()
    }

    #[tokio::test]
    async fn fetch_history_follows_pages_oldest_first() {
        let (client, fake) = client();

        for second in 1..=5 {
            fake.post(
                testing::ts(&format!("178560000{second}.000000")),
                None,
                USER,
                "hello",
            );
        }

        let messages = client
            .fetch_history(CONVERSATION, testing::ts("1785600001.000000"))
            .await
            .unwrap();

        let calls = fake.take_calls();

        assert_eq!(
            tss(&messages),
            [
                "1785600002.000000",
                "1785600003.000000",
                "1785600004.000000",
                "1785600005.000000"
            ]
        );
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].param("limit"), Some("200"));
        assert_eq!(calls[1].param("cursor"), Some("2"));
    }

    #[tokio::test]
    async fn fetch_replies_sets_the_first_message_apart_and_can_be_inclusive() {
        let (client, fake) = client();
        let thread_ts = testing::ts("1785600000.000100");
        fake.post(thread_ts, None, USER, "deploy?");
        fake.post(
            testing::ts("1785600001.000000"),
            Some(thread_ts),
            USER,
            "on it",
        );
        fake.post(
            testing::ts("1785600002.000000"),
            Some(thread_ts),
            USER,
            "done",
        );

        let after = client
            .fetch_replies(
                CONVERSATION,
                thread_ts,
                testing::ts("1785600001.000000"),
                false,
            )
            .await
            .unwrap();
        let from = client
            .fetch_replies(
                CONVERSATION,
                thread_ts,
                testing::ts("1785600001.000000"),
                true,
            )
            .await
            .unwrap();

        assert_eq!(tss(&after.replies), ["1785600002.000000"]);
        assert_eq!(
            tss(&from.replies),
            ["1785600001.000000", "1785600002.000000"]
        );
        assert_eq!(after.first.unwrap().text, "deploy?");
    }

    #[tokio::test]
    async fn fetch_thread_start_returns_the_first_message_or_none_for_a_thread_gone() {
        let (client, fake) = client();
        let thread_ts = testing::ts("1785600000.000100");
        fake.post(thread_ts, None, USER, "deploy?");
        fake.post(
            testing::ts("1785600001.000000"),
            Some(thread_ts),
            USER,
            "on it",
        );

        let start = client
            .fetch_thread_start(CONVERSATION, thread_ts, Ts::EPOCH)
            .await
            .unwrap()
            .unwrap();
        let gone = client
            .fetch_thread_start(CONVERSATION, testing::ts("1785500000.000000"), Ts::EPOCH)
            .await
            .unwrap();

        assert_eq!(start.first.text, "deploy?");
        assert_eq!(
            start.first.latest_reply,
            Some(testing::ts("1785600001.000000"))
        );
        assert_eq!(tss(&start.replies), ["1785600001.000000"]);
        assert_eq!(gone, None);
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_recent_history_shares_a_page_within_its_max_age() {
        let (client, fake) = client();
        fake.post(testing::ts("1785600000.000100"), None, USER, "deploy?");
        let max_age = Duration::from_secs(15);

        let first = client
            .fetch_recent_history(CONVERSATION, max_age, None)
            .await
            .unwrap();
        tokio::time::advance(Duration::from_secs(10)).await;
        let shared = client
            .fetch_recent_history(CONVERSATION, max_age, None)
            .await
            .unwrap();
        tokio::time::advance(Duration::from_secs(10)).await;
        let stale = client
            .fetch_recent_history(CONVERSATION, max_age, None)
            .await
            .unwrap();
        tokio::time::advance(Duration::from_millis(1)).await;
        let fresh = client
            .fetch_recent_history(CONVERSATION, max_age, Some(Instant::now()))
            .await
            .unwrap();

        assert!(Arc::ptr_eq(&first, &shared));
        assert!(!Arc::ptr_eq(&shared, &stale));
        assert!(!Arc::ptr_eq(&stale, &fresh));
        assert_eq!(fake.take_calls().len(), 3);
        assert!(first.is_complete);
        assert!(first.fetched_at.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_recent_history_reports_an_outage_that_was_found_unreported() {
        let (client, fake) = client();
        let max_age = Duration::from_secs(15);
        fake.fail(2);

        let unreported = client
            .fetch_recent_history_unreported(CONVERSATION, max_age, None)
            .await;
        let reported = client
            .fetch_recent_history(CONVERSATION, max_age, None)
            .await;
        let shared = client
            .fetch_recent_history(CONVERSATION, max_age, None)
            .await;

        assert!(matches!(unreported, Err(SlackError::SharedOutage { .. })));
        assert!(matches!(reported, Err(SlackError::Http { .. })));
        assert!(matches!(shared, Err(SlackError::SharedOutage { .. })));
        assert_eq!(fake.take_calls().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_recent_history_shares_an_outage_of_the_page_until_a_fetch_succeeds() {
        let (client, fake) = client();
        fake.post(testing::ts("1785600000.000100"), None, USER, "deploy?");
        let max_age = Duration::from_secs(15);
        let later = Duration::from_secs(20);
        fake.fail(2);

        let found = client
            .fetch_recent_history(CONVERSATION, max_age, None)
            .await;
        let shared = client
            .fetch_recent_history(CONVERSATION, max_age, None)
            .await;
        tokio::time::advance(later).await;
        let still_down = client
            .fetch_recent_history(CONVERSATION, max_age, None)
            .await;
        tokio::time::advance(later).await;
        let back = client
            .fetch_recent_history(CONVERSATION, max_age, None)
            .await;
        fake.fail(1);
        tokio::time::advance(later).await;
        let down_again = client
            .fetch_recent_history(CONVERSATION, max_age, None)
            .await;

        let Err(SlackError::SharedOutage { reason, .. }) = shared else {
            panic!("not told of the shared outage");
        };
        assert!(matches!(found, Err(SlackError::Http { .. })));
        assert_eq!(
            reason,
            "calling conversations.history: HTTP 503, after 5 retries"
        );
        assert!(matches!(still_down, Err(SlackError::SharedOutage { .. })));
        assert_eq!(back.unwrap().messages.len(), 1);
        assert!(matches!(down_again, Err(SlackError::Http { .. })));
        assert_eq!(fake.take_calls().len(), 4);
    }

    #[test]
    fn is_outage_tells_slack_down_from_an_error_answer() {
        let down = SlackError::Http {
            method: Method::History.as_str(),
            error: HttpError::OutOfRetries {
                reason: "HTTP 503".to_owned(),
                reach: Reach::Reached,
            },
        };
        let shared = SlackError::SharedOutage {
            reason: down.to_string(),
            reach: Reach::Reached,
        };
        let refused = SlackError::Answered {
            method: Method::History.as_str(),
            error: "not_in_channel".to_owned(),
        };

        assert!(down.is_outage());
        assert!(shared.is_outage());
        assert!(!refused.is_outage());
    }

    #[tokio::test]
    async fn fetch_message_finds_one_message_or_none() {
        let (client, fake) = client();
        fake.post(testing::ts("1785600000.000100"), None, USER, "deploy?");
        fake.post(testing::ts("1785600002.000000"), None, USER, "done");

        let found = client
            .fetch_message(CONVERSATION, testing::ts("1785600000.000100"))
            .await
            .unwrap();
        let missing = client
            .fetch_message(CONVERSATION, testing::ts("1785600001.000000"))
            .await
            .unwrap();

        assert_eq!(
            found.map(|message| message.text),
            Some("deploy?".to_owned())
        );
        assert_eq!(missing, None);
    }

    #[tokio::test]
    async fn fetch_latest_ts_is_the_epoch_in_an_empty_conversation() {
        let (client, fake) = client();

        let empty = client.fetch_latest_ts(CONVERSATION).await.unwrap();
        fake.post(testing::ts("1785600000.000100"), None, USER, "deploy?");
        fake.post(testing::ts("1785600002.000000"), None, USER, "done");
        let latest = client.fetch_latest_ts(CONVERSATION).await.unwrap();

        assert_eq!(empty, Ts::EPOCH);
        assert_eq!(latest, testing::ts("1785600002.000000"));
    }

    #[tokio::test]
    async fn fetch_page_fails_on_an_error_answer() {
        let (client, _fake) = client();

        let error = client
            .fetch_history("C0999999999", Ts::EPOCH)
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "conversations.history: channel_not_found"
        );
    }

    #[test]
    fn covers_reaches_back_to_the_oldest_message_or_is_complete() {
        let message = |ts: &str| Message {
            ts: testing::ts(ts),
            thread_ts: None,
            latest_reply: None,
            user: None,
            bot_id: None,
            username: None,
            subtype: None,
            text: String::new(),
            edited: None,
            blocks: BTreeSet::new(),
            has_attachment: false,
            has_file: false,
        };
        let page = RecentHistory {
            messages: vec![message("1785600100.000000"), message("1785600200.000000")],
            is_complete: false,
            fetched_at: None,
        };
        let complete = RecentHistory {
            is_complete: true,
            ..page.clone()
        };

        assert!(page.covers(testing::ts("1785600100.000000")));
        assert!(!page.covers(testing::ts("1785600099.000000")));
        assert!(complete.covers(Ts::EPOCH));
        assert!(!RecentHistory::OUT_OF_VIEW.covers(testing::ts("1785600100.000000")));
    }

    #[test]
    fn page_parses_slacks_answer() {
        let answer = serde_json::json!({
            "ok": true,
            "messages": [{
                "type": "message",
                "ts": "1785600000.000100",
                "user": USER,
                "text": "deploy?",
                "thread_ts": "1785600000.000100",
                "latest_reply": "1785600001.000000",
                "reply_count": 1,
                "edited": {"user": USER, "ts": "1785600000.500000"},
                "blocks": [],
            }],
        });

        let page: Page = serde_json::from_value(answer).unwrap();

        assert!(page.has_more);
        assert_eq!(
            page.messages[0].edited_ts(),
            Some(testing::ts("1785600000.500000"))
        );
        assert_eq!(
            page.messages[0].latest_ts(),
            testing::ts("1785600001.000000")
        );
    }

    #[test]
    fn also_has_names_what_the_text_leaves_out() {
        let also_has = |parts: Value| {
            let mut message = serde_json::json!({"ts": "1785600000.000100", "text": "look"});
            message
                .as_object_mut()
                .unwrap()
                .extend(parts.as_object().unwrap().clone());
            let message: Message = serde_json::from_value(message).unwrap();

            message.also_has().into_iter().collect::<Vec<_>>()
        };
        let nothing: [&str; 0] = [];

        assert_eq!(also_has(serde_json::json!({})), nothing);
        assert_eq!(
            also_has(serde_json::json!({"blocks": [
                {"type": "context"}, {"type": "rich_text"}, {"type": "divider"},
            ]})),
            nothing,
        );
        assert_eq!(
            also_has(serde_json::json!({
                "blocks": [{"type": "rich_text"}, {"type": "table"}, {"type": "table"}],
                "files": [{"id": "F1"}, {"id": "F2"}],
            })),
            ["file", "table"],
        );

        let written = serde_json::json!({"type": "rich_text", "elements": [
            {"type": "rich_text_section", "elements": [{"type": "text", "text": "look"}]},
        ]});
        let blank = serde_json::json!({"type": "rich_text", "elements": [
            {"type": "rich_text_section", "elements": []},
        ]});

        assert_eq!(
            also_has(serde_json::json!({
                "text": "",
                "blocks": [written, {"type": "context"}, {"type": "divider"}],
            })),
            ["context", "rich_text"],
        );
        assert_eq!(
            also_has(serde_json::json!({"text": "", "blocks": [blank], "files": [{"id": "F1"}]})),
            ["file"],
        );
        assert_eq!(
            also_has(serde_json::json!({"files": [{"id": "F1", "mode": "tombstone"}]})),
            nothing,
        );

        let preview = serde_json::json!({"from_url": "https://example.com"});
        let app_preview =
            serde_json::json!({"app_unfurl_url": "https://example.com", "is_app_unfurl": true});
        let shared = serde_json::json!({"from_url": "https://example.com", "is_share": true});
        let card = serde_json::json!({"title": "Build 62 failed"});

        assert_eq!(
            also_has(serde_json::json!({"attachments": [preview, app_preview]})),
            nothing
        );
        for attachment in [shared, card] {
            assert_eq!(
                also_has(serde_json::json!({"attachments": [preview, attachment]})),
                ["attachment"],
            );
        }
    }

    #[test]
    fn a_message_is_read_whatever_comes_with_it() {
        for odd in [
            Value::Null,
            serde_json::json!("?"),
            serde_json::json!([null, 7, {"type": null}]),
        ] {
            let message: Result<Message, _> = serde_json::from_value(serde_json::json!({
                "ts": "1785600000.000100",
                "text": "deploy?",
                "blocks": odd,
                "attachments": odd,
                "files": odd,
            }));

            assert_eq!(message.unwrap().text, "deploy?");
        }
    }
}
