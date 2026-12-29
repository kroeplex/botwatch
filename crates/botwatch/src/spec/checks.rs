//! What the spec checks of what a caller watched: how each run's output was delivered, and
//! each source's events, in the form the design spec holds that source to.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde_json::Value;

use crate::record;
use crate::record::Record;
use crate::spec::activity::QUIET_AFTER;
use crate::spec::activity::STEPS;
use crate::spec::caller::Acking;
use crate::spec::caller::Run;
use crate::spec::commands;
use crate::spec::conversation;
use crate::spec::conversation::PARENT;
use crate::spec::conversation::REPORTED;
use crate::spec::iam;
use crate::spec::iam::Triple;
use crate::spec::output;
use crate::spec::pull;
use crate::time::Time;

const POSTED: &str = "slack.message_posted";

const EDITED: &str = "slack.message_edited";

const ANNOUNCED: &str = "slack.thread_active";

/// A record's source, event type and event id.
pub type Written = (String, String, String);

/// The ids of `first_seen`'s events of the type `kind` from the source `key`.
fn ids_of(first_seen: &[Written], key: &str, kind: &str) -> Vec<String> {
    first_seen
        .iter()
        .filter(|(source, event_type, _id)| source == key && event_type == kind)
        .map(|(_source, _kind, id)| id.clone())
        .collect()
}

fn is_quiet(line: &Record) -> bool {
    output::field(&line.event, "type") == record::SOURCE_QUIET
}

/// The source and event id of `line`.
fn identify(line: &Record) -> (String, String) {
    (
        line.source.clone(),
        output::field(&line.event, "id").to_owned(),
    )
}

/// Checks that `run` writes the buffer it started with first, in order, as replays, each as
/// it was first written, waking the caller unless a run that replayed it has ended normally,
/// noting in `written` each first seen as a replay, as one saved but never read is. A killed
/// run's output is read as it stood when it was killed.
fn check_replays(run: &Run, written: &mut BTreeMap<u64, Record>, calmed: &BTreeSet<u64>) {
    let count = run.replays.len().min(run.lines.len());
    let replays = &run.lines[..count];

    let seqs: Vec<(u64, bool)> = replays.iter().map(|line| (line.seq, line.replay)).collect();
    let buffered: Vec<(u64, bool)> = run.replays[..count]
        .iter()
        .map(|entry| (entry.seq, true))
        .collect();

    assert_eq!(seqs, buffered);

    for line in replays {
        assert_eq!(
            line.wake,
            !calmed.contains(&line.seq) && !is_quiet(line),
            "{line:?}"
        );

        let first = written.entry(line.seq).or_insert_with(|| line.clone());

        let repeated = Record {
            replay: true,
            wake: line.wake,
            ..first.clone()
        };

        assert_eq!(line, &repeated);
    }
}

/// Checks that `run` started with every event written before it that the caller hadn't
/// acknowledged, by its own account, `acked` being the last `seq` it had, and with none it
/// had: what botwatch's own buffer can't vouch for.
fn check_unacknowledged(run: &Run, written: &BTreeMap<u64, Record>, acked: u64) {
    let buffered: BTreeSet<u64> = run.replays.iter().map(|entry| entry.seq).collect();

    let unacknowledged: BTreeSet<u64> = written
        .range(acked + 1..)
        .filter(|(_seq, line)| !record::is_failure(&line.event))
        .map(|(seq, _line)| *seq)
        .collect();

    assert!(
        unacknowledged.is_subset(&buffered),
        "{unacknowledged:?} {buffered:?}"
    );
    assert!(
        buffered.iter().all(|seq| *seq > acked),
        "{acked} {buffered:?}"
    );
}

/// Checks that `run` writes, after its replays, only events never written before, under
/// `seq`s never issued before, each waking the caller but quiet reports, which come last, and
/// only with a record that wakes it, and none of them a failure, since nothing breaks; and adds
/// them to `written`.
fn check_new(run: &Run, written: &mut BTreeMap<u64, Record>) {
    let new = &run.lines[run.replays.len().min(run.lines.len())..];

    let reports: Vec<bool> = new.iter().map(is_quiet).collect();
    let newest = written.keys().next_back().copied().unwrap_or_default();

    let known: BTreeSet<(String, String)> = written.values().map(identify).collect();
    let repeated: Vec<&Record> = new
        .iter()
        .filter(|line| known.contains(&identify(line)))
        .collect();

    assert!(
        new.iter()
            .all(|line| !line.replay && line.wake != is_quiet(line)),
        "{new:?}"
    );
    assert!(
        !new.iter().any(|line| record::is_failure(&line.event)),
        "{new:?}"
    );
    assert!(reports.windows(2).all(|pair| pair[0] <= pair[1]), "{new:?}");
    assert!(!reports.contains(&true) || run.lines.iter().any(|line| line.wake));
    assert!(new.first().is_none_or(|line| line.seq > newest), "{new:?}");
    assert!(
        new.windows(2).all(|pair| pair[0].seq < pair[1].seq),
        "{new:?}"
    );
    assert!(repeated.is_empty(), "{repeated:?}");

    written.extend(new.iter().map(|line| (line.seq, line.clone())));
}

/// Checks that each run writes the buffer it started with first, in order, as replays, and
/// then only events never written before, under `seq`s never issued before. Every event the
/// caller hasn't acknowledged is written again, and no other: under `--ack`, each after the
/// last it passed, and under `ack: exit`, each written since a run last ended normally. Once
/// a run that replayed an event has ended normally, it no longer wakes the caller. Reports of
/// quiet sources never wake it, and come last, in a run that has written a record that does.
fn check_delivery(runs: &[Run], acking: Acking) {
    let mut written: BTreeMap<u64, Record> = BTreeMap::new();
    let mut calmed: BTreeSet<u64> = BTreeSet::new();
    let mut exited: u64 = 0;

    for run in runs {
        let acked = if acking == Acking::Exit {
            exited
        } else {
            run.acked
        };

        check_unacknowledged(run, &written, acked);
        check_replays(run, &mut written, &calmed);
        check_new(run, &mut written);

        if !run.is_killed {
            exited = written.keys().next_back().copied().unwrap_or_default();
            calmed.extend(run.replays.iter().map(|entry| entry.seq));
        }
    }

    let replayed: usize = runs.iter().map(|run| run.replays.len()).sum();
    let is_any_killed = runs.iter().any(|run| run.is_killed);

    // The unacknowledged are written again.
    if matches!(acking, Acking::Nothing | Acking::Prefix) {
        assert!(
            replayed > runs.len(),
            "{replayed} replays in {} runs",
            runs.len()
        );
    }

    if matches!(acking, Acking::All | Acking::Exit) && !is_any_killed {
        assert_eq!(replayed, 0);
    }
}

/// What the spec watched: every run's output, as the caller read it, and what the activity
/// made, to compare it with.
pub struct Watched {
    pub runs: Vec<Run>,

    /// The IDs of the GitHub events made.
    pub github_ids: Vec<String>,

    /// The IDs of the records appended that the file source includes.
    pub appended: Vec<String>,

    /// Each commit that landed, by SHA, with its parents.
    pub landed: BTreeMap<String, Vec<String>>,

    /// The IDs of the messages published that the Pub/Sub source includes.
    pub published: Vec<String>,

    /// Every state a run saved for a source, in order.
    pub saves: Vec<Value>,

    /// The watched member's triples in the bucket's policy at the end.
    pub iam_triples: BTreeSet<Triple>,

    /// The ids of the records appended to the stream that it includes.
    pub streamed: Vec<String>,

    /// The ID of each ring Pub/Sub still holds, unacknowledged, of those rung for a message
    /// posted or edited.
    pub unanswered: Vec<String>,

    /// The thread source's `after` when it was removed.
    pub removed_after: String,

    /// Whether every other run was set to be killed.
    pub is_killing: bool,
}

impl Watched {
    /// Every record written, run after run.
    fn lines(&self) -> impl Iterator<Item = &Record> {
        self.runs.iter().flat_map(|run| &run.lines)
    }

    /// Every record written from a source whose key starts with `prefix`.
    fn lines_from<'watched>(&'watched self, prefix: &str) -> Vec<&'watched Record> {
        self.lines()
            .filter(|line| line.source.starts_with(prefix))
            .collect()
    }

    /// Each record's source, event type and event id, at its first appearance.
    fn first_seen(&self) -> Vec<Written> {
        let mut seen = BTreeSet::new();

        self.lines()
            .map(|line| {
                (
                    line.source.clone(),
                    output::field(&line.event, "type").to_owned(),
                    output::field(&line.event, "id").to_owned(),
                )
            })
            .filter(|written| seen.insert(written.clone()))
            .collect()
    }

    /// The types of the sources a run saved holding events back.
    fn held(&self) -> BTreeSet<&str> {
        self.saves
            .iter()
            .filter(|state| !state["held_since"].is_null())
            .map(|state| output::field(state, "type"))
            .collect()
    }

    /// Each announcement's thread, `since` and `latest_reply`.
    fn announcements(&self) -> BTreeSet<(String, String, String)> {
        self.lines()
            .filter(|line| output::field(&line.event, "type") == ANNOUNCED)
            .map(|line| {
                let field = |name: &str| output::field(&line.event, name).to_owned();

                (field("thread_ts"), field("since"), field("latest_reply"))
            })
            .collect()
    }
}

/// Checks that each message's newest edit is reported, unless the message was first read after
/// it, and only edits that were made are.
fn check_edits(watched: &Watched, first_seen: &[Written]) {
    for number in 1..STEPS {
        let key = if conversation::thread_of(number).is_some() {
            conversation::thread_key()
        } else {
            conversation::top_key()
        };

        let ts = conversation::message_ts(number);
        let steps = conversation::edit_steps(number);

        let edits: Vec<String> = steps
            .iter()
            .map(|step| format!("{ts}@{}", conversation::edited_ts(*step)))
            .collect();

        let reported: Vec<String> = ids_of(first_seen, &key, EDITED)
            .into_iter()
            .filter(|id| id.starts_with(&format!("{ts}@")))
            .collect();

        let last_step = steps.last().expect("each message but the last is edited");
        let last_text = format!("edited at {}", conversation::edited_ts(*last_step));

        let posted_texts: BTreeSet<&str> = watched
            .lines()
            .filter(|line| line.source == key && output::field(&line.event, "id") == ts)
            .map(|line| output::field(&line.event, "text"))
            .collect();

        // Edits between two polls fold into the later one, so only the newest is sure to be
        // reported, unless the message was first read after it. A replay repeats the text as
        // first written.
        assert!(reported.iter().all(|id| edits.contains(id)), "{reported:?}");
        assert!(reported.is_sorted(), "{reported:?}");
        assert_eq!(posted_texts.len(), 1, "{posted_texts:?}");
        assert!(
            edits.last().is_some_and(|edit| reported.contains(edit))
                || posted_texts.contains(last_text.as_str()),
            "{key} {ts}: {reported:?} {posted_texts:?}"
        );
    }
}

/// Checks that the top level reports its messages and the thread its replies, each once, in
/// order, and that every reply no thread source reported is covered by an announcement from
/// before it: the reply to the removed thread from the source's `after`, and the first reply
/// to a reported message from that message's `ts`.
fn check_posts(watched: &Watched, first_seen: &[Written]) {
    let reported = conversation::message_ts(REPORTED);

    let top_posts = ids_of(first_seen, &conversation::top_key(), POSTED);
    let expected_top: Vec<String> = (2..=STEPS)
        .step_by(2)
        .map(conversation::message_ts)
        .chain([reported.clone()])
        .collect();

    let thread_posts = ids_of(first_seen, &conversation::thread_key(), POSTED);
    let expected_thread: Vec<String> = (1..=STEPS)
        .step_by(2)
        .map(conversation::message_ts)
        .collect();

    let announcements = BTreeSet::from([
        (
            PARENT.to_owned(),
            watched.removed_after.clone(),
            conversation::message_ts(REPORTED + 2),
        ),
        (
            reported.clone(),
            reported,
            conversation::message_ts(REPORTED + 1),
        ),
    ]);

    assert_eq!(top_posts, expected_top);
    assert_eq!(thread_posts, expected_thread);
    assert_eq!(watched.announcements(), announcements);
    assert_eq!(Some(&watched.removed_after), thread_posts.last());
}

/// Checks that the pull request's events are those made, as one set: GitHub can reveal events
/// out of time order, and its whole-second times don't order the events within one second.
fn check_github(watched: &Watched, first_seen: &[Written]) {
    let key = pull::key();

    let mut reported: Vec<&str> = first_seen
        .iter()
        .filter(|(source, kind, _id)| *source == key && kind.starts_with("github."))
        .map(|(_source, _kind, id)| id.as_str())
        .collect();

    let mut made: Vec<&str> = watched.github_ids.iter().map(String::as_str).collect();

    reported.sort_unstable();
    made.sort_unstable();

    assert_eq!(reported, made);
}

/// Checks the file source's records, as one sequence, and the git source's commits, as one
/// set with each commit after its parents.
fn check_local(watched: &Watched, first_seen: &[Written]) {
    let from = |prefix: &str, kind: &str| -> Vec<String> {
        first_seen
            .iter()
            .filter(|(source, event_type, _id)| source.starts_with(prefix) && event_type == kind)
            .map(|(_source, _kind, id)| id.clone())
            .collect()
    };

    let appended = from("file:", "file.record_appended");
    let landed = from("git:", "git.commit_landed");

    let mut sorted_landed = landed.clone();
    sorted_landed.sort_unstable();

    let made: Vec<String> = watched.landed.keys().cloned().collect();
    let position = |sha: &str| landed.iter().position(|landed| landed == sha);

    let kinds: BTreeSet<&str> = first_seen
        .iter()
        .filter(|(source, _kind, _id)| source.starts_with("file:") || source.starts_with("git:"))
        .map(|(_source, kind, _id)| kind.as_str())
        .collect();

    let held = watched.held();

    assert!(held.contains("file") && held.contains("git"), "{held:?}");
    assert_eq!(watched.appended.len(), STEPS as usize);
    assert_eq!(appended, watched.appended);
    assert_eq!(watched.landed.len(), STEPS as usize + 2);
    assert_eq!(sorted_landed, made);

    for (sha, parents) in &watched.landed {
        for parent in parents
            .iter()
            .filter(|parent| watched.landed.contains_key(*parent))
        {
            assert!(position(parent) < position(sha), "{parent} after {sha}");
        }
    }

    // Nothing was rewound, forced or skipped.
    assert_eq!(
        kinds,
        BTreeSet::from(["file.record_appended", "git.commit_landed"])
    );
}

/// Checks the Pub/Sub source's messages, as one set: each one published after it started that
/// it includes, and nothing else, each reported new only once, however often Pub/Sub delivered
/// it.
fn check_pubsub(watched: &Watched) {
    let lines = watched.lines_from("pubsub:");

    let reported: BTreeSet<&str> = lines
        .iter()
        .map(|line| output::field(&line.event, "id"))
        .collect();

    let new: Vec<&str> = lines
        .iter()
        .filter(|line| !line.replay)
        .map(|line| output::field(&line.event, "id"))
        .collect();

    let unique: BTreeSet<&str> = new.iter().copied().collect();
    let published: BTreeSet<&str> = watched.published.iter().map(String::as_str).collect();
    let is_any_killed = watched.runs.iter().any(|run| run.is_killed);

    let kinds: BTreeSet<&str> = lines
        .iter()
        .map(|line| output::field(&line.event, "type"))
        .collect();

    let held = watched.held();

    assert!(held.contains("pubsub"), "{held:?}");
    assert_eq!(watched.published.len(), STEPS as usize);
    assert_eq!(reported, published);
    assert_eq!(unique.len(), new.len(), "{new:?}");

    // One saved by a run killed before it wrote it first appears as a replay, as all of them
    // may, delivered together, so only with no run killed is each one sure to appear new.
    assert!(is_any_killed || new.len() == STEPS as usize, "{new:?}");
    assert_eq!(kinds, BTreeSet::from(["pubsub.message_received"]));
}

/// Checks that only the sources with a `quiet_after` are reported quiet, each report due
/// `quiet_after` after its source went quiet or after its last report, and none twice.
fn check_quiet_reports(watched: &Watched) {
    let reports: BTreeMap<(String, String), &Value> = watched
        .lines()
        .filter(|line| is_quiet(line))
        .map(|line| (identify(line), &line.event))
        .collect();

    let sources: BTreeSet<&str> = reports
        .keys()
        .map(|(source, _id)| source.as_str())
        .collect();

    let thread = conversation::thread_key();
    let pull = pull::key();

    assert_eq!(sources, BTreeSet::from([thread.as_str(), pull.as_str()]));

    for key in [&thread, &pull] {
        let mut events: Vec<&Value> = reports
            .iter()
            .filter(|((source, _id), _event)| source == key)
            .map(|(_key, event)| *event)
            .collect();

        events.sort_by_key(|event| output::field(event, "due"));

        for (index, event) in events.iter().enumerate() {
            check_quiet_report(event, index.checked_sub(1).map(|previous| events[previous]));
        }
    }
}

fn time_of(event: &Value, name: &str) -> Time {
    Time::parse(output::field(event, name)).expect("a report's times are times")
}

/// Checks that the quiet report `event` is due `quiet_after` after its source went quiet, and
/// after `previous`, the report before it, if that's from the same quiet stretch.
fn check_quiet_report(event: &Value, previous: Option<&Value>) {
    let due = time_of(event, "due");

    assert_eq!(output::field(event, "id"), output::field(event, "due"));
    assert_eq!(output::field(event, "time"), output::field(event, "due"));
    assert!(
        due.since(time_of(event, "quiet_since")) >= QUIET_AFTER,
        "{event}"
    );

    if let Some(previous) = previous
        && previous["quiet_since"] == event["quiet_since"]
    {
        assert!(
            due.since(time_of(previous, "due")) >= QUIET_AFTER,
            "{event}"
        );
    }
}

/// Checks everything the design spec "where a run ends never changes what is emitted" holds
/// of what the caller watched, acknowledging as `acking` says.
pub fn check(watched: &Watched, acking: Acking) {
    let first_seen = watched.first_seen();

    let iam_events: Vec<&Value> = watched
        .lines_from("gcp_iam:")
        .into_iter()
        .map(|line| &line.event)
        .collect();

    check_delivery(&watched.runs, acking);

    if watched.is_killing {
        assert!(
            watched
                .runs
                .iter()
                .any(|run| run.is_killed && !run.lines.is_empty())
        );
    }

    check_posts(watched, &first_seen);
    check_edits(watched, &first_seen);
    check_github(watched, &first_seen);
    check_local(watched, &first_seen);
    check_pubsub(watched);
    iam::check_iam_events(&iam_events, &watched.iam_triples);

    let held = watched.held();

    assert!(held.contains("command"), "{held:?}");
    commands::check_command_events(&watched.lines_from("command:"), &watched.streamed);

    check_quiet_reports(watched);

    // The doorbell, on the engine the Pub/Sub source uses, never went down, which
    // `check_delivery` would have caught, and every ring was answered.
    assert_eq!(watched.unanswered, Vec::<String>::new());
}
