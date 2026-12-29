//! The Slack poller, which polls a conversation's top level or one thread, reading the shared
//! page wherever it can, and the source that starts it just after Slack's newest message.
//! Slack being down fails a poll, or a start, which the driver reports and tries again. A
//! top level that follows threads starts a source for each it finds a reply in, and speaks
//! for them all when Slack is down. What a top level has to check in its threads goes on
//! beside its polls.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use crate::driver::Condition;
use crate::driver::Deferred;
use crate::driver::Pacing;
use crate::driver::PollError;
use crate::driver::Polled;
use crate::driver::Poller;
use crate::network::Reach;
use crate::pubsub::rings::Listener;
use crate::pubsub::rings::Ring;
use crate::slack;
use crate::slack::api::Client;
use crate::slack::api::Message;
use crate::slack::api::RecentHistory;
use crate::slack::api::SlackError;
use crate::slack::api::ThreadReplies;
use crate::slack::checks;
use crate::slack::checks::Checks;
use crate::slack::events::DroppedThread;
use crate::slack::events::SlackEvent;
use crate::slack::exclude;
use crate::slack::exclude::ExcludeRule;
use crate::slack::follow::Crowd;
use crate::slack::follow::Followed;
use crate::slack::follow::Following;
use crate::slack::pacing;
use crate::slack::state;
use crate::slack::state::Folding;
use crate::slack::state::SlackState;
use crate::slack::threads;
use crate::slack::threads::Checked;
use crate::slack::threads::Discovery;
use crate::slack::threads::Found;
use crate::slack::threads::Records;
use crate::slack::threads::Shown;
use crate::slack::ts::Ts;
use crate::source;
use crate::source::Changes;
use crate::source::Fault;
use crate::source::Started;
use crate::source::Update;
use crate::time::Time;

/// `error` as a failed poll's: Slack down, as the poll that found it or as an outage another
/// source's found, or else an error that fails the source.
fn poll_error(error: SlackError) -> PollError {
    let reach = error.reach();

    if matches!(error, SlackError::SharedOutage { .. }) {
        PollError::SharedDown {
            error: Box::new(error),
            reach,
        }
    } else if error.is_outage() {
        PollError::Down {
            error: Box::new(error),
            reach,
        }
    } else if reach == Reach::Reached {
        PollError::Refused(Box::new(error))
    } else {
        PollError::Fatal(Box::new(error))
    }
}

/// What one Slack source watches, and how.
pub struct Watch {
    pub client: Arc<Client>,
    pub conversation: String,

    /// The thread's first message's `ts`, for a thread source.
    pub thread_ts: Option<Ts>,

    pub pacing: Pacing,

    /// How long after a message's posting an edit to it is reported.
    pub edit_window: Duration,

    pub exclude: Vec<ExcludeRule>,

    /// For a top level that discovers or follows threads, the threads with sources of their
    /// own, and its seeds.
    pub discovery: Option<Discovery>,

    /// For a top level that follows threads, and for the source of a thread it follows, what
    /// they share.
    pub following: Option<Arc<Following>>,

    /// For a top level that follows threads, those it goes on following as it starts, each
    /// from its source's state.
    pub followed: BTreeMap<Ts, SlackState>,

    /// Its doorbell's listener for its view, if it has one.
    pub doorbell: Option<Listener>,
}

impl Watch {
    /// What a top level that follows threads shares with their sources, if it's one.
    fn as_follower(&self) -> Option<&Arc<Following>> {
        self.following
            .as_ref()
            .filter(|_following| self.thread_ts.is_none())
    }

    /// The thread and what its source shares with the top level that follows it, if it's one
    /// that's followed.
    fn as_followed(&self) -> Option<(Ts, &Arc<Following>)> {
        self.thread_ts.zip(self.following.as_ref())
    }
}

/// What one poll read.
struct Read {
    /// The messages after the poll's starting position, and those it read again for an edit.
    messages: Vec<Message>,

    /// The shared page: nothing, for a thread out of view of it.
    recent: Arc<RecentHistory>,

    /// For a thread, its first message, if the poll saw it.
    first: Option<Message>,
}

/// What thread discovery makes of a poll from `saved`: the threads it finds, and the records
/// after them, `waiting` being the threads still to check. A source that doesn't discover
/// threads finds none, and keeps its records.
fn discover(
    watch: &Watch,
    saved: &SlackState,
    messages: &[Message],
    recent: &RecentHistory,
    checked: &BTreeMap<Ts, Checked>,
    waiting: &BTreeSet<Ts>,
) -> (Vec<Found>, Records) {
    match &watch.discovery {
        Some(discovery) => {
            let followed = watch
                .as_follower()
                .map(|following| following.threads())
                .unwrap_or_default();

            let watched = &discovery.watched | &followed;

            let shown = Shown {
                recent,
                after: saved.after,
                new_messages: messages
                    .iter()
                    .filter(|message| message.ts > saved.after)
                    .collect(),
                watched: &watched,
                checked,
                waiting,
            };

            threads::discover(&saved.threads, &shown)
        }
        None => (Vec::new(), saved.threads.clone()),
    }
}

/// How long after each try at reading what a doorbell rang the next is made, since the Web
/// API can briefly trail the event that rang it. The try after the last gives up on it.
const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// How old a message that no ring announced must be for a safety-net poll to log the doorbell
/// as having missed it.
const MISSED_AFTER: Duration = Duration::from_secs(30);

/// How long a source waits on its doorbell at most before it looks again.
const DOORBELL_IDLE: Duration = Duration::from_secs(3600);

/// The rings for unwatched threads among `rings` that `threads`, a top level's records,
/// reach, which are answered.
fn find_recorded(rings: Vec<Ring>, threads: &Records) -> Vec<Ring> {
    rings
        .into_iter()
        .filter(|ring| {
            ring.thread_ts.is_some_and(|thread_ts| {
                ring.ts <= threads.get(&thread_ts).copied().unwrap_or(Ts::EPOCH)
            })
        })
        .collect()
}

/// The rings `listener` heard for a thread before its check in `checked`, where that showed a
/// reply after the thread's position, which they all come after, so that its announcement
/// answers them.
fn find_confirmed(listener: &Listener, checked: &BTreeMap<Ts, Checked>) -> Vec<Ring> {
    checked
        .iter()
        .filter(|(_thread_ts, checked)| checked.newest().is_some())
        .flat_map(|(thread_ts, checked)| {
            listener
                .rung_threads(Some(checked.began))
                .into_iter()
                .filter(move |ring| ring.thread_ts == Some(*thread_ts))
        })
        .collect()
}

/// The threads off `recent` with one of `rings` that their record in `threads` doesn't
/// reach, each to check from its record, or else from just before its oldest such ring,
/// which is safe since a ring's `ts` is unique in its conversation.
fn find_rung_sinces(rings: &[Ring], threads: &Records, recent: &RecentHistory) -> Records {
    let mut sinces = Records::new();

    for ring in rings.iter().rev() {
        if let Some(thread_ts) = ring.thread_ts {
            let record = threads.get(&thread_ts).copied();

            if threads::is_off_page(recent, thread_ts) && ring.ts > record.unwrap_or(Ts::EPOCH) {
                sinces.insert(thread_ts, record.unwrap_or_else(|| ring.ts.just_before()));
            }
        }
    }

    sinces
}

/// Acknowledges the rings that `state`, saved, answers: those `after` and `reported`
/// reach, and those for unwatched threads its records reach.
fn acknowledge_answered(listener: &Listener, state: &SlackState) {
    listener.acknowledge(state.after, &state.reported, None);
    listener.acknowledge_threads(&find_recorded(listener.rung_threads(None), &state.threads));
}

/// The rings `listener` has heard for unwatched threads, given `heard_before`, before then,
/// but for those in `unchecked`, whose rings wait for a check.
fn find_checkable(
    listener: &Listener,
    unchecked: &BTreeSet<Ts>,
    heard_before: Option<Instant>,
) -> Vec<Ring> {
    listener
        .rung_threads(heard_before)
        .into_iter()
        .filter(|ring| {
            ring.thread_ts
                .is_none_or(|thread_ts| !unchecked.contains(&thread_ts))
        })
        .collect()
}

/// Whether `listener` has a ring heard before `heard_before`, if given, that `state` and the
/// threads it `checked` haven't answered: a new message's, an edit's to a message in
/// `reported`, or that of an unwatched thread that isn't in `unchecked`.
fn is_unanswered(
    listener: &Listener,
    state: &SlackState,
    checked: &BTreeMap<Ts, Checked>,
    unchecked: &BTreeSet<Ts>,
    heard_before: Option<Instant>,
) -> bool {
    let threads = find_checkable(listener, unchecked, heard_before);
    let recorded = find_recorded(threads.clone(), &state.threads);
    let confirmed = find_confirmed(listener, checked);

    !listener.announced(state.after, heard_before).is_empty()
        || !listener
            .rung_edits(state.after, &state.reported, heard_before)
            .is_empty()
        || threads
            .iter()
            .any(|ring| !recorded.contains(ring) && !confirmed.contains(ring))
}

/// Each announced `ts` that `messages` show a message after without showing it, which
/// applying them would put behind `after` for good.
fn find_skipped(messages: &[Message], announced: &[Ts]) -> Vec<Ts> {
    let shown: BTreeSet<Ts> = messages.iter().map(|message| message.ts).collect();

    announced
        .iter()
        .filter(|ts| !shown.contains(ts) && messages.iter().any(|message| message.ts > **ts))
        .copied()
        .collect()
}

/// The rings a source has given up on, tried to the last without an answer.
#[derive(Clone, Debug)]
struct GivenUp {
    /// When the first of the tries began. Later rings aren't among them.
    since: Instant,

    /// The threads the last try left unchecked, whose rings aren't either.
    unchecked: BTreeSet<Ts>,
}

/// How a source stands with its doorbell.
#[derive(Default)]
struct Ringing {
    /// When its last poll began, and ended. A failed poll begins as it ends, so that a
    /// doorbell that came up meanwhile prompts no poll straight after it: the next, at the
    /// source's pace, catches up.
    started_at: Option<Instant>,
    ended_at: Option<Instant>,

    /// Whether a ring prompted the next poll.
    is_prompted: bool,

    /// How many polls a ring prompted in a row haven't shown what was rung before the first
    /// of them began, and when it began.
    tries: usize,
    trying_since: Option<Instant>,

    /// What it has given up on, whose rings it acknowledges once the last try's update is
    /// saved.
    given_up: Option<GivenUp>,

    /// The state its last poll made, which its update, once saved, answers rings with, and the
    /// checks that poll took in.
    polled: Option<SlackState>,
    checked: BTreeMap<Ts, Checked>,
}

/// How long after its last poll a ring may prompt the next, for a source paced by `pacing`:
/// the active poll interval, or while it retries what a doorbell rang, `tries` in, the
/// retry's delay.
fn ring_wait(pacing: Pacing, tries: usize) -> Duration {
    let active = pacing
        .active
        .map_or(Duration::ZERO, |active| active.poll_interval);

    match tries.checked_sub(1) {
        Some(retry) => RETRY_DELAYS[retry.min(RETRY_DELAYS.len() - 1)],
        None => active,
    }
}

impl Ringing {
    /// Notes that the last poll failed, just now. It says nothing of whether Slack trails its
    /// doorbell, so the tries at what that rang start over.
    fn note_failed_poll(&mut self) {
        let ended = Instant::now();

        self.started_at = Some(ended);
        self.ended_at = Some(ended);
        self.tries = 0;
        self.trying_since = None;
    }

    /// Acknowledges what it has given up on, with `state` saved.
    fn settle_given_up(&mut self, listener: &Listener, state: &SlackState) {
        if let Some(GivenUp { since, unchecked }) = self.given_up.take() {
            listener.acknowledge(state.after, &state.reported, Some(since));
            listener.acknowledge_threads(&find_checkable(listener, &unchecked, Some(since)));
        }
    }

    /// Counts a try at answering what `listener` rang before `started`, when a poll of
    /// `conversation` it prompted began, by whether `polled` and the threads it `checked`
    /// answer it, and after the last try, gives up on it, acknowledging what was rung before
    /// the first. A poll that left the threads in `unchecked` unchecked was no try at theirs.
    fn count_try(
        &mut self,
        listener: &Listener,
        conversation: &str,
        polled: &SlackState,
        checked: &BTreeMap<Ts, Checked>,
        unchecked: BTreeSet<Ts>,
        started: Instant,
    ) {
        if is_unanswered(listener, polled, checked, &unchecked, Some(started)) {
            self.tries += 1;
            let since = *self.trying_since.get_or_insert(started);

            if self.tries > RETRY_DELAYS.len() {
                tracing::warn!("slack:{conversation}: no poll showed what its doorbell rang");

                self.given_up = Some(GivenUp { since, unchecked });
                self.tries = 0;
                self.trying_since = None;
            }
        } else {
            self.tries = 0;
            self.trying_since = None;
        }
    }

    /// Waits until the doorbell of `watch` prompts a poll: once it has come up after the last
    /// poll began, since nothing rang for what came before; once something rung waits, but
    /// for the threads `set_aside`, no sooner than [`ring_wait`] after the last poll; or,
    /// while it's down, once `interval`, the source's own pace, has one due. Without a
    /// doorbell, never.
    async fn wait(&mut self, watch: &Watch, interval: Duration, set_aside: &BTreeSet<Ts>) {
        match &watch.doorbell {
            None => std::future::pending::<()>().await,
            Some(listener) => loop {
                // Its last poll's state is saved by now: the run saves an update before it
                // asks for the next, and a poll without one left it as it was saved.
                if let Some(state) = self.polled.clone() {
                    self.settle_given_up(listener, &state);
                    acknowledge_answered(listener, &state);
                }

                let now = Instant::now();
                let is_up = listener.is_up();
                let ended = self.ended_at.unwrap_or(now);

                let came_up = is_up
                    && listener
                        .up_at()
                        .is_some_and(|up_at| self.started_at.is_none_or(|started| started < up_at));

                let is_rung = is_up
                    && self.polled.as_ref().is_some_and(|state| {
                        is_unanswered(listener, state, &BTreeMap::new(), set_aside, None)
                    });

                let earliest = ended + ring_wait(watch.pacing, self.tries);
                let own_due = ended + interval;

                if came_up || (is_rung && now >= earliest) || (!is_up && now >= own_due) {
                    self.is_prompted = is_rung;

                    break;
                }

                let wait = if is_rung {
                    earliest - now
                } else if is_up {
                    DOORBELL_IDLE
                } else {
                    own_due - now
                };

                listener.wait(wait).await;
            },
        }
    }
}

/// The poller of one Slack source, and how it paces its reads.
pub struct SlackPoller {
    watch: Arc<Watch>,

    /// Whether a thread still reads the shared page, rather than its replies on every poll.
    is_in_view: bool,

    /// Its pace after its last poll, by its activity then.
    interval: Duration,

    /// When a thread last called `conversations.replies`.
    replies_at: Option<Instant>,

    /// When a thread last called `conversations.replies`, by the local clock.
    replies_fetched_at: Option<Time>,

    ringing: Ringing,

    /// Its checks of threads off the page.
    checks: Checks,

    /// Whether only a check's end prompted the next poll, which then starts no more of them,
    /// so that they keep to its pace.
    is_check_prompted: bool,

    /// Whether the threads it follows can be read, as its last poll ended.
    threads_condition: Condition,

    /// The followed threads that have to be read before it can make room for others.
    unread_crowd: BTreeSet<Ts>,

    /// The sources of followed threads to start and to end with its next update. A source can't
    /// be shared between threads, so what awaits a call borrows the poller mutably.
    changes: Changes<SlackState>,

    /// Whether it has said that it follows as many threads as it may.
    is_limit_logged: bool,
}

impl SlackPoller {
    /// The poller of `watch`. A top level that follows threads starts with the sources of
    /// those it goes on following.
    fn new(watch: Arc<Watch>) -> Self {
        let started = watch
            .as_follower()
            .into_iter()
            .flat_map(|following| {
                watch
                    .followed
                    .iter()
                    .map(|(thread_ts, state)| follow(&watch, following, *thread_ts, state.clone()))
            })
            .collect();

        Self {
            interval: watch.pacing.poll_interval,
            watch,
            is_in_view: true,
            replies_at: None,
            replies_fetched_at: None,
            ringing: Ringing::default(),
            checks: Checks::default(),
            is_check_prompted: false,
            threads_condition: Condition::Working,
            unread_crowd: BTreeSet::new(),
            changes: Changes {
                started,
                ended: Vec::new(),
            },
            is_limit_logged: false,
        }
    }

    /// Its doorbell's listener, while the doorbell is up.
    fn up_doorbell(&self) -> Option<&Listener> {
        self.watch
            .doorbell
            .as_ref()
            .filter(|listener| listener.is_up())
    }

    /// How old a shared page a poll may read: half its interval, the doorbell's safety net
    /// while that's up.
    fn max_age(&self) -> Duration {
        self.up_doorbell()
            .map_or(self.interval, |listener| listener.poll_interval())
            / 2
    }

    /// When a shared page a poll reads must have been fetched since: for a poll a ring
    /// prompted, its start, `started`, and otherwise, while the doorbell is up, its coming
    /// up, since nothing rang for what came before.
    fn fetched_after(&self, is_rung: bool, started: Instant) -> Option<Instant> {
        match self.up_doorbell() {
            Some(_listener) if is_rung => Some(started),
            Some(listener) => listener.up_at(),
            None => None,
        }
    }

    /// `messages`, a poll a ring prompted, from `saved`, up to the first message announced
    /// and not shown among them that a newer one comes after, which applying them in full
    /// would put behind `after` for good, as the Web API can trail the event that rang. Only
    /// the last try may skip one, and only one rung before the first, which it gives up on.
    fn cut_at_skipped(
        &self,
        listener: &Listener,
        saved: &SlackState,
        messages: Vec<Message>,
        started: Instant,
    ) -> Vec<Message> {
        let skipped = find_skipped(&messages, &listener.announced(saved.after, None));

        let given_up: BTreeSet<Ts> = if self.ringing.tries == RETRY_DELAYS.len() {
            let first = self.ringing.trying_since.unwrap_or(started);

            listener
                .announced(saved.after, Some(first))
                .into_iter()
                .collect()
        } else {
            BTreeSet::new()
        };

        let blocking = skipped.iter().find(|ts| !given_up.contains(ts)).copied();

        if let (Some(first), None) = (skipped.first(), blocking) {
            tracing::warn!(
                "slack:{}: applying a poll that skips the announced {first}",
                self.watch.conversation
            );
        }

        messages
            .into_iter()
            .filter(|message| blocking.is_none_or(|blocking| message.ts < blocking))
            .collect()
    }

    /// Logs a message after `saved.after` among `messages` that its doorbell, up, should
    /// have announced long since, such as when the publisher is down.
    fn warn_of_missed_rings(&self, saved: &SlackState, messages: &[Message]) {
        if let Some(listener) = self.up_doorbell() {
            let up_since = listener.up_since();
            let newest = listener.newest_heard();
            let now = Time::now();

            let missed = messages.iter().find(|message| {
                let posted = message.ts.time();

                message.ts > saved.after
                    && newest.is_none_or(|newest| message.ts > newest)
                    && up_since.is_some_and(|since| since < posted)
                    && now.since(posted) > MISSED_AFTER
            });

            if let Some(message) = missed {
                tracing::warn!(
                    "slack:{}: no doorbell announced {}",
                    self.watch.conversation,
                    message.ts
                );
            }
        }
    }

    /// The top level's messages after `saved.after`, read straight from `recent` when it
    /// reaches back far enough, and those in `saved.reported` that `recent` shows.
    async fn read_top_level(
        &mut self,
        saved: &SlackState,
        recent: &RecentHistory,
        edits: &[Ts],
    ) -> Result<Vec<Message>, SlackError> {
        let mut messages = if recent.covers(saved.after) {
            recent
                .messages
                .iter()
                .filter(|message| message.ts > saved.after)
                .cloned()
                .collect()
        } else {
            let watch = &self.watch;

            watch
                .client
                .fetch_history(&watch.conversation, saved.after)
                .await?
        };

        messages.extend(
            recent
                .messages
                .iter()
                .filter(|message| saved.reported.contains_key(&message.ts))
                .cloned(),
        );

        for ts in edits {
            if recent.find(*ts).is_none() && !recent.covers(*ts) {
                let watch = &self.watch;
                let message = watch.client.fetch_message(&watch.conversation, *ts).await?;

                messages.extend(message);
            }
        }

        Ok(messages)
    }

    /// A thread's replies after `saved.after`, and those in its `reported`, by one
    /// `conversations.replies` call from the oldest reported, inclusively, with its first
    /// message. It calls when `recent` doesn't show that message without a reply after
    /// `after`, and, while anything is reported, when it hasn't called within its poll
    /// interval, which catches an edit.
    async fn read_thread(
        &mut self,
        saved: &SlackState,
        recent: &RecentHistory,
        thread_ts: Ts,
    ) -> Result<ThreadReplies, SlackError> {
        let now = Instant::now();
        let safety_net = self.watch.pacing.poll_interval;

        let has_new = recent
            .find(thread_ts)
            .is_none_or(|first| first.latest_ts() > saved.after);

        let checks_edits = !saved.reported.is_empty()
            && self
                .replies_at
                .is_none_or(|at| now.duration_since(at) >= safety_net);

        let thread = if has_new || checks_edits {
            self.replies_at = Some(now);
            self.replies_fetched_at = Some(Time::now());

            let oldest = saved.reported.keys().next().copied().unwrap_or(saved.after);
            let watch = &self.watch;

            watch
                .client
                .fetch_replies(
                    &watch.conversation,
                    thread_ts,
                    oldest,
                    !saved.reported.is_empty(),
                )
                .await?
        } else {
            ThreadReplies {
                first: recent.find(thread_ts).cloned(),
                replies: Vec::new(),
            }
        };

        Ok(thread)
    }

    /// The shared page. An outage of it that a followed thread's source finds is still the
    /// top level's to report.
    async fn read_recent(
        &mut self,
        fetched_after: Option<Instant>,
    ) -> Result<Arc<RecentHistory>, SlackError> {
        let Watch {
            client,
            conversation,
            ..
        } = &*self.watch;

        // The sources reading one page see the same activity, so they poll in near step, and
        // half an interval is enough for them to share each call.
        let max_age = self.max_age();

        if self.watch.as_followed().is_some() {
            client
                .fetch_recent_history_unreported(conversation, max_age, fetched_after)
                .await
        } else {
            client
                .fetch_recent_history(conversation, max_age, fetched_after)
                .await
        }
    }

    /// What one poll reads: the messages after `saved.after`, those in its `reported` that it
    /// sees again, and the shared page.
    async fn read(
        &mut self,
        saved: &SlackState,
        is_rung: bool,
        started: Instant,
    ) -> Result<Read, SlackError> {
        let is_direct = is_rung && self.watch.thread_ts.is_some();
        let fetched_after = self.fetched_after(is_rung, started);

        let recent = if self.is_in_view && !is_direct {
            self.read_recent(fetched_after).await?
        } else {
            Arc::new(RecentHistory::OUT_OF_VIEW)
        };

        let edits = match (&self.watch.doorbell, is_rung) {
            (Some(listener), true) => listener.rung_edits(saved.after, &saved.reported, None),
            _ => Vec::new(),
        };

        let thread = match self.watch.thread_ts {
            None => ThreadReplies {
                first: None,
                replies: self.read_top_level(saved, &recent, &edits).await?,
            },
            Some(thread_ts) => self.read_thread(saved, &recent, thread_ts).await?,
        };

        Ok(Read {
            messages: thread.replies,
            recent,
            first: thread.first,
        })
    }

    /// The threads off `recent`, the poll's page, to check, each with the position to check it
    /// from: first those that its doorbell, up, rang before `started`, and then those that
    /// wait in `saved`.
    fn find_sinces(
        &self,
        saved: &SlackState,
        recent: &RecentHistory,
        started: Instant,
    ) -> Vec<(Ts, Ts)> {
        let rings = self
            .up_doorbell()
            .filter(|_listener| self.watch.discovery.is_some())
            .map(|listener| listener.rung_threads(Some(started)))
            .unwrap_or_default();

        let rung = find_rung_sinces(&rings, &saved.threads, recent);

        let others: Records = threads::sinces(&saved.threads, recent, &saved.unchecked)
            .into_iter()
            .filter(|(thread_ts, _since)| !rung.contains_key(thread_ts))
            .collect();

        rung.into_iter().chain(others).collect()
    }

    /// Starts checking the first of the threads in `sinces`, and takes in what has come of the
    /// checks so far. It waits a little for those it starts, unless the poll `is_delivering`,
    /// when they start once its update is saved. In one-pass mode, it checks every thread
    /// instead.
    async fn check_threads(
        &mut self,
        sinces: Vec<(Ts, Ts)>,
        is_delivering: bool,
    ) -> Result<BTreeMap<Ts, Checked>, SlackError> {
        let Watch {
            client,
            conversation,
            pacing,
            ..
        } = &*self.watch;

        if pacing.once {
            threads::check_all(client, conversation, &sinces.into_iter().collect()).await
        } else {
            let waiting = sinces
                .iter()
                .map(|(thread_ts, _since)| *thread_ts)
                .collect();
            let may_start = !self.is_check_prompted;

            if may_start && self.checks.start(client, conversation, sinces) && !is_delivering {
                // Those that take longer go on beside the polls.
                let _settled = tokio::time::timeout(checks::WAIT, self.checks.settle()).await;
            }

            Ok(self.checks.take(conversation, &waiting))
        }
    }

    /// Starts a source for each thread `found`, from the position its announcement would
    /// give, unless it's one to leave alone.
    fn start_found(&mut self, following: &Arc<Following>, found: Vec<Found>) {
        let watch = Arc::clone(&self.watch);

        for found in found {
            let thread_ts = found.first.ts;

            // One poll can find a thread twice, by the page and by a call made since, first
            // from the earlier position.
            let is_followed = following.threads().contains(&thread_ts);
            let is_left_alone = following.leaves_alone(&found.first, &watch.conversation);

            if !is_followed && !is_left_alone {
                let start = SlackState::after(found.since);

                self.changes
                    .started
                    .push(follow(&watch, following, thread_ts, start));
            }

            if !is_followed
                && is_left_alone
                && let Some(listener) = &watch.doorbell
            {
                listener.acknowledge_thread(thread_ts);
            }
        }
    }

    /// Drops the threads that have to make room, as of `recent`, the poll's page, if any.
    /// Returns `state`, the poll's, with a record for each, to be checked once for a reply
    /// posted since its source last read it, and the event that says which they were.
    fn make_room(
        &mut self,
        following: &Arc<Following>,
        recent: &RecentHistory,
        mut state: SlackState,
    ) -> (SlackState, Option<SlackEvent>) {
        let conversation = &self.watch.conversation;
        let limit = following.limit();

        // A peek's sources each make one look, which dropping one could cut short.
        let crowd = if self.watch.pacing.once {
            Crowd::default()
        } else {
            following.find_crowd(|thread_ts| threads::is_off_page(recent, thread_ts))
        };

        if !crowd.read.is_empty() && !self.is_limit_logged {
            tracing::warn!(
                "slack:{conversation}: more old threads than follow_threads.limit, {limit}, so \
                 it drops those quiet for longest"
            );

            self.is_limit_logged = true;
        }

        let dropped: Vec<DroppedThread> = crowd
            .read
            .iter()
            .map(|(thread_ts, newest)| DroppedThread {
                thread_ts: *thread_ts,
                since: *newest,
            })
            .collect();

        for DroppedThread { thread_ts, since } in &dropped {
            following.end(conversation, *thread_ts);

            state.threads.insert(*thread_ts, *since);
            state.unchecked.insert(*thread_ts);
            self.changes
                .ended
                .push(slack::key(conversation, Some(*thread_ts)));
        }

        self.unread_crowd = crowd.unread;

        let id = dropped
            .first()
            .map(|first| format!("{}/{}", first.thread_ts, first.since));

        let event = id.map(|id| SlackEvent::ThreadsDropped {
            id,
            time: Time::now(),
            conversation: conversation.clone(),
            limit,
            threads: dropped,
        });

        (state, event)
    }

    /// Folds the `messages` a poll read into `saved`, returning its events, after its exclude
    /// rules, and the state after them. Messages too old to edit are dropped as of when what
    /// the poll compared them against was fetched: for the top level, `recent`, the shared
    /// page, which can be older than the poll; for a thread, its last replies call, which the
    /// poll can skip.
    fn fold(
        &self,
        saved: &SlackState,
        messages: &[Message],
        recent: &RecentHistory,
    ) -> Update<SlackState, SlackEvent> {
        let compared = match self.watch.thread_ts {
            None => recent.fetched_at,
            Some(_) => self.replies_fetched_at,
        };

        let folding = Folding {
            conversation: &self.watch.conversation,
            edit_window: self.watch.edit_window,
            fetched_at: compared.unwrap_or_else(Time::now),
        };

        let Update { events, state } = state::fold(saved, messages, folding);
        let is_top_level = self.watch.thread_ts.is_none();

        Update {
            state,
            events: events
                .into_iter()
                .filter(|event| !exclude::is_excluded(&self.watch.exclude, event, is_top_level))
                .collect(),
        }
    }

    /// What a poll from `saved` comes to that read `messages` and `recent`, the shared page,
    /// and `folded` the messages in, taking its pace from what it saw. A top level that
    /// discovers threads compares its records against the page, the poll's new messages and
    /// the threads it `checked`, and announces those it finds after the poll's other events,
    /// or follows them. A page that shows messages settles every waiting thread it shows.
    fn apply(
        &mut self,
        saved: &SlackState,
        folded: Update<SlackState, SlackEvent>,
        messages: &[Message],
        recent: &RecentHistory,
        checked: &BTreeMap<Ts, Checked>,
    ) -> Polled<SlackState, SlackEvent> {
        let watch = Arc::clone(&self.watch);

        let waiting: BTreeSet<Ts> = saved
            .unchecked
            .iter()
            .filter(|thread_ts| !checked.contains_key(thread_ts))
            .filter(|thread_ts| {
                recent.messages.is_empty() || threads::is_off_page(recent, **thread_ts)
            })
            .copied()
            .collect();

        let (found, threads) = discover(&watch, saved, messages, recent, checked, &waiting);

        // Only a record says where to check a thread from.
        let unchecked = waiting
            .into_iter()
            .filter(|thread_ts| threads.contains_key(thread_ts))
            .collect();

        let state = SlackState {
            threads,
            unchecked,
            ..folded.state
        };

        let (about_threads, state): (Vec<SlackEvent>, SlackState) = match watch.as_follower() {
            Some(following) => {
                self.start_found(following, found);
                let (state, dropped) = self.make_room(following, recent, state);

                (dropped.into_iter().collect(), state)
            }
            None => (
                found
                    .into_iter()
                    .map(|found| found.announce(&watch.conversation))
                    .collect(),
                state,
            ),
        };

        self.is_in_view = self.is_in_view && pacing::stays_in_view(recent, watch.thread_ts);

        let newest = pacing::newest_ts(recent, self.is_in_view, state.after).time();
        self.interval = watch.pacing.interval(Some(newest), Time::now());

        Polled {
            state,
            events: folded.events.into_iter().chain(about_threads).collect(),
            active_at: Some(newest),
        }
    }

    /// Ends itself, as the source of `thread_ts`, a thread followed as `following` says that
    /// it finds is gone, or is one to leave alone: the run forgets it, and it reports nothing
    /// more. The top level takes the thread for one it has never seen, and passes over the
    /// replies there so far.
    fn leave(
        &mut self,
        following: &Following,
        thread_ts: Ts,
        saved: &SlackState,
    ) -> Polled<SlackState, SlackEvent> {
        let conversation = &self.watch.conversation;

        following.end(conversation, thread_ts);
        self.changes
            .ended
            .push(slack::key(conversation, Some(thread_ts)));

        Polled {
            state: saved.clone(),
            events: Vec::new(),
            active_at: None,
        }
    }

    /// What a poll from `saved` comes to that began at `started` and read `read`, prompted by a
    /// ring if `is_rung`. Its checks of threads wait until any event of its own is saved.
    async fn take_in(
        &mut self,
        saved: &SlackState,
        read: Read,
        is_rung: bool,
        started: Instant,
    ) -> Result<Polled<SlackState, SlackEvent>, SlackError> {
        let Read {
            messages, recent, ..
        } = read;

        let watch = Arc::clone(&self.watch);

        if !is_rung {
            self.warn_of_missed_rings(saved, &messages);
        }

        let messages = match (&watch.doorbell, is_rung) {
            (Some(listener), true) => self.cut_at_skipped(listener, saved, messages, started),
            _ => messages,
        };

        let folded = self.fold(saved, &messages, &recent);

        let sinces = self.find_sinces(saved, &recent, started);
        let mut unchecked: BTreeSet<Ts> = sinces.iter().map(|(ts, _since)| *ts).collect();

        let checked = self
            .check_threads(sinces, !folded.events.is_empty())
            .await?;
        unchecked.retain(|thread_ts| !checked.contains_key(thread_ts));

        let polled = self.apply(saved, folded, &messages, &recent, &checked);

        if let (true, Some(listener)) = (is_rung, &watch.doorbell) {
            self.ringing.count_try(
                listener,
                &watch.conversation,
                &polled.state,
                &checked,
                unchecked,
                started,
            );
        }

        self.ringing.started_at = Some(started);
        self.ringing.ended_at = Some(Instant::now());
        self.ringing.is_prompted = false;
        self.ringing.polled = Some(polled.state.clone());
        self.ringing.checked = checked;

        Ok(polled)
    }

    /// Polls once from `saved`, which the run has saved, so that the rings it answers are
    /// acknowledged first.
    async fn poll_once(
        &mut self,
        saved: &SlackState,
    ) -> Result<Polled<SlackState, SlackEvent>, SlackError> {
        if let Some(listener) = &self.watch.doorbell {
            acknowledge_answered(listener, saved);
        }

        let started = Instant::now();
        let is_rung = self.ringing.is_prompted;

        let watch = Arc::clone(&self.watch);
        let read = self.read(saved, is_rung, started).await?;

        let left_alone = watch.as_followed().filter(|(_thread_ts, following)| {
            read.first
                .as_ref()
                .is_some_and(|first| following.leaves_alone(first, &watch.conversation))
        });

        match left_alone {
            Some((thread_ts, following)) => Ok(self.leave(following, thread_ts, saved)),
            None => self.take_in(saved, read, is_rung, started).await,
        }
    }

    /// What `polled`, a poll from `saved` of the followed thread `thread_ts`, comes to: noted
    /// in `following` for its top level, which reports Slack down for all the threads it
    /// follows, so this source never does. A thread that's gone ends it.
    fn settle_followed(
        &mut self,
        following: &Following,
        thread_ts: Ts,
        saved: &SlackState,
        polled: Result<Polled<SlackState, SlackEvent>, SlackError>,
    ) -> Result<Polled<SlackState, SlackEvent>, PollError> {
        match polled {
            Ok(polled) => {
                following.read(thread_ts, polled.state.after);

                Ok(polled)
            }
            Err(error) if error.is_thread_gone() => {
                tracing::warn!(
                    "slack:{}/{thread_ts}: the thread is gone, so it's no longer followed",
                    self.watch.conversation
                );

                Ok(self.leave(following, thread_ts, saved))
            }
            Err(error) if error.is_outage() => {
                // The top level reads the shared page too, so it finds an outage of that itself.
                if !matches!(error, SlackError::SharedOutage { .. }) {
                    let outage = Fault::new(source::chain(&error), error.reach());

                    following.note_outage(thread_ts, outage);
                }

                Err(PollError::SharedDown {
                    reach: error.reach(),
                    error: Box::new(error),
                })
            }
            Err(error) => {
                following.fail(thread_ts);

                Err(poll_error(error))
            }
        }
    }

    /// Waits until something prompts a poll before its pace has one due: its doorbell, a
    /// check of a thread that has ended, or what the sources of the threads it follows have
    /// read, as far as it's to act on that.
    async fn wait_for_prompt(&mut self) {
        let watch = Arc::clone(&self.watch);
        let set_aside = self.checks.set_aside();

        let threads_changed = async {
            match watch.as_follower() {
                Some(following) => {
                    following
                        .wait_for_change(&self.threads_condition, &self.unread_crowd)
                        .await;
                }
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            biased;

            () = self.ringing.wait(&watch, self.interval, &set_aside) => {}
            () = self.checks.ended() => self.is_check_prompted = true,
            () = threads_changed => {}
        }
    }
}

impl Poller for SlackPoller {
    type State = SlackState;

    type Event = SlackEvent;

    /// Polls once from `saved`. A poll that fails paces the next from its end, as one that
    /// succeeds does, since its doorbell would otherwise prompt one at once.
    async fn poll(
        &mut self,
        saved: &SlackState,
    ) -> Result<Polled<SlackState, SlackEvent>, PollError> {
        self.unread_crowd.clear();

        let polled = self.poll_once(saved).await;
        self.is_check_prompted = false;

        if polled.is_err() {
            self.ringing.note_failed_poll();
        }

        let watch = Arc::clone(&self.watch);

        if let Some(following) = watch.as_follower() {
            self.threads_condition = following.condition();
        }

        match watch.as_followed() {
            Some((thread_ts, following)) => {
                self.settle_followed(following, thread_ts, saved, polled)
            }
            None => polled.map_err(poll_error),
        }
    }

    /// For a top level, by its threads too: those it follows, whose sources never report an
    /// outage themselves, and those that wait for a check. A peek's makes its one look
    /// without them.
    fn condition(&self) -> Condition {
        if self.watch.pacing.once {
            Condition::Working
        } else {
            self.threads_condition.clone().and(self.checks.condition())
        }
    }

    fn changes(&mut self) -> Changes<SlackState> {
        std::mem::take(&mut self.changes)
    }

    /// Acknowledges the rings that the update just saved answers, as 0.x's listener does once
    /// its source is resumed: those its state reaches, and those for the threads its poll
    /// checked and found a reply in.
    fn saved(&mut self) {
        let watch = Arc::clone(&self.watch);

        if let (Some(listener), Some(state)) = (&watch.doorbell, self.ringing.polled.clone()) {
            self.ringing.settle_given_up(listener, &state);
            acknowledge_answered(listener, &state);

            listener.acknowledge_threads(&find_confirmed(listener, &self.ringing.checked));
        }
    }

    fn prompted(&mut self) -> impl Future<Output = ()> + Send {
        self.wait_for_prompt()
    }

    /// The doorbell's safety net while it's up, unless threads wait for a check, which no ring
    /// prompts, and its own pace otherwise.
    fn pace(&self, paced: Duration) -> Duration {
        let is_waiting = self
            .ringing
            .polled
            .as_ref()
            .is_some_and(|state| !state.unchecked.is_subset(self.checks.failed()));

        self.up_doorbell()
            .filter(|_listener| !is_waiting)
            .map_or(paced, |listener| listener.poll_interval())
    }
}

/// The newest `ts` at the top level, or in a thread whose first message is in `recent`, or
/// `None` when `recent` can't tell. An empty conversation starts at the beginning, and Slack
/// can return an empty page while more remain, which tells nothing.
fn latest_on_page(recent: &RecentHistory, thread_ts: Option<Ts>) -> Option<Ts> {
    match thread_ts {
        Some(thread_ts) => recent.find(thread_ts).map(Message::latest_ts),
        None if recent.is_complete && recent.messages.is_empty() => Some(Ts::EPOCH),
        None => recent.messages.last().map(|message| message.ts),
    }
}

/// The state of a source that starts now: just after the newest message already there, with
/// the records it starts from. The position comes from Slack rather than the local clock, so
/// that clock skew can neither skip a message posted just after the start nor report one
/// posted just before it.
async fn fetch_start_state(watch: &Watch) -> Result<SlackState, SlackError> {
    let client = &watch.client;
    let conversation = &watch.conversation;

    let recent = client
        .fetch_recent_history(conversation, watch.pacing.poll_interval / 2, None)
        .await?;

    let latest = match (latest_on_page(&recent, watch.thread_ts), watch.thread_ts) {
        (Some(latest), _) => latest,
        (None, None) => client.fetch_latest_ts(conversation).await?,
        (None, Some(thread_ts)) => {
            client
                .fetch_latest_reply_ts(conversation, thread_ts)
                .await?
        }
    };

    let state = start_records(SlackState::after(latest), watch.discovery.as_ref());

    // Each thread's record comes from the same page as the position, so that a reply posted
    // before the first poll is new to it. A seed keeps its own, which tells what's new since.
    let (_found, mut threads) = discover(
        watch,
        &state,
        &[],
        &recent,
        &BTreeMap::new(),
        &state.unchecked,
    );
    threads.extend(state.threads);

    Ok(SlackState { threads, ..state })
}

/// `state` with the records a source starts from: for one that discovers threads, its own and
/// the seeds, without watched threads, with the seeds' checks pending; and for one that
/// doesn't, none.
fn start_records(state: SlackState, discovery: Option<&Discovery>) -> SlackState {
    match discovery {
        Some(discovery) => SlackState {
            threads: discovery.start(&state.threads),
            unchecked: discovery.start_unchecked(&state.unchecked),
            ..state
        },
        None => SlackState {
            threads: Records::new(),
            unchecked: BTreeSet::new(),
            ..state
        },
    }
}

/// Where a fresh source starts, as [`fetch_start_state`] finds it.
async fn find_start(watch: Arc<Watch>) -> Result<SlackState, PollError> {
    fetch_start_state(&watch).await.map_err(poll_error)
}

/// A Slack source watching `watch`: from `start`, or else from just after the newest message
/// already there, found as it first starts, tried again while Slack is down, and with the
/// records it starts from.
pub fn source(watch: Watch, start: Option<SlackState>) -> Deferred<SlackPoller> {
    let watch = Arc::new(watch);
    let pacing = watch.pacing;

    let start = start.map(|start| start_records(start, watch.discovery.as_ref()));

    let find = {
        let watch = Arc::clone(&watch);

        move || find_start(Arc::clone(&watch))
    };

    let poller = move |_start: &SlackState| SlackPoller::new(watch);

    Deferred::retrying(start, find, poller, pacing)
}

/// The source of the thread `thread_ts` that `top`, a top level, follows as `following` says,
/// from `state` on, with the top level's own settings.
fn follow(
    top: &Watch,
    following: &Arc<Following>,
    thread_ts: Ts,
    state: SlackState,
) -> Started<SlackState> {
    let (is_over, doorbell) = following.start(&top.conversation, thread_ts, state.after);

    let watch = Watch {
        client: Arc::clone(&top.client),
        conversation: top.conversation.clone(),
        thread_ts: Some(thread_ts),
        pacing: top.pacing,
        edit_window: top.edit_window,
        exclude: top.exclude.clone(),
        discovery: None,
        following: Some(Arc::clone(following)),
        followed: BTreeMap::new(),
        doorbell,
    };

    let key = slack::key(&top.conversation, Some(thread_ts));

    let source = Followed {
        key: key.clone(),
        source: source(watch, Some(state.clone())),
        is_over,
    };

    Started {
        key,
        state,
        source: source::erase(slack::TYPE, source),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::driver::Active;
    use crate::pubsub;
    use crate::pubsub::engine::Engine;
    use crate::pubsub::rings;
    use crate::pubsub::rings::RingSource;
    use crate::pubsub::testing::FakePubSub;
    use crate::slack::api::Method;
    use crate::slack::api::SlackApi;
    use crate::slack::follow::FollowThreads;
    use crate::slack::testing;
    use crate::slack::testing::Answers;
    use crate::slack::testing::CONVERSATION;
    use crate::slack::testing::Call;
    use crate::slack::testing::FakeSlack;
    use crate::slack::testing::USER;
    use crate::source::Source;
    use crate::source::Step;

    /// How long a test waits for an update that shouldn't come, in paused time.
    const NOTHING_FOR: Duration = Duration::from_secs(3600);

    /// The fake, and the client its sources share.
    fn fake(page_size: usize) -> (Arc<FakeSlack>, Arc<Client>) {
        let fake = Arc::new(FakeSlack::new(page_size));
        let api: Arc<dyn SlackApi> = fake.clone();

        (fake, Arc::new(Client::new(api)))
    }

    fn watch(client: &Arc<Client>, thread_ts: Option<Ts>, discovery: Option<Discovery>) -> Watch {
        Watch {
            client: Arc::clone(client),
            conversation: CONVERSATION.to_owned(),
            thread_ts,
            pacing: Pacing {
                poll_interval: Duration::from_secs(30),
                active: Some(Active {
                    poll_interval: Duration::from_secs(10),
                    window: Duration::from_secs(600),
                }),
                delay: crate::delay::Delay::default(),
                once: false,
            },
            edit_window: Duration::from_secs(15 * 60),
            exclude: Vec::new(),
            discovery,
            following: None,
            followed: BTreeMap::new(),
            doorbell: None,
        }
    }

    /// The source's next update, saved as a run saves it, or `None` if none comes within
    /// [`NOTHING_FOR`].
    async fn next_update(
        source: &mut Deferred<SlackPoller>,
    ) -> Option<Update<SlackState, SlackEvent>> {
        let step = tokio::time::timeout(NOTHING_FOR, source.next()).await.ok();

        match step.map(|step| step.unwrap()) {
            Some(Step::Update(update)) => {
                source.saved();

                Some(update)
            }
            Some(other) => panic!("not an update: {other:?}"),
            None => None,
        }
    }

    fn methods(calls: &[Call]) -> Vec<Method> {
        calls.iter().map(|call| call.method).collect()
    }

    /// The source's next `count` steps, each update saved as a run saves it.
    async fn steps(
        source: &mut Deferred<SlackPoller>,
        count: usize,
    ) -> Vec<Step<SlackState, SlackEvent>> {
        let mut steps = Vec::new();

        for _ in 0..count {
            let step = source.next().await.unwrap();

            if matches!(step, Step::Update(_)) {
                source.saved();
            }

            steps.push(step);
        }

        steps
    }

    /// The fault of a poll whose call of `method` ran out of retries, its outage another
    /// source's to report if `is_shared`.
    fn fault(method: &str, is_shared: bool) -> Fault {
        Fault {
            error: format!("calling {method}: HTTP 503, after 5 retries"),
            reach: Reach::Reached,
            is_shared,
        }
    }

    /// How the source's polls fail until its next update, and that update.
    async fn faults_until_update(
        source: &mut Deferred<SlackPoller>,
    ) -> (
        Vec<Step<SlackState, SlackEvent>>,
        Update<SlackState, SlackEvent>,
    ) {
        let mut faults = Vec::new();

        loop {
            match source.next().await.unwrap() {
                Step::Update(update) => break (faults, update),
                fault => faults.push(fault),
            }
        }
    }

    /// The events of `step`, which must be an update.
    fn events_of(step: &Step<SlackState, SlackEvent>) -> Vec<String> {
        match step {
            Step::Update(update) => testing::ids(&update.events),
            other => panic!("not an update: {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn next_starts_after_the_newest_message() {
        let (fake, client) = fake(200);
        fake.post(testing::ago(60), None, USER, "deploy?");
        let newest = testing::ago(30);
        fake.post(newest, None, USER, "done");
        let mut source = source(watch(&client, None, None), None);

        let start = next_update(&mut source).await.unwrap();

        assert_eq!(start, Update::checkpoint(SlackState::after(newest)));
    }

    #[tokio::test(start_paused = true)]
    async fn next_starts_once_slack_is_back_reporting_it_down_meanwhile() {
        let (fake, client) = fake(200);
        let newest = testing::ago(30);
        fake.post(newest, None, USER, "deploy?");
        fake.fail(2);
        let mut source = source(watch(&client, None, None), None);
        let started = Instant::now();

        let steps = steps(&mut source, 3).await;

        assert_eq!(steps[0], Step::Down(fault("conversations.history", false)));
        assert_eq!(
            steps[1],
            Step::Failing(fault("conversations.history", true))
        );
        assert_eq!(
            steps[2],
            Step::Update(Update::checkpoint(SlackState::after(newest)))
        );
        assert_eq!(started.elapsed(), Duration::from_secs(60));
    }

    #[tokio::test(start_paused = true)]
    async fn next_reports_the_shared_page_down_once_for_its_conversation() {
        let (fake, client) = fake(200);
        let thread_ts = testing::ago(3600);
        let reply = testing::ago(3500);
        fake.post(thread_ts, None, USER, "deploy?");
        fake.post(reply, Some(thread_ts), USER, "on it");
        let mut top = source(
            watch(&client, None, None),
            Some(SlackState::after(thread_ts)),
        );
        let mut thread = source(
            watch(&client, Some(thread_ts), None),
            Some(SlackState::after(reply)),
        );
        next_update(&mut top).await.unwrap();
        next_update(&mut thread).await.unwrap();
        let (posted, replied) = (testing::ago(10), testing::ago(5));
        fake.post(posted, None, USER, "deployed");
        fake.post(replied, Some(thread_ts), USER, "done");
        fake.fail(3);

        let polls = async {
            tokio::join!(
                faults_until_update(&mut top),
                faults_until_update(&mut thread)
            )
        };
        let ((top_faults, found), (thread_faults, answered)) =
            tokio::time::timeout(NOTHING_FOR, polls).await.unwrap();

        let (own, shared): (Vec<_>, Vec<_>) = top_faults
            .into_iter()
            .chain(thread_faults)
            .partition(|step| matches!(step, Step::Down(_)));
        assert_eq!(own, [Step::Down(fault("conversations.history", false))]);
        assert!(shared.len() >= 2);
        assert!(
            shared
                .iter()
                .all(|step| *step == Step::Failing(fault("conversations.history", true)))
        );
        assert_eq!(testing::ids(&found.events), [posted.to_string()]);
        assert_eq!(testing::ids(&answered.events), [replied.to_string()]);
    }

    #[tokio::test(start_paused = true)]
    async fn next_reports_a_threads_own_replies_down_as_its_own() {
        let (fake, client) = fake(200);
        let thread_ts = testing::ago(3600);
        let after = testing::ago(3500);
        fake.post(thread_ts, None, USER, "deploy?");
        fake.post(after, Some(thread_ts), USER, "on it");
        let mut thread = source(
            watch(&client, Some(thread_ts), None),
            Some(SlackState::after(after)),
        );
        next_update(&mut thread).await.unwrap();
        let reply = testing::ago(10);
        fake.post(reply, Some(thread_ts), USER, "done");
        client
            .fetch_recent_history(CONVERSATION, Duration::from_secs(15), None)
            .await
            .unwrap();
        fake.fail(1);

        let steps = steps(&mut thread, 2).await;

        assert_eq!(steps[0], Step::Down(fault("conversations.replies", false)));
        assert_eq!(events_of(&steps[1]), [reply.to_string()]);
    }

    #[tokio::test(start_paused = true)]
    async fn next_starts_a_thread_after_its_newest_reply_or_its_first_message() {
        let (fake, client) = fake(200);
        let (replied, quiet) = (testing::ago(300), testing::ago(200));
        let reply = testing::ago(100);
        fake.post(replied, None, USER, "deploy?");
        fake.post(quiet, None, USER, "lunch?");
        fake.post(reply, Some(replied), USER, "on it");
        let mut replied_source = source(watch(&client, Some(replied), None), None);
        let mut quiet_source = source(watch(&client, Some(quiet), None), None);

        let replied_start = next_update(&mut replied_source).await.unwrap();
        let quiet_start = next_update(&mut quiet_source).await.unwrap();

        assert_eq!(replied_start.state.after, reply);
        assert_eq!(quiet_start.state.after, quiet);
    }

    #[tokio::test(start_paused = true)]
    async fn next_starts_an_empty_conversation_at_the_beginning() {
        let (_fake, client) = fake(200);
        let mut source = source(watch(&client, None, None), None);

        let start = next_update(&mut source).await.unwrap();

        assert_eq!(start.state.after, Ts::EPOCH);
    }

    #[tokio::test(start_paused = true)]
    async fn next_reports_new_messages_oldest_first_reading_back_past_the_page() {
        let (fake, client) = fake(2);
        let after = testing::ago(600);
        let posted: Vec<Ts> = [500, 400, 300].into_iter().map(testing::ago).collect();
        fake.post(after, None, USER, "deploy?");

        for ts in &posted {
            fake.post(*ts, None, USER, "on it");
        }

        let mut source = source(watch(&client, None, None), Some(SlackState::after(after)));
        next_update(&mut source).await.unwrap();

        let update = next_update(&mut source).await.unwrap();

        let expected: Vec<String> = posted.iter().map(Ts::to_string).collect();

        assert_eq!(testing::ids(&update.events), expected);
        assert_eq!(update.state.after, posted[2]);
        assert!(next_update(&mut source).await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn next_shares_one_page_and_makes_no_calls_for_idle_threads() {
        let (fake, client) = fake(200);
        let thread_ts = testing::ago(3600);
        let reply = testing::ago(3500);
        fake.post(thread_ts, None, USER, "deploy?");
        fake.post(reply, Some(thread_ts), USER, "on it");
        let mut top = source(
            watch(&client, None, None),
            Some(SlackState::after(thread_ts)),
        );
        let mut thread = source(
            watch(&client, Some(thread_ts), None),
            Some(SlackState::after(reply)),
        );
        next_update(&mut top).await.unwrap();
        next_update(&mut thread).await.unwrap();

        let polls = async { tokio::join!(top.next(), thread.next()) };
        let polled = tokio::time::timeout(Duration::from_secs(1), polls).await;

        assert!(polled.is_err());
        assert_eq!(methods(&fake.take_calls()), [Method::History]);
    }

    #[tokio::test(start_paused = true)]
    async fn next_reads_a_thread_with_a_new_reply() {
        let (fake, client) = fake(200);
        let thread_ts = testing::ago(3600);
        let after = testing::ago(3500);
        fake.post(thread_ts, None, USER, "deploy?");
        fake.post(after, Some(thread_ts), USER, "on it");
        let mut source = source(
            watch(&client, Some(thread_ts), None),
            Some(SlackState::after(after)),
        );
        next_update(&mut source).await.unwrap();
        let reply = testing::ago(10);
        fake.post(reply, Some(thread_ts), USER, "done");

        let update = next_update(&mut source).await.unwrap();

        assert_eq!(testing::ids(&update.events), [reply.to_string()]);
        assert_eq!(
            methods(&fake.take_calls()),
            [Method::History, Method::Replies]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn next_reads_a_thread_out_of_view_on_its_own() {
        let (fake, client) = fake(2);
        let thread_ts = testing::ago(3600);
        fake.post(thread_ts, None, USER, "deploy?");
        fake.post(testing::ago(3500), None, USER, "lunch?");
        fake.post(testing::ago(3400), None, USER, "coffee?");
        let mut source = source(
            watch(&client, Some(thread_ts), None),
            Some(SlackState::after(thread_ts)),
        );
        next_update(&mut source).await.unwrap();
        let first = testing::ago(20);
        fake.post(first, Some(thread_ts), USER, "on it");
        next_update(&mut source).await.unwrap();
        fake.take_calls();
        let second = testing::ago(10);
        fake.post(second, Some(thread_ts), USER, "done");

        let update = next_update(&mut source).await.unwrap();

        assert_eq!(testing::ids(&update.events), [second.to_string()]);
        assert_eq!(methods(&fake.take_calls()), [Method::Replies]);
    }

    /// How long after one update a top level's next comes, polling a conversation whose
    /// newest message was posted `seconds` ago.
    async fn pace_after(seconds: u64) -> Duration {
        let (fake, client) = fake(200);
        let after = testing::ago(seconds);
        fake.post(after, None, USER, "deploy?");
        let mut source = source(watch(&client, None, None), Some(SlackState::after(after)));
        next_update(&mut source).await.unwrap();
        let first = testing::ago(seconds.saturating_sub(1));
        fake.post(first, None, USER, "on it");
        next_update(&mut source).await.unwrap();
        fake.post(testing::ago(seconds.saturating_sub(2)), None, USER, "done");

        let started = Instant::now();
        next_update(&mut source).await.unwrap();

        started.elapsed()
    }

    #[tokio::test(start_paused = true)]
    async fn next_polls_faster_while_the_conversation_is_active() {
        assert_eq!(pace_after(60).await, Duration::from_secs(10));
        assert_eq!(pace_after(3600).await, Duration::from_secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn next_reports_an_edit_once_and_drops_messages_too_old_to_edit() {
        let (fake, client) = fake(200);
        let (old, young) = (testing::ago(20 * 60), testing::ago(60));
        fake.post(old, None, USER, "deploy?");
        fake.post(young, None, USER, "on it");
        let state = SlackState {
            after: young,
            reported: BTreeMap::from([(old, None), (young, None)]),
            ..SlackState::default()
        };
        let mut source = source(watch(&client, None, None), Some(state));
        next_update(&mut source).await.unwrap();
        let edited_ts = testing::ago(5);
        fake.edit(young, None, edited_ts);

        let update = next_update(&mut source).await.unwrap();
        let again = next_update(&mut source).await;

        assert_eq!(
            testing::ids(&update.events),
            [format!("{young}@{edited_ts}")]
        );
        assert_eq!(
            update.state.reported,
            BTreeMap::from([(young, Some(edited_ts))])
        );
        assert!(again.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn next_reads_a_threads_reported_replies_once_per_poll_interval() {
        let (fake, client) = fake(200);
        let thread_ts = testing::ago(3600);
        let reply = testing::ago(60);
        fake.post(thread_ts, None, USER, "deploy?");
        fake.post(reply, Some(thread_ts), USER, "on it");
        let state = SlackState {
            after: reply,
            reported: BTreeMap::from([(reply, None)]),
            ..SlackState::default()
        };
        let mut source = source(watch(&client, Some(thread_ts), None), Some(state));
        next_update(&mut source).await.unwrap();
        let edited_ts = testing::ago(5);
        fake.edit(reply, Some(thread_ts), edited_ts);
        let update = next_update(&mut source).await.unwrap();
        let first_calls = fake.take_calls();
        let edited_again = testing::ago(1);
        fake.edit(reply, Some(thread_ts), edited_again);

        let started = Instant::now();
        let later = next_update(&mut source).await.unwrap();

        let replies = first_calls
            .iter()
            .find(|call| call.method == Method::Replies)
            .unwrap();
        let later_calls = fake.take_calls();

        assert_eq!(
            testing::ids(&update.events),
            [format!("{reply}@{edited_ts}")]
        );
        assert_eq!(replies.param("inclusive"), Some("true"));
        assert_eq!(replies.param("oldest"), Some(reply.to_string().as_str()));
        assert_eq!(
            testing::ids(&later.events),
            [format!("{reply}@{edited_again}")]
        );
        assert_eq!(started.elapsed(), Duration::from_secs(30));
        assert_eq!(
            methods(&later_calls),
            [
                Method::History,
                Method::History,
                Method::History,
                Method::Replies
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn next_skips_excluded_messages_but_advances_past_them() {
        let (fake, client) = fake(200);
        let after = testing::ago(600);
        fake.post(after, None, USER, "deploy?");
        let mut excluding = watch(&client, None, None);
        excluding.exclude =
            vec![serde_json::from_value(serde_json::json!({"user": "U0123BOT"})).unwrap()];
        let mut source = source(excluding, Some(SlackState::after(after)));
        next_update(&mut source).await.unwrap();
        let own = testing::ago(20);
        fake.post(own, None, "U0123BOT", "[bot] on it");

        let update = next_update(&mut source).await.unwrap();

        assert!(update.events.is_empty());
        assert_eq!(update.state.after, own);
    }

    #[tokio::test(start_paused = true)]
    async fn next_skips_excluded_edits_but_never_excluded_announcements() {
        let (fake, client) = fake(200);
        let (started, edited) = (testing::ago(3600), testing::ago(60));
        fake.post(started, None, "U0123BOT", "[bot] deploying 2.4.1");
        fake.post(edited, None, "U0123BOT", "[bot] deployed");
        let mut excluding = watch(&client, None, discovering(&[], &[]));
        excluding.exclude =
            vec![serde_json::from_value(serde_json::json!({"user": "U0123BOT"})).unwrap()];
        let state = SlackState {
            after: edited,
            reported: BTreeMap::from([(edited, None)]),
            threads: BTreeMap::from([(started, started)]),
            ..SlackState::default()
        };
        let mut source = source(excluding, Some(state));
        next_update(&mut source).await.unwrap();
        let reply = testing::ago(20);
        let edited_ts = testing::ago(5);
        fake.post(reply, Some(started), USER, "staging looks good");
        fake.edit(edited, None, edited_ts);

        let update = next_update(&mut source).await.unwrap();

        assert_eq!(testing::ids(&update.events), [format!("{started}/{reply}")]);
        assert_eq!(update.state.reported.get(&edited), Some(&Some(edited_ts)));
    }

    #[tokio::test(start_paused = true)]
    async fn next_makes_one_poll_in_one_pass_mode() {
        let (fake, client) = fake(200);
        let after = testing::ago(600);
        fake.post(after, None, USER, "deploy?");
        let mut once = watch(&client, None, None);
        once.pacing.once = true;
        let mut source = source(once, Some(SlackState::after(after)));
        next_update(&mut source).await.unwrap();

        let done = source.next().await.unwrap();

        assert_eq!(done, Step::Done);
    }

    fn discovering(watched: &[Ts], seeds: &[(Ts, Ts)]) -> Option<Discovery> {
        Some(Discovery {
            watched: watched.iter().copied().collect(),
            seeds: seeds.iter().copied().collect(),
        })
    }

    #[tokio::test(start_paused = true)]
    async fn next_announces_a_reply_once_and_never_in_a_watched_thread() {
        let (fake, client) = fake(200);
        let (unwatched, watched) = (testing::ago(3600), testing::ago(3500));
        fake.post(unwatched, None, USER, "deploy?");
        fake.post(watched, None, USER, "lunch?");
        let mut source = source(
            watch(&client, None, discovering(&[watched], &[])),
            Some(SlackState::after(watched)),
        );
        next_update(&mut source).await.unwrap();
        next_update(&mut source).await.unwrap();
        let reply = testing::ago(20);
        fake.post(reply, Some(unwatched), USER, "on it");
        fake.post(testing::ago(10), Some(watched), USER, "sure");

        let update = next_update(&mut source).await.unwrap();
        let again = next_update(&mut source).await;

        assert_eq!(
            testing::ids(&update.events),
            [format!("{unwatched}/{reply}")]
        );
        assert_eq!(update.state.threads, BTreeMap::from([(unwatched, reply)]));
        assert!(again.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn next_announces_a_reply_posted_between_the_start_and_the_first_poll() {
        for is_same_run in [true, false] {
            let (fake, client) = fake(200);
            let thread_ts = testing::ago(3600);
            fake.post(thread_ts, None, USER, "deploy?");
            fake.post(testing::ago(3500), Some(thread_ts), USER, "which one?");
            let watching = || watch(&client, None, discovering(&[], &[]));
            let mut first = source(watching(), None);
            let start = next_update(&mut first).await.unwrap().state;

            let mut polling = if is_same_run {
                first
            } else {
                let mut later = source(watching(), Some(start));
                next_update(&mut later).await.unwrap();

                later
            };

            // Long enough for the poll to read a page of its own.
            tokio::time::advance(Duration::from_secs(60)).await;
            let reply = testing::ago(10);
            fake.post(reply, Some(thread_ts), USER, "on it");
            let update = next_update(&mut polling).await.unwrap();

            assert_eq!(
                testing::ids(&update.events),
                [format!("{thread_ts}/{reply}")]
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn next_checks_a_seed_off_the_page_once() {
        let (fake, client) = fake(2);
        let thread_ts = testing::ago(3600);
        let seeded = testing::ago(3500);
        fake.post(thread_ts, None, USER, "deploy?");
        fake.post(seeded, Some(thread_ts), USER, "on it");
        fake.post(testing::ago(3400), None, USER, "lunch?");
        fake.post(testing::ago(3300), None, USER, "coffee?");
        let reply = testing::ago(20);
        fake.post(reply, Some(thread_ts), USER, "done");
        let mut source = source(
            watch(&client, None, discovering(&[], &[(thread_ts, seeded)])),
            Some(SlackState::after(testing::ago(3300))),
        );

        let start = next_update(&mut source).await.unwrap();
        let update = next_update(&mut source).await.unwrap();
        fake.take_calls();
        let again = next_update(&mut source).await;

        assert_eq!(start.state.unchecked, BTreeSet::from([thread_ts]));
        assert_eq!(
            testing::ids(&update.events),
            [format!("{thread_ts}/{reply}")]
        );
        assert!(update.state.unchecked.is_empty());
        assert_eq!(update.state.threads.get(&thread_ts), Some(&reply));
        assert!(again.is_none());
        assert!(
            fake.take_calls()
                .iter()
                .all(|call| call.method == Method::History)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn next_delivers_a_channels_messages_before_it_checks_a_thread() {
        let (fake, client) = fake(2);
        let (thread_ts, seeded) = (testing::ago(3600), testing::ago(3500));
        let read = testing::ago(3300);
        fake.post(thread_ts, None, USER, "deploy?");
        fake.post(seeded, Some(thread_ts), USER, "on it");
        fake.post(testing::ago(3400), None, USER, "lunch?");
        fake.post(read, None, USER, "coffee?");
        let mut source = source(
            watch(&client, None, discovering(&[], &[(thread_ts, seeded)])),
            Some(SlackState::after(read)),
        );
        next_update(&mut source).await.unwrap();
        let posted = testing::ago(5);
        fake.post(posted, None, USER, "tea?");
        fake.answer_replies(Answers::Down);
        fake.take_calls();

        let started = Instant::now();
        let update = next_update(&mut source).await.unwrap();

        assert_eq!(testing::ids(&update.events), [posted.to_string()]);
        assert_eq!(update.state.after, posted);
        assert_eq!(update.state.unchecked, BTreeSet::from([thread_ts]));
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(methods(&fake.take_calls()), [Method::History]);
    }

    /// A check that Slack keeps waiting: its retries go on for half a minute.
    #[tokio::test(start_paused = true)]
    async fn next_delivers_a_channels_messages_while_a_check_of_a_thread_goes_on() {
        let (fake, client) = fake(2);
        let (thread_ts, seeded) = (testing::ago(3600), testing::ago(3500));
        let read = testing::ago(300);
        fake.post(thread_ts, None, USER, "deploy?");
        fake.post(seeded, Some(thread_ts), USER, "on it");
        fake.post(testing::ago(400), None, USER, "lunch?");
        fake.post(read, None, USER, "coffee?");
        fake.answer_replies(Answers::Down);
        let mut source = source(
            watch(&client, None, discovering(&[], &[(thread_ts, seeded)])),
            Some(SlackState::after(read)),
        );
        next_update(&mut source).await.unwrap();

        // The first poll records the page's threads, and leaves the check it started going on.
        let started = Instant::now();
        let recorded = next_update(&mut source).await.unwrap();
        let posted = testing::ago(5);
        fake.post(posted, None, USER, "tea?");
        let update = next_update(&mut source).await.unwrap();

        assert!(recorded.events.is_empty());
        assert_eq!(recorded.state.unchecked, BTreeSet::from([thread_ts]));
        assert_eq!(testing::ids(&update.events), [posted.to_string()]);
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[tokio::test(start_paused = true)]
    async fn next_drops_the_records_of_a_source_that_doesnt_discover() {
        let (_fake, client) = fake(200);
        let thread_ts = testing::ts("1785600000.000100");
        let state = SlackState {
            threads: BTreeMap::from([(thread_ts, thread_ts)]),
            unchecked: BTreeSet::from([thread_ts]),
            ..SlackState::after(thread_ts)
        };
        let mut source = source(watch(&client, None, None), Some(state));

        let start = next_update(&mut source).await.unwrap();

        assert_eq!(start, Update::checkpoint(SlackState::after(thread_ts)));
    }

    /// A doorbell on a fake subscription whose safety net is `safety_net`, and the fake.
    async fn doorbell_with(safety_net: Duration) -> (Arc<FakePubSub>, RingSource) {
        let pubsub = FakePubSub::new();
        let (engine, _outages) = Engine::new(pubsub.clone());
        let ring_source = RingSource::new(
            &engine,
            pubsub::testing::SUBSCRIPTION,
            pubsub::testing::TOPIC,
            safety_net,
        );

        (pubsub, ring_source)
    }

    /// A top level on `client` that follows threads as `settings` say, from `after`, and goes
    /// on following each of `followed`, a thread and the newest message read in it.
    fn follower(
        client: &Arc<Client>,
        settings: serde_json::Value,
        after: Ts,
        followed: &[(Ts, Ts)],
    ) -> Deferred<SlackPoller> {
        let settings: FollowThreads = serde_json::from_value(settings).unwrap();

        source(
            Watch {
                following: Some(Arc::new(Following::new(&settings, None))),
                followed: followed
                    .iter()
                    .map(|(thread_ts, after)| (*thread_ts, SlackState::after(*after)))
                    .collect(),
                ..watch(client, None, discovering(&[], &[]))
            },
            Some(SlackState::after(after)),
        )
    }

    /// The `id` of each event in the followed thread's next update, past any reads that fail
    /// first, saved as a run saves it, or `None` once it's over, or if none comes within
    /// [`NOTHING_FOR`].
    async fn next_ids(thread: &mut Started<SlackState>) -> Option<Vec<String>> {
        let settling = async {
            loop {
                match thread.source.next().await.unwrap() {
                    Step::Failing(_) => {}
                    step => break step,
                }
            }
        };

        match tokio::time::timeout(NOTHING_FOR, settling).await.ok()? {
            Step::Update(update) => {
                thread.source.saved();

                let ids = update.events.iter().map(|event| event["id"].as_str());

                Some(ids.map(|id| id.unwrap().to_owned()).collect())
            }
            Step::Done => None,
            other => panic!("neither an update nor over: {other:?}"),
        }
    }

    fn key_of(thread_ts: Ts) -> String {
        slack::key(CONVERSATION, Some(thread_ts))
    }

    #[tokio::test(start_paused = true)]
    async fn next_follows_a_thread_from_where_its_announcement_would_start() {
        let (fake, client) = fake(200);
        let (thread_ts, old) = (testing::ago(3600), testing::ago(3500));
        fake.post(thread_ts, None, USER, "deploy?");
        fake.post(old, Some(thread_ts), USER, "on it");
        let mut top = follower(&client, serde_json::json!({}), thread_ts, &[]);
        next_update(&mut top).await.unwrap();
        next_update(&mut top).await.unwrap();
        let replies = [testing::ago(20), testing::ago(10)];
        for reply in replies {
            fake.post(reply, Some(thread_ts), USER, "done");
        }

        let update = next_update(&mut top).await.unwrap();
        let mut started = top.changes().started;
        let start = next_ids(&mut started[0]).await;
        let read = next_ids(&mut started[0]).await;
        let after = next_update(&mut top).await;

        assert!(update.events.is_empty());
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].key, key_of(thread_ts));
        assert_eq!(started[0].state, SlackState::after(old));
        assert_eq!(start, Some(Vec::new()));
        assert_eq!(read, Some(replies.map(|reply| reply.to_string()).to_vec()));
        assert!(after.is_none_or(|update| update.events.is_empty()));
        assert!(top.changes().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn next_follows_a_thread_once_that_a_poll_shows_with_two_newest_replies() {
        let (fake, client) = fake(2);
        let before = testing::ago(3600);
        let (first, second, third) = (testing::ago(50), testing::ago(40), testing::ago(30));
        fake.post(before, None, USER, "deploy?");
        let mut top = follower(&client, serde_json::json!({}), before, &[]);
        next_update(&mut top).await.unwrap();
        for ts in [first, second, third] {
            fake.post(ts, None, USER, "deployed");
        }
        fake.post(testing::ago(20), Some(second), USER, "thanks");

        // The poll shares this page, and reads the messages it lacks after one more reply.
        client
            .fetch_recent_history(CONVERSATION, Duration::from_secs(15), None)
            .await
            .unwrap();
        fake.post(testing::ago(10), Some(second), USER, "well done");
        next_update(&mut top).await.unwrap();
        let started = top.changes().started;

        assert_eq!(started.len(), 1);
        assert_eq!(started[0].state, SlackState::after(second));
    }

    #[tokio::test(start_paused = true)]
    async fn next_drops_the_quietest_past_the_limit_and_follows_it_again_for_a_late_reply() {
        let (fake, client) = fake(2);
        let (quieter, livelier) = (testing::ago(3600), testing::ago(3500));
        let (quieter_after, livelier_after) = (testing::ago(3400), testing::ago(3300));
        let newest = testing::ago(3100);
        fake.post(quieter, None, USER, "deploy?");
        fake.post(livelier, None, USER, "lunch?");
        fake.post(quieter_after, Some(quieter), USER, "on it");
        fake.post(livelier_after, Some(livelier), USER, "at noon");
        fake.post(testing::ago(3200), None, USER, "coffee?");
        fake.post(newest, None, USER, "tea?");
        let mut top = follower(
            &client,
            serde_json::json!({"limit": 1}),
            newest,
            &[(quieter, quieter_after), (livelier, livelier_after)],
        );
        next_update(&mut top).await.unwrap();
        let mut followed = top.changes().started;

        // Each source starts, and reads its thread once.
        for thread in &mut followed {
            next_ids(thread).await.unwrap();
            tokio::time::timeout(Duration::from_secs(1), thread.source.next())
                .await
                .unwrap_err();
        }
        fake.post(testing::ago(5), Some(quieter), USER, "done");
        let dropped = next_update(&mut top).await.unwrap();
        let ended = top.changes().ended;
        let is_over = matches!(followed[0].source.next().await, Ok(Step::Done));
        next_update(&mut top).await.unwrap();
        let again = top.changes().started;

        assert_eq!(ended, [key_of(quieter)]);
        assert_eq!(dropped.state.threads.get(&quieter), Some(&quieter_after));
        assert!(is_over);
        assert_eq!(again[0].key, key_of(quieter));
        assert_eq!(again[0].state, SlackState::after(quieter_after));
    }

    #[tokio::test(start_paused = true)]
    async fn next_ends_a_followed_thread_thats_deleted_without_an_event() {
        let (fake, client) = fake(200);
        let (thread_ts, reply) = (testing::ago(3600), testing::ago(3500));
        fake.post(thread_ts, None, USER, "deploy?");
        fake.post(reply, Some(thread_ts), USER, "on it");
        let mut top = follower(
            &client,
            serde_json::json!({}),
            thread_ts,
            &[(thread_ts, reply)],
        );
        next_update(&mut top).await.unwrap();
        let mut thread = top.changes().started.remove(0);
        next_ids(&mut thread).await.unwrap();
        fake.delete_thread(thread_ts);

        let left = next_ids(&mut thread).await;
        let ended = thread.source.changes().ended;
        let after = next_ids(&mut thread).await;
        let found = next_update(&mut top).await;

        assert_eq!(left, Some(Vec::new()));
        assert_eq!(ended, [key_of(thread_ts)]);
        assert_eq!(after, None);
        assert!(found.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn next_leaves_an_excluded_thread_alone_and_ends_one_followed_before() {
        let (fake, client) = fake(200);
        let (thread_ts, followed_ts) = (testing::ago(3600), testing::ago(3500));
        let followed_after = testing::ago(3400);
        fake.post(thread_ts, None, "U0STANDUP", "standup");
        fake.post(followed_ts, None, "U0STANDUP", "standup");
        fake.post(followed_after, Some(followed_ts), USER, "here");
        let mut top = follower(
            &client,
            serde_json::json!({"exclude": [{"user": "U0STANDUP"}]}),
            followed_ts,
            &[(followed_ts, followed_after)],
        );
        next_update(&mut top).await.unwrap();
        let mut thread = top.changes().started.remove(0);
        next_ids(&mut thread).await.unwrap();
        fake.post(testing::ago(10), Some(thread_ts), USER, "here too");
        fake.post(testing::ago(5), Some(followed_ts), USER, "me too");

        let left = next_ids(&mut thread).await;
        let ended = thread.source.changes().ended;
        let mut events = 0;
        let mut started = 0;
        while let Some(update) = next_update(&mut top).await {
            events += update.events.len();
            started += top.changes().started.len();
        }

        assert_eq!(left, Some(Vec::new()));
        assert_eq!(ended, [key_of(followed_ts)]);
        assert_eq!((events, started), (0, 0));
    }

    /// A top level following one thread with a new reply, both sources started, and the reply.
    async fn follow_one(
        fake: &FakeSlack,
        client: &Arc<Client>,
    ) -> (Deferred<SlackPoller>, Started<SlackState>, Ts) {
        let (thread_ts, after) = (testing::ago(3600), testing::ago(3500));
        let reply = testing::ago(5);
        fake.post(thread_ts, None, USER, "deploy?");
        fake.post(after, Some(thread_ts), USER, "on it");
        let followed = [(thread_ts, after)];
        let mut top = follower(client, serde_json::json!({}), thread_ts, &followed);
        next_update(&mut top).await.unwrap();
        let mut thread = top.changes().started.remove(0);
        next_ids(&mut thread).await.unwrap();
        fake.post(reply, Some(thread_ts), USER, "done");

        (top, thread, reply)
    }

    #[tokio::test(start_paused = true)]
    async fn next_reports_the_page_down_for_a_followed_thread_that_finds_it_first() {
        let (fake, client) = fake(200);
        let (mut top, mut thread, reply) = follow_one(&fake, &client).await;
        fake.fail(2);

        let (read, down) = tokio::join!(next_ids(&mut thread), top.next());

        assert_eq!(
            down.unwrap(),
            Step::Down(Fault::new(
                "calling conversations.history: HTTP 503, after 5 retries".to_owned(),
                Reach::Reached,
            ))
        );
        assert_eq!(read, Some(vec![reply.to_string()]));
    }

    #[tokio::test(start_paused = true)]
    async fn next_reports_a_followed_threads_own_replies_down_as_the_top_levels() {
        let (fake, client) = fake(200);
        let (mut top, mut thread, reply) = follow_one(&fake, &client).await;
        client
            .fetch_recent_history(CONVERSATION, Duration::from_secs(15), None)
            .await
            .unwrap();
        fake.fail(1);

        let reporting = tokio::time::timeout(NOTHING_FOR, top.next());
        let (read, down) = tokio::join!(next_ids(&mut thread), reporting);

        assert_eq!(
            down.unwrap().unwrap(),
            Step::Down(Fault::new(
                "calling conversations.replies: HTTP 503, after 5 retries".to_owned(),
                Reach::Reached,
            ))
        );
        assert_eq!(read, Some(vec![reply.to_string()]));
    }

    /// A doorbell on a fake subscription, and the fake.
    async fn doorbell() -> (Arc<FakePubSub>, RingSource) {
        doorbell_with(rings::DEFAULT_SAFETY_NET).await
    }

    /// Rings `ts` at the top level, for an edit at `edited` if given, returning the ack ID of
    /// its delivery.
    fn ring_edit(pubsub: &FakePubSub, ts: Ts, edited: Option<Ts>) -> String {
        let ts = ts.to_string();
        let edited = edited.map(|edited| edited.to_string());

        let mut attributes = vec![
            ("botwatch", "1"),
            ("type", "slack"),
            ("conversation", CONVERSATION),
            ("ts", ts.as_str()),
        ];
        attributes.extend(edited.as_deref().map(|edited| ("edited", edited)));

        let message_id = pubsub.publish(b"", &attributes);

        format!(
            "ack-{}",
            message_id.parse::<u64>().unwrap() - 17_284_711_290_000
        )
    }

    /// Rings `ts` at the top level, returning the ack ID of its delivery.
    fn ring(pubsub: &FakePubSub, ts: Ts) -> String {
        ring_edit(pubsub, ts, None)
    }

    /// A top-level source on `client` rung through `ring_source`, from `start` if given.
    fn rung_source(
        client: &Arc<Client>,
        ring_source: &RingSource,
        start: Option<SlackState>,
    ) -> Deferred<SlackPoller> {
        let listener = ring_source.listen(CONVERSATION, None, false);

        source(
            Watch {
                doorbell: Some(listener),
                ..watch(client, None, None)
            },
            start,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn next_polls_on_a_ring_and_acknowledges_it_once_saved() {
        let (slack, client) = fake(200);
        let (pubsub, ring_source) = doorbell().await;
        let listener = ring_source.listen(CONVERSATION, None, false);
        ring_source.open().await;
        let mut source = source(
            Watch {
                doorbell: Some(listener),
                ..watch(&client, None, None)
            },
            None,
        );
        next_update(&mut source).await;
        let _idle = tokio::time::timeout(Duration::from_secs(5), source.next()).await;

        let posted = testing::ago(0);
        slack.post(posted, None, USER, "deploy done");
        let ack_id = ring(&pubsub, posted);
        let started = Instant::now();
        let rung = next_update(&mut source).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;

        assert_eq!(rung.state.after, posted);
        assert!(started.elapsed() < Duration::from_secs(30));
        assert_eq!(pubsub.state().acked, [ack_id]);
    }

    /// `count` old threads on `fake`, each with a reply after the one that the seeds returned
    /// for them say has been read, and newer than any, two messages that fill a page of two,
    /// the last of which is returned too.
    fn leave_page(fake: &FakeSlack, count: u64) -> (Vec<(Ts, Ts)>, Ts) {
        let first = |number: u64| testing::ago(9000 - number * 100);
        let seeds: Vec<(Ts, Ts)> = (0..count)
            .map(|number| (first(number), testing::ago(4000 - number * 100)))
            .collect();

        for (thread_ts, _read) in &seeds {
            fake.post(*thread_ts, None, USER, "deploy?");
        }

        for (number, (thread_ts, read)) in (0..).zip(&seeds) {
            fake.post(*read, Some(*thread_ts), USER, "on it");
            fake.post(
                testing::ago(2000 - number * 100),
                Some(*thread_ts),
                USER,
                "done",
            );
        }

        let newest = testing::ago(300);
        fake.post(testing::ago(400), None, USER, "lunch?");
        fake.post(newest, None, USER, "coffee?");

        (seeds, newest)
    }

    /// The threads that `events` announce.
    fn announced(events: &[SlackEvent]) -> Vec<Ts> {
        events
            .iter()
            .filter_map(|event| match event {
                SlackEvent::ThreadActive { thread_ts, .. } => Some(*thread_ts),
                _ => None,
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn next_checks_first_the_threads_it_has_failed_to_check_least() {
        let (fake, client) = fake(2);
        let (seeds, newest) = leave_page(&fake, 6);
        let threads: Vec<Ts> = seeds.iter().map(|(thread_ts, _read)| *thread_ts).collect();
        for thread_ts in &threads[..3] {
            fake.answer_thread(*thread_ts, Answers::Down);
        }
        fake.answer_replies(Answers::Down);
        let mut source = source(
            watch(&client, None, discovering(&[], &seeds)),
            Some(SlackState::after(newest)),
        );
        next_update(&mut source).await.unwrap();

        // Every thread's check fails at least once, and then only the oldest three's do.
        let mut found = BTreeSet::new();
        let started = Instant::now();

        while started.elapsed() < Duration::from_secs(600) && found.len() < 3 {
            fake.answer_replies(if started.elapsed() < Duration::from_secs(120) {
                Answers::Down
            } else {
                Answers::Usual
            });

            if let Ok(Step::Update(update)) = source.next().await {
                source.saved();
                found.extend(announced(&update.events));
            }
        }

        assert_eq!(found, threads[3..].iter().copied().collect());
        assert!(started.elapsed() < Duration::from_secs(240));
    }

    /// The answer about the channel's one thread doesn't come in all this time. The channel is
    /// asked to say so again as a run asks a source that works: 5 minutes after it last did.
    #[tokio::test(start_paused = true)]
    async fn next_says_it_reached_slack_while_a_thread_is_unread_without_another_call() {
        let mut calls = Vec::new();
        let mut said_at = Vec::new();

        for is_asked in [false, true] {
            let (fake, client) = fake(2);
            let (seeds, newest) = leave_page(&fake, 1);
            fake.answer_thread(seeds[0].0, Answers::Late(2 * NOTHING_FOR));
            let mut source = source(
                watch(&client, None, discovering(&[], &seeds)),
                Some(SlackState::after(newest)),
            );
            next_update(&mut source).await.unwrap();
            let started = Instant::now();

            let watching = async {
                let mut from = started;

                loop {
                    if is_asked {
                        source.follow(from);
                    }

                    match source.next().await.unwrap() {
                        Step::Update(_) => source.saved(),
                        step => {
                            assert_eq!(step, Step::Reached);

                            said_at.push(started.elapsed());
                            from = Instant::now() + Duration::from_secs(300);
                        }
                    }
                }
            };

            let ended = tokio::time::timeout(NOTHING_FOR, watching).await;

            assert!(ended.is_err());
            calls.push(methods(&fake.take_calls()));
        }

        let gaps: Vec<Duration> = said_at.windows(2).map(|pair| pair[1] - pair[0]).collect();

        assert!(said_at[0] < Duration::from_secs(60), "{said_at:?}");
        assert!(gaps.len() >= 8, "{said_at:?}");
        assert!(
            gaps.iter().all(|gap| *gap <= Duration::from_secs(400)),
            "{said_at:?}"
        );
        assert_eq!(calls[0], calls[1]);
    }

    #[tokio::test(start_paused = true)]
    async fn next_leaves_a_thread_whose_check_is_refused_for_the_next_run() {
        let (fake, client) = fake(2);
        let (seeds, newest) = leave_page(&fake, 1);
        let refused = seeds[0].0;
        fake.answer_thread(refused, Answers::Refused);
        let run = |state: SlackState, seeds: &[(Ts, Ts)]| {
            source(watch(&client, None, discovering(&[], seeds)), Some(state))
        };
        let mut first = run(SlackState::after(newest), &seeds);
        first.follow(Instant::now());
        let start = next_update(&mut first).await.unwrap();

        // The channel works, and nothing is left to wait for.
        let up = first.next().await.unwrap();
        let recorded = next_update(&mut first).await.unwrap();
        let more = next_update(&mut first).await;
        let calls = methods(&fake.take_calls());
        fake.answer_thread(refused, Answers::Usual);
        let mut second = run(recorded.state.clone(), &[]);
        next_update(&mut second).await.unwrap();
        let checked = next_update(&mut second).await.unwrap();

        let checks = calls.iter().filter(|call| **call == Method::Replies);

        assert_eq!(start.state.unchecked, BTreeSet::from([refused]));
        assert_eq!(up, Step::Up);
        assert_eq!(recorded.state.unchecked, BTreeSet::from([refused]));
        assert_eq!(more, None);
        assert_eq!(checks.count(), 1);
        assert_eq!(announced(&checked.events), [refused]);
        assert!(checked.state.unchecked.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn next_leaves_a_ring_for_a_thread_whose_check_is_refused_for_the_next_run() {
        let (slack, client) = fake(2);
        let (seeds, newest) = leave_page(&slack, 1);
        let thread_ts = seeds[0].0;
        slack.answer_thread(thread_ts, Answers::Refused);
        let (pubsub, ring_source) = doorbell().await;
        let listener = ring_source.listen(CONVERSATION, None, true);
        ring_source.open().await;
        let mut source = source(
            Watch {
                doorbell: Some(listener),
                ..watch(&client, None, discovering(&[], &seeds))
            },
            Some(SlackState::after(newest)),
        );
        next_update(&mut source).await.unwrap();

        pubsub.publish(
            b"",
            &[
                ("botwatch", "1"),
                ("type", "slack"),
                ("conversation", CONVERSATION),
                ("ts", &testing::ago(0).to_string()),
                ("thread_ts", &thread_ts.to_string()),
            ],
        );
        while next_update(&mut source).await.is_some() {}
        let calls = methods(&slack.take_calls());

        // Past its start, only the safety net polls.
        let checks = calls.iter().filter(|call| **call == Method::Replies);
        assert_eq!(checks.count(), 1);
        assert!(calls.len() < 20, "{}", calls.len());
        assert!(pubsub.state().acked.is_empty());
    }

    /// How many polls a top level makes in ten minutes of an outage of everything that begins
    /// while it checks a thread, up to a thousand. It follows the threads it finds if
    /// `is_following`, or else announces them.
    async fn count_polls_in_an_outage(is_following: bool) -> usize {
        let (fake, client) = fake(2);
        let (seeds, newest) = leave_page(&fake, 1);
        fake.answer_replies(Answers::Down);
        let following = Arc::new(Following::new(&FollowThreads::default(), None));
        let mut source = source(
            Watch {
                following: is_following.then_some(following),
                ..watch(&client, None, discovering(&[], &seeds))
            },
            Some(SlackState::after(newest)),
        );
        next_update(&mut source).await.unwrap();
        next_update(&mut source).await.unwrap();
        fake.fail(usize::MAX);

        let started = Instant::now();
        let mut polls = 0;

        while started.elapsed() < Duration::from_secs(600) && polls < 1000 {
            source.next().await.unwrap();
            polls += 1;
        }

        polls
    }

    #[tokio::test(start_paused = true)]
    async fn next_keeps_its_pace_in_an_outage_that_begins_during_a_check() {
        let discovering = count_polls_in_an_outage(false).await;
        let following = count_polls_in_an_outage(true).await;

        // It polls every 10 s, and once more as the check ends.
        assert!((55..=62).contains(&discovering), "{discovering}");
        assert!((55..=62).contains(&following), "{following}");
    }

    #[tokio::test(start_paused = true)]
    async fn next_follows_a_thread_dropped_at_the_limit_again_on_a_ring_for_a_reply() {
        let (slack, client) = fake(2);
        let (quieter, livelier) = (testing::ago(3600), testing::ago(3500));
        let (quieter_after, livelier_after) = (testing::ago(3400), testing::ago(3300));
        let newest = testing::ago(3100);
        slack.post(quieter, None, USER, "deploy?");
        slack.post(livelier, None, USER, "lunch?");
        slack.post(quieter_after, Some(quieter), USER, "on it");
        slack.post(livelier_after, Some(livelier), USER, "at noon");
        slack.post(testing::ago(3200), None, USER, "coffee?");
        slack.post(newest, None, USER, "tea?");
        let (pubsub, ring_source) = doorbell().await;
        let listener = ring_source.listen(CONVERSATION, None, true);
        ring_source.open().await;
        let limit: FollowThreads = serde_json::from_value(serde_json::json!({"limit": 1})).unwrap();
        let mut top = source(
            Watch {
                following: Some(Arc::new(Following::new(&limit, Some(ring_source)))),
                followed: [(quieter, quieter_after), (livelier, livelier_after)]
                    .map(|(thread_ts, after)| (thread_ts, SlackState::after(after)))
                    .into(),
                doorbell: Some(listener),
                ..watch(&client, None, discovering(&[], &[]))
            },
            Some(SlackState::after(newest)),
        );
        next_update(&mut top).await.unwrap();
        let mut followed = top.changes().started;
        for thread in &mut followed {
            next_ids(thread).await.unwrap();
            tokio::time::timeout(Duration::from_secs(1), thread.source.next())
                .await
                .unwrap_err();
        }
        next_update(&mut top).await.unwrap();
        let ended = top.changes().ended;

        // The run goes on, and someone answers in the thread that made room.
        let reply = testing::ago(5);
        slack.post(reply, Some(quieter), USER, "done");
        pubsub.publish(
            b"",
            &[
                ("botwatch", "1"),
                ("type", "slack"),
                ("conversation", CONVERSATION),
                ("ts", &reply.to_string()),
                ("thread_ts", &quieter.to_string()),
            ],
        );
        let rung_at = Instant::now();
        next_update(&mut top).await.unwrap();
        let mut again = top.changes().started;
        next_ids(&mut again[0]).await.unwrap();
        let read = next_ids(&mut again[0]).await;

        assert_eq!(ended, [key_of(quieter)]);
        assert_eq!(again[0].key, key_of(quieter));
        assert_eq!(read, Some(vec![reply.to_string()]));
        assert!(rung_at.elapsed() < Duration::from_secs(15));
    }

    #[tokio::test(start_paused = true)]
    async fn next_gives_up_on_a_ring_no_poll_answers() {
        let (_slack, client) = fake(200);
        let (pubsub, ring_source) = doorbell().await;
        let listener = ring_source.listen(CONVERSATION, None, false);
        ring_source.open().await;
        let mut source = source(
            Watch {
                doorbell: Some(listener),
                ..watch(&client, None, None)
            },
            None,
        );
        next_update(&mut source).await;

        let ack_id = ring(&pubsub, testing::ago(0));
        let _polling = tokio::time::timeout(Duration::from_secs(60), source.next()).await;

        assert_eq!(pubsub.state().acked, [ack_id]);
    }

    #[tokio::test(start_paused = true)]
    async fn prompted_waits_after_a_failed_poll_with_the_doorbell_up() {
        let (slack, client) = fake(200);
        let (_pubsub, ring_source) = doorbell().await;
        let listener = ring_source.listen(CONVERSATION, None, false);
        ring_source.open().await;
        let mut poller = SlackPoller::new(Arc::new(Watch {
            doorbell: Some(listener),
            ..watch(&client, None, None)
        }));
        slack.fail(1);

        let polled = poller.poll(&SlackState::after(testing::ago(60))).await;
        let prompted = tokio::time::timeout(Duration::from_secs(60), poller.prompted()).await;

        assert!(matches!(polled, Err(PollError::Down { .. })));
        assert!(prompted.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn next_polls_at_its_pace_while_slack_is_down_with_the_doorbell_up() {
        let (slack, client) = fake(200);
        let (_pubsub, ring_source) = doorbell().await;
        ring_source.open().await;
        let after = testing::ago(600);
        slack.post(after, None, USER, "deploy?");
        let mut source = rung_source(&client, &ring_source, Some(SlackState::after(after)));
        next_update(&mut source).await.unwrap();
        let posted = testing::ago(0);
        slack.post(posted, None, USER, "deployed");
        slack.fail(3);

        let down = source.next().await.unwrap();
        let started = Instant::now();
        let (_faults, update) = faults_until_update(&mut source).await;

        assert_eq!(down, Step::Down(fault("conversations.history", false)));
        assert_eq!(testing::ids(&update.events), [posted.to_string()]);
        assert_eq!(started.elapsed(), rings::DEFAULT_SAFETY_NET * 3);
        assert_eq!(slack.take_calls().len(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn next_keeps_its_pace_in_an_outage_that_begins_as_it_retries_a_ring() {
        let (slack, client) = fake(200);
        let (pubsub, ring_source) = doorbell().await;
        let after = testing::ago(600);
        slack.post(after, None, USER, "deploy?");
        ring_source.open().await;
        let mut source = rung_source(&client, &ring_source, Some(SlackState::after(after)));
        next_update(&mut source).await.unwrap();
        let _idle = tokio::time::timeout(Duration::from_secs(5), source.next()).await;

        // The first poll it prompts doesn't show it, and then nothing can be read.
        slack.take_calls();
        ring(&pubsub, testing::ago(0));

        while slack.take_calls().is_empty() {
            let _polled = tokio::time::timeout(Duration::from_millis(100), source.next()).await;
        }

        slack.fail(usize::MAX);
        let started = Instant::now();
        let mut polls = 0;

        while started.elapsed() < Duration::from_secs(600) && polls < 1000 {
            source.next().await.unwrap();
            polls += 1;
        }

        // It polls every 10 s, after one last retry.
        assert!((55..=62).contains(&polls), "{polls}");
    }

    #[tokio::test(start_paused = true)]
    async fn pace_is_the_doorbells_safety_net_while_it_is_up() {
        let (_slack, client) = fake(200);
        let (_pubsub, ring_source) = doorbell().await;
        let listener = ring_source.listen(CONVERSATION, None, false);
        let poller = SlackPoller::new(Arc::new(Watch {
            doorbell: Some(listener),
            ..watch(&client, None, None)
        }));

        let down = poller.pace(Duration::from_secs(30));
        ring_source.open().await;
        let up = poller.pace(Duration::from_secs(30));

        assert_eq!(down, Duration::from_secs(30));
        assert_eq!(up, rings::DEFAULT_SAFETY_NET);
    }

    /// Waits up to a minute for `ring_source`, reopening with backoff, to come back up, and
    /// then for its source's poll on coming up.
    async fn wait_until_up(ring_source: &RingSource, source: &mut Deferred<SlackPoller>) {
        let came_up = tokio::time::timeout(Duration::from_secs(60), async {
            while !ring_source.is_up() {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        })
        .await;

        assert!(came_up.is_ok(), "the doorbell is still down");

        let _polled = tokio::time::timeout(Duration::from_secs(5), source.next()).await;
    }

    #[tokio::test(start_paused = true)]
    async fn next_polls_at_its_own_pace_while_the_doorbell_is_down_and_on_rings_once_back() {
        let (slack, client) = fake(200);
        let (pubsub, ring_source) = doorbell().await;
        let mut source = rung_source(&client, &ring_source, None);
        ring_source.open().await;
        next_update(&mut source).await;
        let _idle = tokio::time::timeout(Duration::from_secs(5), source.next()).await;

        let unrung = testing::ago(1);
        slack.post(unrung, None, USER, "deploy done");
        pubsub.state().failing = true;
        let failing_at = Instant::now();
        let caught = next_update(&mut source).await.unwrap();
        let caught_after = failing_at.elapsed();
        pubsub.state().failing = false;
        wait_until_up(&ring_source, &mut source).await;
        let rung = testing::ago(0);
        slack.post(rung, None, USER, "rolled back");
        ring(&pubsub, rung);
        let rung_at = Instant::now();
        let answered = next_update(&mut source).await.unwrap();

        assert_eq!(testing::ids(&caught.events), [unrung.to_string()]);
        assert!(
            caught_after > pubsub::engine::DOWN_AFTER,
            "{caught_after:?}"
        );
        assert!(caught_after < rings::DEFAULT_SAFETY_NET, "{caught_after:?}");
        assert_eq!(testing::ids(&answered.events), [rung.to_string()]);
        assert!(rung_at.elapsed() < Duration::from_secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn next_reads_a_rung_edit_off_the_page_on_its_own() {
        let (slack, client) = fake(2);
        let (pubsub, ring_source) = doorbell().await;
        let edited = testing::ago(600);
        slack.post(edited, None, USER, "deploy?");
        slack.post(testing::ago(500), None, USER, "lunch?");
        slack.post(testing::ago(400), None, USER, "tacos");
        let newest = testing::ago(300);
        slack.post(newest, None, USER, "done");
        let start = SlackState {
            reported: BTreeMap::from([(edited, None)]),
            ..SlackState::after(newest)
        };
        let mut source = rung_source(&client, &ring_source, Some(start));
        ring_source.open().await;
        next_update(&mut source).await;
        let _idle = tokio::time::timeout(Duration::from_secs(5), source.next()).await;
        slack.take_calls();

        let edited_at = testing::ago(0);
        slack.edit(edited, None, edited_at);
        let ack_id = ring_edit(&pubsub, edited, Some(edited_at));
        let rung = next_update(&mut source).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;

        let fetched = slack
            .take_calls()
            .into_iter()
            .any(|call| call.param("latest") == Some(edited.to_string().as_str()));
        assert!(matches!(
            &rung.events[..],
            [SlackEvent::MessageEdited { .. }]
        ));
        assert_eq!(rung.state.reported[&edited], Some(edited_at));
        assert!(fetched);
        assert_eq!(pubsub.state().acked, [ack_id]);
    }

    #[tokio::test(start_paused = true)]
    async fn next_applies_a_rung_poll_only_up_to_an_announcement_it_skips() {
        let (slack, client) = fake(200);
        let (pubsub, ring_source) = doorbell().await;
        slack.post(testing::ago(600), None, USER, "deploy?");
        let mut source = rung_source(&client, &ring_source, None);
        ring_source.open().await;
        next_update(&mut source).await;
        let _idle = tokio::time::timeout(Duration::from_secs(5), source.next()).await;

        let (announced, later) = (testing::ago(2), testing::ago(1));
        slack.post(later, None, USER, "and done");
        ring(&pubsub, announced);
        let trailing = tokio::time::timeout(Duration::from_secs(7), source.next()).await;
        slack.post(announced, None, USER, "deploying");
        let caught_up = next_update(&mut source).await.unwrap();

        let posted: Vec<Ts> = caught_up
            .events
            .iter()
            .filter_map(|event| match event {
                SlackEvent::MessagePosted { message, .. } => Some(message.ts),
                _ => None,
            })
            .collect();
        assert!(trailing.is_err());
        assert_eq!(posted, [announced, later]);
        assert_eq!(caught_up.state.after, later);
    }

    #[tokio::test(start_paused = true)]
    async fn next_takes_a_ring_due_with_the_safety_net_as_the_ring() {
        let (slack, client) = fake(200);
        let (pubsub, ring_source) = doorbell_with(Duration::from_secs(10)).await;
        slack.post(testing::ago(600), None, USER, "deploy?");
        let mut source = rung_source(&client, &ring_source, None);
        ring_source.open().await;
        next_update(&mut source).await;
        let _first = tokio::time::timeout(Duration::from_millis(1), source.next()).await;

        let (announced, later) = (testing::ago(2), testing::ago(1));
        slack.post(later, None, USER, "and done");
        ring(&pubsub, announced);
        let due = tokio::time::timeout(Duration::from_millis(10_500), source.next()).await;

        assert!(
            due.is_err(),
            "the safety net's poll applied what the ring's holds back"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn next_gives_up_on_a_ring_once_the_last_tries_update_is_saved() {
        let (slack, client) = fake(200);
        let (pubsub, ring_source) = doorbell().await;
        let edited = testing::ago(60);
        slack.post(edited, None, USER, "deploy?");
        let start = SlackState {
            reported: BTreeMap::from([(edited, None)]),
            ..SlackState::after(edited)
        };
        let mut source = rung_source(&client, &ring_source, Some(start));
        ring_source.open().await;
        next_update(&mut source).await;
        let _idle = tokio::time::timeout(Duration::from_secs(5), source.next()).await;

        let ack_id = ring_edit(&pubsub, edited, Some(testing::ago(0)));
        slack.post(testing::ago(0), None, USER, "first");
        next_update(&mut source).await.unwrap();
        let _retrying = tokio::time::timeout(Duration::from_millis(6_500), source.next()).await;
        slack.post(testing::ago(0), None, USER, "second");
        let last = tokio::time::timeout(Duration::from_secs(60), source.next()).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        let before = pubsub.state().acked.clone();
        source.saved();
        tokio::time::sleep(Duration::from_millis(1)).await;

        assert!(matches!(last, Ok(Ok(Step::Update(_)))));
        assert_eq!(before, Vec::<String>::new());
        assert_eq!(pubsub.state().acked, [ack_id]);
    }
}
