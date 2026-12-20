//! The Slack poller, which polls a conversation's top level or one thread, reading the shared
//! page wherever it can, and the source that starts it just after Slack's newest message.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use crate::driver::Deferred;
use crate::driver::Pacing;
use crate::driver::PollError;
use crate::driver::Polled;
use crate::driver::Poller;
use crate::pubsub::rings::Listener;
use crate::pubsub::rings::Ring;
use crate::slack::api::Client;
use crate::slack::api::Message;
use crate::slack::api::RecentHistory;
use crate::slack::api::SlackError;
use crate::slack::events::SlackEvent;
use crate::slack::exclude;
use crate::slack::exclude::ExcludeRule;
use crate::slack::pacing;
use crate::slack::state;
use crate::slack::state::Folding;
use crate::slack::state::SlackState;
use crate::slack::threads;
use crate::slack::threads::Checked;
use crate::slack::threads::Discovery;
use crate::slack::threads::Records;
use crate::slack::threads::Shown;
use crate::slack::ts::Ts;
use crate::source::SourceError;
use crate::time::Time;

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

    /// For a top level that discovers threads, the threads with sources of their own, and
    /// its seeds.
    pub discovery: Option<Discovery>,

    /// Its doorbell's listener for its view, if it has one.
    pub doorbell: Option<Listener>,
}

/// What thread discovery makes of a poll from `saved`: its announcements, and the records
/// after them. A source that doesn't discover threads makes none, and keeps its records.
fn discover(
    watch: &Watch,
    saved: &SlackState,
    messages: &[Message],
    recent: &RecentHistory,
    checked: &BTreeMap<Ts, Checked>,
) -> (Vec<SlackEvent>, Records) {
    match &watch.discovery {
        Some(discovery) => {
            let shown = Shown {
                recent,
                conversation: &watch.conversation,
                after: saved.after,
                new_messages: messages
                    .iter()
                    .filter(|message| message.ts > saved.after)
                    .collect(),
                watched: &discovery.watched,
                checked,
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

/// The rings among `rings` for a thread whose check in `checked` showed a reply after its
/// position, which they all come after, so that its announcement answers them.
fn find_confirmed(rings: Vec<Ring>, checked: &BTreeMap<Ts, Checked>) -> Vec<Ring> {
    rings
        .into_iter()
        .filter(|ring| {
            ring.thread_ts
                .and_then(|thread_ts| checked.get(&thread_ts))
                .is_some_and(|checked| checked.newest().is_some())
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

/// Whether `listener` has a ring heard before `heard_before`, if given, that `state` and the
/// threads it `checked` haven't answered: a new message's, an edit's to a message in
/// `reported`, or an unwatched thread's.
fn is_unanswered(
    listener: &Listener,
    state: &SlackState,
    checked: &BTreeMap<Ts, Checked>,
    heard_before: Option<Instant>,
) -> bool {
    let threads = listener.rung_threads(heard_before);
    let recorded = find_recorded(threads.clone(), &state.threads);
    let confirmed = find_confirmed(threads.clone(), checked);

    !listener.announced(state.after, heard_before).is_empty()
        || !listener
            .rung_edits(state.after, &state.reported, heard_before)
            .is_empty()
        || threads
            .iter()
            .any(|ring| !recorded.contains(ring) && !confirmed.contains(ring))
}

/// How a source stands with its doorbell.
#[derive(Default)]
struct Ringing {
    /// When its last poll began, and ended.
    started_at: Option<Instant>,
    ended_at: Option<Instant>,

    /// When a ring last prompted a poll, which only a page fetched since then answers.
    rung_at: Option<Instant>,

    /// How many polls a ring prompted in a row haven't shown what was rung before the first
    /// of them began, and when it began.
    tries: usize,
    trying_since: Option<Instant>,

    /// The state its last poll made, which its update, once saved, answers rings with, and the
    /// threads that poll checked.
    polled: Option<SlackState>,
    checked: BTreeMap<Ts, Checked>,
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
}

impl SlackPoller {
    fn new(watch: Arc<Watch>) -> Self {
        Self {
            interval: watch.pacing.poll_interval,
            watch,
            is_in_view: true,
            replies_at: None,
            replies_fetched_at: None,
            ringing: Ringing::default(),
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
    /// while that's up, and then no older than the doorbell's coming up, since nothing rang
    /// for what came before, or than the ring that prompted it.
    fn max_age(&self) -> Duration {
        match self.up_doorbell() {
            Some(listener) => {
                let since = |at: Option<Instant>| at.map(|at| at.elapsed());

                [
                    Some(listener.poll_interval() / 2),
                    since(listener.up_at()),
                    since(self.ringing.rung_at),
                ]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or_default()
            }
            None => self.interval / 2,
        }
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

    /// Counts a try at answering what `listener` rang before `started`, when a poll it
    /// prompted began, by whether `polled` and the threads it `checked` answer it, and after
    /// the last try, gives up on it, acknowledging what was rung before the first.
    fn count_try(
        &mut self,
        listener: &Listener,
        polled: &SlackState,
        checked: &BTreeMap<Ts, Checked>,
        started: Instant,
    ) {
        if is_unanswered(listener, polled, checked, Some(started)) {
            self.ringing.tries += 1;
            let since = *self.ringing.trying_since.get_or_insert(started);

            if self.ringing.tries > RETRY_DELAYS.len() {
                tracing::warn!(
                    "slack:{}: no poll showed what its doorbell rang",
                    self.watch.conversation
                );

                listener.acknowledge(polled.after, &polled.reported, Some(since));
                listener.acknowledge_threads(&listener.rung_threads(Some(since)));

                self.ringing.tries = 0;
                self.ringing.trying_since = None;
            }
        } else {
            self.ringing.tries = 0;
            self.ringing.trying_since = None;
        }
    }

    /// How long after its last poll a ring may prompt the next: the active poll interval, or
    /// while it retries what a doorbell rang, the retry's delay.
    fn ring_wait(&self) -> Duration {
        let active = self
            .watch
            .pacing
            .active
            .map_or(Duration::ZERO, |active| active.poll_interval);

        match self.ringing.tries.checked_sub(1) {
            Some(retry) => RETRY_DELAYS[retry.min(RETRY_DELAYS.len() - 1)],
            None => active,
        }
    }

    /// Waits until its doorbell prompts a poll: once it has come up after the last poll
    /// began, since nothing rang for what came before; once something rung waits, no sooner
    /// than [`Self::ring_wait`] after the last poll; or, while it's down, once its own pace
    /// has one due. Without a doorbell, never.
    async fn wait_for_doorbell(&mut self) {
        let watch = Arc::clone(&self.watch);

        match &watch.doorbell {
            None => std::future::pending::<()>().await,
            Some(listener) => loop {
                if let Some(state) = &self.ringing.polled {
                    acknowledge_answered(listener, state);
                }

                let now = Instant::now();
                let is_up = listener.is_up();
                let ended = self.ringing.ended_at.unwrap_or(now);

                let came_up = is_up
                    && listener.up_at().is_some_and(|up_at| {
                        self.ringing
                            .started_at
                            .is_none_or(|started| started < up_at)
                    });

                let is_rung = is_up
                    && self.ringing.polled.as_ref().is_some_and(|state| {
                        is_unanswered(listener, state, &BTreeMap::new(), None)
                    });

                let earliest = ended + self.ring_wait();
                let own_due = ended + self.interval;

                if came_up || (is_rung && now >= earliest) || (!is_up && now >= own_due) {
                    self.ringing.rung_at = is_rung.then_some(now);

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

    /// The top level's messages after `saved.after`, read straight from `recent` when it
    /// reaches back far enough, and those in `saved.reported` that `recent` shows.
    async fn read_top_level(
        &self,
        saved: &SlackState,
        recent: &RecentHistory,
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

        Ok(messages)
    }

    /// A thread's replies after `saved.after`, and those in its `reported`, by one
    /// `conversations.replies` call from the oldest reported, inclusively. It calls when
    /// `recent` doesn't show the thread's first message without a reply after `after`, and,
    /// while anything is reported, when it hasn't called within its poll interval, which
    /// catches an edit.
    async fn read_thread(
        &mut self,
        saved: &SlackState,
        recent: &RecentHistory,
        thread_ts: Ts,
    ) -> Result<Vec<Message>, SlackError> {
        let now = Instant::now();
        let safety_net = self.watch.pacing.poll_interval;

        let has_new = recent
            .find(thread_ts)
            .is_none_or(|first| first.latest_ts() > saved.after);

        let checks_edits = !saved.reported.is_empty()
            && self
                .replies_at
                .is_none_or(|at| now.duration_since(at) >= safety_net);

        let messages = if has_new || checks_edits {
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
            Vec::new()
        };

        Ok(messages)
    }

    /// One poll's messages, those after `saved.after` and those in its `reported` that it
    /// read, and the shared page it read: nothing, for a thread out of view of it.
    async fn read(
        &mut self,
        saved: &SlackState,
    ) -> Result<(Vec<Message>, Arc<RecentHistory>), SlackError> {
        let recent = if self.is_in_view {
            // The sources reading one page see the same activity, so they poll in near step,
            // and half an interval is enough for them to share each call.
            self.watch
                .client
                .fetch_recent_history(&self.watch.conversation, self.max_age())
                .await?
        } else {
            Arc::new(RecentHistory::OUT_OF_VIEW)
        };

        let messages = match self.watch.thread_ts {
            None => self.read_top_level(saved, &recent).await?,
            Some(thread_ts) => self.read_thread(saved, &recent, thread_ts).await?,
        };

        Ok((messages, recent))
    }

    /// Checks each seed still unchecked that `recent`, the poll's page, finds off it, with
    /// one `conversations.replies` call each.
    async fn check_threads(
        &self,
        saved: &SlackState,
        recent: &RecentHistory,
        started: Instant,
    ) -> Result<BTreeMap<Ts, Checked>, SlackError> {
        let rings = self
            .up_doorbell()
            .map(|listener| listener.rung_threads(Some(started)))
            .unwrap_or_default();

        let sinces = if self.watch.discovery.is_some() {
            let mut sinces = find_rung_sinces(&rings, &saved.threads, recent);
            sinces.extend(threads::sinces(&saved.threads, recent, &saved.unchecked));

            sinces
        } else {
            Records::new()
        };

        threads::check(&self.watch.client, &self.watch.conversation, &sinces).await
    }

    /// Folds a poll into `saved`, returning its events, after its exclude rules, and the
    /// state after them, and taking its pace from what it saw. A top level that discovers
    /// threads compares its records against the page, the poll's new messages and the threads
    /// it `checked`, and its announcements follow the poll's other events. A page that shows
    /// messages settles every seed still unchecked. Messages too old to edit are dropped as of
    /// when what the poll compared them against was fetched: for the top level, the shared
    /// page, which can be older than the poll; for a thread, its last replies call, which the
    /// poll can skip.
    fn apply(
        &mut self,
        saved: &SlackState,
        messages: &[Message],
        recent: &RecentHistory,
        checked: &BTreeMap<Ts, Checked>,
    ) -> Polled<SlackState, SlackEvent> {
        let watch = Arc::clone(&self.watch);

        let compared = match watch.thread_ts {
            None => recent.fetched_at,
            Some(_) => self.replies_fetched_at,
        };

        let folding = Folding {
            conversation: &watch.conversation,
            edit_window: watch.edit_window,
            fetched_at: compared.unwrap_or_else(Time::now),
        };

        let folded = state::fold(saved, messages, folding);
        let (announcements, threads) = discover(&watch, saved, messages, recent, checked);

        let unchecked = if recent.messages.is_empty() {
            saved.unchecked.clone()
        } else {
            BTreeSet::new()
        };

        let state = SlackState {
            threads,
            unchecked,
            ..folded.state
        };

        self.is_in_view = self.is_in_view && pacing::stays_in_view(recent, watch.thread_ts);

        let newest = pacing::newest_ts(recent, self.is_in_view, state.after).time();
        self.interval = watch.pacing.interval(Some(newest), Time::now());

        let events = folded
            .events
            .into_iter()
            .filter(|event| !exclude::is_excluded(&watch.exclude, event))
            .chain(announcements)
            .collect();

        Polled {
            state,
            events,
            active_at: Some(newest),
        }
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
        let is_rung = self.ringing.rung_at.is_some();

        let (messages, recent) = self.read(saved).await?;

        if !is_rung {
            self.warn_of_missed_rings(saved, &messages);
        }

        let checked = self.check_threads(saved, &recent, started).await?;
        let polled = self.apply(saved, &messages, &recent, &checked);

        let watch = Arc::clone(&self.watch);

        if let (true, Some(listener)) = (is_rung, &watch.doorbell) {
            self.count_try(listener, &polled.state, &checked, started);
        }

        self.ringing.started_at = Some(started);
        self.ringing.ended_at = Some(Instant::now());
        self.ringing.rung_at = None;
        self.ringing.polled = Some(polled.state.clone());
        self.ringing.checked = checked;

        Ok(polled)
    }
}

impl Poller for SlackPoller {
    type State = SlackState;

    type Event = SlackEvent;

    async fn poll(
        &mut self,
        saved: &SlackState,
    ) -> Result<Polled<SlackState, SlackEvent>, PollError> {
        self.poll_once(saved)
            .await
            .map_err(|error| PollError::Fatal(Box::new(error)))
    }

    /// Acknowledges the rings that the update just saved answers, as 0.x's listener does once
    /// its source is resumed: those its state reaches, and those for the threads its poll
    /// checked and found a reply in.
    fn saved(&mut self) {
        if let (Some(listener), Some(state)) = (&self.watch.doorbell, &self.ringing.polled) {
            acknowledge_answered(listener, state);

            let rings = listener.rung_threads(self.ringing.started_at);
            listener.acknowledge_threads(&find_confirmed(rings, &self.ringing.checked));
        }
    }

    fn prompted(&mut self) -> impl Future<Output = ()> + Send {
        self.wait_for_doorbell()
    }

    /// The doorbell's safety net while it's up, and its own pace otherwise.
    fn pace(&self, paced: Duration) -> Duration {
        self.up_doorbell()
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

/// The state of a source that starts now: just after the newest message already there. The
/// position comes from Slack rather than the local clock, so that clock skew can neither skip
/// a message posted just after the start nor report one posted just before it.
async fn fetch_start_state(watch: &Watch) -> Result<SlackState, SlackError> {
    let client = &watch.client;
    let conversation = &watch.conversation;

    let recent = client
        .fetch_recent_history(conversation, watch.pacing.poll_interval / 2)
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

    Ok(SlackState::after(latest))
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

/// Where a fresh source starts: just after the newest message already there, with the
/// records it starts from.
async fn find_start(watch: Arc<Watch>) -> Result<SlackState, SourceError> {
    let state = fetch_start_state(&watch)
        .await
        .map_err(|error| SourceError::Failed(Box::new(error)))?;

    Ok(start_records(state, watch.discovery.as_ref()))
}

/// A Slack source watching `watch`: from `start`, or else from just after the newest message
/// already there, found as it first starts, and with the records it starts from.
pub fn source(watch: Watch, start: Option<SlackState>) -> Deferred<SlackPoller> {
    let watch = Arc::new(watch);
    let pacing = watch.pacing;

    let start = start.map(|start| start_records(start, watch.discovery.as_ref()));
    let find = find_start(Arc::clone(&watch));
    let poller = move |_start: &SlackState| SlackPoller::new(watch);

    Deferred::new(start, find, poller, pacing)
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
    use crate::slack::testing;
    use crate::slack::testing::CONVERSATION;
    use crate::slack::testing::Call;
    use crate::slack::testing::FakeSlack;
    use crate::slack::testing::USER;
    use crate::source::Source;
    use crate::source::Step;
    use crate::source::Update;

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

    /// A doorbell on a fake subscription, open, and the fake.
    async fn doorbell() -> (Arc<FakePubSub>, RingSource) {
        let pubsub = FakePubSub::new();
        let (engine, _outages) = Engine::new(pubsub.clone());
        let ring_source = RingSource::new(
            &engine,
            pubsub::testing::SUBSCRIPTION,
            None,
            rings::DEFAULT_SAFETY_NET,
        );

        (pubsub, ring_source)
    }

    /// Rings `ts` at the top level, returning the ack ID of its delivery.
    fn ring(pubsub: &FakePubSub, ts: Ts) -> String {
        let ts = ts.to_string();
        let message_id = pubsub.publish(
            b"",
            &[
                ("botwatch", "1"),
                ("type", "slack"),
                ("conversation", CONVERSATION),
                ("ts", &ts),
            ],
        );

        format!(
            "ack-{}",
            message_id.parse::<u64>().unwrap() - 17_284_711_290_000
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
}
