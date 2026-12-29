//! The design specs of `docs/design.md`, as property tests: botwatch run again and again
//! in-process, as a caller runs it, on fakes of the APIs it reads and real files, repositories
//! and commands, while every source type sees activity, over every way the runs end and every
//! way the caller acknowledges their output.
//!
//! Those cases take minutes, so they're ignored unless asked for, as `scripts/ci` and CI ask:
//! `cargo test -p botwatch --lib spec:: -- --ignored`. The specs of how often a broken source
//! wakes the caller, in [`failures`], of following threads, in [`following`], and of what a
//! wait prints, in [`waits`], run in virtual time instead, and take seconds.

mod activity;
mod output;
mod conversation;
mod pull;
mod iam;
mod commands;
mod local;
mod caller;
mod checks;
mod chance;
mod failures;
mod following;
mod waits;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::Mutex;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::duration::Span;
use crate::github::fake;
use crate::github::fake::FakeGitHub;
use crate::slack::testing;
use crate::slack::testing::FakeSlack;
use crate::slack::testing::USER;
use crate::spec::activity::Gates;
use crate::spec::activity::QUIET_AFTER;
use crate::spec::caller::Acking;
use crate::spec::caller::Apis;
use crate::spec::caller::Caller;
use crate::spec::checks::Watched;
use crate::spec::conversation::PARENT;
use crate::spec::conversation::REPORTED;
use crate::spec::local::Local;
use crate::state::StateFile;

/// How long a run waits for an event while the activity goes on: long enough for it to start
/// every source, each start a save of its own.
const QUIET_TIMEOUT: Duration = Duration::from_millis(500);

/// How long the runs that wait for activity already made wait for an event, long enough that
/// a loaded machine's slow start and slow git calls still finish inside one.
const PATIENT_QUIET_TIMEOUT: Duration = Duration::from_secs(1);

/// The most runs made waiting for activity already made to be reported.
const MAX_PATIENT_RUNS: usize = 100;

/// How long a case may take before it fails rather than hangs.
const CASE_TIMEOUT: Duration = Duration::from_secs(120);

/// The linger of the cases that kill runs: past the latest of [`caller::KILL_TIMES`], so that a
/// run killed once it writes anything is killed before it departs, even one that starts with
/// replays that wake, whose linger starts with the select.
const KILLED_LINGER: Duration = Duration::from_millis(300);

/// One case at a time, so that the cases' runs don't load each other's.
static SERIAL: Mutex<()> = Mutex::const_new(());

/// How a case's runs end, and how their output is acknowledged.
#[derive(Clone, Copy, Debug)]
struct Case {
    /// How much longer each run collects events after its first.
    linger: Duration,

    /// Whether every other run is killed, as [`Caller`] kills them.
    is_killing: bool,

    acking: Acking,
}

/// Where the spec's sources start.
#[derive(Clone, Copy, Debug)]
enum Start {
    /// From a saved state.
    SavedState,

    /// From each one's `start_after`.
    StartAfter,
}

/// The config the spec runs, but for how long each run waits for an event.
struct Settings {
    case: Case,
    sources: Vec<Value>,
}

impl Settings {
    /// The sources `start` gives, with the history before the activity at `local`, and the
    /// state they start from.
    fn of(start: Start, case: Case, local: &Local) -> (Self, StateFile) {
        let is_started_after = matches!(start, Start::StartAfter);
        let slack_start = is_started_after.then_some(PARENT);

        let mut sources = vec![
            conversation::top(slack_start),
            conversation::thread(slack_start),
            pull::source(is_started_after.then(|| fake::at(0))),
        ];

        sources.extend(local.sources(is_started_after));

        let state = match start {
            Start::SavedState => {
                let mut states = BTreeMap::from([
                    (conversation::top_key(), conversation::saved_state()),
                    (conversation::thread_key(), conversation::saved_state()),
                    (pull::key(), pull::saved_state()),
                ]);

                states.extend(local.saved_states());

                StateFile {
                    sources: states,
                    ..StateFile::default()
                }
            }
            Start::StartAfter => StateFile::default(),
        };

        (Self { case, sources }, state)
    }

    /// The config, each run of which waits up to `quiet_timeout` for an event.
    fn config(&self, quiet_timeout: Duration) -> Value {
        let ack = if self.case.acking == Acking::Exit {
            "exit"
        } else {
            "explicit"
        };

        let quiet_after = Span(QUIET_AFTER).to_string();

        serde_json::json!({
            "quiet_timeout": Span(quiet_timeout).to_string(),
            "linger": Span(self.case.linger).to_string(),
            "ack": ack,
            "defaults": {
                "slack": {"quiet_after": quiet_after},
                "github": {"quiet_after": quiet_after},
            },
            "doorbell": conversation::doorbell(),
            "sources": self.sources,
        })
    }
}

/// What the activity made, to compare what the runs reported with.
struct Made {
    rung: Vec<String>,
    github_ids: Vec<String>,
    appended: Vec<String>,
    published: Vec<String>,
    streamed: Vec<String>,
}

/// The activity at every source, started: messages, edits and rings, comments and reviews,
/// records, commits, Pub/Sub messages, IAM changes and command output, a step at a time; the
/// posts and the push waiting at `gates` on the state `settled` after each run, as theirs say.
fn start_activity(
    slack: &Arc<FakeSlack>,
    github: &FakeGitHub,
    local: &Local,
    settled: &watch::Receiver<StateFile>,
    gates: &Gates,
) -> JoinHandle<Made> {
    let posting = conversation::post_over_time(
        Arc::clone(slack),
        Arc::clone(&local.pubsub),
        settled.clone(),
        gates.clone(),
    );
    let reviewing = pull::post_over_time(Arc::clone(&github.pull), settled.clone(), gates.clone());
    let appending = local::append_over_time(local.path.clone());
    let committing = local.commit_over_time();
    let publishing = local::publish_over_time(Arc::clone(&local.pubsub));
    let granting = iam::grant_over_time(Arc::clone(&local.iam));
    let changing = commands::change_over_time(local.directory.clone());

    tokio::spawn(async move {
        let (rung, github_ids, appended, (), published, (), streamed) = tokio::join!(
            posting, reviewing, appending, committing, publishing, granting, changing,
        );

        Made {
            rung,
            github_ids,
            appended,
            published,
            streamed,
        }
    })
}

/// Runs again and again until `activity` is over. While a step waits at `gates` for a run to
/// leave what it needs, the runs wait [`PATIENT_QUIET_TIMEOUT`], so that those not killed last
/// long enough for every source to start, however slowly they do.
async fn run_through(
    activity: &JoinHandle<Made>,
    gates: &Gates,
    caller: &mut Caller,
    settings: &Settings,
) {
    let eager = settings.config(QUIET_TIMEOUT);
    let patient = settings.config(PATIENT_QUIET_TIMEOUT);

    while !activity.is_finished() {
        let config = if gates.is_waiting() { &patient } else { &eager };

        caller.run(config).await;
    }
}

/// Whether the sources have caught up with the activity, as `state` says: the top level and
/// those at `local`.
fn is_caught_up(local: &Local, state: &StateFile) -> bool {
    conversation::is_caught_up(state) && local.is_caught_up(state)
}

/// Whether the last run wrote no new record, and the sources have caught up, as `state` says,
/// so that every source has read the last activity before more pushes it off the page.
fn is_drained(caller: &Caller, local: &Local, state: &StateFile) -> bool {
    let is_quiet = caller
        .runs
        .last()
        .is_some_and(|run| run.lines.iter().all(|line| line.replay));

    is_quiet && is_caught_up(local, state)
}

/// Runs until [`is_drained`]. These runs wait [`PATIENT_QUIET_TIMEOUT`].
async fn drain(caller: &mut Caller, settings: &Settings, local: &Local) {
    let draining = settings.config(PATIENT_QUIET_TIMEOUT);
    let mut state = caller.run(&draining).await;
    let mut runs = 1;

    while runs < MAX_PATIENT_RUNS && !is_drained(caller, local, &state) {
        state = caller.run(&draining).await;
        runs += 1;
    }

    assert!(is_caught_up(local, &state), "{:?}", state.sources);
}

/// Whether the last run wrote the top level's event of the type `kind` and the id `id`, new
/// or as a replay.
fn has_written(caller: &Caller, kind: &str, id: &str) -> bool {
    let top = conversation::top_key();

    caller.runs.last().is_some_and(|run| {
        run.lines.iter().any(|line| {
            line.source == top
                && output::field(&line.event, "type") == kind
                && output::field(&line.event, "id") == id
        })
    })
}

/// Runs until a run writes the top level's event of the type `kind` and the id `id`, so that
/// what was just posted is read however slowly a loaded machine starts a run, returning the
/// last save. These runs wait [`PATIENT_QUIET_TIMEOUT`].
async fn run_until_written(
    caller: &mut Caller,
    settings: &Settings,
    kind: &str,
    id: &str,
) -> StateFile {
    let waiting = settings.config(PATIENT_QUIET_TIMEOUT);
    let mut state = caller.run(&waiting).await;
    let mut runs = 1;

    while runs < MAX_PATIENT_RUNS && !has_written(caller, kind, id) {
        state = caller.run(&waiting).await;
        runs += 1;
    }

    assert!(has_written(caller, kind, id), "{kind} {id}");

    state
}

/// Posts [`REPORTED`] and its first reply, and then, having removed the thread source, a reply
/// to that thread, running after each until the top level reports it. Returns the thread
/// source's `after` as it was removed.
async fn reply_in_threads(
    caller: &mut Caller,
    settings: &mut Settings,
    slack: &FakeSlack,
) -> String {
    let reported = conversation::message_ts(REPORTED);
    let first_reply = conversation::message_ts(REPORTED + 1);
    let reply = conversation::message_ts(REPORTED + 2);

    slack.post(
        testing::ts(&reported),
        None,
        USER,
        "Who can review the fix?",
    );
    run_until_written(caller, settings, "slack.message_posted", &reported).await;

    slack.post(
        testing::ts(&first_reply),
        Some(testing::ts(&reported)),
        USER,
        "I can",
    );
    let state = run_until_written(
        caller,
        settings,
        "slack.thread_active",
        &format!("{reported}/{first_reply}"),
    )
    .await;

    let removed_after = state
        .sources
        .get(&conversation::thread_key())
        .and_then(|stored| stored["after"].as_str())
        .expect("the thread source has saved how far it got")
        .to_owned();

    settings
        .sources
        .retain(|source| source["thread_ts"] != PARENT);

    slack.post(testing::ts(&reply), Some(testing::ts(PARENT)), USER, "Done");
    run_until_written(
        caller,
        settings,
        "slack.thread_active",
        &format!("{PARENT}/{reply}"),
    )
    .await;

    removed_after
}

/// Runs botwatch again and again, as a caller does, from `start`'s sources and state, while
/// the activity goes on at every source, and until a run finds nothing new and nothing is
/// held; then it replies in threads as [`reply_in_threads`] does, and runs once more.
async fn watch_in_runs(start: Start, case: Case) -> Watched {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let slack = Arc::new(FakeSlack::new(conversation::PAGE_SIZE));
    let github = FakeGitHub::start().await;
    let local = Local::new(directory.path());

    slack.post(testing::ts(PARENT), None, USER, "The deploy is failing");

    let (mut settings, state) = Settings::of(start, case, &local);

    let apis = Apis {
        slack: Arc::clone(&slack),
        github_url: github.server.uri(),
        pubsub: Arc::clone(&local.pubsub),
        iam: Arc::clone(&local.iam),
    };

    let mut caller = Caller::new(apis, directory.path(), case.acking, case.is_killing);
    caller.save(&state);

    let gates = Gates::default();
    let activity = start_activity(&slack, &github, &local, &caller.settled(), &gates);

    run_through(&activity, &gates, &mut caller, &settings).await;

    let made = activity.await.expect("the activity finishes");

    caller.is_killing = false;
    drain(&mut caller, &settings, &local).await;

    let removed_after = reply_in_threads(&mut caller, &mut settings, &slack).await;

    caller.is_killing = false;
    caller.run(&settings.config(QUIET_TIMEOUT)).await;

    let unanswered = made
        .rung
        .iter()
        .filter(|ring| local.pubsub.state().messages_contain(ring))
        .cloned()
        .collect();

    Watched {
        runs: caller.runs,
        github_ids: made.github_ids,
        appended: made.appended,
        landed: local.parents.clone(),
        published: made.published,
        saves: caller.saves,
        iam_triples: local.iam.triples(),
        streamed: made.streamed,
        unanswered,
        removed_after,
        is_killing: case.is_killing,
    }
}

/// The design spec "Where a run ends never changes what is emitted", from `start`, with the
/// runs ending and acknowledged as `case` says.
async fn check_where_runs_end(start: Start, case: Case) {
    let _serial = SERIAL.lock().await;

    let watched = tokio::time::timeout(CASE_TIMEOUT, watch_in_runs(start, case))
        .await
        .expect("the case finishes in time");

    checks::check(&watched, case.acking);
}

const ACKING_ALL: Case = Case {
    linger: Duration::ZERO,
    is_killing: false,
    acking: Acking::All,
};

const ACKING_BY_EXIT: Case = Case {
    linger: Duration::from_millis(30),
    is_killing: false,
    acking: Acking::Exit,
};

const ACKING_A_PREFIX: Case = Case {
    linger: Duration::from_millis(300),
    is_killing: false,
    acking: Acking::Prefix,
};

const ACKING_NOTHING: Case = Case {
    linger: Duration::from_millis(30),
    is_killing: false,
    acking: Acking::Nothing,
};

/// `case`, with every other run killed.
const fn killing(case: Case) -> Case {
    Case {
        linger: KILLED_LINGER,
        is_killing: true,
        ..case
    }
}

/// From a saved state, acknowledging everything read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes: cargo test -p botwatch --lib spec:: -- --ignored"]
async fn run_emits_the_same_however_runs_end_from_saved_state_acking_all() {
    check_where_runs_end(Start::SavedState, ACKING_ALL).await;
}

/// From a saved state, acknowledging by each run's normal end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes: cargo test -p botwatch --lib spec:: -- --ignored"]
async fn run_emits_the_same_however_runs_end_from_saved_state_acking_by_exit() {
    check_where_runs_end(Start::SavedState, ACKING_BY_EXIT).await;
}

/// From a saved state, acknowledging half of each run's output.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes: cargo test -p botwatch --lib spec:: -- --ignored"]
async fn run_emits_the_same_however_runs_end_from_saved_state_acking_a_prefix() {
    check_where_runs_end(Start::SavedState, ACKING_A_PREFIX).await;
}

/// From a saved state, acknowledging nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes: cargo test -p botwatch --lib spec:: -- --ignored"]
async fn run_emits_the_same_however_runs_end_from_saved_state_acking_nothing() {
    check_where_runs_end(Start::SavedState, ACKING_NOTHING).await;
}

/// From a saved state, every other run killed, acknowledging everything read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes: cargo test -p botwatch --lib spec:: -- --ignored"]
async fn run_emits_the_same_however_runs_end_from_saved_state_killed_acking_all() {
    check_where_runs_end(Start::SavedState, killing(ACKING_ALL)).await;
}

/// From a saved state, every other run killed, acknowledging by each run's normal end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes: cargo test -p botwatch --lib spec:: -- --ignored"]
async fn run_emits_the_same_however_runs_end_from_saved_state_killed_acking_by_exit() {
    check_where_runs_end(Start::SavedState, killing(ACKING_BY_EXIT)).await;
}

/// From a saved state, every other run killed, acknowledging half of each run's output.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes: cargo test -p botwatch --lib spec:: -- --ignored"]
async fn run_emits_the_same_however_runs_end_from_saved_state_killed_acking_a_prefix() {
    check_where_runs_end(Start::SavedState, killing(ACKING_A_PREFIX)).await;
}

/// From a saved state, every other run killed, acknowledging nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes: cargo test -p botwatch --lib spec:: -- --ignored"]
async fn run_emits_the_same_however_runs_end_from_saved_state_killed_acking_nothing() {
    check_where_runs_end(Start::SavedState, killing(ACKING_NOTHING)).await;
}

/// From `start_after`, acknowledging everything read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes: cargo test -p botwatch --lib spec:: -- --ignored"]
async fn run_emits_the_same_however_runs_end_from_start_after_acking_all() {
    check_where_runs_end(Start::StartAfter, ACKING_ALL).await;
}

/// From `start_after`, acknowledging by each run's normal end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes: cargo test -p botwatch --lib spec:: -- --ignored"]
async fn run_emits_the_same_however_runs_end_from_start_after_acking_by_exit() {
    check_where_runs_end(Start::StartAfter, ACKING_BY_EXIT).await;
}

/// From `start_after`, acknowledging half of each run's output.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes: cargo test -p botwatch --lib spec:: -- --ignored"]
async fn run_emits_the_same_however_runs_end_from_start_after_acking_a_prefix() {
    check_where_runs_end(Start::StartAfter, ACKING_A_PREFIX).await;
}

/// From `start_after`, acknowledging nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes: cargo test -p botwatch --lib spec:: -- --ignored"]
async fn run_emits_the_same_however_runs_end_from_start_after_acking_nothing() {
    check_where_runs_end(Start::StartAfter, ACKING_NOTHING).await;
}

/// From `start_after`, every other run killed, acknowledging everything read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes: cargo test -p botwatch --lib spec:: -- --ignored"]
async fn run_emits_the_same_however_runs_end_from_start_after_killed_acking_all() {
    check_where_runs_end(Start::StartAfter, killing(ACKING_ALL)).await;
}

/// From `start_after`, every other run killed, acknowledging by each run's normal end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes: cargo test -p botwatch --lib spec:: -- --ignored"]
async fn run_emits_the_same_however_runs_end_from_start_after_killed_acking_by_exit() {
    check_where_runs_end(Start::StartAfter, killing(ACKING_BY_EXIT)).await;
}

/// From `start_after`, every other run killed, acknowledging half of each run's output.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes: cargo test -p botwatch --lib spec:: -- --ignored"]
async fn run_emits_the_same_however_runs_end_from_start_after_killed_acking_a_prefix() {
    check_where_runs_end(Start::StartAfter, killing(ACKING_A_PREFIX)).await;
}

/// From `start_after`, every other run killed, acknowledging nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes: cargo test -p botwatch --lib spec:: -- --ignored"]
async fn run_emits_the_same_however_runs_end_from_start_after_killed_acking_nothing() {
    check_where_runs_end(Start::StartAfter, killing(ACKING_NOTHING)).await;
}
