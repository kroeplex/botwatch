//! The spec's sources besides Slack and GitHub: a JSON-lines file, a git repository, a Pub/Sub
//! subscription, a bucket's IAM policy and command sources, each with some history before the
//! sources start and each but the policy holding what it finds for a moment; the changes made
//! to them over time; and whether the sources have caught up with them.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::duration::Span;
use crate::pubsub::testing::FakePubSub;
use crate::pubsub::testing::SUBSCRIPTION;
use crate::pubsub::testing::TOPIC;
use crate::spec::activity;
use crate::spec::activity::STEPS;
use crate::spec::commands::Commands;
use crate::spec::conversation::RING_TOPIC;
use crate::spec::conversation::RINGS;
use crate::spec::iam;
use crate::spec::iam::FakeIam;
use crate::spec::output;
use crate::state::StateFile;
use crate::time::Time;

/// How long the file, git, Pub/Sub, status and stream sources hold what they find.
const DELAY: Duration = Duration::from_millis(30);

/// How often the file source polls.
const FILE_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// How often the git source polls.
const GIT_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// The ref the git source watches.
const MAIN: &str = "refs/heads/main";

/// The SHA-1 of the empty tree, which every repository has without writing it.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// The step of [`Local::new`]'s history that merges two commits.
const MERGE_STEP: u64 = 5;

/// Appends each of `records` to the file at `path` as a JSON line, returning the offset each
/// starts at.
fn append(path: &Path, records: &[Value]) -> Vec<u64> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("the file opens");

    let mut offset = file.metadata().expect("the file has metadata").len();
    let mut offsets = Vec::new();

    for record in records {
        let line = format!("{record}\n");
        file.write_all(line.as_bytes())
            .expect("the file is appended to");

        offsets.push(offset);
        offset += line.len() as u64;
    }

    offsets
}

/// A repository whose commits all have the empty tree, made with `commit-tree`, so that no
/// working tree is needed.
#[derive(Clone)]
struct Repository {
    path: PathBuf,
}

impl Repository {
    fn create(path: PathBuf) -> Self {
        std::fs::create_dir_all(&path).expect("the repository's directory is made");

        let repository = Self { path };
        repository.git(&[
            "init",
            "--quiet",
            "--initial-branch=main",
            "--ref-format=files",
        ]);

        repository
    }

    /// Runs git in the repository, as a fixed author, without the machine's own settings,
    /// such as commit signing, returning its stdout, trimmed.
    fn git(&self, arguments: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.path)
            .args(arguments)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Ada Lovelace")
            .env("GIT_AUTHOR_EMAIL", "ada@example.com")
            .env("GIT_COMMITTER_NAME", "Charles Babbage")
            .env("GIT_COMMITTER_EMAIL", "charles@example.com")
            .output()
            .expect("git runs");

        assert!(output.status.success(), "git {arguments:?}: {output:?}");

        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// A new commit after `parents`, moving no ref.
    fn commit(&self, subject: &str, parents: &[&str]) -> String {
        let mut arguments = vec!["commit-tree", EMPTY_TREE];

        for parent in parents {
            arguments.extend(["-p", parent]);
        }

        arguments.extend(["-m", subject]);

        self.git(&arguments)
    }

    /// Moves `main` to `sha` without running git, by writing its loose ref file atomically,
    /// so that it costs nothing however loaded the machine.
    fn move_main(&self, sha: &str) {
        let path = self.path.join(".git").join(MAIN);
        let written = path.with_extension("new");

        std::fs::create_dir_all(path.parent().expect("a ref has a directory"))
            .expect("the ref's directory is made");
        std::fs::write(&written, format!("{sha}\n")).expect("the ref is written");
        std::fs::rename(&written, &path).expect("the ref is moved into place");
    }
}

/// Commits the history `main` moves along after `base`, one step a merge of two commits made
/// for it, returning each step's commit, and each commit that lands, with its parents.
fn commit_history(
    repository: &Repository,
    base: &str,
) -> (Vec<String>, BTreeMap<String, Vec<String>>) {
    let mut steps: Vec<String> = Vec::new();
    let mut parents: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for number in 1..=STEPS {
        let main = steps.last().map_or(base, String::as_str).to_owned();

        let merged = if number == MERGE_STEP {
            let side = repository.commit("Add the retry", &[&main]);
            let beside = repository.commit("Log each retry", &[&main]);

            parents.insert(side.clone(), vec![main.clone()]);
            parents.insert(beside.clone(), vec![main]);

            vec![beside, side]
        } else {
            vec![main]
        };

        let merged_refs: Vec<&str> = merged.iter().map(String::as_str).collect();
        let step = repository.commit(&format!("Step {number}"), &merged_refs);

        parents.insert(step.clone(), merged);
        steps.push(step);
    }

    (steps, parents)
}

/// The spec's local and Google Cloud sources' worlds, each with some history before the
/// sources start.
pub struct Local {
    /// Where the config is, which the commands run in.
    pub directory: PathBuf,

    /// The JSON-lines file.
    pub path: PathBuf,

    repository: Repository,

    /// The commit `main` is at as the sources start.
    base: String,

    /// The commit `main` moves to at each step of [`Self::commit_over_time`], made in advance.
    steps: Vec<String>,

    /// Each commit that lands after `base`, by SHA, with its parents.
    pub parents: BTreeMap<String, Vec<String>>,

    /// Pub/Sub, holding the source's subscription and the doorbell's.
    pub pubsub: Arc<FakePubSub>,

    /// When the Pub/Sub source starts: after a backlog that it never reports.
    started: Time,

    pub iam: Arc<FakeIam>,

    commands: Commands,
}

impl Local {
    /// Every world, in `directory`, as the sources start.
    pub fn new(directory: &Path) -> Self {
        let path = directory.join("log.jsonl");
        append(
            &path,
            &[serde_json::json!({"n": 0}), serde_json::json!({"skip": 0})],
        );

        let repository = Repository::create(directory.join("repo"));
        let before = repository.commit("Start the project", &[]);
        let base = repository.commit("Add the client", &[&before]);
        repository.move_main(&base);

        let (steps, parents) = commit_history(&repository, &base);

        let pubsub = FakePubSub::new();
        let now = chrono::Utc::now();
        let started = Time::of(now);

        pubsub
            .state()
            .subscriptions
            .insert(RINGS.to_owned(), RING_TOPIC.to_owned());
        pubsub.publish_at(
            br#"{"n": 0}"#,
            &[],
            Time::of(now - chrono::TimeDelta::seconds(1)),
        );

        Self {
            directory: directory.to_path_buf(),
            path,
            repository,
            base,
            steps,
            parents,
            pubsub,
            started,
            iam: FakeIam::new(),
            commands: Commands::new(directory, DELAY),
        }
    }

    fn file_key(&self) -> String {
        format!("file:{}", self.path.display())
    }

    fn git_key(&self) -> String {
        format!("git:{}#{MAIN}", self.repository.path.display())
    }

    fn pubsub_key() -> String {
        format!("pubsub:{SUBSCRIPTION}")
    }

    fn file_size(&self) -> u64 {
        std::fs::metadata(&self.path)
            .expect("the file has metadata")
            .len()
    }

    /// The sources, each from `start_after`, given the history before the activity, if
    /// `is_started_after`.
    pub fn sources(&self, is_started_after: bool) -> Vec<Value> {
        let delay = Span(DELAY).to_string();

        let mut file = serde_json::json!({
            "type": "file",
            "path": self.path,
            "include": [{"n": r"\d+"}],
            "fields": ["n"],
            "poll_interval": Span(FILE_POLL_INTERVAL).to_string(),
            "delay": delay,
        });

        let mut git = serde_json::json!({
            "type": "git",
            "repo": self.repository.path,
            "ref": MAIN,
            "poll_interval": Span(GIT_POLL_INTERVAL).to_string(),
            "delay": delay,
        });

        let mut pubsub = serde_json::json!({
            "type": "pubsub",
            "subscription": SUBSCRIPTION,
            "topic": TOPIC,
            "include": [{"data.n": r"\d+"}],
            "fields": ["data.n"],
            "delay": delay,
        });

        if is_started_after {
            file["start_after"] = serde_json::json!(self.file_size());
            git["start_after"] = serde_json::json!(self.base);
            pubsub["start_after"] = serde_json::json!(self.started);
        }

        let mut sources = vec![file, git, pubsub, iam::source(is_started_after)];
        sources.extend(self.commands.sources(is_started_after));

        sources
    }

    /// Each source's state, knowing the history before the activity.
    pub fn saved_states(&self) -> BTreeMap<String, Value> {
        let metadata = std::fs::metadata(&self.path).expect("the file has metadata");

        let mut states = BTreeMap::from([
            (
                self.file_key(),
                serde_json::json!({
                    "type": "file",
                    "offset": metadata.len(),
                    "device": metadata.dev(),
                    "inode": metadata.ino(),
                }),
            ),
            (
                self.git_key(),
                serde_json::json!({"type": "git", "cursor": self.base}),
            ),
            (
                Self::pubsub_key(),
                serde_json::json!({"type": "pubsub", "started": self.started}),
            ),
            (iam::key(), iam::saved_state()),
        ]);

        states.extend(self.commands.saved_states());

        states
    }

    /// Whether the sources in `state` have reported everything, holding nothing back, and the
    /// Pub/Sub source's subscription has had every message acknowledged.
    pub fn is_caught_up(&self, state: &StateFile) -> bool {
        let stored = |key: &str| state.sources.get(key);
        let is_holding = |stored: &Value| !stored["held_since"].is_null();

        let is_iam_caught_up = stored(&iam::key())
            .is_some_and(|stored| iam::stored_triples(stored) == self.iam.triples());

        let is_file_caught_up = stored(&self.file_key()).is_some_and(|stored| {
            !is_holding(stored) && stored["offset"].as_u64() == Some(self.file_size())
        });

        let is_git_caught_up = stored(&self.git_key()).is_some_and(|stored| {
            let last = self.steps.last().map(String::as_str);

            !is_holding(stored) && Some(output::field(stored, "cursor")) == last
        });

        let is_pubsub_caught_up = stored(&Self::pubsub_key()).is_some_and(|stored| {
            !is_holding(stored) && self.pubsub.count_unacknowledged_on(SUBSCRIPTION) == 0
        });

        is_iam_caught_up
            && is_file_caught_up
            && is_git_caught_up
            && is_pubsub_caught_up
            && self.commands.is_caught_up(state)
    }

    /// Moves `main` along the history, a step at a time, as commits and a merge land on it.
    pub fn commit_over_time(&self) -> impl Future<Output = ()> + Send + 'static {
        let repository = self.repository.clone();
        let steps = self.steps.clone();

        async move {
            for sha in steps {
                activity::step().await;
                repository.move_main(&sha);
            }
        }
    }
}

/// Appends a record that the file source includes every step, each with one it doesn't,
/// returning the `id` each included one takes.
pub async fn append_over_time(path: PathBuf) -> Vec<String> {
    let mut ids = Vec::new();

    for number in 1..=STEPS {
        activity::step().await;

        let offsets = append(
            &path,
            &[
                serde_json::json!({"n": number}),
                serde_json::json!({"skip": number}),
            ],
        );
        ids.push(format!("0:{}", offsets[0]));
    }

    ids
}

/// Publishes a message that the Pub/Sub source includes every step, each with one it doesn't,
/// and has Pub/Sub deliver again whatever is leased twice along the way, returning the ID of
/// each included one.
pub async fn publish_over_time(pubsub: Arc<FakePubSub>) -> Vec<String> {
    let mut ids = Vec::new();

    for number in 1..=STEPS {
        activity::step().await;

        ids.push(pubsub.publish(serde_json::json!({"n": number}).to_string().as_bytes(), &[]));
        pubsub.publish(
            serde_json::json!({"skip": number}).to_string().as_bytes(),
            &[],
        );

        if [4, 9].contains(&number) {
            pubsub.expire_leases();
        }
    }

    ids
}
