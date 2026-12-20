//! The git source: the commits that land on a ref of a local repository, read by running git
//! as a subprocess. botwatch never fetches; it watches the repository as it is.

use std::fmt;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use chrono::DateTime;
use regex::Regex;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde_json::Value;
use tokio::process::Command;

use crate::config::ConfigError;
use crate::config::SourceConfig;
use crate::delay::Delay;
use crate::delay::Held;
use crate::driver::Deferred;
use crate::driver::Detected;
use crate::driver::Pacing;
use crate::driver::PollError;
use crate::driver::Polled;
use crate::driver::Poller;
use crate::duration::Span;
use crate::registry::Built;
use crate::registry::Configs;
use crate::registry::Policy;
use crate::registry::SourceType;
use crate::registry::Stored;
use crate::registry::Watched;
use crate::service::Needs;
use crate::service::Services;
use crate::settings;
use crate::settings::InvalidSetting;
use crate::settings::LocalDefaults;
use crate::settings::LocalPath;
use crate::source;
use crate::source::BoxSource;
use crate::source::SourceError;
use crate::time::Time;

/// The source type, as a config's `type` and a state's.
pub const TYPE: &str = "git";

/// How often a source polls unless it sets its own `poll_interval`.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// The most commits one report carries: the newest, after a `git.commits_skipped` for the
/// rest.
pub const MAX_COMMITS: usize = 100;

/// How much of a commit's SHA `botwatch show` prints.
const SHA_SHOWN: usize = 12;

/// Each commit's SHA, author's name and email, committer time and subject, a line each: none
/// of them can hold a newline.
const FORMAT: &str = "%H%n%an%n%ae%n%ct%n%s";

/// The git executable, found on `PATH`.
const PROGRAM: &str = "git";

/// What git runs with: reading never takes the index lock, so a watcher can't hold up a
/// commit, and git never prompts, and speaks in one locale.
const ENVIRONMENT: [(&str, &str); 3] = [
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("LC_ALL", "C"),
];

/// The variables git runs without, which would point it somewhere other than the repository.
const DROPPED: [&str; 4] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
];

/// A commit's full SHA, SHA-1 or SHA-256.
static SHA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[0-9a-f]{40}(?:[0-9a-f]{24})?\z").unwrap());

/// A ref's full name, short of the rules [`Ref::parse`] adds.
static REF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\Arefs/[^\s~^:?*\[\\]+\z").unwrap());

/// A commit's full SHA, SHA-1 or SHA-256, in lowercase hex.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Sha(String);

impl Sha {
    /// Parses a full SHA, refusing an abbreviated one.
    pub fn parse(text: &str) -> Result<Self, InvalidSetting> {
        SHA.is_match(text)
            .then(|| Self(text.to_owned()))
            .ok_or_else(|| InvalidSetting(format!("not a commit's full SHA: {text:?}")))
    }

    /// The SHA as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Its first digits, as `botwatch show` prints it.
    fn short(&self) -> &str {
        self.0.get(..SHA_SHOWN).unwrap_or(self.0.as_str())
    }
}

impl fmt::Display for Sha {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Serialize for Sha {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Sha {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;

        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// A git source's events.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum GitEvent {
    /// A commit landed on the ref. Its `id` is its SHA, and its `time` is when it was
    /// committed.
    #[serde(rename = "git.commit_landed")]
    CommitLanded {
        id: String,
        time: Time,
        sha: Sha,

        /// The first line of its message.
        subject: String,

        /// The author's name.
        author: String,

        /// The author's email.
        email: String,
    },

    /// The ref moved to a commit whose history doesn't hold the one last reported, such as
    /// after a rebase or a reset. The new commits follow. Its `id` is `ref_forced:<moves>`,
    /// and its `time` is when the source found it.
    #[serde(rename = "git.ref_forced")]
    RefForced {
        id: String,
        time: Time,

        /// The commit last reported, which may no longer exist.
        before: Sha,

        after: Sha,
    },

    /// More commits landed than one report carries, and only the newest are reported, after
    /// this. Its `id` is `commits_skipped:<moves>`, and its `time` is when the source found
    /// them.
    #[serde(rename = "git.commits_skipped")]
    CommitsSkipped {
        id: String,
        time: Time,

        /// How many commits were left out.
        count: usize,

        /// The commit last reported.
        before: Sha,

        /// The commit the ref is at.
        after: Sha,
    },
}

/// What a git command that finished printed to stdout, decoded as UTF-8 with replacement,
/// since commit messages aren't always UTF-8, and its exit status.
struct Completed {
    status: i32,
    stdout: String,
}

/// An exit status as `exit status 1`, or as the signal that ended it.
fn describe_status(status: ExitStatus) -> String {
    status
        .code()
        .map_or_else(|| status.to_string(), |code| format!("exit status {code}"))
}

/// The commit a log entry describes, or `None` for one that isn't in [`FORMAT`].
fn parse_commit(entry: &str) -> Option<GitEvent> {
    let mut fields = entry.splitn(5, '\n');

    let sha = Sha::parse(fields.next()?).ok()?;
    let author = fields.next()?.to_owned();
    let email = fields.next()?.to_owned();
    let committed: i64 = fields.next()?.parse().ok()?;
    let subject = fields.next()?.to_owned();
    let time = DateTime::from_timestamp(committed, 0)?;

    Some(GitEvent::CommitLanded {
        id: sha.to_string(),
        time: Time::of(time),
        sha,
        subject,
        author,
        email,
    })
}

/// Why git, run in a repository, failed, which fails the source.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    /// git couldn't be run, such as when it isn't installed.
    #[error("running git: {0}")]
    Run(#[source] std::io::Error),

    /// git exited with a status the call doesn't take, such as on a path that's missing or
    /// isn't a repository, or one it refuses as another user's, with its message.
    #[error("git {command} in {repo}: {message}")]
    Failed {
        command: String,
        repo: String,
        message: String,
    },

    /// git printed what the source can't read.
    #[error("git {command} in {repo} printed what botwatch can't read: {output:?}")]
    Unreadable {
        command: String,
        repo: String,
        output: String,
    },

    /// A name `botwatch add` was given doesn't stand for a ref.
    #[error("{name} is not a ref in {repo}")]
    NotRef { name: String, repo: String },
}

/// A local repository, read by running git in it.
#[derive(Clone, Debug)]
struct Repo {
    path: LocalPath,

    /// The git executable.
    program: PathBuf,
}

impl Repo {
    /// The directory above the repository, which git doesn't search, so that a directory
    /// inside another repository isn't taken for one.
    fn ceiling(&self) -> &Path {
        self.path.as_path().parent().unwrap_or(Path::new("/"))
    }

    /// The error for `command`'s exit with `status`, with git's message from `stderr`.
    fn failure(&self, command: &str, status: ExitStatus, stderr: &[u8]) -> GitError {
        let printed = String::from_utf8_lossy(stderr).trim().to_owned();

        let message = if printed.is_empty() {
            describe_status(status)
        } else {
            printed
        };

        GitError::Failed {
            command: command.to_owned(),
            repo: self.path.to_string(),
            message,
        }
    }

    /// The error for `output`, which `command` printed and the source can't read.
    fn unreadable(&self, command: &str, output: &str) -> GitError {
        GitError::Unreadable {
            command: command.to_owned(),
            repo: self.path.to_string(),
            output: output.to_owned(),
        }
    }

    /// Runs `git -C <repo> --no-pager <arguments>`, failing with git's message unless it exits
    /// with one of `statuses`. Dropped, it kills git.
    async fn run(&self, arguments: &[&str], statuses: &[i32]) -> Result<Completed, GitError> {
        let mut command = Command::new(&self.program);
        command
            .arg("-C")
            .arg(self.path.as_path())
            .arg("--no-pager")
            .args(arguments)
            .envs(ENVIRONMENT)
            .env("GIT_CEILING_DIRECTORIES", self.ceiling())
            .stdin(Stdio::null())
            .kill_on_drop(true);

        for variable in DROPPED {
            command.env_remove(variable);
        }

        let output = command.output().await.map_err(GitError::Run)?;
        let status = output.status.code().filter(|code| statuses.contains(code));
        let subcommand = arguments.first().copied().unwrap_or_default();

        match status {
            Some(status) => Ok(Completed {
                status,
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            }),
            None => Err(self.failure(subcommand, output.status, &output.stderr)),
        }
    }

    /// The commit `revision` names, peeling an annotated tag, or `None` if there's none.
    async fn resolve(&self, revision: &str) -> Result<Option<Sha>, GitError> {
        let peeled = format!("{revision}^{{commit}}");

        let completed = self
            .run(&["rev-parse", "--verify", "--quiet", &peeled], &[0, 1])
            .await?;

        let printed = completed.stdout.trim();

        (completed.status == 0)
            .then(|| Sha::parse(printed).map_err(|_| self.unreadable("rev-parse", printed)))
            .transpose()
    }

    /// Whether `ancestor` is in `commit`'s history.
    async fn is_ancestor(&self, ancestor: &Sha, commit: &Sha) -> Result<bool, GitError> {
        let arguments = [
            "merge-base",
            "--is-ancestor",
            ancestor.as_str(),
            commit.as_str(),
        ];

        let completed = self.run(&arguments, &[0, 1]).await?;

        Ok(completed.status == 0)
    }

    /// The newest `MAX_COMMITS + 1` commits `revision` covers, oldest first, each after its
    /// parents.
    async fn log(&self, revision: &str) -> Result<Vec<GitEvent>, GitError> {
        let max_count = format!("--max-count={}", MAX_COMMITS + 1);
        let format = format!("--format={FORMAT}");

        // Limited before reversed, so the newest one more than the cap, oldest first. A
        // user's `log.showSignature` would add lines that break the format.
        let arguments = [
            "log",
            "--reverse",
            "--topo-order",
            "--no-show-signature",
            "-z",
            &max_count,
            &format,
            revision,
            "--",
        ];

        let completed = self.run(&arguments, &[0]).await?;

        completed
            .stdout
            .split('\0')
            .filter(|entry| !entry.is_empty())
            .map(|entry| parse_commit(entry).ok_or_else(|| self.unreadable("log", entry)))
            .collect()
    }

    /// How many commits `revision` covers.
    async fn count(&self, revision: &str) -> Result<usize, GitError> {
        let completed = self
            .run(&["rev-list", "--count", revision, "--"], &[0])
            .await?;

        let printed = completed.stdout.trim();

        printed
            .parse()
            .map_err(|_| self.unreadable("rev-list", printed))
    }

    /// The full name of the ref `name` stands for, such as `refs/heads/main` for `main`. A
    /// full name is kept as it is, even if it doesn't exist yet.
    async fn full_name(&self, name: &str) -> Result<String, GitError> {
        let full_name = if name.starts_with("refs/") {
            name.to_owned()
        } else {
            let arguments = ["rev-parse", "--symbolic-full-name", name];

            self.run(&arguments, &[0]).await?.stdout.trim().to_owned()
        };

        if full_name.starts_with("refs/") {
            Ok(full_name)
        } else {
            Err(GitError::NotRef {
                name: name.to_owned(),
                repo: self.path.to_string(),
            })
        }
    }
}

/// The commits new since the cursor.
#[derive(Debug)]
struct Range {
    /// Whether the cursor isn't in the new commit's history, or no longer exists.
    is_forced: bool,

    /// The newest [`MAX_COMMITS`], oldest first, after their parents.
    commits: Vec<GitEvent>,

    /// How many older ones were left out.
    skipped: usize,
}

/// The commits in `new`'s history and not in `cursor`'s, or all of them when `cursor` no
/// longer exists. Only a range over the cap is counted.
async fn list_range(repo: &Repo, cursor: &Sha, new: &Sha) -> Result<Range, GitError> {
    let is_found = repo.resolve(cursor.as_str()).await?.is_some();
    let is_forced = !is_found || !repo.is_ancestor(cursor, new).await?;

    let revision = if is_found {
        format!("{cursor}..{new}")
    } else {
        new.to_string()
    };

    let mut commits = repo.log(&revision).await?;

    let total = if commits.len() > MAX_COMMITS {
        repo.count(&revision).await?
    } else {
        commits.len()
    };

    let kept = commits.split_off(commits.len().saturating_sub(MAX_COMMITS));

    Ok(Range {
        is_forced,
        commits: kept,
        skipped: total.saturating_sub(MAX_COMMITS),
    })
}

/// How far a git source has got: the commit it last reported.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GitState {
    /// The commit last reported, or that the source started from; `None` until the ref is
    /// first seen.
    #[serde(default)]
    pub cursor: Option<Sha>,

    /// How many forced moves and skips the source has reported, which numbers each, so that
    /// no `id` repeats.
    #[serde(default)]
    pub moves: u64,

    /// When the source first found the commits it's holding back, under its `delay`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_since: Option<Time>,
}

impl GitState {
    /// Where the source is up to, for people.
    pub fn describe(&self) -> String {
        let position = self.cursor.as_ref().map_or_else(
            || "waiting for the ref".to_owned(),
            |cursor| format!("at {}", cursor.short()),
        );

        let held = self.held_since.map_or(String::new(), |since| {
            format!(", holding since {} UTC", since.to_seconds_text())
        });

        format!("{position}{held}")
    }
}

impl Held for GitState {
    fn held_since(&self) -> Option<Time> {
        self.held_since
    }

    fn with_held_since(self, held_since: Option<Time>) -> Self {
        Self { held_since, ..self }
    }
}

/// What reporting `range`, from `cursor` to `new`, comes to, found at `now`: any forced move
/// and skip, numbered on from `moves`, then the commits.
fn report(
    cursor: &Sha,
    new: &Sha,
    range: Range,
    moves: u64,
    now: Time,
) -> Polled<GitState, GitEvent> {
    let mut moves = moves;
    let mut events = Vec::new();

    if range.is_forced {
        moves += 1;

        events.push(GitEvent::RefForced {
            id: format!("ref_forced:{moves}"),
            time: now,
            before: cursor.clone(),
            after: new.clone(),
        });
    }

    if range.skipped > 0 {
        moves += 1;

        events.push(GitEvent::CommitsSkipped {
            id: format!("commits_skipped:{moves}"),
            time: now,
            count: range.skipped,
            before: cursor.clone(),
            after: new.clone(),
        });
    }

    events.extend(range.commits);

    Polled {
        state: GitState {
            cursor: Some(new.clone()),
            moves,
            held_since: None,
        },
        events,
        active_at: None,
    }
}

/// A failed git command as a poll's failure, which fails the source.
fn fatal(error: GitError) -> PollError {
    PollError::Fatal(Box::new(error))
}

/// The state a poll that reports nothing leaves, with the ref at `new`: `saved`'s, or for a
/// source yet to see its ref, at the first commit it sees there, silently. A ref that's
/// missing reports nothing until it's back.
fn seen(saved: &GitState, new: Option<Sha>) -> GitState {
    GitState {
        cursor: saved.cursor.clone().or(new),
        ..saved.clone().with_held_since(None)
    }
}

/// A ref's full name, such as `refs/heads/main` or `refs/tags/v1`, so that it can't be read
/// as a branch, a tag or a path.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Ref(String);

impl Ref {
    /// Parses a full ref name, refusing a short one and what git refuses as a ref's name.
    pub fn parse(text: &str) -> Result<Self, InvalidSetting> {
        let is_valid = REF.is_match(text)
            && !text.contains("..")
            && !text.contains("@{")
            && !text.contains("//")
            && !text.ends_with(['/', '.'])
            && !text.ends_with(".lock");

        is_valid.then(|| Self(text.to_owned())).ok_or_else(|| {
            InvalidSetting(format!(
                "not a full ref name such as refs/heads/main: {text:?}"
            ))
        })
    }

    /// The name as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Ref {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Serialize for Ref {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Ref {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;

        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// The git poller: it resolves the ref each poll, and lists what's new only when the driver
/// reports it, so that a poll under a delay runs only `rev-parse` until the hold falls due.
struct GitPoller {
    repo: Repo,
    reference: Ref,
}

impl GitPoller {
    /// The commit the ref is at, if it exists.
    async fn resolve_ref(&self) -> Result<Option<Sha>, PollError> {
        self.repo
            .resolve(self.reference.as_str())
            .await
            .map_err(fatal)
    }
}

impl Poller for GitPoller {
    type State = GitState;

    type Event = GitEvent;

    async fn poll(&mut self, saved: &GitState) -> Result<Polled<GitState, GitEvent>, PollError> {
        let new = self.resolve_ref().await?;
        let now = Time::now();

        let polled = match (&saved.cursor, new) {
            (Some(cursor), Some(new)) if new != *cursor => {
                let range = list_range(&self.repo, cursor, &new).await.map_err(fatal)?;

                report(cursor, &new, range, saved.moves, now)
            }
            (_, new) => Polled {
                state: seen(saved, new),
                events: Vec::new(),
                active_at: None,
            },
        };

        Ok(polled)
    }

    // A ref that has moved from the cursor always has something to report: a forced move, or
    // at least one commit.
    async fn detect(&mut self, saved: &GitState) -> Result<Detected<GitState>, PollError> {
        let new = self.resolve_ref().await?;

        let is_new = matches!((&saved.cursor, &new), (Some(cursor), Some(new)) if new != cursor);

        Ok(Detected {
            state: seen(saved, new),
            is_new,
        })
    }
}

/// A fresh source's state: at the commit the ref is at, or waiting for the ref.
async fn find_start(repo: Repo, reference: Ref) -> Result<GitState, SourceError> {
    let cursor = repo
        .resolve(reference.as_str())
        .await
        .map_err(|error| SourceError::Failed(Box::new(error)))?;

    Ok(GitState {
        cursor,
        ..GitState::default()
    })
}

/// Watches the commits that land on a ref of a local repository.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GitConfig {
    /// The repository's working tree or git directory.
    pub repo: LocalPath,

    /// The ref's full name, such as `refs/heads/main`.
    #[serde(rename = "ref")]
    pub reference: Ref,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval: Option<Span>,

    /// How long after it finds a commit it reports, with those landed meanwhile; `0s`
    /// reports each poll's at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<Span>,

    /// How long it can go without events before it's reported as `botwatch.source_quiet`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_after: Option<Span>,

    /// Where the source starts while it has no saved state: after this commit. Without it,
    /// the source starts at the ref's commit as the run that first watches it finds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_after: Option<Sha>,
}

impl GitConfig {
    /// A git source's config, as its type reads it, checked.
    pub fn parse(source: &SourceConfig) -> Result<Self, ConfigError> {
        let config: Self = source.read()?;
        config.check()?;

        Ok(config)
    }

    /// A git source as it runs: its config, with `defaults`, its type's as written, applied
    /// to the settings it leaves unset, each checked.
    pub fn running(source: &SourceConfig, defaults: Option<&Value>) -> Result<Self, ConfigError> {
        let running = Self::parse(source)?.resolve(&LocalDefaults::read(defaults)?);
        running.check()?;

        Ok(running)
    }

    /// The source's key, `git:<repo>#<ref>`.
    pub fn key(&self) -> String {
        format!("{TYPE}:{}#{}", self.repo, self.reference)
    }

    /// How long it can go quiet before it's reported, if ever.
    pub fn quiet_after(&self) -> Option<Duration> {
        self.quiet_after.map(|Span(duration)| duration)
    }

    /// Checks the settings serde can't: a poll interval more than zero, and a `quiet_after`
    /// in range.
    pub fn check(&self) -> Result<(), InvalidSetting> {
        settings::check_positive("poll_interval", self.poll_interval)?;
        settings::check_quiet_after(self.quiet_after)
    }

    /// This source as it runs: with each setting it leaves unset that `defaults` gives.
    pub fn resolve(&self, defaults: &LocalDefaults) -> Self {
        Self {
            poll_interval: self.poll_interval.or(defaults.poll_interval),
            delay: self.delay.or(defaults.delay),
            quiet_after: self.quiet_after.or(defaults.quiet_after),
            ..self.clone()
        }
    }

    /// The state it starts from while it has no saved state, if not the ref's current
    /// commit.
    pub fn start_state(&self) -> Option<GitState> {
        self.start_after.clone().map(|cursor| GitState {
            cursor: Some(cursor),
            ..GitState::default()
        })
    }

    /// Its source, running git as `program`, as [`GitConfig::watch`] describes.
    fn source(
        &self,
        stored: Option<&Value>,
        policy: Policy,
        program: &Path,
    ) -> Result<BoxSource, SourceError> {
        let stored: Option<GitState> = source::untag_state(TYPE, stored)?;

        let is_peek = policy == Policy::Peek;

        let delay = self
            .delay
            .filter(|_delay| !is_peek)
            .map_or(Duration::ZERO, |span| span.0);

        let pacing = Pacing {
            poll_interval: self
                .poll_interval
                .map_or(DEFAULT_POLL_INTERVAL, |span| span.0),
            active: None,
            delay: Delay(delay),
            once: is_peek,
        };

        let repo = Repo {
            path: self.repo.clone(),
            program: program.to_path_buf(),
        };

        let poller = GitPoller {
            repo: repo.clone(),
            reference: self.reference.clone(),
        };

        let source = Deferred::new(
            stored.or_else(|| self.start_state()),
            find_start(repo, self.reference.clone()),
            move |_start: &GitState| poller,
            pacing,
        );

        Ok(source::erase(TYPE, source))
    }

    /// Its source, from `stored`, its saved state, or else its `start_after`, or else from
    /// the ref's commit as it first starts. For a peek, it makes one poll, and holds nothing
    /// back, since a peek saves nothing for a delay to protect.
    pub fn watch(&self, stored: Option<&Value>, policy: Policy) -> Result<BoxSource, SourceError> {
        self.source(stored, policy, Path::new(PROGRAM))
    }

    /// Where a source is up to, for people, from its stored state, if it's a git state.
    pub fn describe(stored: &Value) -> Option<String> {
        let state: Option<GitState> = source::untag_state(TYPE, Some(stored)).ok().flatten();

        state.map(|state| state.describe())
    }
}

/// The full name of the ref `name` stands for in `repo`, such as `refs/heads/main` for
/// `main`, as `botwatch add` watches it. A full name is kept as it is, even if it doesn't
/// exist yet.
pub async fn full_name(repo: &LocalPath, name: &str) -> Result<String, GitError> {
    let repo = Repo {
        path: repo.clone(),
        program: PathBuf::from(PROGRAM),
    };

    repo.full_name(name).await
}

/// A git source as it runs, from its config, with `defaults` applied, and its stored state
/// in `stored`, by its key.
fn build_source(
    source: &SourceConfig,
    defaults: Option<&Value>,
    stored: &Stored,
    policy: Policy,
) -> Result<(String, BoxSource), ConfigError> {
    let config = GitConfig::running(source, defaults)?;
    let key = config.key();
    let state = stored.get(&key);

    let watching = config
        .watch(state, policy)
        .map_err(|error| ConfigError::Source {
            key: key.clone(),
            error,
        })?;

    Ok((key, watching))
}

/// The git source type, whose sources are each built on their own.
pub struct GitType;

impl SourceType for GitType {
    fn kind(&self) -> &'static str {
        TYPE
    }

    fn check_defaults(&self, defaults: &Value) -> Result<(), ConfigError> {
        LocalDefaults::read(Some(defaults))?;

        Ok(())
    }

    fn watched(
        &self,
        source: &SourceConfig,
        defaults: Option<&Value>,
    ) -> Result<Watched, ConfigError> {
        let running = GitConfig::running(source, defaults)?;

        Ok(Watched {
            key: running.key(),
            quiet_after: running.quiet_after(),
        })
    }

    fn needs(&self, _configs: &Configs) -> Needs {
        Needs::new()
    }

    fn build(
        &self,
        configs: Configs,
        stored: Stored,
        policy: Policy,
        _services: &Services,
    ) -> Result<Built, ConfigError> {
        let sources: Result<Vec<(String, BoxSource)>, ConfigError> = configs
            .sources
            .iter()
            .map(|source| build_source(source, configs.defaults.as_ref(), &stored, policy))
            .collect();

        Ok(Built {
            sources: sources?,
            ..Built::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command as Process;

    use crate::source::ErasedStep;
    use crate::source::Step;

    const TIMEOUT: Duration = Duration::from_secs(10);

    const MAIN: &str = "refs/heads/main";

    const AUTHOR: &str = "Ada Lovelace";

    const EMAIL: &str = "ada@example.com";

    /// A commit no repository has.
    const MISSING: &str = "0123456789abcdef0123456789abcdef01234567";

    /// The SHA-1 of the empty tree, which every repository has without writing it.
    const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

    /// The `fast-import` command for the `number`th of a run of commits on `main`, after
    /// `parent`, if given.
    fn import_command(number: usize, parent: Option<&str>) -> String {
        let subject = format!("Commit {number}");
        let time = 1_785_600_000 + number;
        let signature = format!("{AUTHOR} <{EMAIL}> {time} +0000");
        let from = parent.map_or(String::new(), |parent| format!("from {parent}\n"));

        format!(
            "commit {MAIN}\nauthor {signature}\ncommitter {signature}\ndata {}\n{subject}\n{from}\n",
            subject.len()
        )
    }

    /// A repository whose commits all have the empty tree, made with `commit-tree` and
    /// `update-ref`, so that no working tree is needed.
    struct Repository {
        path: PathBuf,
    }

    impl Repository {
        fn create(path: PathBuf) -> Self {
            std::fs::create_dir_all(&path).unwrap();

            let repository = Self { path };
            repository.git(&["init", "--quiet", "--initial-branch=main"]);

            repository
        }

        /// git in the repository, as a fixed author, without the machine's own settings,
        /// such as commit signing.
        fn command(&self, arguments: &[&str]) -> Process {
            let mut command = Process::new("git");
            command
                .arg("-C")
                .arg(&self.path)
                .args(arguments)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", AUTHOR)
                .env("GIT_AUTHOR_EMAIL", EMAIL)
                .env("GIT_COMMITTER_NAME", "Charles Babbage")
                .env("GIT_COMMITTER_EMAIL", "charles@example.com");

            command
        }

        /// Runs git in the repository, returning its stdout, trimmed.
        fn git(&self, arguments: &[&str]) -> String {
            let output = self.command(arguments).output().unwrap();

            assert!(output.status.success(), "git {arguments:?}: {output:?}");

            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        }

        /// The commit `reference` is at, if it exists.
        fn find(&self, reference: &str) -> Option<String> {
            let output = self
                .command(&["rev-parse", "--verify", "--quiet", reference])
                .output()
                .unwrap();

            output
                .status
                .success()
                .then(|| String::from_utf8(output.stdout).unwrap().trim().to_owned())
        }

        /// A new commit after `parents`, committed at `time`, if given, as a Unix time.
        fn commit_after(&self, subject: &str, parents: &[&str], time: Option<i64>) -> String {
            let mut arguments = vec!["commit-tree", EMPTY_TREE];

            for parent in parents {
                arguments.extend(["-p", parent]);
            }

            arguments.extend(["-m", subject]);

            let mut command = self.command(&arguments);

            if let Some(time) = time {
                command.env("GIT_COMMITTER_DATE", format!("{time} +0000"));
            }

            let output = command.output().unwrap();

            assert!(output.status.success(), "commit-tree: {output:?}");

            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        }

        /// A new commit on `reference`, after its commit if it has one, moving it there.
        fn commit_on(&self, reference: &str, subject: &str) -> String {
            let parent = self.find(reference);
            let parents: Vec<&str> = parent.iter().map(String::as_str).collect();

            let sha = self.commit_after(subject, &parents, None);
            self.move_ref(reference, &sha);

            sha
        }

        fn commit(&self, subject: &str) -> String {
            self.commit_on(MAIN, subject)
        }

        /// `count` commits in a row on `main`, oldest first, in one `fast-import`.
        fn commit_many(&self, count: usize) -> Vec<String> {
            let found = self.find(MAIN);

            let commands: String = (0..count)
                .map(|number| import_command(number, found.as_deref().filter(|_| number == 0)))
                .collect();

            let mut child = self
                .command(&["fast-import", "--quiet"])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();

            child
                .stdin
                .take()
                .unwrap()
                .write_all(commands.as_bytes())
                .unwrap();

            assert!(child.wait().unwrap().success());

            let count = format!("--max-count={count}");
            let listed = self.git(&["rev-list", "--reverse", &count, MAIN]);

            listed.split_whitespace().map(str::to_owned).collect()
        }

        /// Moves `reference` to `sha`, as a reset or a forced push does.
        fn move_ref(&self, reference: &str, sha: &str) {
            self.git(&["update-ref", reference, sha]);
        }

        fn delete(&self, reference: &str) {
            self.git(&["update-ref", "-d", reference]);
        }
    }

    fn repository(directory: &tempfile::TempDir) -> Repository {
        Repository::create(directory.path().join("repo"))
    }

    fn state(cursor: &str, moves: u64) -> GitState {
        GitState {
            cursor: Some(Sha::parse(cursor).unwrap()),
            moves,
            held_since: None,
        }
    }

    /// A source on `reference` in `repository`, polled often, from `stored`, if given, running
    /// git as `program`.
    fn watch_as(
        repository: &Repository,
        reference: &str,
        stored: Option<GitState>,
        delay: &str,
        program: &Path,
    ) -> BoxSource {
        let config: GitConfig = serde_json::from_value(serde_json::json!({
            "repo": repository.path,
            "ref": reference,
            "poll_interval": "10ms",
            "delay": delay,
        }))
        .unwrap();

        let stored = stored.map(|state| {
            let mut tagged = serde_json::to_value(state).unwrap();
            tagged["type"] = serde_json::json!(TYPE);

            tagged
        });

        config
            .source(
                stored.as_ref(),
                Policy::Run {
                    has_state_file: true,
                },
                program,
            )
            .unwrap()
    }

    fn watch(
        repository: &Repository,
        reference: &str,
        stored: Option<GitState>,
        delay: &str,
    ) -> BoxSource {
        watch_as(repository, reference, stored, delay, Path::new(PROGRAM))
    }

    /// An executable `sh` script at `path`, of `body`, to run in git's place.
    fn write_program(path: &Path, body: &str) -> PathBuf {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();

        path.to_path_buf()
    }

    fn is_alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    /// The pid a program run in git's place wrote to `path`, once it has.
    async fn started_pid(path: &Path) -> i32 {
        loop {
            let written = std::fs::read_to_string(path).unwrap_or_default();

            if let Ok(pid) = written.trim().parse() {
                break pid;
            }

            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Whether `pid` has gone, and been reaped, within five seconds.
    async fn goes(pid: i32) -> bool {
        let mut tries = 0;

        while is_alive(pid) && tries < 250 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            tries += 1;
        }

        !is_alive(pid)
    }

    /// The source's next step, which must be an update, saved as the run saves it.
    async fn next(source: &mut BoxSource) -> (Vec<Value>, GitState) {
        let step = tokio::time::timeout(TIMEOUT, source.next())
            .await
            .unwrap()
            .unwrap();

        source.saved();

        updated(step)
    }

    /// An update's events and state.
    fn updated(step: ErasedStep) -> (Vec<Value>, GitState) {
        match step {
            Step::Update(update) => {
                let state = source::untag_state(TYPE, Some(&update.state)).unwrap();

                (update.events, state.unwrap())
            }
            other => panic!("not an update: {other:?}"),
        }
    }

    /// Each event as its commit's SHA, or as its type and `id`.
    fn summarize(events: &[Value]) -> Vec<String> {
        events
            .iter()
            .map(|event| match event["type"].as_str() {
                Some("git.commit_landed") => event["sha"].as_str().unwrap().to_owned(),
                _ => format!("{} {}", event["type"], event["id"]).replace('"', ""),
            })
            .collect()
    }

    #[tokio::test]
    async fn watch_reports_each_commit_oldest_first() {
        let directory = tempfile::tempdir().unwrap();
        let repository = repository(&directory);
        let base = repository.commit("Start the project");
        let mut source = watch(&repository, MAIN, None, "0s");

        let (_, checkpoint) = next(&mut source).await;
        let first = repository.commit_after("Add the parser", &[&base], Some(1_785_600_000));
        repository.move_ref(MAIN, &first);
        let second = repository.commit("Fix the parser\n\nIt was off by one.");
        let (events, state) = next(&mut source).await;

        assert_eq!(checkpoint, self::state(&base, 0));
        assert_eq!(summarize(&events), [first.clone(), second.clone()]);
        assert_eq!(
            events[0],
            serde_json::json!({
                "type": "git.commit_landed",
                "id": first,
                "time": "2026-08-01T16:00:00.000Z",
                "sha": first,
                "subject": "Add the parser",
                "author": AUTHOR,
                "email": EMAIL,
            })
        );
        assert_eq!(events[1]["subject"], "Fix the parser");
        assert_eq!(state, self::state(&second, 0));
    }

    #[tokio::test]
    async fn watch_reports_a_merge_after_its_parents() {
        let directory = tempfile::tempdir().unwrap();
        let repository = repository(&directory);
        let base = repository.commit("Start the project");
        let side = repository.commit_after("Draft the docs", &[&base], None);
        let main = repository.commit("Add the parser");
        let merge = repository.commit_after("Merge the docs", &[&main, &side], None);
        repository.move_ref(MAIN, &merge);
        let mut source = watch(&repository, MAIN, Some(state(&base, 0)), "0s");

        next(&mut source).await;
        let (events, _) = next(&mut source).await;

        let mut reported = summarize(&events);
        let last = reported.last().cloned();
        reported.sort();
        let mut expected = vec![side, main, merge.clone()];
        expected.sort();
        assert_eq!(reported, expected);
        assert_eq!(last, Some(merge));
    }

    #[tokio::test]
    async fn watch_reports_a_forced_move_then_the_new_commits() {
        let directory = tempfile::tempdir().unwrap();
        let repository = repository(&directory);
        let base = repository.commit("Start the project");
        let dropped = repository.commit("Add the parser");
        let mut source = watch(&repository, MAIN, Some(state(&dropped, 2)), "0s");

        next(&mut source).await;
        repository.move_ref(MAIN, &base);
        let rebased = repository.commit("Add the parser, rebased");
        let (events, state) = next(&mut source).await;

        assert_eq!(
            summarize(&events),
            ["git.ref_forced ref_forced:3".to_owned(), rebased.clone()]
        );
        assert_eq!(events[0]["before"], dropped.as_str());
        assert_eq!(events[0]["after"], rebased.as_str());
        assert_eq!(state, self::state(&rebased, 3));
    }

    #[tokio::test]
    async fn watch_reports_a_move_back_as_forced() {
        let directory = tempfile::tempdir().unwrap();
        let repository = repository(&directory);
        let base = repository.commit("Start the project");
        let reported = repository.commit("Add the parser");
        let mut source = watch(&repository, MAIN, Some(state(&reported, 0)), "0s");

        next(&mut source).await;
        repository.move_ref(MAIN, &base);
        let (events, _) = next(&mut source).await;

        assert_eq!(summarize(&events), ["git.ref_forced ref_forced:1"]);
    }

    #[tokio::test]
    async fn watch_counts_a_missing_cursor_as_forced() {
        let directory = tempfile::tempdir().unwrap();
        let repository = repository(&directory);
        let history = repository.commit_many(3);
        let mut source = watch(&repository, MAIN, Some(state(MISSING, 0)), "0s");

        next(&mut source).await;
        let (events, _) = next(&mut source).await;

        let mut expected = vec!["git.ref_forced ref_forced:1".to_owned()];
        expected.extend(history);
        assert_eq!(summarize(&events), expected);
    }

    #[tokio::test]
    async fn watch_reports_the_newest_commits_after_a_skip() {
        let directory = tempfile::tempdir().unwrap();
        let repository = repository(&directory);
        let base = repository.commit("Start the project");
        let mut source = watch(&repository, MAIN, None, "0s");

        next(&mut source).await;
        let landed = repository.commit_many(MAX_COMMITS + 5);
        let (events, state) = next(&mut source).await;

        let newest = landed.last().unwrap();
        assert_eq!(
            events[0],
            serde_json::json!({
                "type": "git.commits_skipped",
                "id": "commits_skipped:1",
                "time": events[0]["time"],
                "count": 5,
                "before": base,
                "after": newest,
            })
        );
        assert_eq!(summarize(&events[1..]), landed[5..]);
        assert_eq!(state, self::state(newest, 1));
    }

    #[tokio::test]
    async fn watch_counts_a_missing_cursors_whole_history_as_skipped() {
        let directory = tempfile::tempdir().unwrap();
        let repository = repository(&directory);
        let history = repository.commit_many(MAX_COMMITS + 2);
        let mut source = watch(&repository, MAIN, Some(state(MISSING, 0)), "0s");

        next(&mut source).await;
        let (events, _) = next(&mut source).await;

        assert_eq!(
            summarize(&events[..2]),
            [
                "git.ref_forced ref_forced:1",
                "git.commits_skipped commits_skipped:2"
            ]
        );
        assert_eq!(events[1]["count"], 2);
        assert_eq!(summarize(&events[2..]), history[2..]);
    }

    #[tokio::test]
    async fn watch_waits_for_a_missing_ref() {
        let directory = tempfile::tempdir().unwrap();
        let repository = repository(&directory);
        repository.commit("Start the project");
        let branch = "refs/heads/feature";
        let mut source = watch(&repository, branch, None, "0s");

        let (_, checkpoint) = next(&mut source).await;
        let started = repository.commit_on(branch, "Start the feature");
        let seen = next(&mut source).await;
        let landed = repository.commit_on(branch, "Finish the feature");
        let (update, _) = next(&mut source).await;
        repository.delete(branch);
        let pulling = source.next();
        tokio::pin!(pulling);
        let early = tokio::time::timeout(Duration::from_millis(100), &mut pulling).await;
        let back = repository.commit_after("Revive the feature", &[&landed], None);
        repository.move_ref(branch, &back);
        let returned = tokio::time::timeout(TIMEOUT, pulling)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(checkpoint, GitState::default());
        assert_eq!(seen, (Vec::new(), state(&started, 0)));
        assert_eq!(summarize(&update), [landed]);
        assert!(early.is_err());
        assert_eq!(summarize(&updated(returned).0), [back]);
    }

    #[tokio::test]
    async fn watch_peels_an_annotated_tag() {
        let directory = tempfile::tempdir().unwrap();
        let repository = repository(&directory);
        let base = repository.commit("Start the project");
        repository.git(&["tag", "--annotate", "--message", "The first", "v1", &base]);
        let mut source = watch(&repository, "refs/tags/v1", None, "0s");

        let (_, checkpoint) = next(&mut source).await;

        assert_eq!(checkpoint, state(&base, 0));
    }

    #[tokio::test]
    async fn watch_fails_outside_a_repository() {
        let directory = tempfile::tempdir().unwrap();
        let outer = Repository::create(directory.path().join("outer"));
        outer.commit("Start the project");
        let nested = directory.path().join("outer").join("nested");
        std::fs::create_dir(&nested).unwrap();
        let plain = directory.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        let cases = [
            (plain, "not a git repository"),
            (directory.path().join("missing"), "cannot change to"),
            (nested, "not a git repository"),
        ];

        for (path, message) in cases {
            let repository = Repository { path };
            let mut source = watch(&repository, MAIN, None, "0s");

            let failed = source.next().await;

            let error = match failed {
                Err(SourceError::Failed(error)) => error.to_string(),
                other => panic!("not a failure: {other:?}"),
            };
            assert!(error.contains(message), "{error}");
        }
    }

    #[tokio::test]
    async fn watch_holds_commits_for_its_delay() {
        let directory = tempfile::tempdir().unwrap();
        let repository = repository(&directory);
        let base = repository.commit("Start the project");
        let mut source = watch(&repository, MAIN, Some(state(&base, 0)), "200ms");

        next(&mut source).await;
        let first = repository.commit("Add the parser");
        let (held, holding) = next(&mut source).await;
        let held_at = tokio::time::Instant::now();
        let second = repository.commit("Fix the parser");
        let (events, state) = next(&mut source).await;
        let waited = held_at.elapsed();

        assert!(held.is_empty());
        assert_eq!(holding.cursor, Some(Sha::parse(&base).unwrap()));
        assert!(holding.held_since.is_some());
        assert_eq!(summarize(&events), [first, second.clone()]);
        assert_eq!(state, self::state(&second, 0));
        assert!(waited >= Duration::from_millis(180), "{waited:?}");
    }

    #[tokio::test]
    async fn watch_reports_at_once_a_hold_past_its_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let repository = repository(&directory);
        let base = repository.commit("Start the project");
        let landed = repository.commit("Add the parser");
        let held = GitState {
            held_since: Some(Time::of(chrono::Utc::now() - chrono::TimeDelta::minutes(5))),
            ..state(&base, 0)
        };
        let mut source = watch(&repository, MAIN, Some(held.clone()), "1m");

        let (_, checkpoint) = next(&mut source).await;
        let (events, state) = next(&mut source).await;

        assert_eq!(checkpoint, held);
        assert_eq!(summarize(&events), [landed]);
        assert_eq!(state.held_since, None);
    }

    #[tokio::test]
    async fn watch_clears_a_hold_whose_commits_are_gone() {
        let directory = tempfile::tempdir().unwrap();
        let repository = repository(&directory);
        let base = repository.commit("Start the project");
        let mut source = watch(&repository, MAIN, Some(state(&base, 0)), "100ms");

        next(&mut source).await;
        repository.commit("Add the parser");
        let (_, holding) = next(&mut source).await;
        repository.move_ref(MAIN, &base);
        let cleared = next(&mut source).await;

        assert!(holding.held_since.is_some());
        assert_eq!(cleared, (Vec::new(), state(&base, 0)));
    }

    #[tokio::test]
    async fn watch_ends_after_one_poll_in_one_pass_mode() {
        let directory = tempfile::tempdir().unwrap();
        let repository = repository(&directory);
        let base = repository.commit("Start the project");
        let landed = repository.commit("Add the parser");
        let config: GitConfig = serde_json::from_value(serde_json::json!({
            "repo": repository.path,
            "ref": MAIN,
            "start_after": base,
        }))
        .unwrap();
        let mut source = config.watch(None, Policy::Peek).unwrap();

        next(&mut source).await;
        let (events, _) = next(&mut source).await;
        let ended = source.next().await.unwrap();

        assert_eq!(summarize(&events), [landed]);
        assert_eq!(ended, Step::Done);
    }

    #[tokio::test]
    async fn watch_reads_signed_commits_whatever_log_shows() {
        let directory = tempfile::tempdir().unwrap();
        let repository = repository(&directory);
        let base = repository.commit("Start the project");
        let key = directory.path().join("key");
        let key_text = key.to_string_lossy().into_owned();
        let generated = Process::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f", &key_text])
            .output()
            .unwrap();

        assert!(generated.status.success(), "ssh-keygen: {generated:?}");

        let signing_key = format!("user.signingkey={key_text}");
        let signed = repository.git(&[
            "-c",
            "gpg.format=ssh",
            "-c",
            &signing_key,
            "commit-tree",
            EMPTY_TREE,
            "-p",
            &base,
            "-S",
            "-m",
            "Sign the release",
        ]);
        repository.move_ref(MAIN, &signed);
        repository.git(&["config", "log.showSignature", "true"]);
        let mut source = watch(&repository, MAIN, Some(state(&base, 0)), "0s");

        next(&mut source).await;
        let (events, _) = next(&mut source).await;

        assert_eq!(summarize(&events), [signed]);
        assert_eq!(events[0]["subject"], "Sign the release");
    }

    #[tokio::test]
    async fn full_name_resolves_a_short_name_and_keeps_a_full_one() {
        let directory = tempfile::tempdir().unwrap();
        let repository = repository(&directory);
        repository.commit("Start the project");
        let repo = LocalPath::parse(&repository.path.to_string_lossy()).unwrap();

        let short = full_name(&repo, "main").await.unwrap();
        let full = full_name(&repo, "refs/heads/release").await.unwrap();
        let missing = full_name(&repo, "release").await;
        let commit = full_name(&repo, "HEAD~0").await;

        assert_eq!(short, MAIN);
        assert_eq!(full, "refs/heads/release");
        assert!(matches!(missing, Err(GitError::Failed { .. })));
        assert!(matches!(commit, Err(GitError::NotRef { .. })));
    }

    #[test]
    fn ref_parse_refuses_what_isnt_a_full_ref_name() {
        let refused = [
            "main",
            "refs/heads/a..b",
            "refs/heads/main@{1}",
            "refs//heads",
            "refs/heads/",
            "refs/heads/main.",
            "refs/heads/main.lock",
            "refs/heads/a b",
            "refs/heads/a:b",
        ];

        let parsed: Vec<bool> = refused
            .iter()
            .map(|text| Ref::parse(text).is_ok())
            .collect();

        assert_eq!(parsed, [false; 9]);
        assert!(Ref::parse("refs/tags/v1.2.0").is_ok());
    }

    #[test]
    fn sha_parse_takes_a_full_sha_1_or_sha_256() {
        let sha_256 = "a".repeat(64);

        assert!(Sha::parse(MISSING).is_ok());
        assert!(Sha::parse(&sha_256).is_ok());
        assert!(Sha::parse(&MISSING[..12]).is_err());
        assert!(Sha::parse(&MISSING.to_uppercase()).is_err());
    }

    #[test]
    fn git_state_writes_python_s_fields() {
        let waiting = GitState::default();
        let held = GitState {
            held_since: Some(Time::parse("2026-08-01T16:00:00Z").unwrap()),
            ..state(MISSING, 2)
        };

        let written = serde_json::to_value(&waiting).unwrap();
        let read: GitState =
            serde_json::from_value(serde_json::json!({"cursor": MISSING, "moves": 2})).unwrap();

        assert_eq!(written, serde_json::json!({"cursor": null, "moves": 0}));
        assert_eq!(read, state(MISSING, 2));
        assert_eq!(waiting.describe(), "waiting for the ref");
        assert_eq!(
            held.describe(),
            "at 0123456789ab, holding since 2026-08-01 16:00:00 UTC"
        );
    }

    #[test]
    fn git_config_keys_on_its_repo_and_ref_and_refuses_a_short_ref() {
        let config: GitConfig = serde_json::from_value(serde_json::json!({
            "repo": "/home/me/src//botwatch/",
            "ref": MAIN,
        }))
        .unwrap();
        let short: Result<GitConfig, serde_json::Error> =
            serde_json::from_value(serde_json::json!({"repo": "/home/me/src", "ref": "main"}));

        assert_eq!(config.key(), "git:/home/me/src/botwatch#refs/heads/main");
        assert!(short.is_err());
    }

    #[tokio::test]
    async fn watch_runs_only_rev_parse_until_a_hold_falls_due() {
        let directory = tempfile::tempdir().unwrap();
        let repository = repository(&directory);
        let base = repository.commit("Start the project");
        let calls = directory.path().join("calls");
        let wrapper = format!("echo \"$4\" >> '{}'\nexec git \"$@\"", calls.display());
        let program = write_program(&directory.path().join("git"), &wrapper);
        let stored = Some(state(&base, 0));
        let mut source = watch_as(&repository, MAIN, stored, "1s", &program);

        next(&mut source).await;
        let first = repository.commit("Add the parser");
        let (_, holding) = next(&mut source).await;
        let second = repository.commit("Fix the parser");
        let (events, _) = next(&mut source).await;

        let called = std::fs::read_to_string(&calls).unwrap();
        let count = |name: &str| called.lines().filter(|line| *line == name).count();
        assert!(holding.held_since.is_some());
        assert_eq!(summarize(&events), [first, second]);
        assert_eq!((count("merge-base"), count("log")), (1, 1));
        assert_eq!(count("rev-parse") + 2, called.lines().count(), "{called}");
    }

    #[tokio::test]
    async fn run_kills_git_when_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let pid_file = directory.path().join("pid");
        let hanging = format!("echo $$ > '{}'\nexec sleep 30", pid_file.display());
        let repo = Repo {
            path: LocalPath::parse(&directory.path().to_string_lossy()).unwrap(),
            program: write_program(&directory.path().join("git"), &hanging),
        };

        let started = tokio::time::timeout(TIMEOUT, async {
            tokio::select! {
                resolved = repo.resolve(MAIN) => panic!("git ended: {resolved:?}"),
                pid = started_pid(&pid_file) => pid,
            }
        })
        .await
        .unwrap();

        assert!(goes(started).await);
    }

    #[test]
    fn watched_keys_a_source_by_its_repo_and_ref_with_the_types_defaults() {
        let source: SourceConfig = serde_json::from_value(serde_json::json!({
            "type": "git",
            "repo": "/home/me/src/botwatch",
            "ref": MAIN,
        }))
        .unwrap();
        let defaults = serde_json::json!({"quiet_after": "3d"});

        let watched = GitType.watched(&source, Some(&defaults)).unwrap();
        let refused = GitType.check_defaults(&serde_json::json!({"timeout": "5s"}));

        assert_eq!(
            watched,
            Watched {
                key: format!("git:/home/me/src/botwatch#{MAIN}"),
                quiet_after: Some(Duration::from_secs(3 * 86_400)),
            }
        );
        assert!(refused.is_err());
    }
}
