//! The design spec "with `follow_threads`, no reply is lost or repeated", as a property test: a
//! Slack channel posted to at random, while a caller runs botwatch again and again, some runs
//! killed, and changes the config between them. In some cases every thread is on the channel's
//! newest page. In the others the page is tiny, so that threads scroll off it and more are
//! followed than the limit allows, with a doorbell to ring for each reply, or without one, when
//! only the replies in threads already followed are sure to be found. It's all in virtual time,
//! and each case follows from its seed, so that a failure reproduces.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::engine;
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
use crate::slack::testing::CONVERSATION;
use crate::slack::testing::FakeSlack;
use crate::slack::testing::USER;
use crate::slack::ts::Ts;
use crate::spec::chance::Chance;
use crate::state::StateFile;

/// How many cases there are, each from its own seed.
const CASES: u64 = 60;

/// How many times a caller runs botwatch in a case, before the runs that catch up.
const RUNS: usize = 40;

/// The most runs made to catch up.
const MAX_LAST_RUNS: usize = 60;

const MINUTE: Duration = Duration::from_secs(60);

/// How many messages a tiny page holds.
const TINY_PAGE: usize = 3;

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

/// The channel, and what was posted to it.
struct Channel {
    view: View,
    slack: Arc<FakeSlack>,
    pubsub: Arc<FakePubSub>,

    /// The `ts` of the first message, in seconds.
    first: u64,

    posted: Mutex<Vec<Posted>>,

    /// The state file, as last saved.
    state: Arc<Mutex<StateFile>>,
}

impl Channel {
    /// An empty channel that shows `view` of itself, to a caller that keeps `state`.
    fn new(view: View, state: Arc<Mutex<StateFile>>) -> Self {
        let page_size = if view == View::Whole { 1000 } else { TINY_PAGE };
        let first = testing::ago(FIRST_POSTED_AGO).to_string();
        let seconds = first.split('.').next().and_then(|text| text.parse().ok());

        // As long as Pub/Sub holds an empty pull open, rather than a test's moment.
        let pubsub = FakePubSub::new();
        pubsub.state().hold = PULL_HOLD;

        Self {
            view,
            slack: Arc::new(FakeSlack::new(page_size)),
            pubsub,
            first: seconds.expect("a ts starts with its seconds"),
            posted: Mutex::default(),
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

    /// Posts the next message, as `choice` says, and rings the doorbell for it: at the top
    /// level, or in one of the threads there.
    fn post(&self, choice: u64) {
        let mut posted = self.posted();
        let ts = self.ts(posted.len() + 1);

        let threads: Vec<Ts> = posted
            .iter()
            .filter(|message| message.thread_ts.is_none())
            .map(|message| message.ts)
            .collect();

        // Half the replies go to one of the newest threads, which even a tiny page shows.
        let is_near = (choice / 4).is_multiple_of(2);
        let reach = if is_near { TINY_PAGE } else { usize::MAX };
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
            is_found: is_top_level || is_followed || self.view != View::Tiny,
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

/// Runs botwatch once on `channel`, as `call` says, with `settings`.
async fn run_once(runner: &mut Runner, channel: &Channel, settings: &Settings, call: Call) -> Left {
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

    let left = runner.run(call, plan, state).await;
    cut.cancel();

    left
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

    killed: usize,
}

impl Seen {
    /// Notes what a run `left`.
    fn note(&mut self, seed: u64, left: &Left) {
        self.killed += usize::from(left.is_killed);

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
    let view = [View::Whole, View::Rung, View::Tiny][usize::try_from(seed % 3).unwrap_or(0)];
    let mut runner = Runner::new();
    let channel = Arc::new(Channel::new(view, runner.share_state()));
    let mut seen = Seen::default();

    let mut settings = Settings {
        view,
        quiet_after: NONE_QUIET,
        limit: 2,
        configured: BTreeSet::new(),
    };

    for _run in 0..RUNS {
        let call = choose_call(&mut chance);
        let before = find_followed(&runner.state(), &BTreeSet::new());
        let mut posting = JoinSet::new();

        // Half the time, the posts come all at once, within a poll of each other.
        let burst = chance.within(call.quiet_timeout);
        let is_burst = chance.pick(&[true, false]);

        for _post in 0..chance.next() % 8 {
            let channel = Arc::clone(&channel);
            let choice = chance.next();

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

        let left = run_once(&mut runner, &channel, &settings, call).await;

        // What the run ended before is posted before the next.
        while posting.join_next().await.is_some() {}

        let state = runner.state();
        let after = find_followed(&state, &BTreeSet::new());
        let left_alone = channel.left_alone();

        assert!(after.is_disjoint(&left_alone), "seed {seed}: {after:?}");
        seen.note(seed, &left);
        seen.followed += after.difference(&before).count();
        seen.dropped += before.difference(&after).count();

        settings.change(&mut chance, &state);
        tokio::time::sleep(chance.pick(&[Duration::ZERO, 2 * MINUTE])).await;
    }

    settings.quiet_after = NONE_QUIET;

    let last = Call {
        quiet_timeout: 20 * MINUTE,
        linger: 5 * MINUTE,
        ..Call::default()
    };

    let mut is_caught_up = false;
    let mut runs = 0;

    while !is_caught_up && runs < MAX_LAST_RUNS {
        let left = run_once(&mut runner, &channel, &settings, last).await;

        seen.note(seed, &left);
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
    let mut dropped = 0;
    let mut crowded_out = 0;
    let mut killed = 0;

    for seed in 0..CASES {
        let seen = check_case(seed).await;

        followed += seen.followed;
        dropped += seen.dropped;
        crowded_out += seen.crowded_out;
        killed += seen.killed;
    }

    // The cases do follow threads, drop them, and kill runs.
    assert!(followed > 300, "{followed}");
    assert!(dropped > 300, "{dropped}");
    assert!(crowded_out > 100, "{crowded_out}");
    assert!(killed > 300, "{killed}");
}
