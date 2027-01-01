//! Following threads: what a top level that follows them is set to do, what it shares with the
//! sources of those threads, and how such a source ends: without a word, since no config
//! names it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Duration;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de::Error;
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::driver::Condition;
use crate::duration::Span;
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
use crate::source::Fault;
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

/// How long a top level waits, once its threads' sources have read something it's to act on,
/// for others to read theirs, so that it acts on them together.
const SETTLING: Duration = Duration::from_secs(1);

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

/// A source's `follow_threads`, which is given if it's written at all. Left empty, it might
/// say that threads are followed or that they aren't, so it's refused, and so is `true`.
pub fn deserialize_given<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<FollowThreads>, D::Error> {
    let written = Value::deserialize(deserializer)?;

    if !written.is_object() {
        return Err(D::Error::custom(format!(
            "follow_threads takes a mapping, not {written}: for its defaults, write \
             `follow_threads: {{}}`"
        )));
    }

    serde_json::from_value(written)
        .map(Some)
        .map_err(|error| D::Error::custom(format!("follow_threads: {error}")))
}

impl FollowThreads {
    /// Checks the settings serde can't: a `quiet_after` in range, a `limit` that leaves room for
    /// a thread, and rules that can tell one thread from another, which `top_level` can't.
    pub fn check(&self) -> Result<(), InvalidSetting> {
        settings::check_quiet_after(self.quiet_after).map_err(|InvalidSetting(reason)| {
            InvalidSetting(format!("follow_threads: {reason}"))
        })?;

        if self.limit == Some(0) {
            Err(InvalidSetting(
                "follow_threads: limit is at least 1".to_owned(),
            ))
        } else if self
            .exclude
            .iter()
            .flatten()
            .any(ExcludeRule::sets_top_level)
        {
            Err(InvalidSetting(
                "follow_threads: exclude goes by a thread's first message, which is always at \
                 the top level, so a rule there can't set top_level; to skip the \
                 conversation's own messages, set it in the source's exclude"
                    .to_owned(),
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

/// How the source of one followed thread stands.
struct Standing {
    /// The position it started from.
    after: Ts,

    /// The newest message it has read, once it has read the thread in this run.
    newest: Option<Ts>,

    /// Why its last call failed, if Slack was down for it.
    outage: Option<Fault>,

    /// Whether it has failed, and so reads nothing more in this run.
    has_failed: bool,

    /// Cancelled once the thread is no longer followed.
    is_over: CancellationToken,
}

impl Standing {
    /// How the source of a thread stands that starts from `after`.
    fn new(after: Ts) -> Self {
        Self {
            after,
            newest: None,
            outage: None,
            has_failed: false,
            is_over: CancellationToken::new(),
        }
    }

    /// The newest message in its thread, as far as it's known.
    fn latest(&self) -> Ts {
        self.newest.unwrap_or(self.after)
    }
}

/// The followed threads off the page that are too many.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Crowd {
    /// Those to drop, each with the newest message its source has read.
    pub read: Vec<(Ts, Ts)>,

    /// Those to read first, since what came in them meanwhile could keep them.
    pub unread: BTreeSet<Ts>,
}

/// Where each followed thread's source stands, by the thread's first message's `ts`.
type Standings = BTreeMap<Ts, Standing>;

/// Whether the threads of `standings` can be read, by the last try at each.
fn find_condition(standings: &Standings) -> Condition {
    let outage = standings
        .values()
        .find_map(|standing| standing.outage.clone());

    let is_unread = standings
        .values()
        .any(|standing| standing.newest.is_none() && !standing.has_failed);

    match outage {
        Some(outage) => Condition::Down(outage),
        None if is_unread => Condition::Unknown,
        None => Condition::Working,
    }
}

/// What a top level that follows threads shares with the sources of those threads.
pub struct Following {
    /// The rules for the first message of a thread to leave alone.
    exclude: Vec<ExcludeRule>,

    /// How many followed threads can be off the conversation's newest page.
    limit: u32,

    /// The doorbell its threads' sources are rung through, if there's one.
    doorbell: Option<RingSource>,

    standings: watch::Sender<Standings>,
}

impl Following {
    /// Follows no thread yet, as `settings` say, each to be rung through `doorbell`, if given.
    pub fn new(settings: &FollowThreads, doorbell: Option<RingSource>) -> Self {
        Self {
            exclude: settings.exclude.clone().unwrap_or_default(),
            limit: settings.limit.unwrap_or(DEFAULT_LIMIT),
            doorbell,
            standings: watch::Sender::default(),
        }
    }

    /// Changes where the source of `thread_ts` stands, if the thread is followed.
    fn change(&self, thread_ts: Ts, change: impl FnOnce(&mut Standing)) {
        self.standings.send_modify(|standings| {
            if let Some(standing) = standings.get_mut(&thread_ts) {
                change(standing);
            }
        });
    }

    /// How many followed threads can be off the conversation's newest page.
    pub fn limit(&self) -> u32 {
        self.limit
    }

    /// Whether the thread that `first` starts in `conversation` is one to leave alone.
    pub fn leaves_alone(&self, first: &Message, conversation: &str) -> bool {
        let fields = state::fields(first, conversation);

        self.exclude.iter().any(|rule| rule.matches(&fields, true))
    }

    /// Starts following the thread `thread_ts` of `conversation`, whose source starts from
    /// `after`. Returns what says that it's over, and its source's doorbell, if there's one.
    pub fn start(
        &self,
        conversation: &str,
        thread_ts: Ts,
        after: Ts,
    ) -> (CancellationToken, Option<Listener>) {
        let standing = Standing::new(after);
        let is_over = standing.is_over.clone();

        self.standings.send_modify(|standings| {
            standings.insert(thread_ts, standing);
        });

        let listener = self
            .doorbell
            .as_ref()
            .map(|doorbell| doorbell.listen(conversation, Some(thread_ts), false));

        (is_over, listener)
    }

    /// Stops following the thread `thread_ts` of `conversation`: its source ends before it
    /// delivers anything more, and rings it hasn't answered go back to the top level.
    pub fn end(&self, conversation: &str, thread_ts: Ts) {
        self.standings.send_modify(|standings| {
            if let Some(standing) = standings.remove(&thread_ts) {
                standing.is_over.cancel();
            }
        });

        if let Some(doorbell) = &self.doorbell {
            doorbell.stop_listening(conversation, thread_ts);
        }
    }

    /// The threads followed.
    pub fn threads(&self) -> BTreeSet<Ts> {
        self.standings.borrow().keys().copied().collect()
    }

    /// Notes that the source of `thread_ts` has read it, up to its newest message, `newest`.
    pub fn read(&self, thread_ts: Ts, newest: Ts) {
        self.change(thread_ts, |standing| {
            standing.newest = Some(newest);
            standing.outage = None;
        });
    }

    /// Notes `outage`, which the source of `thread_ts` met as it tried to read it.
    pub fn note_outage(&self, thread_ts: Ts, outage: Fault) {
        self.change(thread_ts, |standing| standing.outage = Some(outage));
    }

    /// Notes that the source of `thread_ts` has failed.
    pub fn fail(&self, thread_ts: Ts) {
        self.change(thread_ts, |standing| {
            standing.has_failed = true;
            standing.outage = None;
        });
    }

    /// Whether the followed threads can be read, by the last try at each.
    pub fn condition(&self) -> Condition {
        find_condition(&self.standings.borrow())
    }

    /// Waits until the top level has reason to look at its threads again, as it last found
    /// them in `condition`, with `crowd` to read before it can make room: once they're in
    /// another, or one of `crowd` has been read.
    pub async fn wait_for_change(&self, condition: &Condition, crowd: &BTreeSet<Ts>) {
        let known = std::mem::discriminant(condition);

        let is_changed = |standings: &Standings| {
            let is_read = |thread_ts: &Ts| {
                standings
                    .get(thread_ts)
                    .is_some_and(|standing| standing.newest.is_some())
            };

            std::mem::discriminant(&find_condition(standings)) != known || crowd.iter().any(is_read)
        };

        let mut standings = self.standings.subscribe();

        // It fails only without a sender, which `self` holds. What it returns is a lock.
        drop(standings.wait_for(is_changed).await);

        tokio::time::sleep(SETTLING).await;
    }

    /// The threads that have to make room: as many as `is_off_page` holds for beyond the
    /// limit, those quiet for longest. One not yet read in this run ranks by where its source
    /// started, which its newest message is no older than, and stays until it's read. One
    /// whose source has failed costs no calls, so it takes no room.
    pub fn find_crowd(&self, is_off_page: impl Fn(Ts) -> bool) -> Crowd {
        let standings = self.standings.borrow();

        let mut off_page: Vec<(Ts, &Standing)> = standings
            .iter()
            .filter(|(thread_ts, standing)| !standing.has_failed && is_off_page(**thread_ts))
            .map(|(thread_ts, standing)| (*thread_ts, standing))
            .collect();

        let limit = usize::try_from(self.limit).unwrap_or(usize::MAX);
        let excess = off_page.len().saturating_sub(limit);

        off_page.sort_by_key(|(thread_ts, standing)| (standing.latest(), *thread_ts));
        off_page.truncate(excess);

        let (read, unread): (Vec<_>, Vec<_>) = off_page
            .into_iter()
            .partition(|(_thread_ts, standing)| standing.newest.is_some());

        Crowd {
            read: read
                .into_iter()
                .map(|(thread_ts, standing)| (thread_ts, standing.latest()))
                .collect(),
            unread: unread
                .into_iter()
                .map(|(thread_ts, _standing)| thread_ts)
                .collect(),
        }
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

    fn follow(&mut self, from: Instant) {
        self.source.follow(from);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::network::Reach;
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
    fn find_crowd_takes_the_quietest_that_cost_calls_once_they_have_been_read() {
        let following = Following::new(&settings(serde_json::json!({"limit": 1})), None);
        let thread = |number: u32| testing::ts(&format!("1785600000.{number:06}"));
        let at = |minute: u32| testing::ts(&format!("{}.000000", 1_785_600_000 + minute * 60));
        let [on_page, failed, liveliest, quiet, quietest] = [1, 2, 3, 4, 5].map(thread);

        for (thread_ts, minute) in [
            (on_page, 1),
            (failed, 2),
            (liveliest, 5),
            (quiet, 4),
            (quietest, 3),
        ] {
            following.start(CONVERSATION, thread_ts, at(minute));
        }

        following.read(failed, at(2));
        following.fail(failed);
        following.read(quiet, at(4));

        // Three take room, and what came in the quietest since is unknown until it's read.
        let find = || following.find_crowd(|thread_ts| thread_ts != on_page);
        let unread = find();
        following.read(quietest, at(6));
        let read = find();
        following.end(CONVERSATION, quiet);
        following.end(CONVERSATION, liveliest);
        let within = find();

        assert_eq!(
            unread,
            Crowd {
                read: vec![(quiet, at(4))],
                unread: BTreeSet::from([quietest]),
            }
        );
        assert_eq!(
            read,
            Crowd {
                read: vec![(quiet, at(4))],
                unread: BTreeSet::from([liveliest]),
            }
        );
        assert_eq!(within, Crowd::default());
    }

    #[test]
    fn condition_forgets_an_outage_of_a_thread_no_longer_followed() {
        let following = Following::new(&settings(serde_json::json!({})), None);
        let (down, fine) = (
            testing::ts("1785600000.000001"),
            testing::ts("1785600000.000002"),
        );
        let fault = Fault::new("HTTP 503, after 5 retries".to_owned(), Reach::Unconnected);
        following.start(CONVERSATION, down, down);
        following.start(CONVERSATION, fine, fine);
        following.read(fine, fine);

        following.note_outage(down, fault.clone());
        let before = following.condition();
        following.end(CONVERSATION, down);
        let after = following.condition();

        assert_eq!(before, Condition::Down(fault));
        assert_eq!(after, Condition::Working);
    }
}
