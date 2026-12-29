//! The design spec "with `follow_threads`, no reply is lost or repeated", as a property test: a
//! Slack channel posted to at random, while a caller runs botwatch again and again, some runs
//! killed, some of them rounds of a wait, which may be cut short, and changes the config
//! between them. In some cases every thread is on the channel's
//! newest page. In others the page is tiny, so that threads scroll off it and more are
//! followed than the limit allows, with a doorbell to ring for each reply, or without one, when
//! only the replies in threads already followed are sure to be found. In the rest, many
//! threads leave the page at once, and Slack limits how fast they can be read. Meanwhile Slack
//! or a thread's replies go down for a while, or a thread is deleted, of which nothing is sure
//! to be found any more. It's all in virtual time, and each case follows from its seed, so that
//! a failure reproduces.
//!
//! Beside it, what no number of threads changes: how soon the channel's own messages are
//! written, that the liveliest threads stay followed, and that an outage of the threads is told
//! once, or if the caller doesn't acknowledge it, again. And that a wait calls Slack as often
//! for them as plain runs do, and no more than twice as often if it's cut short all the time.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::future;
use std::path::Path;
use std::pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::task::JoinHandle;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::engine;
use crate::health::Failure;
use crate::health::testing::Call;
use crate::health::testing::Kill;
use crate::health::testing::Left;
use crate::health::testing::Runner;
use crate::pubsub::PubsubType;
use crate::pubsub::api::NewSubscription;
use crate::pubsub::api::PubSubApi;
use crate::pubsub::api::PubSubError;
use crate::pubsub::api::ReceivedMessage;
use crate::pubsub::api::Subscription;
use crate::pubsub::engine::EngineType;
use crate::pubsub::rings;
use crate::pubsub::testing::FakePubSub;
use crate::pubsub::testing::SUBSCRIPTION;
use crate::pubsub::testing::TOPIC;
use crate::record;
use crate::registry::Registry;
use crate::slack;
use crate::slack::SlackType;
use crate::slack::api::SlackApi;
use crate::slack::testing;
use crate::slack::testing::Answers;
use crate::slack::testing::CONVERSATION;
use crate::slack::testing::FakeSlack;
use crate::slack::testing::USER;
use crate::slack::ts::Ts;
use crate::spec::chance::Chance;
use crate::state::StateFile;
use crate::wait::CUTS_APART;
use crate::wait::Wait;

/// How many cases there are, each from its own seed.
const CASES: u64 = 64;

/// How many times a caller runs botwatch in a case, before the runs that catch up.
const RUNS: usize = 40;

/// The most runs made to catch up.
const MAX_LAST_RUNS: usize = 60;

/// How often a case may be woken at one moment, which is more than it ever needs, before it
/// counts as working on and on without a pause.
const MOST_WAKES: u32 = 100_000;

const MINUTE: Duration = Duration::from_secs(60);

/// How many messages a tiny page holds.
const TINY_PAGE: usize = 3;

/// How many messages a page holds that many threads leave at once.
const FLOODED_PAGE: usize = 20;

/// How many calls for replies Slack answers an app a minute.
const REPLIES_LIMIT: usize = 50;

/// The number of the first message posted while botwatch runs on a [`Backlog`], and how many
/// there may be, past every number that the backlog itself uses.
const FIRST_POST: usize = 1000;
const MOST_POSTS: u32 = 100;

/// How soon after it's posted a channel's message is written: within two polls of a quiet
/// channel, and the time one gives the checks it starts.
const PROMPT: Duration = Duration::from_secs(65);

/// How long the fake Pub/Sub holds an empty pull open.
const PULL_HOLD: Duration = Duration::from_secs(90);

/// How long ago the channel's first message was posted, in seconds, by the local clock, which
/// says how long a thread has been quiet.
const FIRST_POSTED_AGO: u64 = 30 * 86_400;

/// A `quiet_after` that every thread has passed, so that each run drops all it finds followed.
const ALL_QUIET: &str = "1d";

/// A `quiet_after` that none has.
const NONE_QUIET: &str = "36500d";

/// The author whose threads `follow_threads.exclude` leaves alone.
const LEFT_ALONE: &str = "U0STANDUP";

/// The author whose messages the source's `exclude` leaves out.
const NOISY: &str = "U0NOISY";

/// What a case's channel shows botwatch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum View {
    /// Every thread is on its newest page.
    Whole,

    /// Its page is tiny, and a doorbell rings for each message.
    Rung,

    /// Its page is tiny, and there's no doorbell.
    Tiny,

    /// Its page holds many threads, which a burst of posts pushes off it all at once, while
    /// Slack limits how fast they can be read, and there's no doorbell.
    Flooded,
}

impl View {
    /// How many messages the channel's page holds.
    fn page_size(self) -> usize {
        match self {
            Self::Whole => 1000,
            Self::Rung | Self::Tiny => TINY_PAGE,
            Self::Flooded => FLOODED_PAGE,
        }
    }

    /// Whether the page shows a thread long enough for a reply in it to be found even if the
    /// thread isn't followed yet, or a ring finds it.
    fn finds_every_reply(self) -> bool {
        matches!(self, Self::Whole | Self::Rung)
    }
}

/// A message posted to the channel.
#[derive(Clone, Debug)]
struct Posted {
    ts: Ts,
    thread_ts: Option<Ts>,
    user: &'static str,

    /// Whether botwatch is sure to find it: not a reply in a thread that wasn't followed as it
    /// was posted, unless the channel shows it.
    is_found: bool,
}

/// What goes wrong with the channel, for a while or for good.
#[derive(Clone, Copy, Debug)]
enum Trouble {
    /// Slack is down.
    Down { lasts: Duration },

    /// Slack is down for replies alone.
    RepliesDown { lasts: Duration },

    /// Slack answers the calls for a thread's replies with an error.
    Refused { thread_ts: Ts, lasts: Duration },

    /// A thread is deleted.
    Deleted { thread_ts: Ts },
}

/// The channel, and what was posted to it.
struct Channel {
    view: View,
    slack: Arc<FakeSlack>,
    pubsub: Arc<FakePubSub>,

    /// The `ts` of the first message, in seconds.
    first: u64,

    posted: Mutex<Vec<Posted>>,

    /// The threads that were deleted.
    deleted: Mutex<BTreeSet<Ts>>,

    /// The state file, as last saved.
    state: Arc<Mutex<StateFile>>,
}

impl Channel {
    /// An empty channel that shows `view` of itself, to a caller that keeps `state`.
    fn new(view: View, state: Arc<Mutex<StateFile>>) -> Self {
        let slack = FakeSlack::new(view.page_size());
        let first = testing::ago(FIRST_POSTED_AGO).to_string();
        let seconds = first.split('.').next().and_then(|text| text.parse().ok());

        // As long as Pub/Sub holds an empty pull open, rather than a test's moment.
        let pubsub = FakePubSub::new();
        pubsub.state().hold = PULL_HOLD;

        if view == View::Flooded {
            slack.limit_replies(REPLIES_LIMIT);
        }

        Self {
            view,
            slack: Arc::new(slack),
            pubsub,
            first: seconds.expect("a ts starts with its seconds"),
            posted: Mutex::default(),
            deleted: Mutex::default(),
            state,
        }
    }

    /// The `ts` of the message `number`, counting from 1.
    fn ts(&self, number: usize) -> Ts {
        testing::ts(&format!("{}.000000", self.first + number as u64))
    }

    fn posted(&self) -> MutexGuard<'_, Vec<Posted>> {
        self.posted.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn deleted(&self) -> MutexGuard<'_, BTreeSet<Ts>> {
        self.deleted.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The threads there are, among the messages `posted`, oldest first.
    fn threads(&self, posted: &[Posted]) -> Vec<Ts> {
        let deleted = self.deleted();

        posted
            .iter()
            .filter(|message| message.thread_ts.is_none())
            .map(|message| message.ts)
            .filter(|thread_ts| !deleted.contains(thread_ts))
            .collect()
    }

    /// Posts the next message, as `choice` says, and rings the doorbell for it: at the top
    /// level, or in one of the threads there.
    fn post(&self, choice: u64) {
        let mut posted = self.posted();
        let ts = self.ts(posted.len() + 1);
        let threads = self.threads(&posted);

        // Half the replies go to one of the newest threads, which the page shows.
        let is_near = (choice / 4).is_multiple_of(2);
        let reach = if is_near {
            self.view.page_size().min(FLOODED_PAGE)
        } else {
            usize::MAX
        };
        let place =
            usize::try_from(choice / 64).unwrap_or_default() % reach.min(threads.len()).max(1);

        let thread_ts = threads
            .iter()
            .rev()
            .nth(place)
            .copied()
            .filter(|_ts| !choice.is_multiple_of(4));

        let is_top_level = thread_ts.is_none();

        let user = match (choice / 8 % 8, is_top_level) {
            (0, _) => NOISY,
            (1 | 2, true) => LEFT_ALONE,
            _ => USER,
        };

        let is_followed = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);

            state
                .sources
                .contains_key(&slack::key(CONVERSATION, thread_ts))
        };

        self.slack.post(ts, thread_ts, user, "Is it fixed?");
        posted.push(Posted {
            ts,
            thread_ts,
            user,
            is_found: is_top_level || is_followed || self.view.finds_every_reply(),
        });

        let texts = (ts.to_string(), thread_ts.map(|ts| ts.to_string()));

        let mut attributes = vec![
            ("botwatch", "1"),
            ("type", "slack"),
            ("conversation", CONVERSATION),
            ("ts", texts.0.as_str()),
        ];

        attributes.extend(texts.1.as_deref().map(|thread_ts| ("thread_ts", thread_ts)));

        self.pubsub.publish(b"", &attributes);
    }

    /// What goes wrong next, if anything can.
    fn choose_trouble(&self, chance: &mut Chance) -> Option<Trouble> {
        let threads = self.threads(&self.posted());
        let place = usize::try_from(chance.next()).unwrap_or(0) % threads.len().max(1);
        let lasts = chance.within(10 * MINUTE);

        threads
            .get(place)
            .map(|&thread_ts| match chance.next() % 4 {
                0 => Trouble::Down { lasts },
                1 => Trouble::RepliesDown { lasts },
                2 => Trouble::Refused { thread_ts, lasts },
                _ => Trouble::Deleted { thread_ts },
            })
    }

    /// Goes through `trouble`, until it's over.
    async fn suffer(&self, trouble: Trouble) {
        match trouble {
            Trouble::Down { lasts } => {
                self.slack.fail(usize::MAX);
                tokio::time::sleep(lasts).await;
                self.slack.fail(0);
            }
            Trouble::RepliesDown { lasts } => {
                self.slack.answer_replies(Answers::Down);
                tokio::time::sleep(lasts).await;
                self.slack.answer_replies(Answers::Usual);
            }
            Trouble::Refused { thread_ts, lasts } => {
                self.slack.answer_thread(thread_ts, Answers::Refused);
                tokio::time::sleep(lasts).await;
                self.slack.answer_thread(thread_ts, Answers::Usual);
            }
            Trouble::Deleted { thread_ts } => {
                self.slack.delete_thread(thread_ts);
                self.deleted().insert(thread_ts);

                for message in self.posted().iter_mut() {
                    message.is_found = message.is_found
                        && message.ts != thread_ts
                        && message.thread_ts != Some(thread_ts);
                }
            }
        }
    }

    /// The threads that `follow_threads.exclude` leaves alone.
    fn left_alone(&self) -> BTreeSet<Ts> {
        self.posted()
            .iter()
            .filter(|message| message.thread_ts.is_none() && message.user == LEFT_ALONE)
            .map(|message| message.ts)
            .collect()
    }
}

/// One run's way to Pub/Sub, cut as the run ends, however it does, as a process's is: what a
/// killed run leaves in the background gets no further answer.
struct Line {
    pubsub: Arc<FakePubSub>,
    cut: CancellationToken,
}

impl Line {
    /// `call`'s answer, unless the line is cut first.
    fn answer<'a, T: Send + 'a>(&'a self, call: BoxFuture<'a, T>) -> BoxFuture<'a, T> {
        Box::pin(async move {
            tokio::select! {
                biased;

                () = self.cut.cancelled() => std::future::pending().await,
                answer = call => answer,
            }
        })
    }
}

impl PubSubApi for Line {
    fn subscription(
        &self,
        name: String,
    ) -> BoxFuture<'_, Result<Option<Subscription>, PubSubError>> {
        self.answer(self.pubsub.subscription(name))
    }

    fn create_subscription(
        &self,
        name: String,
        settings: NewSubscription,
    ) -> BoxFuture<'_, Result<Subscription, PubSubError>> {
        self.answer(self.pubsub.create_subscription(name, settings))
    }

    fn pull(
        &self,
        name: String,
        max_messages: usize,
        return_immediately: bool,
    ) -> BoxFuture<'_, Result<Vec<ReceivedMessage>, PubSubError>> {
        self.answer(self.pubsub.pull(name, max_messages, return_immediately))
    }

    fn acknowledge(
        &self,
        name: String,
        ack_ids: Vec<String>,
    ) -> BoxFuture<'_, Result<(), PubSubError>> {
        self.answer(self.pubsub.acknowledge(name, ack_ids))
    }

    fn modify_ack_deadline(
        &self,
        name: String,
        ack_ids: Vec<String>,
        deadline: Duration,
    ) -> BoxFuture<'_, Result<(), PubSubError>> {
        self.answer(self.pubsub.modify_ack_deadline(name, ack_ids, deadline))
    }
}

/// What the caller's config says, apart from what every case's does.
#[derive(Clone, Debug)]
struct Settings {
    view: View,
    quiet_after: &'static str,
    limit: u64,

    /// The threads with sources of their own.
    configured: BTreeSet<Ts>,
}

impl Settings {
    /// The config, which starts at `start_after`.
    fn config(&self, start_after: Ts) -> String {
        let mut sources = vec![serde_json::json!({
            "type": "slack",
            "conversation": CONVERSATION,
            "start_after": start_after,
            "exclude": [{"user": NOISY}],
            "follow_threads": {
                "quiet_after": self.quiet_after,
                "limit": self.limit,
                "exclude": [{"user": LEFT_ALONE}],
            },
        })];

        sources.extend(self.configured.iter().map(|thread_ts| {
            serde_json::json!({
                "type": "slack",
                "conversation": CONVERSATION,
                "thread_ts": thread_ts,
                "exclude": [{"user": NOISY}],
            })
        }));

        let mut config = serde_json::json!({"sources": sources});

        if self.view == View::Rung {
            config["doorbell"] = serde_json::json!({
                "pubsub": {"topic": TOPIC, "subscription": SUBSCRIPTION},
            });
        }

        config.to_string()
    }

    /// Changes them for the next run, from the state file the last one left. Only a thread
    /// that's followed is given a source of its own, since any other's would start from now.
    fn change(&mut self, chance: &mut Chance, state: &StateFile) {
        let followed = find_followed(state, &self.configured);

        self.quiet_after = chance.pick(&[ALL_QUIET, NONE_QUIET, NONE_QUIET, NONE_QUIET]);
        self.limit = chance.pick(&[1, 1, 2]);

        if chance.next().is_multiple_of(4) {
            self.configured.pop_first();
        }

        if chance.next().is_multiple_of(4) {
            self.configured.extend(followed.first());
        }
    }
}

/// The threads in `state` with no source in the config, whose sources are `configured`.
fn find_followed(state: &StateFile, configured: &BTreeSet<Ts>) -> BTreeSet<Ts> {
    let prefix = format!("{}/", slack::key(CONVERSATION, None));

    state
        .sources
        .keys()
        .filter_map(|key| Ts::parse(key.strip_prefix(&prefix)?).ok())
        .filter(|thread_ts| !configured.contains(thread_ts))
        .collect()
}

/// How the caller runs botwatch next.
fn choose_call(chance: &mut Chance) -> Call {
    let quiet_timeout = chance.pick(&[MINUTE, 5 * MINUTE, 20 * MINUTE]);

    let kill = match chance.next() % 8 {
        0 => Some(Kill::At(chance.within(quiet_timeout))),
        1 => Some(Kill::BeforeSaved(chance.pick(&[1, 2, 3, 4, 5]))),
        2 => Some(Kill::AsSaved(chance.pick(&[1, 2, 3, 4, 5]))),
        3 => Some(Kill::AfterSaved(chance.pick(&[1, 2, 3, 4, 5]))),
        _ => None,
    };

    Call {
        quiet_timeout,
        linger: chance.pick(&[Duration::ZERO, MINUTE / 2, 5 * MINUTE]),
        is_acking: chance.pick(&[true, true, false]),
        kill,
        ..Call::default()
    }
}

/// What `case`, the case of `seed`, comes to, unless it's woken over and over without a moment
/// passing, which would go on for good in virtual time, and fills the log in real time.
async fn check_pauses<F: Future>(seed: u64, case: F) -> F::Output {
    let mut case = pin::pin!(case);
    let mut moment = Instant::now();
    let mut wakes = 0;

    future::poll_fn(|context| {
        let now = Instant::now();

        wakes = if now == moment { wakes + 1 } else { 0 };
        moment = now;

        assert!(
            wakes < MOST_WAKES,
            "seed {seed}: it works on and on without a pause"
        );

        case.as_mut().poll(context)
    })
    .await
}

/// Runs botwatch once on `channel`, as `call` says, with `settings`, as a round of `wait`, if
/// given.
async fn run_as(
    runner: &mut Runner,
    channel: &Channel,
    settings: &Settings,
    call: Call,
    wait: Option<&mut Wait>,
) -> Left {
    let slack: Arc<dyn SlackApi> = channel.slack.clone();
    let cut = CancellationToken::new();

    let line = Line {
        pubsub: channel.pubsub.clone(),
        cut: cut.clone(),
    };

    let mut registry = Registry::default();
    registry.register(Box::new(SlackType::new(slack)));
    registry.register(Box::new(PubsubType));
    registry.register_service(Box::new(EngineType::new(Arc::new(line))));

    let config = registry
        .parse(&settings.config(channel.ts(0)), true)
        .expect("the spec's config checks");

    rings::register_doorbell(&mut registry, &config).expect("the spec's doorbell reads");

    let state = runner.open(call);
    let stop = CancellationToken::new();

    let planned = engine::plan(&registry, &config, Path::new("/"), &state, true, &stop)
        .await
        .expect("the spec's sources start");

    let plan = engine::Run {
        policy: engine::Policy {
            quiet_timeout: call.quiet_timeout,
            linger: call.linger,
            ack: call.ack,
        },
        ..planned
    };

    let left = runner.run(call, plan, state, wait).await;
    cut.cancel();

    left
}

/// Gives `wait` a new round, to be cut short once `after` has passed.
fn cut_later(wait: &mut Wait, after: Duration) -> JoinHandle<()> {
    let cut = CancellationToken::new();
    wait.cut = cut.clone();

    tokio::spawn(async move {
        tokio::time::sleep(after).await;
        cut.cancel();
    })
}

/// Runs botwatch once on `channel`, as `call` says, with `settings`.
async fn run_once(runner: &mut Runner, channel: &Channel, settings: &Settings, call: Call) -> Left {
    run_as(runner, channel, settings, call, None).await
}

/// What the runs of a case wrote, and how often it did what the spec is about.
#[derive(Debug, Default)]
struct Seen {
    /// The `seq`s under which each message was written, by its source's key and its `ts`.
    messages: BTreeMap<(String, String), BTreeSet<u64>>,

    /// The `seq`s under which each report of threads dropped to make room was written, by its
    /// `id`, and how many threads they name.
    reports: BTreeMap<String, BTreeSet<u64>>,
    crowded_out: usize,

    /// How often a thread was found followed that wasn't before, and the other way around.
    followed: usize,
    dropped: usize,

    /// How many of those found followed were so by a round of a wait that was cut short.
    followed_as_cut: usize,

    /// How often a thread's own source failed.
    failed: usize,

    killed: usize,
}

impl Seen {
    /// Notes what a run `left` that had sources for the threads in `configured`.
    fn note(&mut self, seed: u64, left: &Left, configured: &BTreeSet<Ts>) {
        self.killed += usize::from(left.is_killed);

        let may_fail: BTreeSet<String> = configured
            .iter()
            .map(|thread_ts| slack::key(CONVERSATION, Some(*thread_ts)))
            .collect();

        for record in &left.records {
            let text = |field: &str| record.event[field].as_str().unwrap_or_default().to_owned();

            match record::kind(&record.event) {
                Some("slack.message_posted") => {
                    self.messages
                        .entry((record.source.clone(), text("ts")))
                        .or_default()
                        .insert(record.seq);
                }
                Some(record::THREADS_DROPPED) => {
                    let threads = record.event["threads"].as_array().map_or(0, Vec::len);
                    let is_new = self
                        .reports
                        .entry(text("id"))
                        .or_default()
                        .insert(record.seq);

                    assert_eq!(record.source, slack::key(CONVERSATION, None), "seed {seed}");
                    assert!(threads > 0 && !record.wake, "seed {seed}: {record:?}");

                    self.crowded_out += if is_new { threads } else { 0 };
                }

                // Only what the config names is ever told of, and one thread's error isn't the
                // channel's.
                Some(record::SOURCE_DOWN)
                    if record.source == slack::key(CONVERSATION, None)
                        || may_fail.contains(&record.source) => {}
                Some(record::SOURCE_FAILED) if may_fail.contains(&record.source) => {
                    self.failed += 1;
                }
                _ => panic!("seed {seed}: {record:?}"),
            }
        }
    }
}

/// Checks that every message posted to `channel` that was sure to be found was written once,
/// and any other no more than once, each under its thread's key or the channel's, but for
/// those the config excludes, and the replies in threads it leaves alone, which weren't.
fn check_messages(seed: u64, channel: &Channel, seen: &Seen) {
    let left_alone = channel.left_alone();

    let wanted: Vec<Posted> = channel
        .posted()
        .iter()
        .filter(|message| message.user != NOISY)
        .filter(|message| {
            message
                .thread_ts
                .is_none_or(|thread_ts| !left_alone.contains(&thread_ts))
        })
        .cloned()
        .collect();

    let name = |message: &Posted| {
        (
            slack::key(CONVERSATION, message.thread_ts),
            message.ts.to_string(),
        )
    };

    let allowed: BTreeSet<(String, String)> = wanted.iter().map(name).collect();
    let expected: BTreeSet<(String, String)> = wanted
        .iter()
        .filter(|message| message.is_found)
        .map(name)
        .collect();

    let written: BTreeSet<(String, String)> = seen.messages.keys().cloned().collect();
    let lost: Vec<_> = expected.difference(&written).collect();
    let unwanted: Vec<_> = written.difference(&allowed).collect();

    let repeated: Vec<_> = seen
        .messages
        .iter()
        .filter(|(_message, seqs)| seqs.len() > 1)
        .collect();

    let repeated_reports: Vec<_> = seen
        .reports
        .iter()
        .filter(|(_id, seqs)| seqs.len() > 1)
        .collect();

    assert!(lost.is_empty(), "seed {seed}: lost {lost:?}");
    assert!(unwanted.is_empty(), "seed {seed}: unwanted {unwanted:?}");
    assert!(repeated.is_empty(), "seed {seed}: repeated {repeated:?}");
    assert!(
        repeated_reports.is_empty(),
        "seed {seed}: {repeated_reports:?}"
    );
}

/// Runs the case of `seed`, and returns what its runs came to.
async fn check_case(seed: u64) -> Seen {
    let mut chance = Chance::new(seed);
    let views = [View::Whole, View::Rung, View::Tiny, View::Flooded];
    let view = views[usize::try_from(seed % 4).unwrap_or(0)];
    let mut runner = Runner::new();
    let channel = Arc::new(Channel::new(view, runner.share_state()));
    let mut seen = Seen::default();

    // They go on from one run to the next.
    let mut troubles = JoinSet::new();

    let mut settings = Settings {
        view,
        quiet_after: NONE_QUIET,
        limit: 2,
        configured: BTreeSet::new(),
    };

    // The wait that the next run is a round of, if one goes on.
    let mut waiting: Option<Wait> = None;

    for _run in 0..RUNS {
        let mut call = choose_call(&mut chance);

        // Half the runs that may start a wait do, and only its first round acknowledges.
        if waiting.is_some() {
            call.is_acking = false;
        } else if chance.pick(&[true, false]) {
            waiting = Some(Wait::new(None));
        }

        let cut_after = chance
            .pick(&[true, false])
            .then(|| chance.within(call.quiet_timeout));

        let cutting = waiting
            .as_mut()
            .map(|wait| cut_later(wait, cut_after.unwrap_or(Duration::MAX)));
        let before = find_followed(&runner.state(), &BTreeSet::new());
        let mut posting = JoinSet::new();

        // Half the time, the posts come all at once, within a poll of each other.
        let burst = chance.within(call.quiet_timeout);
        let is_burst = chance.pick(&[true, false]);

        // Every fourth post is at the top level, and so is all of a flood.
        let flood = if view == View::Flooded && chance.next().is_multiple_of(4) {
            FLOODED_PAGE
        } else {
            0
        };
        let most = if view == View::Flooded { 24 } else { 8 };

        let mut choices: Vec<u64> = (0..chance.next() % most)
            .map(|_post| chance.next())
            .collect();
        choices.extend((0..flood).map(|_post| chance.next() / 4 * 4));

        // In half the rounds to be cut short, only what the config excludes is posted, such as
        // the agent's own replies. They have threads followed, and wake nobody before the cut.
        if waiting.is_some() && cut_after.is_some() && chance.pick(&[true, false]) {
            for choice in &mut choices {
                *choice -= *choice / 8 % 8 * 8;
            }
        }

        for choice in choices {
            let channel = Arc::clone(&channel);

            let after = if is_burst {
                burst + chance.within(MINUTE / 2)
            } else {
                chance.within(call.quiet_timeout)
            };

            posting.spawn(async move {
                tokio::time::sleep(after).await;

                channel.post(choice);
            });
        }

        for _trouble in 0..chance.next() % 3 {
            let after = chance.within(call.quiet_timeout);

            if let Some(trouble) = channel.choose_trouble(&mut chance) {
                let channel = Arc::clone(&channel);

                troubles.spawn(async move {
                    tokio::time::sleep(after).await;
                    channel.suffer(trouble).await;
                });
            }
        }

        let left = run_as(&mut runner, &channel, &settings, call, waiting.as_mut()).await;

        if let Some(cutting) = cutting {
            cutting.abort();
        }

        let is_cut = waiting.is_some() && cut_after == Some(left.lasted);
        waiting = waiting.filter(|wait| !wait.is_over() && !left.is_killed);

        // What the run ended before is posted before the next.
        while posting.join_next().await.is_some() {}

        let state = runner.state();
        let after = find_followed(&state, &BTreeSet::new());
        let left_alone = channel.left_alone();

        assert!(after.is_disjoint(&left_alone), "seed {seed}: {after:?}");
        seen.note(seed, &left, &settings.configured);
        let found = after.difference(&before).count();
        seen.followed += found;
        seen.followed_as_cut += if is_cut { found } else { 0 };
        seen.dropped += before.difference(&after).count();

        settings.change(&mut chance, &state);
        tokio::time::sleep(chance.pick(&[Duration::ZERO, 2 * MINUTE])).await;
    }

    // All is well again, and the caller takes the deleted threads out of the config.
    while troubles.join_next().await.is_some() {}

    settings.quiet_after = NONE_QUIET;
    settings
        .configured
        .retain(|thread_ts| !channel.deleted().contains(thread_ts));

    let last = Call {
        quiet_timeout: 20 * MINUTE,
        linger: 5 * MINUTE,
        ..Call::default()
    };

    let mut is_caught_up = false;
    let mut runs = 0;

    while !is_caught_up && runs < MAX_LAST_RUNS {
        let left = run_once(&mut runner, &channel, &settings, last).await;

        seen.note(seed, &left, &settings.configured);
        is_caught_up = left.records.is_empty();
        runs += 1;
    }

    assert!(is_caught_up, "seed {seed}");
    check_messages(seed, &channel, &seen);

    if view == View::Rung {
        assert_eq!(channel.pubsub.count_unacknowledged(), 0, "seed {seed}");
    }

    seen
}

#[tokio::test(start_paused = true)]
async fn run_loses_and_repeats_nothing_in_the_threads_it_follows() {
    let mut followed = 0;
    let mut followed_as_cut = 0;
    let mut dropped = 0;
    let mut crowded_out = 0;
    let mut failed = 0;
    let mut killed = 0;

    for seed in 0..CASES {
        let seen = check_pauses(seed, check_case(seed)).await;

        followed += seen.followed;
        followed_as_cut += seen.followed_as_cut;
        dropped += seen.dropped;
        crowded_out += seen.crowded_out;
        failed += seen.failed;
        killed += seen.killed;
    }

    // The cases do follow threads, in rounds cut short too, drop them, and kill runs.
    assert!(followed > 300, "{followed}");
    assert!(followed_as_cut > 20, "{followed_as_cut}");
    assert!(dropped > 300, "{dropped}");
    assert!(crowded_out > 100, "{crowded_out}");
    assert!(failed > 30, "{failed}");
    assert!(killed > 300, "{killed}");
}

/// A channel whose newest page, full of its own messages, all of its `threads` threads have
/// left, and a caller that hasn't run since. Each thread has a reply that came meanwhile, and
/// Slack limits how fast they can be read. The caller's last run left them followed, if
/// `are_followed`, or else waiting for a check, as threads that went quiet do.
struct Backlog {
    channel: Channel,
    runner: Runner,
    settings: Settings,
}

impl Backlog {
    fn new(threads: usize, are_followed: bool) -> Self {
        let runner = Runner::new();
        let channel = Channel::new(View::Flooded, runner.share_state());
        let slack = &channel.slack;
        let end = threads + 1;

        // Each thread's first message, one reply read, and one since.
        for number in 1..end {
            let thread_ts = channel.ts(number);

            slack.post(thread_ts, None, USER, "Is it fixed?");
            slack.post(channel.ts(end + number), Some(thread_ts), USER, "Not yet.");
            slack.post(
                channel.ts(end * 3 + number),
                Some(thread_ts),
                USER,
                "It is.",
            );
        }

        for number in 1..=FLOODED_PAGE {
            slack.post(channel.ts(end * 2 + number), None, USER, "Lunch?");
        }

        let read = |number: usize| (channel.ts(number), channel.ts(end + number));
        let records: BTreeMap<Ts, Ts> = (1..end).map(read).collect();

        let mut top = serde_json::json!({"type": slack::TYPE, "after": channel.ts(end * 2)});
        let mut sources = BTreeMap::new();

        if are_followed {
            sources.extend(records.iter().map(|(thread_ts, after)| {
                (
                    slack::key(CONVERSATION, Some(*thread_ts)),
                    serde_json::json!({"type": slack::TYPE, "after": after}),
                )
            }));
        } else {
            top["threads"] = serde_json::json!(records);
            top["unchecked"] = records.keys().map(Ts::to_string).collect();
        }

        sources.insert(slack::key(CONVERSATION, None), top);

        *channel.state.lock().unwrap_or_else(PoisonError::into_inner) = StateFile {
            sources,
            ..StateFile::default()
        };

        Self {
            channel,
            runner,
            settings: Settings {
                view: View::Flooded,
                quiet_after: NONE_QUIET,
                limit: 10,
                configured: BTreeSet::new(),
            },
        }
    }

    /// The message that's posted to the channel as the `count`th, from 1.
    fn posted(&self, count: u32) -> Ts {
        self.channel
            .ts(FIRST_POST + usize::try_from(count).unwrap_or(0))
    }

    /// Runs botwatch as `call` says, one run right after another, while a message is posted to
    /// the channel every `apart`, until `is_done` says so of the runs so far.
    async fn run_until(
        &mut self,
        call: Call,
        apart: Duration,
        mut is_done: impl FnMut(&[Left], Duration) -> bool,
    ) -> Vec<Left> {
        let slack = Arc::clone(&self.channel.slack);
        let posts: Vec<Ts> = (1..MOST_POSTS).map(|count| self.posted(count)).collect();

        let posting = async {
            for ts in posts {
                tokio::time::sleep(apart).await;
                slack.post(ts, None, USER, "Coffee?");
            }
        };

        let running = async {
            let mut runs = Vec::new();

            while !is_done(&runs, self.runner.now()) {
                runs.push(run_once(&mut self.runner, &self.channel, &self.settings, call).await);
            }

            runs
        };

        tokio::select! {
            () = posting => panic!("{MOST_POSTS} messages weren't enough"),
            runs = running => runs,
        }
    }

    /// When the messages posted to the channel were written, from the first on, among the
    /// records of `runs`.
    fn written(&self, runs: &[Left]) -> Vec<Option<Duration>> {
        let records: Vec<_> = runs.iter().flat_map(|left| &left.records).collect();

        (1..MOST_POSTS)
            .map(|count| {
                let ts = self.posted(count).to_string();

                records
                    .iter()
                    .find(|record| record.event["ts"] == ts.as_str())
                    .map(|record| self.runner.issued_at(record.seq))
            })
            .collect()
    }

    /// Checks that every message posted to the channel `apart` was written promptly by
    /// `runs`, but for those there wasn't time for.
    fn check_prompt(&self, runs: &[Left], apart: Duration) {
        for (count, written_at) in (1..).zip(self.written(runs)) {
            let due_at = apart * count + PROMPT;

            assert!(
                written_at.map_or(due_at > self.runner.now(), |at| at <= due_at),
                "message {count}, due at {due_at:?}, was written at {written_at:?}"
            );
        }
    }
}

/// Runs botwatch on `threads` threads that have left the channel's page, for `quiet_timeout`
/// at a time or until it wakes the caller, until every thread's reply has come, in no more
/// than `within`. A message is posted to the channel every `apart`, and must be written
/// promptly all the while.
async fn check_backlog(
    threads: usize,
    are_followed: bool,
    quiet_timeout: Duration,
    apart: Duration,
    within: Duration,
) {
    let mut backlog = Backlog::new(threads, are_followed);
    let top_level = slack::key(CONVERSATION, None);

    let call = Call {
        quiet_timeout,
        linger: Duration::from_secs(5),
        ..Call::default()
    };

    let answered = |runs: &[Left]| {
        let records = runs.iter().flat_map(|left| &left.records);
        let replies = records.filter(|record| record.event["text"] == "It is.");

        replies
            .map(|record| record.source.clone())
            .filter(|source| *source != top_level)
            .collect::<BTreeSet<_>>()
            .len()
    };

    let runs = backlog
        .run_until(call, apart, |runs, now| {
            answered(runs) == threads || now > within
        })
        .await;

    assert_eq!(answered(&runs), threads, "after {} runs", runs.len());
    backlog.check_prompt(&runs, apart);
}

#[tokio::test(start_paused = true)]
async fn run_writes_a_channels_messages_promptly_as_a_hundred_threads_leave_its_page() {
    check_backlog(100, true, 20 * MINUTE, 3 * MINUTE, 30 * MINUTE).await;
}

#[tokio::test(start_paused = true)]
async fn run_writes_a_channels_messages_promptly_and_gets_through_its_checks_in_short_runs() {
    check_backlog(150, false, MINUTE * 2 / 3, 3 * MINUTE, 30 * MINUTE).await;
}

/// Runs botwatch for a while on `threads` followed threads that have left the channel's page,
/// more than it may follow, the quieter answered the later, up to `latest`. Checks that the
/// liveliest stay followed, however the answers come.
async fn check_liveliest_stay(threads: usize, latest: Duration) {
    let mut backlog = Backlog::new(threads, true);
    let channel = &backlog.channel;

    // The threads are numbered from the quietest on.
    let liveliest: BTreeSet<Ts> = (1..=threads)
        .rev()
        .take(10)
        .map(|number| channel.ts(number))
        .collect();

    for (number, before) in (1..=threads).rev().zip(0..) {
        let late = latest * before / u32::try_from(threads).unwrap_or(1);

        channel
            .slack
            .answer_thread(channel.ts(number), Answers::Late(late));
    }

    let call = Call {
        quiet_timeout: 5 * MINUTE,
        linger: 5 * MINUTE,
        ..Call::default()
    };

    backlog
        .run_until(call, 3 * MINUTE, |_runs, now| now > 10 * MINUTE)
        .await;

    assert_eq!(
        find_followed(&backlog.runner.state(), &BTreeSet::new()),
        liveliest
    );
}

#[tokio::test(start_paused = true)]
async fn run_keeps_following_the_liveliest_threads_however_their_answers_come() {
    check_liveliest_stay(12, Duration::from_millis(1500)).await;
    check_liveliest_stay(100, Duration::from_secs(10)).await;
}

/// Runs botwatch while Slack's replies fail for an hour, as `answers` says, and the channel's
/// page doesn't, on a thread that has left the page, followed if `is_followed`, or else waiting
/// for a check. Checks that the outage is told as any source's is, while the channel's messages
/// come.
async fn check_outage(is_followed: bool, answers: Answers) {
    let mut backlog = Backlog::new(1, is_followed);
    let key = slack::key(CONVERSATION, None);
    let apart = 5 * MINUTE;

    let call = Call {
        quiet_timeout: 20 * MINUTE,
        linger: MINUTE / 2,
        ..Call::default()
    };

    let is_broken = |backlog: &Backlog| {
        let state = backlog.runner.state();

        state.failures.get(&key).is_some_and(Failure::is_broken)
    };

    backlog.channel.slack.answer_replies(answers);
    let mut runs = backlog
        .run_until(call, apart, |_runs, now| now > 60 * MINUTE)
        .await;
    let was_broken = is_broken(&backlog);

    let downs: Vec<Vec<_>> = runs
        .iter()
        .map(|left| {
            left.records
                .iter()
                .filter(|record| record.event["type"] == record::SOURCE_DOWN)
                .map(|record| {
                    assert_eq!(record.source, key);

                    (record.wake, backlog.runner.issued_at(record.seq))
                })
                .collect()
        })
        .collect();

    let told: Vec<_> = downs.iter().flatten().collect();
    let news: Vec<_> = told.iter().filter(|(wake, _at)| *wake).collect();

    // A run says so once as it finds it, and it's news once.
    assert!(
        downs
            .iter()
            .all(|run| run.iter().filter(|(wake, _at)| !wake).count() <= 1),
        "{downs:?}"
    );
    assert_eq!(news.len(), 1, "{downs:?}");
    assert!(told[0].1 < 2 * MINUTE, "{downs:?}");
    assert!(news[0].1 - told[0].1 >= 30 * MINUTE, "{downs:?}");
    assert!(news[0].1 < 35 * MINUTE, "{downs:?}");
    assert!(was_broken);
    backlog.check_prompt(&runs, apart);

    backlog.channel.slack.answer_replies(Answers::Usual);
    runs.push(
        run_once(
            &mut backlog.runner,
            &backlog.channel,
            &backlog.settings,
            call,
        )
        .await,
    );
    let back = runs.last().map(|left| left.records.as_slice());

    assert!(!is_broken(&backlog));
    assert!(back.is_some_and(|records| {
        records
            .iter()
            .any(|record| record.event["text"] == "It is.")
            && records
                .iter()
                .all(|record| record.event["type"] != record::SOURCE_DOWN)
    }));
}

#[tokio::test(start_paused = true)]
async fn run_tells_once_of_an_outage_of_a_channels_threads_while_its_own_messages_come() {
    for answers in [Answers::Down, Answers::Unreachable] {
        check_outage(true, answers).await;
        check_outage(false, answers).await;
    }
}

/// Runs botwatch until the outage of a thread's replies is news, and then again and again, by a
/// caller that first doesn't acknowledge it, then does. The thread is followed if `is_followed`,
/// or else waiting for a check.
async fn check_outage_repeats(is_followed: bool) {
    let mut backlog = Backlog::new(1, is_followed);
    let key = slack::key(CONVERSATION, None);

    let acking = Call {
        quiet_timeout: 40 * MINUTE,
        linger: MINUTE / 2,
        ..Call::default()
    };
    let unacked = Call {
        is_acking: false,
        ..acking
    };

    backlog.channel.slack.answer_replies(Answers::Down);

    let mut told = Vec::new();

    // The first run ends early, for what's new on the channel's page.
    for call in [acking, acking, unacked, unacked, acking] {
        let left = run_once(
            &mut backlog.runner,
            &backlog.channel,
            &backlog.settings,
            call,
        )
        .await;

        let downs: Vec<(bool, bool)> = left
            .records
            .iter()
            .filter(|record| record.event["type"] == record::SOURCE_DOWN)
            .map(|record| {
                assert_eq!(record.source, key);

                (record.replay, record.wake)
            })
            .collect();

        told.push(downs);
    }

    // It's found, and then news. Until it's acknowledged, it's told again, as news once.
    assert_eq!(
        told,
        [
            vec![],
            vec![(false, false), (false, true)],
            vec![(true, true)],
            vec![(true, false)],
            vec![(false, false)],
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn run_repeats_an_outage_of_a_channels_threads_that_was_never_acknowledged() {
    check_outage_repeats(true).await;
    check_outage_repeats(false).await;
}

/// How botwatch runs again and again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Rounds {
    /// As plain runs, in a caller's loop, each of which lasts so long.
    Plain(Duration),

    /// As rounds of a wait, each of which lasts so long.
    Whole(Duration),

    /// As rounds of a wait, cut short as often as a changed config may cut them, every other
    /// one after so long.
    Cut(Duration),
}

/// How many calls Slack gets in an hour from a caller that follows ten quiet threads, which
/// have left the channel's page, with nothing to read.
async fn count_calls(rounds: Rounds) -> usize {
    let mut backlog = Backlog::new(10, true);
    let mut wait = Wait::new(None);

    let settling = Call {
        quiet_timeout: 20 * MINUTE,
        linger: 20 * MINUTE,
        ..Call::default()
    };

    // The first reads what's new, and by the end of the second, all has gone quiet.
    for _run in 0..2 {
        run_once(
            &mut backlog.runner,
            &backlog.channel,
            &backlog.settings,
            settling,
        )
        .await;
    }

    backlog.channel.slack.take_calls();
    let begun = Instant::now();

    for number in 1.. {
        if begun.elapsed() >= 60 * MINUTE {
            break;
        }

        let (quiet_timeout, cut_after) = match rounds {
            Rounds::Plain(each) | Rounds::Whole(each) => (each, None),
            Rounds::Cut(after) if number % 2 == 1 => (60 * MINUTE, Some(after)),
            Rounds::Cut(after) => (60 * MINUTE, Some(2 * CUTS_APART - after)),
        };

        let call = Call {
            quiet_timeout,
            ..Call::default()
        };

        let round = (!matches!(rounds, Rounds::Plain(_))).then_some(&mut wait);
        let left = run_cut(&mut backlog, call, round, cut_after).await;

        assert_eq!(left.records.len(), 0);
    }

    backlog.channel.slack.take_calls().len()
}

/// Runs botwatch once on `backlog`, as `call` says, as a round of `wait`, if given, that's cut
/// short after `cut_after`, if given.
async fn run_cut(
    backlog: &mut Backlog,
    call: Call,
    wait: Option<&mut Wait>,
    cut_after: Option<Duration>,
) -> Left {
    let mut wait = wait;

    let cutting = wait
        .as_deref_mut()
        .zip(cut_after)
        .map(|(wait, after)| cut_later(wait, after));

    let left = run_as(
        &mut backlog.runner,
        &backlog.channel,
        &backlog.settings,
        call,
        wait,
    )
    .await;

    if let Some(cutting) = cutting {
        cutting.abort();
    }

    left
}

#[tokio::test(start_paused = true)]
async fn run_round_calls_slack_as_often_as_a_run_does_and_at_most_twice_if_cut_again_and_again() {
    let one_run = count_calls(Rounds::Plain(60 * MINUTE)).await;

    for each in [MINUTE / 2, 5 * MINUTE, 20 * MINUTE] {
        let plain = count_calls(Rounds::Plain(each)).await;
        let whole = count_calls(Rounds::Whole(each)).await;

        assert_eq!(whole, plain, "each lasts {each:?}");
    }

    // From one right after the other to evenly apart, and past a second poll.
    for seconds in [1, 10, 20, 30, 31, 45] {
        let cut = count_calls(Rounds::Cut(Duration::from_secs(seconds))).await;

        assert!(
            cut <= one_run * 2,
            "{cut} calls if cut after {seconds}s, and {one_run} by one run"
        );
    }
}
