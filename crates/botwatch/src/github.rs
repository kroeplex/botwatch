//! The GitHub source: one pull request's comments, reviews, head, state and checks, read
//! through the REST API by a poller that the driver paces, and that GitHub being down fails a
//! poll or a start of, which the driver reports and tries again.

pub mod api;
pub mod events;
pub mod cache;
mod checks;
pub mod exclude;

#[cfg(test)]
pub(crate) mod fake;

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use chrono::DateTime;
use regex::Regex;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::config::ConfigError;
use crate::delay::Delay;
use crate::delay::Held;
use crate::driver::Deferred;
use crate::driver::Pacing;
use crate::driver::PollError;
use crate::driver::Polled;
use crate::driver::Poller;
use crate::duration::Span;
use crate::github::api::Client;
use crate::github::api::GitHubError;
use crate::github::api::IssueComment;
use crate::github::api::IssueEvent;
use crate::github::api::Review;
use crate::github::cache::Cache;
use crate::github::cache::CacheFile;
use crate::github::checks::Failures;
use crate::github::checks::JobTimes;
use crate::github::checks::Verdict;
use crate::github::events::Conclusion;
use crate::github::events::Detail;
use crate::github::events::GitHubEvent;
use crate::github::events::ReviewComment;
use crate::github::events::StateName;
use crate::github::exclude::ExcludeRule;
use crate::http::Budget;
use crate::network::Reach;
use crate::registry::Built;
use crate::registry::Configs;
use crate::registry::Policy;
use crate::registry::SourceSettings;
use crate::registry::Stored;
use crate::registry::TypedSourceType;
use crate::service::Needs;
use crate::service::Services;
use crate::settings;
use crate::settings::InvalidSetting;
use crate::source;
use crate::source::BoxSource;
use crate::source::SourceError;
use crate::source::Update;
use crate::time::Time;
use crate::token;
use crate::token::Tokens;

/// The source type, as a config's `type` and a state's.
pub const TYPE: &str = "github";

/// How often a source polls unless it sets its own `poll_interval`.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// How long after its time an event may still be becoming visible. GitHub's timestamps don't
/// follow the order in which events become visible, and a poll lists them in several calls.
const SETTLE_TIME: Duration = Duration::from_secs(10);

/// A repository's full name, such as `octo-org/octo-repo`.
static REPO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[\w.-]+/[\w.-]+\z").unwrap());

/// A head commit's checks conclusion, as last seen.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CheckResult {
    pub head: String,

    /// `None` while the checks have no conclusion yet. 0.x needs it written even then.
    pub conclusion: Option<Conclusion>,

    /// The failures and cancellations that this conclusion's reports have named. One that no
    /// report has named isn't here.
    #[serde(default, skip_serializing_if = "Failures::is_empty")]
    pub failed: Failures,
}

impl CheckResult {
    fn is_like(&self, last: &Self) -> bool {
        last.head == self.head && last.conclusion == self.conclusion
    }

    /// Whether something has failed anew since `last`, a result like this one: a job it has
    /// ran again and failed again, or nothing it has is left. One more failure beside those
    /// isn't news. Nor is any, if an earlier version saved `last`, without its failures.
    fn has_failed_anew(&self, last: &Self) -> bool {
        let mut shared = self
            .failed
            .iter()
            .filter_map(|(name, now)| Some((*now, *last.failed.get(name)?)))
            .peekable();

        let is_other = !last.failed.is_empty() && shared.peek().is_none();

        is_other
            || shared.any(|(now, before)| {
                now.zip(before)
                    .is_some_and(|(now, before)| now.is_rerun_of(before))
            })
    }

    /// Whether to report this result, with `last` the last one recorded.
    fn is_news(&self, last: Option<&Self>) -> bool {
        last.is_none_or(|last| !self.is_like(last) || self.has_failed_anew(last))
    }

    /// What to record for this result, with `last` the last one recorded.
    fn recorded(self, last: Option<&Self>) -> Self {
        let is_news = self.is_news(last);

        let before = last
            .filter(|last| self.is_like(last))
            .map(|last| last.failed.clone())
            .unwrap_or_default();

        let failed = if is_news || before.is_empty() {
            let mut failed = self.failed;

            for (name, times) in before {
                let latest = failed.entry(name).or_default();
                *latest = (*latest).into_iter().chain(times).reduce(JobTimes::latest);
            }

            failed
        } else {
            before
        };

        Self { failed, ..self }
    }
}

/// How far a GitHub source has got: a time, trailing the newest event reported by up to ten
/// seconds so that an event that becomes visible late is still listed by the next poll, and
/// the events from then on already reported.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GitHubState {
    /// The source reports only events at or after this time, by GitHub's clock.
    pub after: Time,

    /// The events at or after `after` already reported: each one's ID, and its time.
    #[serde(default)]
    pub seen: BTreeMap<String, Time>,

    /// The pull request's head commit when last polled. `None` until the source records it
    /// as it starts, which reports no head change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,

    /// How many head changes the source has reported, which numbers each one so that no ID
    /// repeats, even when the head returns to an earlier commit.
    #[serde(default)]
    pub head_changes: u64,

    /// The checks' conclusion when last polled, or `None` until the source records it as it
    /// starts. A conclusion reached before `after` is recorded as seen; a later one is
    /// reported by the first poll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<CheckResult>,

    /// How many checks conclusions the source has reported, which numbers each one so that no
    /// ID repeats.
    #[serde(default)]
    pub checks_reports: u64,
}

impl GitHubState {
    /// A state from `after` on, with nothing seen.
    pub fn new(after: Time) -> Self {
        Self {
            after,
            seen: BTreeMap::new(),
            head: None,
            head_changes: 0,
            checks: None,
            checks_reports: 0,
        }
    }

    /// Where the source is up to, for people.
    pub fn describe(&self) -> String {
        format!("after {} UTC", self.after.to_seconds_text())
    }
}

impl Held for GitHubState {
    fn held_since(&self) -> Option<Time> {
        None
    }

    fn with_held_since(self, _held_since: Option<Time>) -> Self {
        self
    }
}

/// `time`, `by` earlier.
fn earlier(time: Time, by: Duration) -> Time {
    let millis = i64::try_from(by.as_millis()).unwrap_or(i64::MAX);

    DateTime::from_timestamp_millis(time.millis().saturating_sub(millis)).map_or(time, Time::of)
}

/// `time`, from the start of its second, since GitHub's times are whole seconds.
fn whole_second(time: Time) -> Time {
    DateTime::from_timestamp(time.millis().div_euclid(1000), 0).map_or(time, Time::of)
}

/// The order events are reported in: by time, then by ID.
fn by_time_then_id(left: &GitHubEvent, right: &GitHubEvent) -> Ordering {
    left.time
        .cmp(&right.time)
        .then_with(|| left.id.cmp(&right.id))
}

/// What one poll found, for [`apply_poll`] to fold into the state.
#[derive(Clone, Debug)]
struct Findings {
    /// The events listed, placed by time: comments, reviews and state changes.
    listed: Vec<GitHubEvent>,

    /// The events found by comparing with the state rather than placed by time, such as a
    /// change of head, which are always reported.
    found: Vec<GitHubEvent>,

    /// Before when every event is visible.
    settled_before: Time,

    head: String,

    /// The checks result to record, or `None` to keep the last.
    checks: Option<CheckResult>,
}

/// Folds one poll's findings into `state`: the listed events not yet reported, and the found
/// ones, oldest first, and the state after them, which moves on to the newest event reported,
/// but no further than `settled_before`, and remembers every event reported from there on, the
/// head, and the checks unless `findings` has none.
fn apply_poll(state: &GitHubState, findings: Findings) -> Update<GitHubState, GitHubEvent> {
    let mut reported: Vec<GitHubEvent> = findings
        .listed
        .into_iter()
        .filter(|event| event.time >= state.after && !state.seen.contains_key(&event.id))
        .collect();

    reported.sort_by(by_time_then_id);

    let after = reported.last().map_or(state.after, |newest| {
        state.after.max(newest.time.min(findings.settled_before))
    });

    let mut seen = state.seen.clone();
    seen.extend(reported.iter().map(|event| (event.id.clone(), event.time)));
    seen.retain(|_id, time| *time >= after);

    let count = |is_kind: fn(&Detail) -> bool| {
        findings
            .found
            .iter()
            .filter(|event| is_kind(&event.detail))
            .count() as u64
    };

    let head_changes = count(|detail| matches!(detail, Detail::HeadChanged { .. }));
    let checks_reports = count(|detail| matches!(detail, Detail::ChecksConcluded { .. }));

    let next = GitHubState {
        after,
        seen,
        head: Some(findings.head),
        head_changes: state.head_changes + head_changes,
        checks: findings.checks.or_else(|| state.checks.clone()),
        checks_reports: state.checks_reports + checks_reports,
    };

    let mut events = reported;
    events.extend(findings.found);
    events.sort_by(by_time_then_id);

    Update {
        events,
        state: next,
    }
}

fn review_id(review: &Review) -> String {
    format!("review-{}", review.id)
}

/// The pull request a source watches, and the client it reads it through.
struct PullRequest {
    client: Client,
    repo: String,
    number: u64,
}

impl PullRequest {
    /// The pull request on github.com.
    fn url(&self) -> String {
        format!("https://github.com/{}/pull/{}", self.repo, self.number)
    }

    fn event(&self, id: String, time: Time, detail: Detail) -> GitHubEvent {
        GitHubEvent {
            id,
            time,
            repo: self.repo.clone(),
            pull: self.number,
            detail,
        }
    }

    fn comment_event(&self, comment: IssueComment) -> GitHubEvent {
        let detail = Detail::CommentPosted {
            user: comment.user.map(|user| user.login),
            body: comment.body.unwrap_or_default(),
            url: comment.html_url,
        };

        self.event(
            format!("comment-{}", comment.id),
            comment.created_at,
            detail,
        )
    }

    fn review_event(
        &self,
        review: Review,
        submitted_at: Time,
        mut comments: Vec<api::ReviewComment>,
    ) -> GitHubEvent {
        comments.sort_by_key(|comment| comment.id);

        let comments = comments
            .into_iter()
            .map(|comment| ReviewComment {
                id: comment.id,
                path: comment.path,
                line: comment.line,
                in_reply_to: comment.in_reply_to_id,
                body: comment.body,
                url: comment.html_url,
            })
            .collect();

        let id = review_id(&review);

        let detail = Detail::ReviewSubmitted {
            user: review.user.map(|user| user.login),
            state: review.state,
            body: review.body.unwrap_or_default(),
            url: review.html_url,
            comments,
        };

        self.event(id, submitted_at, detail)
    }

    /// The issue events that change the pull request's state, without the `closed` that
    /// comes with a merge.
    fn state_changes(&self, issue_events: Vec<IssueEvent>) -> Vec<GitHubEvent> {
        let merged_at: Vec<Time> = issue_events
            .iter()
            .filter(|event| event.event == "merged")
            .map(|event| event.created_at)
            .collect();

        issue_events
            .into_iter()
            .filter(|event| !(event.event == "closed" && merged_at.contains(&event.created_at)))
            .filter_map(|event| {
                let detail = Detail::StateChanged {
                    user: event.actor.map(|actor| actor.login),
                    state: StateName::of(&event.event)?,
                    url: self.url(),
                };

                Some(self.event(format!("event-{}", event.id), event.created_at, detail))
            })
            .collect()
    }

    /// The comments, submitted reviews and state changes at or after `state.after`, a review
    /// placed by when it was submitted, not by its ID, which it gets while still pending. The
    /// diff comments are listed only when a review there is new.
    async fn fetch_events(&self, state: &GitHubState) -> Result<Vec<GitHubEvent>, GitHubError> {
        let client = &self.client;

        let comments = client
            .fetch_issue_comments(&self.repo, self.number, state.after)
            .await?;

        let submitted: Vec<(Review, Time)> = client
            .fetch_reviews(&self.repo, self.number)
            .await?
            .into_iter()
            .filter_map(|review| {
                let submitted_at = review.submitted_at?;

                (submitted_at >= state.after).then_some((review, submitted_at))
            })
            .collect();

        let is_any_new = submitted
            .iter()
            .any(|(review, _submitted_at)| !state.seen.contains_key(&review_id(review)));

        let mut by_review: BTreeMap<u64, Vec<api::ReviewComment>> = BTreeMap::new();

        if is_any_new {
            for comment in client
                .fetch_review_comments(&self.repo, self.number)
                .await?
            {
                by_review
                    .entry(comment.pull_request_review_id)
                    .or_default()
                    .push(comment);
            }
        }

        let issue_events = client.fetch_issue_events(&self.repo, self.number).await?;

        let mut events: Vec<GitHubEvent> = comments
            .into_iter()
            .map(|comment| self.comment_event(comment))
            .collect();

        events.extend(self.state_changes(issue_events));

        for (review, submitted_at) in submitted {
            let comments = by_review.remove(&review.id).unwrap_or_default();

            events.push(self.review_event(review, submitted_at, comments));
        }

        Ok(events)
    }

    /// The `number`th head change, from `before` to `after`. A push has no time of its own,
    /// so it takes `time`, when the poll saw it.
    async fn fetch_head_change(
        &self,
        number: u64,
        before: &str,
        after: &str,
        time: Time,
    ) -> Result<GitHubEvent, GitHubError> {
        let commit = self.client.fetch_commit(&self.repo, after).await?;

        let detail = Detail::HeadChanged {
            user: commit.committer.map(|committer| committer.login),
            before: before.to_owned(),
            after: after.to_owned(),
            message: commit.commit.message,
            url: format!(
                "https://github.com/{}/compare/{before}...{after}",
                self.repo
            ),
        };

        Ok(self.event(format!("head-{number}-{after}"), time, detail))
    }

    /// `head`'s checks verdict at `now`, and the result to record for it.
    async fn fetch_checks(
        &self,
        head: &str,
        now: Time,
    ) -> Result<(Option<Verdict>, CheckResult), GitHubError> {
        // The runs go first: if a re-run has taken some away, the suites then show it.
        let runs = self.client.fetch_check_runs(&self.repo, head).await?;
        let suites = self.client.fetch_check_suites(&self.repo, head).await?;
        let statuses = self.client.fetch_statuses(&self.repo, head).await?;

        let verdict = checks::conclude(&runs, &suites, &statuses, now);

        let result = CheckResult {
            head: head.to_owned(),
            conclusion: verdict.as_ref().map(|verdict| verdict.conclusion),
            failed: verdict
                .as_ref()
                .map(|verdict| verdict.failed.clone())
                .unwrap_or_default(),
        };

        Ok((verdict, result))
    }

    /// The state a source starts from: `state`, or else now by GitHub's clock. A state
    /// without a head takes the current one, and one without checks takes their conclusion as
    /// seen, unless it was reached at or after `after`, which the first poll then reports.
    async fn start_state(&self, state: Option<GitHubState>) -> Result<GitHubState, GitHubError> {
        let current = match state {
            Some(state) => state,
            None => GitHubState::new(self.client.fetch_time().await?),
        };

        let head = match &current.head {
            Some(head) => head.clone(),
            None => self.client.fetch_head(&self.repo, self.number).await?,
        };

        let checks = match &current.checks {
            Some(checks) => checks.clone(),
            None => {
                let now = self.client.fetch_time().await?;
                let (verdict, checks) = self.fetch_checks(&head, now).await?;

                if verdict.is_some_and(|verdict| verdict.reached_at >= current.after) {
                    CheckResult {
                        head: head.clone(),
                        conclusion: None,
                        failed: Failures::new(),
                    }
                } else {
                    checks
                }
            }
        };

        Ok(GitHubState {
            head: Some(head),
            checks: Some(checks),
            ..current
        })
    }

    /// The report of `verdict`, the checks conclusion that a poll at `time` from `current`
    /// found for `head`.
    fn checks_event(
        &self,
        current: &GitHubState,
        head: &str,
        verdict: Verdict,
        time: Time,
    ) -> GitHubEvent {
        let id = format!(
            "checks-{}-{head}-{}",
            current.checks_reports + 1,
            verdict.conclusion.as_str()
        );

        let detail = Detail::ChecksConcluded {
            head: head.to_owned(),
            conclusion: verdict.conclusion,
            failed: verdict.failed.into_keys().collect(),
            pending: verdict.pending,
            url: format!("{}/checks", self.url()),
        };

        self.event(id, time, detail)
    }

    /// One poll from `current`: the events it finds, if any, and the state after them. What it
    /// read is saved first, as its events can end the run.
    async fn poll(
        &self,
        current: &GitHubState,
    ) -> Result<Update<GitHubState, GitHubEvent>, GitHubError> {
        let started_at = self.client.fetch_time().await?;
        let head = self.client.fetch_head(&self.repo, self.number).await?;
        let listed = self.fetch_events(current).await?;

        let head_changed = match &current.head {
            Some(before) if *before != head => {
                let number = current.head_changes + 1;

                Some(
                    self.fetch_head_change(number, before, &head, started_at)
                        .await?,
                )
            }
            _ => None,
        };

        let last = current.checks.as_ref();
        let (verdict, checks) = self.fetch_checks(&head, started_at).await?;
        let is_concluded = verdict.is_some();
        let is_news = checks.is_news(last);

        let checks_concluded = verdict
            .filter(|_verdict| is_news)
            .map(|verdict| self.checks_event(current, &head, verdict, started_at));

        self.client.settle().await;

        // Without a verdict, the last result stays: a workflow re-running on a head whose
        // checks concluded mustn't make them conclude again.
        let findings = Findings {
            listed,
            found: head_changed.into_iter().chain(checks_concluded).collect(),
            settled_before: earlier(started_at, SETTLE_TIME),
            head,
            checks: is_concluded.then(|| checks.recorded(last)),
        };

        Ok(apply_poll(current, findings))
    }
}

/// `error` as a failed poll's: GitHub down, or else an error that fails the source.
fn poll_error(error: GitHubError) -> PollError {
    let reach = error.reach();

    if error.is_outage() {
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

/// The GitHub poller: each poll reads the pull request through the API, and drops the
/// events its exclude rules match, which still advance the state.
struct GitHubPoller {
    pull: Arc<PullRequest>,
    exclude: Arc<[ExcludeRule]>,
}

impl Poller for GitHubPoller {
    type State = GitHubState;

    type Event = GitHubEvent;

    async fn poll(
        &mut self,
        saved: &GitHubState,
    ) -> Result<Polled<GitHubState, GitHubEvent>, PollError> {
        let update = self.pull.poll(saved).await.map_err(poll_error)?;

        let events = update
            .events
            .into_iter()
            .filter(|event| !self.exclude.iter().any(|rule| rule.matches(event)))
            .collect();

        Ok(Polled {
            state: update.state,
            events,
            active_at: None,
        })
    }
}

/// A source of `pull`, skipping what `exclude` matches, that finds its starting state through
/// the API as it first starts, from `start` if given, trying again while GitHub is down, and
/// then drives its poller.
fn deferred(
    pull: PullRequest,
    exclude: Arc<[ExcludeRule]>,
    start: Option<GitHubState>,
    pacing: Pacing,
) -> Deferred<GitHubPoller> {
    let pull = Arc::new(pull);

    // A stored state can still lack its head or its checks, so the start always runs.
    let find = {
        let pull = Arc::clone(&pull);

        move || {
            let pull = Arc::clone(&pull);
            let start = start.clone();

            async move { pull.start_state(start).await.map_err(poll_error) }
        }
    };

    let poller = move |_start: &GitHubState| GitHubPoller { pull, exclude };

    Deferred::retrying(None, find, poller, pacing)
}

/// Settings for every GitHub source.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GitHubDefaults {
    /// The poll interval of each source that doesn't set its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval: Option<Span>,

    /// Rules every source applies ahead of its own, such as one skipping the caller's own
    /// posts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude: Option<Vec<ExcludeRule>>,

    /// The `quiet_after` of each source that doesn't set its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_after: Option<Span>,
}

/// Watches a pull request's comments, reviews, head, state and checks.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GitHubConfig {
    /// The repository's full name, such as `octo-org/octo-repo`.
    pub repo: String,

    /// The pull request's number.
    pub pull: u64,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval: Option<Span>,

    /// The events to skip: those matching any of these rules, such as the caller's own.
    /// Skipped ones still advance the source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude: Option<Vec<ExcludeRule>>,

    /// How long it can go without events before it's reported as `botwatch.source_quiet`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_after: Option<Span>,

    /// Where the source starts while it has no saved state: from this time on, such as that
    /// of the newest event the caller has read there, not of its own comment. Events in that
    /// same second are reported again. Without it, the source starts from the run that first
    /// watches it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_after: Option<Time>,
}

impl SourceSettings for GitHubConfig {
    type Defaults = GitHubDefaults;

    /// The source's key, `github:<repo>#<pull>`.
    fn key(&self) -> String {
        format!("{TYPE}:{}#{}", self.repo, self.pull)
    }

    /// How long it can go quiet before it's reported, if ever.
    fn quiet_after(&self) -> Option<Duration> {
        self.quiet_after.map(|Span(duration)| duration)
    }

    /// Checks the settings serde can't: a repository's full name, a pull request number more
    /// than zero, a poll interval more than zero, and a `quiet_after` in range.
    fn check(&self) -> Result<(), InvalidSetting> {
        if !REPO.is_match(&self.repo) {
            return Err(InvalidSetting(format!(
                "not a repository such as octo-org/octo-repo: {}",
                self.repo
            )));
        }

        if self.pull == 0 {
            return Err(InvalidSetting(
                "pull is a pull request's number, more than 0".to_owned(),
            ));
        }

        settings::check_positive("poll_interval", self.poll_interval)?;
        settings::check_quiet_after(self.quiet_after)
    }

    /// This source as it runs: with each setting it leaves unset that `defaults` gives, and the
    /// default exclude rules ahead of its own.
    fn resolve(&self, defaults: &GitHubDefaults) -> Self {
        let exclude = match &defaults.exclude {
            Some(inherited) => Some(
                inherited
                    .iter()
                    .chain(self.exclude.iter().flatten())
                    .cloned()
                    .collect(),
            ),
            None => self.exclude.clone(),
        };

        Self {
            poll_interval: self.poll_interval.or(defaults.poll_interval),
            quiet_after: self.quiet_after.or(defaults.quiet_after),
            exclude,
            ..self.clone()
        }
    }
}

impl GitHubConfig {
    /// The state it starts from while it has no saved state, if not now: from the start of
    /// `start_after`'s second, since GitHub's times are whole seconds.
    pub fn start_state(&self) -> Option<GitHubState> {
        self.start_after
            .map(|time| GitHubState::new(whole_second(time)))
    }

    /// How long after a poll ends the next starts.
    fn poll_interval(&self) -> Duration {
        self.poll_interval
            .map_or(DEFAULT_POLL_INTERVAL, |span| span.0)
    }

    /// Its source, read through `client`, from `stored`, its saved state, or else its start
    /// state, or else from now by GitHub's clock. For a peek, it makes one poll.
    pub fn watch(
        &self,
        stored: Option<&Value>,
        policy: Policy,
        client: Client,
    ) -> Result<BoxSource, SourceError> {
        let stored: Option<GitHubState> = source::untag_state(TYPE, stored)?;
        let start = stored.or_else(|| self.start_state());

        let pull = PullRequest {
            client,
            repo: self.repo.clone(),
            number: self.pull,
        };

        let exclude: Arc<[ExcludeRule]> = self.exclude.clone().unwrap_or_default().into();

        let pacing = Pacing {
            poll_interval: self.poll_interval(),
            active: None,
            delay: Delay(Duration::ZERO),
            once: policy == Policy::Peek,
        };

        Ok(source::erase(TYPE, deferred(pull, exclude, start, pacing)))
    }

    /// Where a source is up to, for people, from its stored state, if it's a GitHub state.
    pub fn describe(stored: &Value) -> Option<String> {
        let state: Option<GitHubState> = source::untag_state(TYPE, Some(stored)).ok().flatten();

        state.map(|state| state.describe())
    }
}

/// The GitHub source type: every GitHub source of a run shares its connections, its token and
/// its cache file.
pub struct GitHubType {
    token: String,
    base_url: Option<String>,
    budget: Budget,

    /// The state file, beside which the sources keep what they last read.
    state_path: Option<PathBuf>,
}

impl GitHubType {
    /// The type whose sources read with `token`, unless the config names a command that
    /// prints one, from the API at `base_url`, or else GitHub's, each call retrying
    /// GitHub failing within `budget`.
    pub fn new(token: String, base_url: Option<String>, budget: Budget) -> Self {
        Self {
            token,
            base_url,
            budget,
            state_path: None,
        }
    }

    /// This type, with its sources keeping what they last read in a file beside the state file
    /// at `state_path`, so that the next run asks GitHub only for what has changed.
    pub fn caching_beside(self, state_path: &Path) -> Self {
        Self {
            state_path: Some(state_path.to_path_buf()),
            ..self
        }
    }
}

impl TypedSourceType for GitHubType {
    type Settings = GitHubConfig;

    type State = GitHubState;

    const KIND: &'static str = TYPE;

    const USES_NETWORK: bool = true;

    fn reads_token(&self) -> bool {
        true
    }

    fn needs(&self, configs: &Configs<GitHubConfig>) -> Needs {
        token::needs(configs)
    }

    fn build(
        &self,
        configs: Configs<GitHubConfig>,
        stored: Stored,
        policy: Policy,
        services: &Services,
    ) -> Result<Built, ConfigError> {
        let intervals = configs.sources.iter().map(GitHubConfig::poll_interval);

        let tokens = Tokens::of(
            TYPE,
            &self.token,
            &configs,
            intervals.min().unwrap_or_default(),
            services,
        )?;

        let client =
            Client::new(tokens, self.base_url.as_deref(), self.budget).map_err(|error| {
                ConfigError::Type {
                    kind: TYPE.to_owned(),
                    error: Box::new(error),
                }
            })?;

        let file = self.state_path.as_deref().map(|state_path| {
            let keys = configs.sources.iter().map(GitHubConfig::key).collect();

            Arc::new(CacheFile::beside(state_path, &keys))
        });

        Built::of(&configs.sources, &stored, |config, state| {
            let cache = Cache::of(config.key(), file.clone());

            config.watch(state, policy, client.with_cache(cache))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeSet;

    use crate::github::fake;
    use crate::github::fake::FakeGitHub;
    use crate::github::fake::HEAD;
    use crate::github::fake::at;
    use crate::network::Reach;
    use crate::source::Fault;
    use crate::source::Source;
    use crate::source::Step;

    const TIMEOUT: Duration = Duration::from_secs(5);

    const NEW_HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn comment(id: &str, time: Time) -> GitHubEvent {
        GitHubEvent {
            id: id.to_owned(),
            time,
            repo: fake::REPO.to_owned(),
            pull: fake::PULL,
            detail: Detail::CommentPosted {
                user: Some("octocat".to_owned()),
                body: "hello".to_owned(),
                url: "https://github.com/octo-org/octo-repo/pull/26#issuecomment".to_owned(),
            },
        }
    }

    fn state(after: Time, seen: &[(&str, Time)]) -> GitHubState {
        GitHubState {
            seen: seen
                .iter()
                .map(|(id, time)| ((*id).to_owned(), *time))
                .collect(),
            ..GitHubState::new(after)
        }
    }

    fn listed(events: Vec<GitHubEvent>, settled_before: Time) -> Findings {
        Findings {
            listed: events,
            found: Vec::new(),
            settled_before,
            head: HEAD.to_owned(),
            checks: None,
        }
    }

    fn ids(events: &[GitHubEvent]) -> Vec<&str> {
        events.iter().map(|event| event.id.as_str()).collect()
    }

    /// A source of the fake's pull request `number`, from `start`, polling without a pause.
    fn source_of(
        fake: &FakeGitHub,
        number: u64,
        start: Option<GitHubState>,
        exclude: &str,
        once: bool,
    ) -> Deferred<GitHubPoller> {
        let pull = PullRequest {
            client: fake.client(),
            repo: fake::REPO.to_owned(),
            number,
        };

        let exclude: Vec<ExcludeRule> = crate::yaml::from_str(exclude).unwrap();

        let pacing = Pacing {
            poll_interval: Duration::ZERO,
            active: None,
            delay: Delay(Duration::ZERO),
            once,
        };

        deferred(pull, exclude.into(), start, pacing)
    }

    /// A source of the fake's pull request, from `start`, polling without a pause.
    fn source(
        fake: &FakeGitHub,
        start: Option<GitHubState>,
        exclude: &str,
        once: bool,
    ) -> Deferred<GitHubPoller> {
        source_of(fake, fake::PULL, start, exclude, once)
    }

    /// The source's next update, saved as the run saves it, after any polls that only failed.
    async fn next(source: &mut Deferred<GitHubPoller>) -> Update<GitHubState, GitHubEvent> {
        loop {
            let step = tokio::time::timeout(TIMEOUT, source.next())
                .await
                .unwrap()
                .unwrap();

            match step {
                Step::Update(update) => {
                    source.saved();

                    break update;
                }
                Step::Failing(_) => {}
                other => panic!("not an update: {other:?}"),
            }
        }
    }

    /// The source's next step, whatever it is.
    async fn step(source: &mut Deferred<GitHubPoller>) -> Step<GitHubState, GitHubEvent> {
        tokio::time::timeout(TIMEOUT, source.next())
            .await
            .unwrap()
            .unwrap()
    }

    /// The events of the source's first poll that finds any, from `start`.
    async fn first_events(fake: &FakeGitHub, start: GitHubState) -> Vec<GitHubEvent> {
        let mut source = source(fake, Some(start), "[]", false);
        next(&mut source).await;

        next(&mut source).await.events
    }

    fn bodies(events: &[GitHubEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match &event.detail {
                Detail::CommentPosted { body, .. } | Detail::ReviewSubmitted { body, .. } => {
                    Some(body.clone())
                }
                _ => None,
            })
            .collect()
    }

    fn conclusions(events: &[GitHubEvent]) -> Vec<(String, Conclusion, Vec<String>, Vec<String>)> {
        events
            .iter()
            .filter_map(|event| match &event.detail {
                Detail::ChecksConcluded {
                    head,
                    conclusion,
                    failed,
                    pending,
                    ..
                } => Some((head.clone(), *conclusion, failed.clone(), pending.clone())),
                _ => None,
            })
            .collect()
    }

    fn with_head(state: GitHubState) -> GitHubState {
        GitHubState {
            head: Some(HEAD.to_owned()),
            ..state
        }
    }

    #[test]
    fn apply_poll_reports_new_events_oldest_first() {
        let state = state(at(1), &[("comment-1", at(1))]);
        let events = vec![
            comment("comment-3", at(3)),
            comment("comment-1", at(1)),
            comment("comment-2", at(1)),
        ];

        let update = apply_poll(&state, listed(events, at(10)));

        let expected = with_head(super::tests::state(at(3), &[("comment-3", at(3))]));
        assert_eq!(ids(&update.events), vec!["comment-2", "comment-3"]);
        assert_eq!(update.state, expected);
    }

    #[test]
    fn apply_poll_trails_events_that_may_not_have_settled() {
        let events = vec![comment("comment-1", at(1)), comment("comment-3", at(3))];

        let update = apply_poll(&state(at(1), &[]), listed(events, at(2)));

        let expected = with_head(state(at(2), &[("comment-3", at(3))]));
        assert_eq!(ids(&update.events), vec!["comment-1", "comment-3"]);
        assert_eq!(update.state, expected);
    }

    #[test]
    fn apply_poll_remembers_reported_events_a_listing_misses() {
        let start = state(at(10), &[("comment-1", at(16)), ("comment-2", at(15))]);
        let missing_one = vec![comment("comment-2", at(15)), comment("comment-3", at(20))];

        let first = apply_poll(&start, listed(missing_one.clone(), at(14)));
        let mut all = vec![comment("comment-1", at(16))];
        all.extend(missing_one);
        let second = apply_poll(&first.state, listed(all, at(14)));

        let seen = [
            ("comment-1", at(16)),
            ("comment-2", at(15)),
            ("comment-3", at(20)),
        ];
        assert_eq!(ids(&first.events), vec!["comment-3"]);
        assert_eq!(first.state, with_head(state(at(14), &seen)));
        assert!(second.events.is_empty());
    }

    #[test]
    fn apply_poll_counts_found_events_and_records_checks() {
        let start = GitHubState {
            checks: Some(CheckResult {
                head: HEAD.to_owned(),
                conclusion: None,
                failed: Failures::new(),
            }),
            ..with_head(state(at(1), &[]))
        };

        let concluded = GitHubEvent {
            id: format!("checks-1-{HEAD}-success"),
            time: at(5),
            repo: fake::REPO.to_owned(),
            pull: fake::PULL,
            detail: Detail::ChecksConcluded {
                head: HEAD.to_owned(),
                conclusion: Conclusion::Success,
                failed: Vec::new(),
                pending: Vec::new(),
                url: "https://github.com/octo-org/octo-repo/pull/26/checks".to_owned(),
            },
        };

        let checks = CheckResult {
            head: HEAD.to_owned(),
            conclusion: Some(Conclusion::Success),
            failed: Failures::new(),
        };

        let findings = Findings {
            found: vec![concluded.clone()],
            checks: Some(checks.clone()),
            ..listed(Vec::new(), at(10))
        };

        let update = apply_poll(&start, findings);
        let kept = apply_poll(&update.state, listed(Vec::new(), at(10)));

        assert_eq!(update.events, vec![concluded]);
        assert_eq!(update.state.checks.as_ref(), Some(&checks));
        assert_eq!(update.state.checks_reports, 1);
        assert_eq!(kept.state.checks, Some(checks));
    }

    #[test]
    fn apply_poll_without_new_events_keeps_the_state() {
        let start = state(at(1), &[("comment-1", at(1))]);

        let update = apply_poll(&start, listed(vec![comment("comment-1", at(1))], at(10)));

        assert!(update.events.is_empty());
        assert_eq!(update.state, with_head(start));
    }

    #[tokio::test]
    async fn next_starts_from_now_by_githubs_clock() {
        let fake = FakeGitHub::start().await;

        fake.with(|pull| {
            pull.now = Some(at(5));
            pull.comment(4, "octocat", "before the source started");
        });

        let checkpoint = next(&mut source(&fake, None, "[]", false)).await;

        let expected = GitHubState {
            head: Some(HEAD.to_owned()),
            checks: Some(CheckResult {
                head: HEAD.to_owned(),
                conclusion: None,
                failed: Failures::new(),
            }),
            ..GitHubState::new(at(5))
        };
        assert!(checkpoint.events.is_empty());
        assert_eq!(checkpoint.state, expected);
    }

    #[tokio::test]
    async fn next_starts_once_github_is_back_reporting_it_down_meanwhile() {
        let fake = FakeGitHub::start().await;
        fake.with(|pull| pull.failing = 7);
        let mut source = source(&fake, None, "[]", false);

        let down = step(&mut source).await;
        let checkpoint = next(&mut source).await;

        let error = "/rate_limit: HTTP 503, after 5 retries".to_owned();
        assert_eq!(down, Step::Down(Fault::new(error, Reach::Reached)));
        assert_eq!(checkpoint.state.head.as_deref(), Some(HEAD));
    }

    #[tokio::test]
    async fn next_reports_github_down_once_per_outage_then_carries_on() {
        let fake = FakeGitHub::start().await;
        let mut source = source(&fake, Some(state(at(0), &[])), "[]", false);
        next(&mut source).await;

        fake.with(|pull| {
            pull.comment(5, "octocat", "Ready for review.");
            pull.failing = 13;
        });
        let down = step(&mut source).await;
        let update = next(&mut source).await;

        let error = "/rate_limit: HTTP 503, after 5 retries".to_owned();
        assert_eq!(down, Step::Down(Fault::new(error, Reach::Reached)));
        assert_eq!(bodies(&update.events), ["Ready for review."]);
    }

    #[tokio::test]
    async fn next_fails_on_an_error_github_answers() {
        let fake = FakeGitHub::start().await;
        let mut source = source_of(&fake, fake::PULL + 1, Some(state(at(0), &[])), "[]", false);

        let failed = tokio::time::timeout(TIMEOUT, source.next()).await.unwrap();

        assert!(matches!(failed, Err(SourceError::Refused(_))));
    }

    #[tokio::test]
    async fn next_reports_comments_and_reviews() {
        let fake = FakeGitHub::start().await;

        fake.with(|pull| {
            pull.comment(1, "octocat", "before");
            pull.comment(3, "octocat", "please look");
            let review = pull.start_review("reviewer");
            pull.add_review_comment(review, "typo here");
            pull.add_review_comment(review, "and here");
            pull.submit(review, 4, "CHANGES_REQUESTED", "a few things");
            pull.start_review("reviewer");
        });

        let events = first_events(&fake, state(at(2), &[])).await;

        let Detail::ReviewSubmitted {
            state, comments, ..
        } = &events[1].detail
        else {
            panic!("not a review: {:?}", events[1]);
        };
        let comments: Vec<(&str, Option<u64>)> = comments
            .iter()
            .map(|comment| (comment.body.as_str(), comment.line))
            .collect();
        assert_eq!(bodies(&events), vec!["please look", "a few things"]);
        assert_eq!(state, "CHANGES_REQUESTED");
        assert_eq!(
            comments,
            vec![("typo here", Some(1)), ("and here", Some(1))]
        );
    }

    #[tokio::test]
    async fn next_places_a_review_by_when_it_was_submitted() {
        let fake = FakeGitHub::start().await;

        let (review, comment) = fake.with(|pull| {
            let review = pull.start_review("reviewer");
            let comment = pull.comment(3, "octocat", "meanwhile");

            (review, comment)
        });

        let start = state(at(3), &[(&format!("comment-{comment}"), at(3))]);
        fake.with(|pull| pull.submit(review, 5, "COMMENTED", "done"));

        let events = first_events(&fake, start).await;

        assert_eq!(bodies(&events), vec!["done"]);
    }

    #[tokio::test]
    async fn next_reports_an_event_listed_late() {
        let fake = FakeGitHub::start().await;

        fake.with(|pull| {
            pull.now = Some(at(5));

            let mut is_done = false;

            pull.after_each = Some(Box::new(move |pull, path| {
                if path.ends_with("/issues/26/comments") && !is_done {
                    is_done = true;
                    pull.comment(4, "octocat", "after the comments were listed");
                    pull.review(5, "before the reviews were listed");
                }
            }));
        });

        let mut source = source(&fake, Some(state(at(2), &[])), "[]", false);
        next(&mut source).await;
        let first = next(&mut source).await;
        let second = next(&mut source).await;

        assert_eq!(
            bodies(&first.events),
            vec!["before the reviews were listed"]
        );
        assert_eq!(
            bodies(&second.events),
            vec!["after the comments were listed"]
        );
    }

    #[tokio::test]
    async fn next_reports_nothing_twice() {
        let fake = FakeGitHub::start().await;
        fake.with(|pull| pull.comment(3, "octocat", "first"));

        let mut source = source(&fake, Some(state(at(2), &[])), "[]", false);
        next(&mut source).await;
        let first = next(&mut source).await;
        fake.with(|pull| pull.comment(3, "octocat", "same second"));
        let second = next(&mut source).await;

        assert_eq!(bodies(&first.events), vec!["first"]);
        assert_eq!(bodies(&second.events), vec!["same second"]);
    }

    #[tokio::test]
    async fn next_reports_a_push() {
        let fake = FakeGitHub::start().await;

        fake.with(|pull| {
            pull.now = Some(at(3));
            pull.push(NEW_HEAD, Some("octocat"), "Fix the typo");
        });

        let events = first_events(&fake, with_head(state(at(2), &[]))).await;

        let expected = GitHubEvent {
            id: format!("head-1-{NEW_HEAD}"),
            time: at(3),
            repo: fake::REPO.to_owned(),
            pull: fake::PULL,
            detail: Detail::HeadChanged {
                user: Some("octocat".to_owned()),
                before: HEAD.to_owned(),
                after: NEW_HEAD.to_owned(),
                message: "Fix the typo".to_owned(),
                url: format!("https://github.com/octo-org/octo-repo/compare/{HEAD}...{NEW_HEAD}"),
            },
        };
        assert_eq!(events, vec![expected]);
    }

    #[tokio::test]
    async fn next_numbers_pushes_that_return_to_a_head() {
        let fake = FakeGitHub::start().await;
        let mut source = source(&fake, Some(with_head(state(at(2), &[]))), "[]", false);
        next(&mut source).await;
        let mut pushes = Vec::new();

        for head in [NEW_HEAD, HEAD, NEW_HEAD] {
            fake.with(|pull| pull.push(head, Some("octocat"), "Fix it"));
            pushes.extend(next(&mut source).await.events);
        }

        assert_eq!(
            ids(&pushes),
            vec![
                format!("head-1-{NEW_HEAD}"),
                format!("head-2-{HEAD}"),
                format!("head-3-{NEW_HEAD}"),
            ]
        );
    }

    #[tokio::test]
    async fn next_makes_an_idle_poll_of_304s() {
        let fake = FakeGitHub::start().await;

        fake.with(|pull| {
            pull.review(3, "looks good");

            let mut clock_reads = 0;

            pull.after_each = Some(Box::new(move |pull, path| {
                if path == "/rate_limit" {
                    clock_reads += 1;

                    // The start reads the clock once, and then each poll.
                    if clock_reads == 4 {
                        pull.comment(4, "octocat", "hello");
                    }
                }
            }));
        });

        let mut source = source(&fake, Some(with_head(state(at(2), &[]))), "[]", false);
        next(&mut source).await;
        next(&mut source).await;
        next(&mut source).await;

        let served = fake.served();
        let clock_reads: Vec<usize> = served
            .iter()
            .enumerate()
            .filter(|(_i, served)| served.path == "/rate_limit")
            .map(|(i, _served)| i)
            .collect();
        let idle: Vec<u16> = served[clock_reads[2] + 1..clock_reads[3]]
            .iter()
            .map(|served| served.status)
            .collect();

        // The head, comments, reviews, issue events, check runs, check suites and statuses.
        assert_eq!(idle, vec![304; 7]);
    }

    /// The fake's pull request, as a run whose state file is at `state_path` first reads it.
    fn reopened(fake: &FakeGitHub, state_path: &Path) -> PullRequest {
        let key = format!("{TYPE}:{}#{}", fake::REPO, fake::PULL);
        let file = CacheFile::beside(state_path, &BTreeSet::from([key.clone()]));

        PullRequest {
            client: fake
                .client()
                .with_cache(Cache::of(key, Some(Arc::new(file)))),
            repo: fake::REPO.to_owned(),
            number: fake::PULL,
        }
    }

    /// The paths, apart from the clock's, that a run's first poll from `state` was answered in
    /// full, each without its part up to the pull request's or commit's own, and what the poll
    /// found.
    async fn first_poll(
        fake: &FakeGitHub,
        state_path: &Path,
        state: &GitHubState,
    ) -> (Vec<String>, Update<GitHubState, GitHubEvent>) {
        let before = fake.served().len();
        let update = reopened(fake, state_path).poll(state).await.unwrap();

        let read = fake.served()[before..]
            .iter()
            .filter(|served| served.status == 200 && served.path != "/rate_limit")
            .filter_map(|served| served.path.rsplit('/').next().map(str::to_owned))
            .collect();

        (read, update)
    }

    #[tokio::test]
    async fn poll_reads_only_what_changed_since_the_run_before() {
        let directory = tempfile::tempdir().unwrap();
        let state_path = directory.path().join("state.yaml");
        let fake = FakeGitHub::start().await;
        fake.with(|pull| {
            pull.now = Some(at(60));
            pull.comment(3, "octocat", "hello");
        });

        let start = with_head(state(at(2), &[]));
        let (cold, first) = first_poll(&fake, &state_path, &start).await;
        let (after_event, second) = first_poll(&fake, &state_path, &first.state).await;
        let (idle, third) = first_poll(&fake, &state_path, &second.state).await;
        fake.with(|pull| pull.review(9, "looks good"));
        let (after_review, fourth) = first_poll(&fake, &state_path, &third.state).await;

        assert_eq!(cold.len(), 7);
        assert_eq!(ids(&first.events), vec!["comment-1001"]);

        // An event moves the time that the comments are listed from.
        assert_eq!(after_event, vec!["comments"]);
        assert!(second.events.is_empty());

        assert!(idle.is_empty());
        assert!(third.events.is_empty());

        // The reviews, and the comments that came with the new one.
        assert_eq!(after_review, vec!["reviews", "comments"]);
        assert_eq!(ids(&fourth.events), vec!["review-1002"]);
    }

    #[tokio::test]
    async fn poll_reports_again_from_an_older_state_than_the_cache() {
        let directory = tempfile::tempdir().unwrap();
        let state_path = directory.path().join("state.yaml");
        let fake = FakeGitHub::start().await;
        fake.with(|pull| {
            pull.comment(3, "octocat", "hello");
            pull.review(4, "looks good");
            pull.act(5, "merged", "octocat");
        });

        let start = with_head(state(at(2), &[]));
        let (_read, first) = first_poll(&fake, &state_path, &start).await;
        let (read, again) = first_poll(&fake, &state_path, &start).await;

        assert_eq!(first.events.len(), 3);
        assert_eq!(again.events, first.events);
        assert_eq!(again.state, first.state);
        assert!(read.is_empty(), "{read:?}");
    }

    #[tokio::test]
    async fn poll_follows_checks_that_go_on_across_runs() {
        let directory = tempfile::tempdir().unwrap();
        let state_path = directory.path().join("state.yaml");
        let fake = FakeGitHub::start().await;
        fake.with(|pull| pull.check("build", None));

        let start = with_head(state(at(0), &[]));
        let (_read, first) = first_poll(&fake, &state_path, &start).await;
        fake.with(|pull| pull.check("build", Some("success")));
        let (read, second) = first_poll(&fake, &state_path, &first.state).await;
        let (idle, third) = first_poll(&fake, &state_path, &second.state).await;

        assert!(first.events.is_empty());
        assert_eq!(read, vec!["check-runs"]);
        assert_eq!(second.events.len(), 1);
        assert!(idle.is_empty());
        assert!(third.events.is_empty());
    }

    #[tokio::test]
    async fn next_records_a_missing_head_as_it_starts() {
        let fake = FakeGitHub::start().await;
        fake.with(|pull| pull.push(NEW_HEAD, Some("octocat"), "Fix it"));

        let checkpoint = next(&mut source(&fake, Some(state(at(2), &[])), "[]", false)).await;

        assert_eq!(checkpoint.state.head.as_deref(), Some(NEW_HEAD));
    }

    #[tokio::test]
    async fn next_reports_state_changes() {
        let fake = FakeGitHub::start().await;

        fake.with(|pull| {
            pull.act(3, "labeled", "maintainer");
            pull.act(4, "merged", "maintainer");
            pull.act(4, "closed", "maintainer");
            pull.act(5, "reopened", "octocat");
            pull.act(6, "convert_to_draft", "maintainer");
            pull.act(7, "ready_for_review", "maintainer");
            pull.act(8, "closed", "maintainer");
        });

        let events = first_events(&fake, with_head(state(at(2), &[]))).await;

        let changes: Vec<(StateName, Option<String>)> = events
            .iter()
            .filter_map(|event| match &event.detail {
                Detail::StateChanged { state, user, .. } => Some((*state, user.clone())),
                _ => None,
            })
            .collect();
        let maintainer = Some("maintainer".to_owned());
        assert_eq!(
            changes,
            vec![
                (StateName::Merged, maintainer.clone()),
                (StateName::Reopened, Some("octocat".to_owned())),
                (StateName::ConvertedToDraft, maintainer.clone()),
                (StateName::ReadyForReview, maintainer.clone()),
                (StateName::Closed, maintainer),
            ]
        );
    }

    #[tokio::test]
    async fn next_records_the_conclusion_as_it_starts() {
        let fake = FakeGitHub::start().await;

        fake.with(|pull| {
            pull.check("test", Some("success"));
            pull.now = Some(at(5));
        });

        let checkpoint = next(&mut source(&fake, None, "[]", false)).await;

        let expected = CheckResult {
            head: HEAD.to_owned(),
            conclusion: Some(Conclusion::Success),
            failed: Failures::new(),
        };
        assert_eq!(checkpoint.state.checks, Some(expected));
    }

    /// When a failed run of a job started and finished, in seconds.
    type Ran = Option<(u64, u64)>;

    /// A failure for the head, made of `failed`, with `None` for what isn't a GitHub Actions
    /// job.
    fn failure(failed: &[(&str, Ran)]) -> CheckResult {
        let times = |(started_at, finished_at)| JobTimes {
            started_at: at(started_at),
            finished_at: at(finished_at),
        };

        CheckResult {
            head: HEAD.to_owned(),
            conclusion: Some(Conclusion::Failure),
            failed: failed
                .iter()
                .map(|(name, ran)| ((*name).to_owned(), ran.map(times)))
                .collect(),
        }
    }

    /// Which of `results`, each found by a poll after the one before, are reported.
    fn reported(results: &[CheckResult]) -> Vec<bool> {
        let mut last: Option<CheckResult> = None;

        results
            .iter()
            .map(|result| {
                let is_news = result.is_news(last.as_ref());
                last = Some(result.clone().recorded(last.as_ref()));

                is_news
            })
            .collect()
    }

    #[test]
    fn is_news_tells_a_new_failure_from_one_still_standing() {
        let (lint, test) = (Some((0, 10)), Some((0, 20)));
        let before = failure(&[("lint", lint), ("test", test), ("coverage", None)]);

        let is_news = |failed: &[(&str, Ran)]| failure(failed).is_news(Some(&before));

        // The same, some of it gone, one more, or one that can't be told from before.
        assert!(!is_news(&[("lint", lint), ("test", test)]));
        assert!(!is_news(&[("test", test)]));
        assert!(!is_news(&[("test", test), ("docs", Some((0, 30)))]));
        assert!(!is_news(&[("coverage", None)]));

        // One that ran again, alone or beside one that didn't, and one instead of them all.
        assert!(is_news(&[("test", Some((25, 40)))]));
        assert!(is_news(&[("lint", lint), ("test", Some((25, 40)))]));
        assert!(is_news(&[("docs", Some((0, 30)))]));
    }

    #[test]
    fn is_news_leaves_a_failure_an_earlier_version_recorded() {
        let before = failure(&[]);
        let same = failure(&[("test", Some((0, 10)))]);
        let again = failure(&[("test", Some((15, 25)))]);

        assert_eq!(reported(&[before, same, again]), [true, false, true]);
    }

    #[test]
    fn is_news_leaves_the_same_job_failing_in_another_workflow() {
        let first = failure(&[("test", Some((5, 10)))]);
        let second = failure(&[("test", Some((5, 20)))]);

        // While the workflow whose job finished last is run again, only the other is listed.
        let again = failure(&[("test", Some((35, 45)))]);
        let both = [first.clone(), second, first, again.clone(), again];

        assert_eq!(reported(&both), [true, false, false, true, false]);
    }

    #[test]
    fn is_news_leaves_checks_of_other_apps_that_fail_in_turn() {
        let style = failure(&[("style", None)]);
        let docs = failure(&[("docs", None)]);
        let turns = [style.clone(), docs.clone(), style, docs];

        assert_eq!(reported(&turns), [true, true, false, false]);
    }

    #[tokio::test]
    async fn next_reports_a_conclusion_per_push_and_rerun() {
        let fake = FakeGitHub::start().await;

        fake.with(|pull| {
            pull.now = Some(at(5));
            pull.check("test", None);
        });

        let mut source = source(&fake, Some(with_head(state(at(2), &[]))), "[]", false);
        next(&mut source).await;
        let mut reported = Vec::new();

        for (head, conclusion) in [(HEAD, "failure"), (HEAD, "success"), (NEW_HEAD, "success")] {
            fake.with(|pull| {
                if pull.head() != head {
                    pull.push(head, Some("octocat"), "Fix it");
                }

                pull.check("test", Some(conclusion));
            });

            reported.extend(conclusions(&next(&mut source).await.events));
        }

        let test = vec!["test".to_owned()];
        assert_eq!(
            reported,
            vec![
                (HEAD.to_owned(), Conclusion::Failure, test, Vec::new()),
                (HEAD.to_owned(), Conclusion::Success, Vec::new(), Vec::new()),
                (
                    NEW_HEAD.to_owned(),
                    Conclusion::Success,
                    Vec::new(),
                    Vec::new()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn next_reports_an_early_failure_once() {
        let fake = FakeGitHub::start().await;

        fake.with(|pull| {
            pull.check("lint", None);
            pull.check("test", None);
            pull.status("ci/legacy", "pending");
        });

        let mut source = source(&fake, Some(with_head(state(at(2), &[]))), "[]", false);
        next(&mut source).await;
        fake.with(|pull| pull.check("test", Some("failure")));
        let early = next(&mut source).await;

        fake.with(|pull| {
            pull.check("lint", Some("failure"));
            pull.status("ci/legacy", "success");
            pull.comment(3, "octocat", "hello");
        });

        let later = next(&mut source).await;

        let pending = vec!["ci/legacy".to_owned(), "lint".to_owned()];
        assert_eq!(
            conclusions(&early.events),
            vec![(
                HEAD.to_owned(),
                Conclusion::Failure,
                vec!["test".to_owned()],
                pending
            )]
        );
        assert_eq!(bodies(&later.events), vec!["hello"]);
        assert_eq!(later.events.len(), 1);
    }

    #[tokio::test]
    async fn next_holds_back_success_while_a_suite_runs() {
        let fake = FakeGitHub::start().await;

        fake.with(|pull| {
            pull.check("build", Some("success"));
            pull.suite("in_progress", 1);
        });

        let mut source = source(&fake, Some(state(at(2), &[])), "[]", false);
        let checkpoint = next(&mut source).await;

        fake.with(|pull| {
            pull.check("test", Some("success"));
            pull.suite("completed", 2);
        });

        let update = next(&mut source).await;

        let unconcluded = CheckResult {
            head: HEAD.to_owned(),
            conclusion: None,
            failed: Failures::new(),
        };
        let reported: Vec<Conclusion> = conclusions(&update.events)
            .into_iter()
            .map(|(_head, conclusion, _failed, _pending)| conclusion)
            .collect();
        assert_eq!(checkpoint.state.checks, Some(unconcluded));
        assert_eq!(reported, vec![Conclusion::Success]);
    }

    #[tokio::test]
    async fn next_skips_excluded_events_and_moves_on() {
        let fake = FakeGitHub::start().await;

        fake.with(|pull| {
            pull.now = Some(at(30));
            pull.comment(3, "kroebot", "🤖 **Claude:** on it");
        });

        let exclude = "[{user: kroebot, text: '^🤖'}]";
        let mut source = source(&fake, Some(with_head(state(at(2), &[]))), exclude, false);
        next(&mut source).await;
        let skipped = next(&mut source).await;
        fake.with(|pull| pull.comment(25, "octocat", "thanks"));
        let reported = next(&mut source).await;

        assert!(skipped.events.is_empty());
        assert_eq!(skipped.state.after, at(3));
        assert_eq!(bodies(&reported.events), vec!["thanks"]);
    }

    #[tokio::test]
    async fn next_ends_after_one_poll_once() {
        let fake = FakeGitHub::start().await;
        let mut source = source(&fake, Some(with_head(state(at(2), &[]))), "[]", true);
        next(&mut source).await;

        let polled = source.next().await.unwrap();

        assert_eq!(polled, Step::Done);
    }

    #[tokio::test]
    async fn next_fails_for_a_missing_pull_request() {
        let fake = FakeGitHub::start().await;
        let mut source = source_of(&fake, fake::PULL + 1, Some(state(at(2), &[])), "[]", false);

        let failed = source.next().await;

        let Err(SourceError::Refused(error)) = failed else {
            panic!("not a failure: {failed:?}");
        };
        assert_eq!(
            error.to_string(),
            "/repos/octo-org/octo-repo/commits/refs/pull/27/head: HTTP 404: Not Found"
        );
    }

    fn config(yaml: &str) -> GitHubConfig {
        crate::yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn deserialize_refuses_a_pull_written_as_text() {
        let quoted: Result<GitHubConfig, _> =
            crate::yaml::from_str("{repo: octo-org/octo-repo, pull: '26'}");
        let float: Result<GitHubConfig, _> =
            crate::yaml::from_str("{repo: octo-org/octo-repo, pull: 26.0}");

        assert_eq!(config("{repo: octo-org/octo-repo, pull: 26}").pull, 26);
        assert!(quoted.is_err());
        assert!(float.is_err());
    }

    #[test]
    fn check_refuses_a_bad_repo_and_pull() {
        let bad_repo = config("{repo: octo-repo, pull: 26}").check();
        let bad_pull = config("{repo: octo-org/octo-repo, pull: 0}").check();

        assert!(
            config("{repo: octo-org/octo-repo, pull: 26}")
                .check()
                .is_ok()
        );
        assert!(bad_repo.is_err());
        assert!(bad_pull.is_err());
    }

    #[test]
    fn resolve_puts_the_default_rules_first() {
        let source = config("{repo: octo-org/octo-repo, pull: 26, exclude: [{user: octocat}]}");
        let defaults: GitHubDefaults =
            crate::yaml::from_str("{poll_interval: 15s, exclude: [{user: kroebot}]}").unwrap();

        let resolved = source.resolve(&defaults);

        let users: Vec<Option<String>> = resolved
            .exclude
            .unwrap()
            .into_iter()
            .map(|rule| rule.fields.user)
            .collect();
        assert_eq!(resolved.poll_interval, Some(Span(Duration::from_secs(15))));
        assert_eq!(
            users,
            vec![Some("kroebot".to_owned()), Some("octocat".to_owned())]
        );
    }

    #[test]
    fn key_names_the_pull_request() {
        assert_eq!(
            config("{repo: octo-org/octo-repo, pull: 26}").key(),
            "github:octo-org/octo-repo#26"
        );
    }

    #[test]
    fn describe_reads_a_state_0x_wrote() {
        let stored = serde_json::json!({
            "type": "github",
            "after": "2026-08-01T16:00:00.000Z",
            "seen": {"comment-1001": "2026-08-01T16:00:03.000Z"},
            "head": HEAD,
            "head_changes": 2,
            "checks": {"head": HEAD, "conclusion": null},
            "checks_reports": 0,
        });

        assert_eq!(
            GitHubConfig::describe(&stored).as_deref(),
            Some("after 2026-08-01 16:00:00 UTC")
        );
    }

    #[test]
    fn serialize_writes_a_conclusion_even_without_one() {
        let state = GitHubState {
            checks: Some(CheckResult {
                head: HEAD.to_owned(),
                conclusion: None,
                failed: Failures::new(),
            }),
            ..GitHubState::new(at(0))
        };

        let written = serde_json::to_value(&state).unwrap();

        assert_eq!(
            written,
            serde_json::json!({
                "after": "2026-08-01T16:00:00.000Z",
                "seen": {},
                "head_changes": 0,
                "checks": {"head": HEAD, "conclusion": null},
                "checks_reports": 0,
            })
        );
    }

    #[test]
    fn whole_second_drops_the_milliseconds() {
        let time = Time::parse("2026-08-01T16:00:07.250Z").unwrap();

        assert_eq!(whole_second(time), at(7));
        assert_eq!(earlier(at(17), SETTLE_TIME), at(7));
    }
}
