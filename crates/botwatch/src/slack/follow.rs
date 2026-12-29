//! Following threads: what a top level that follows them is set to do, what it shares with the
//! sources of those threads, and how such a source ends: without a word, since no config
//! names it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;

use serde::Deserialize;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::duration::Span;
use crate::network::Reach;
use crate::pubsub::rings::Listener;
use crate::pubsub::rings::RingSource;
use crate::settings;
use crate::settings::InvalidSetting;
use crate::slack::api::Message;
use crate::slack::exclude::ExcludeRule;
use crate::slack::state;
use crate::slack::ts::Ts;
use crate::source;
use crate::source::Changes;
use crate::source::Next;
use crate::source::Source;
use crate::source::Step;
use crate::time::Time;

/// How long a followed thread can go without a message before it's dropped, unless a source
/// sets its own.
pub const DEFAULT_QUIET_AFTER: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How many followed threads can be off their conversation's newest page, unless a source sets
/// its own. Each costs a `conversations.replies` call per poll, 2 a minute while it's quiet,
/// so this many cost 20 of the 50 or so that Slack allows an app.
pub const DEFAULT_LIMIT: u32 = 10;

/// How a top level follows the threads that get a reply: its `follow_threads`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FollowThreads {
    /// How long a followed thread can go without a message before it's dropped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_after: Option<Span>,

    /// How many followed threads can be off the conversation's newest page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,

    /// The threads to leave alone: those whose first message matches any of these rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude: Option<Vec<ExcludeRule>>,
}

impl FollowThreads {
    /// Checks the settings serde can't: a `quiet_after` in range, and a `limit` that leaves
    /// room for a thread.
    pub fn check(&self) -> Result<(), InvalidSetting> {
        settings::check_quiet_after(self.quiet_after).map_err(|InvalidSetting(reason)| {
            InvalidSetting(format!("follow_threads: {reason}"))
        })?;

        if self.limit == Some(0) {
            Err(InvalidSetting(
                "follow_threads: limit is at least 1".to_owned(),
            ))
        } else {
            Ok(())
        }
    }

    /// Whether a thread whose newest message is at `newest` has been quiet for so long, at
    /// `now`, that it's dropped.
    pub fn is_quiet(&self, newest: Ts, now: Time) -> bool {
        let quiet_after = self
            .quiet_after
            .map_or(DEFAULT_QUIET_AFTER, |Span(duration)| duration);

        now.since(newest.time()) >= quiet_after
    }
}

/// Slack down for a call: why, and how far the call got on the network.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Outage {
    pub reason: String,
    pub reach: Reach,
}

/// How the source of one followed thread stands.
#[derive(Default)]
struct Standing {
    /// The newest message it has read, once it has read the thread in this run.
    newest: Option<Ts>,

    /// The outage its last call met, if Slack was down for it.
    outage: Option<Outage>,

    /// Whether it has failed, and so reads nothing more in this run.
    has_failed: bool,

    /// Cancelled once the thread is no longer followed.
    is_over: CancellationToken,
}

/// What a top level that follows threads shares with the sources of those threads.
pub struct Following {
    /// The rules for the first message of a thread to leave alone.
    exclude: Vec<ExcludeRule>,

    /// How many followed threads can be off the conversation's newest page.
    limit: usize,

    /// The doorbell its threads' sources are rung through, if there's one.
    doorbell: Option<RingSource>,

    standings: Mutex<BTreeMap<Ts, Standing>>,
}

impl Following {
    /// Follows no thread yet, as `settings` say, each to be rung through `doorbell`, if given.
    pub fn new(settings: &FollowThreads, doorbell: Option<RingSource>) -> Self {
        let limit = settings.limit.unwrap_or(DEFAULT_LIMIT);

        Self {
            exclude: settings.exclude.clone().unwrap_or_default(),
            limit: usize::try_from(limit).unwrap_or(usize::MAX),
            doorbell,
            standings: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<Ts, Standing>> {
        self.standings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the thread that `first` starts in `conversation` is one to leave alone.
    pub fn leaves_alone(&self, first: &Message, conversation: &str) -> bool {
        let fields = state::fields(first, conversation);

        self.exclude.iter().any(|rule| rule.matches(&fields))
    }

    /// Starts following the thread `thread_ts` of `conversation`. Returns what says that it's
    /// over, and its source's doorbell, if there's one.
    pub fn start(
        &self,
        conversation: &str,
        thread_ts: Ts,
    ) -> (CancellationToken, Option<Listener>) {
        let standing = Standing::default();
        let is_over = standing.is_over.clone();

        self.lock().insert(thread_ts, standing);

        let listener = self
            .doorbell
            .as_ref()
            .map(|doorbell| doorbell.listen(conversation, Some(thread_ts), false));

        (is_over, listener)
    }

    /// Stops following the thread `thread_ts` of `conversation`: its source ends before it
    /// delivers anything more, and rings it hasn't answered go back to the top level.
    pub fn end(&self, conversation: &str, thread_ts: Ts) {
        if let Some(standing) = self.lock().remove(&thread_ts) {
            standing.is_over.cancel();
        }

        if let Some(doorbell) = &self.doorbell {
            doorbell.stop_listening(conversation, thread_ts);
        }
    }

    /// The threads followed.
    pub fn threads(&self) -> BTreeSet<Ts> {
        self.lock().keys().copied().collect()
    }

    /// Notes that the source of `thread_ts` has read it, up to its newest message, `newest`.
    pub fn read(&self, thread_ts: Ts, newest: Ts) {
        if let Some(standing) = self.lock().get_mut(&thread_ts) {
            standing.newest = Some(newest);
            standing.outage = None;
        }
    }

    /// Notes `outage`, which the source of `thread_ts` met as it tried to read it.
    pub fn note_outage(&self, thread_ts: Ts, outage: Outage) {
        if let Some(standing) = self.lock().get_mut(&thread_ts) {
            standing.outage = Some(outage);
        }
    }

    /// Notes that the source of `thread_ts` has failed.
    pub fn fail(&self, thread_ts: Ts) {
        if let Some(standing) = self.lock().get_mut(&thread_ts) {
            standing.has_failed = true;
            standing.outage = None;
        }
    }

    /// The outage that keeps a followed thread from being read, if Slack was down for the last
    /// try at one.
    pub fn outage(&self) -> Option<Outage> {
        self.lock()
            .values()
            .find_map(|standing| standing.outage.clone())
    }

    /// The threads that have to make room, each with the newest message its source has read:
    /// as many as `is_off_page` holds for beyond the limit, those quiet for longest. One not
    /// yet read in this run stays until it is, since how long it's been quiet isn't known. One
    /// whose source has failed costs no calls, so it takes no room.
    pub fn find_crowded_out(&self, is_off_page: impl Fn(Ts) -> bool) -> Vec<(Ts, Ts)> {
        let standings = self.lock();

        let off_page: Vec<(Ts, Option<Ts>)> = standings
            .iter()
            .filter(|(thread_ts, standing)| !standing.has_failed && is_off_page(**thread_ts))
            .map(|(thread_ts, standing)| (*thread_ts, standing.newest))
            .collect();

        let excess = off_page.len().saturating_sub(self.limit);

        let mut read: Vec<(Ts, Ts)> = off_page
            .into_iter()
            .filter_map(|(thread_ts, newest)| Some((thread_ts, newest?)))
            .collect();

        read.sort_by_key(|(thread_ts, newest)| (*newest, *thread_ts));
        read.truncate(excess);

        read
    }
}

/// The source of a followed thread: `source`, until the thread is no longer followed, as
/// `is_over` says. Nobody chose the thread, so a failure ends it for the run with no more than
/// a line in the log; if it's the whole conversation's, the top level fails too.
pub struct Followed<S> {
    pub key: String,
    pub source: S,
    pub is_over: CancellationToken,
}

impl<S: Source> Source for Followed<S> {
    type State = S::State;

    type Event = S::Event;

    async fn next(&mut self) -> Next<S::State, S::Event> {
        // Being over wins, so that a read that ends as its thread is dropped delivers nothing
        // after the position it's dropped at.
        let step = tokio::select! {
            biased;

            () = self.is_over.cancelled() => Ok(Step::Done),
            step = self.source.next() => step,
        };

        if let Err(error) = &step {
            tracing::error!(
                "{} failed, so it isn't read again until the next run: {}",
                self.key,
                source::chain(error)
            );
        }

        Ok(step.unwrap_or(Step::Done))
    }

    fn changes(&mut self) -> Changes<S::State> {
        self.source.changes()
    }

    fn saved(&mut self) {
        self.source.saved();
    }

    fn follow(&mut self) {
        self.source.follow();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::slack::testing;
    use crate::slack::testing::CONVERSATION;

    fn settings(written: serde_json::Value) -> FollowThreads {
        serde_json::from_value(written).unwrap()
    }

    #[test]
    fn is_quiet_once_quiet_after_has_passed_or_seven_days_by_default() {
        let now = Time::now();
        let set = settings(serde_json::json!({"quiet_after": "1h"}));
        let unset = settings(serde_json::json!({}));

        assert!(!set.is_quiet(testing::ago(3000), now));
        assert!(set.is_quiet(testing::ago(3700), now));
        assert!(!unset.is_quiet(testing::ago(6 * 86_400), now));
        assert!(unset.is_quiet(testing::ago(8 * 86_400), now));
    }

    #[test]
    fn find_crowded_out_takes_the_quietest_that_cost_calls_and_have_been_read() {
        let following = Following::new(&settings(serde_json::json!({"limit": 1})), None);
        let on_page = testing::ts("1785600000.000001");
        let unread = testing::ts("1785600000.000002");
        let failed = testing::ts("1785600000.000003");
        let quiet = testing::ts("1785600000.000004");
        let livelier = testing::ts("1785600000.000005");
        for thread_ts in [on_page, unread, failed, quiet, livelier] {
            following.start(CONVERSATION, thread_ts);
        }
        let newest = testing::ts("1785600100.000000");
        following.read(on_page, on_page);
        following.read(failed, failed);
        following.fail(failed);
        following.read(quiet, newest);
        following.read(livelier, testing::ts("1785600200.000000"));

        let crowded_out = following.find_crowded_out(|thread_ts| thread_ts != on_page);
        following.end(CONVERSATION, unread);
        following.end(CONVERSATION, quiet);
        let within = following.find_crowded_out(|thread_ts| thread_ts != on_page);

        // Three take room, two too many, but the one not yet read can't make any.
        assert_eq!(crowded_out[0], (quiet, newest));
        assert_eq!(crowded_out.len(), 2);
        assert!(within.is_empty());
    }
}
