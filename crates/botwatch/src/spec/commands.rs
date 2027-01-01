//! The spec's command sources: a text poll of a status file, a `json` poll of a file of jobs
//! that come and go, and a stream of a JSON-lines file through `tail`, from a cursor it
//! resumes inclusively; and the changes made to those files over time.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;

use crate::command;
use crate::duration::Span;
use crate::record::Record;
use crate::spec::activity;
use crate::spec::activity::STEPS;
use crate::spec::output;
use crate::state::StateFile;

/// How often the polls run their commands.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// A stream of the file `stream.jsonl`, whose records' ids are their line numbers, from the
/// line at `BOTWATCH_CURSOR`, inclusively, or else the first.
const TAIL: [&str; 3] = [
    "sh",
    "-c",
    r#"exec tail -n +"${BOTWATCH_CURSOR:-1}" -f stream.jsonl"#,
];

const STATUS: &str = "status";

const JOBS: &str = "jobs.jsonl";

const STREAM: &str = "stream.jsonl";

fn key(name: &str) -> String {
    format!("command:{name}")
}

/// `text` written over the file at `path` as a whole, as a rename does.
fn replace(path: &Path, text: &str) {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".new");

    let replacement = path.with_file_name(name);

    std::fs::write(&replacement, text).expect("the replacement is written");
    std::fs::rename(&replacement, path).expect("the replacement is moved into place");
}

/// `records` as JSON lines.
fn to_lines(records: &[Value]) -> String {
    records.iter().map(|record| format!("{record}\n")).collect()
}

/// The jobs queued at `step` of [`change_over_time`]: each from its step for three steps, and
/// job 0 from the start, apart from steps 2 to 9.
fn jobs(step: u64) -> Vec<u64> {
    let returning = (!(2..=9).contains(&step)).then_some(0);

    returning
        .into_iter()
        .chain(step.saturating_sub(2).max(1)..=step)
        .collect()
}

/// The ids of the jobs queued at `step`, sorted, as a `json` poll's state keeps them.
fn job_ids(step: u64) -> Vec<String> {
    let ids: BTreeSet<String> = jobs(step)
        .iter()
        .map(|number| format!("job-{number}"))
        .collect();

    ids.into_iter().collect()
}

/// Replaces the jobs file with a queued job for each of `numbers`, each followed by a job a
/// `json` poll on `state: queued` skips.
fn write_jobs(path: &Path, numbers: &[u64]) {
    let records: Vec<Value> = numbers
        .iter()
        .flat_map(|number| {
            [
                serde_json::json!({"id": format!("job-{number}"), "state": "queued"}),
                serde_json::json!({"id": format!("skip-{number}"), "state": "done"}),
            ]
        })
        .collect();

    replace(path, &to_lines(&records));
}

fn write_status(path: &Path, step: u64) {
    replace(path, &format!("step {step}\n"));
}

fn count_lines(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .expect("the stream reads")
        .lines()
        .count()
}

/// Appends a record to the stream that `include` doesn't match, then one it does, returning
/// the id the matching one takes. Ending on a match leaves a stream that has read past the
/// step with its cursor on a record it reported, which resuming inclusively prints again.
fn append_to_stream(path: &Path, step: u64) -> String {
    let number = count_lines(path) + 1;

    let records = [
        serde_json::json!({"id": number, "skip": step}),
        serde_json::json!({"id": number + 1, "n": step}),
    ];

    let mut stream = OpenOptions::new()
        .append(true)
        .open(path)
        .expect("the stream opens");

    stream
        .write_all(to_lines(&records).as_bytes())
        .expect("the stream is appended to");

    (number + 1).to_string()
}

/// At each step, queues and finishes jobs, as [`jobs`] has them, writes the step as the
/// status, and appends to the stream as [`append_to_stream`] does. Returns the id each
/// matching stream record takes.
pub async fn change_over_time(directory: PathBuf) -> Vec<String> {
    let mut ids = Vec::new();

    for step in 1..=STEPS {
        activity::step().await;
        write_jobs(&directory.join(JOBS), &jobs(step));
        write_status(&directory.join(STATUS), step);
        ids.push(append_to_stream(&directory.join(STREAM), step));
    }

    ids
}

/// Command sources on the files [`change_over_time`] changes, in `directory`, the config's,
/// which they run in.
pub struct Commands {
    directory: PathBuf,

    /// How long the status poll and the stream hold what they find.
    delay: Duration,
}

impl Commands {
    /// The sources, on files as they start: a stream whose last record, before the sources
    /// start, is the one they start at, which none reports.
    pub fn new(directory: &Path, delay: Duration) -> Self {
        write_jobs(&directory.join(JOBS), &jobs(0));
        write_status(&directory.join(STATUS), 0);

        let stream = [
            serde_json::json!({"id": 1, "skip": 0}),
            serde_json::json!({"id": 2, "n": 0}),
        ];
        std::fs::write(directory.join(STREAM), to_lines(&stream)).expect("the stream is written");

        Self {
            directory: directory.to_path_buf(),
            delay,
        }
    }

    /// The sources, each from `start_after`, given what the files start with, if
    /// `is_started_after`: a status poll, a poll of the queued jobs, and the stream.
    pub fn sources(&self, is_started_after: bool) -> Vec<Value> {
        let poll = Span(POLL_INTERVAL).to_string();
        let delay = Span(self.delay).to_string();

        let mut status = serde_json::json!({
            "type": "command",
            "name": "status",
            "argv": ["cat", STATUS],
            "poll_interval": poll,
            "delay": delay,
        });

        let mut jobs = serde_json::json!({
            "type": "command",
            "name": "jobs",
            "format": "json",
            "argv": ["cat", JOBS],
            "include": [{"state": "queued"}],
            "poll_interval": poll,
        });

        let mut stream = serde_json::json!({
            "type": "command",
            "name": "stream",
            "mode": "stream",
            "argv": TAIL,
            "include": [{"n": r"\d+"}],
            "delay": delay,
        });

        if is_started_after {
            status["start_after"] = serde_json::json!("step 0");
            jobs["start_after"] = serde_json::json!(job_ids(0));
            stream["start_after"] = serde_json::json!("2");
        }

        vec![status, jobs, stream]
    }

    /// Each source's state, knowing what the files start with.
    pub fn saved_states(&self) -> BTreeMap<String, Value> {
        BTreeMap::from([
            (
                key("status"),
                serde_json::json!({"type": "command", "output": command::output_digest("step 0")}),
            ),
            (
                key("jobs"),
                serde_json::json!({"type": "command", "ids": job_ids(0)}),
            ),
            (
                key("stream"),
                serde_json::json!({"type": "command", "cursor": "2"}),
            ),
        ])
    }

    /// Whether the sources in `state` have reported everything [`change_over_time`] did,
    /// holding nothing back.
    pub fn is_caught_up(&self, state: &StateFile) -> bool {
        let stored = |name: &str| state.sources.get(&key(name));
        let last_status = command::output_digest(&format!("step {STEPS}"));
        let last_line = count_lines(&self.directory.join(STREAM));

        let is_status_caught_up = stored("status").is_some_and(|status| {
            status["held_since"].is_null() && output::field(status, "output") == last_status
        });

        let is_jobs_caught_up =
            stored("jobs").is_some_and(|jobs| jobs["ids"] == serde_json::json!(job_ids(STEPS)));

        let is_stream_caught_up = stored("stream").is_some_and(|stream| {
            let cursor: Option<usize> = output::field(stream, "cursor").parse().ok();

            stream["held_since"].is_null() && cursor.is_some_and(|cursor| cursor >= last_line)
        });

        is_status_caught_up && is_jobs_caught_up && is_stream_caught_up
    }
}

/// Each of `events`' first appearance, by `id`, in order.
fn first_by_id<'event>(events: &[&'event Value]) -> Vec<&'event Value> {
    let mut seen = BTreeSet::new();

    events
        .iter()
        .copied()
        .filter(|event| seen.insert(output::field(event, "id")))
        .collect()
}

/// A text poll's events, replays included, while [`change_over_time`] ran: each status still
/// in place at a poll, once, in order, under ids numbering them from 1, ending with the last.
fn check_status_events(events: &[&Value]) {
    let first = first_by_id(events);

    let ids: Vec<&str> = first
        .iter()
        .map(|event| output::field(event, "id"))
        .collect();
    let numbered: Vec<String> = (1..=first.len())
        .map(|number| format!("changed:{number}"))
        .collect();

    let steps: Vec<u64> = first
        .iter()
        .map(|event| {
            let status = output::field(event, "output");

            status
                .strip_prefix("step ")
                .and_then(|step| step.parse().ok())
                .expect("a status names its step")
        })
        .collect();

    let kinds: BTreeSet<&str> = events
        .iter()
        .map(|event| output::field(event, "type"))
        .collect();

    assert_eq!(ids, numbered);
    assert!(steps.windows(2).all(|pair| pair[0] < pair[1]), "{steps:?}");
    assert_eq!(steps.last(), Some(&STEPS));
    assert_eq!(kinds, BTreeSet::from(["command.changed"]));
}

/// A `json` poll's events, replays included, while [`change_over_time`] ran: each job still
/// queued at a poll, once for each time it was queued, those finished at the end at most, and
/// job 0 at most once, for its return; and only queued jobs, under ids numbering the polls
/// that found them.
fn check_job_events(events: &[&Value]) {
    let first = first_by_id(events);

    let numbers: Vec<u64> = first
        .iter()
        .map(|event| {
            let (number, _job) = output::field(event, "id")
                .split_once(':')
                .expect("a record's id is numbered");

            number.parse().expect("a record's number is a number")
        })
        .collect();

    let jobs: Vec<&str> = first
        .iter()
        .map(|event| output::field(&event["record"], "id"))
        .collect();

    let ids: Vec<&str> = first
        .iter()
        .map(|event| output::field(event, "id"))
        .collect();
    let expected_ids: Vec<String> = numbers
        .iter()
        .zip(&jobs)
        .map(|(number, job)| format!("{number}:{job}"))
        .collect();

    let reported: BTreeSet<&str> = jobs.iter().copied().collect();
    let remaining: BTreeSet<String> = jobs_after_zero(STEPS);
    let finished: BTreeSet<String> = (0..=STEPS).map(|number| format!("job-{number}")).collect();

    let states: BTreeSet<&str> = first
        .iter()
        .map(|event| output::field(&event["record"], "state"))
        .collect();

    assert!(
        numbers.windows(2).all(|pair| pair[0] <= pair[1]),
        "{numbers:?}"
    );
    assert_eq!(ids, expected_ids);
    assert_eq!(reported.len(), jobs.len(), "{jobs:?}");
    assert!(
        remaining.iter().all(|job| reported.contains(job.as_str())),
        "{jobs:?}"
    );
    assert!(
        reported.iter().all(|job| finished.contains(*job)),
        "{jobs:?}"
    );
    assert_eq!(states, BTreeSet::from(["queued"]));
}

/// The jobs queued at `step` besides job 0.
fn jobs_after_zero(step: u64) -> BTreeSet<String> {
    jobs(step)
        .into_iter()
        .filter(|number| *number != 0)
        .map(|number| format!("job-{number}"))
        .collect()
}

/// A stream's events, replays included, while [`change_over_time`] ran: each record `include`
/// matches, once, in order.
fn check_stream_events(events: &[&Value], streamed: &[String]) {
    let first: Vec<&str> = first_by_id(events)
        .iter()
        .map(|event| output::field(event, "id"))
        .collect();

    let kinds: BTreeSet<&str> = events
        .iter()
        .map(|event| output::field(event, "type"))
        .collect();

    assert_eq!(first, streamed);
    assert_eq!(kinds, BTreeSet::from(["command.record"]));
}

/// The events in `lines` of [`Commands`]' sources, as [`check_status_events`],
/// [`check_job_events`] and [`check_stream_events`] have them, given the ids `streamed`.
pub fn check_command_events(lines: &[&Record], streamed: &[String]) {
    let events = |name: &str| -> Vec<&Value> {
        let key = key(name);

        lines
            .iter()
            .filter(|line| line.source == key)
            .map(|line| &line.event)
            .collect()
    };

    check_status_events(&events("status"));
    check_job_events(&events("jobs"));
    check_stream_events(&events("stream"), streamed);
}
