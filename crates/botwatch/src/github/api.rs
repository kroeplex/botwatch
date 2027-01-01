//! A thin client for the parts of the GitHub REST API that a GitHub source reads. It keeps
//! each page's `ETag`, in its source's cache, and asks for it again conditionally, so a
//! poll that finds nothing changed is answered with 304s, which GitHub doesn't count
//! against its rate limit. It waits out rate limiting, retries GitHub failing within a
//! budget, and calls with another token once GitHub refuses one that a command printed.

use std::sync::Arc;
use std::time::Duration;

use chrono::DateTime;
use chrono::Utc;
use reqwest::StatusCode;
use reqwest::Url;
use reqwest::header::ACCEPT;
use reqwest::header::DATE;
use reqwest::header::ETAG;
use reqwest::header::IF_NONE_MATCH;
use reqwest::header::RETRY_AFTER;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::github::cache::Cache;
use crate::github::cache::Page;
use crate::http;
use crate::http::Budget;
use crate::http::HttpError;
use crate::http::Response;
use crate::http::Retry;
use crate::network::Reach;
use crate::time::Time;
use crate::token::CallError;
use crate::token::TokenError;
use crate::token::Tokens;

/// The REST API's base URL, unless the client is given another.
pub const BASE_URL: &str = "https://api.github.com/";

/// The most items a list page holds, which the client asks for.
const PAGE_SIZE: usize = 100;

/// How long a call waits for each part of its response.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

const API_VERSION: &str = "2022-11-28";

const JSON: &str = "application/vnd.github+json";

/// The media type in which a commit is its SHA alone.
const SHA: &str = "application/vnd.github.sha";

/// The wait, at least, on a secondary rate limit that names no wait, as GitHub asks.
const SECONDARY_LIMIT_WAIT: Duration = Duration::from_secs(60);

const RATE_LIMIT_REMAINING: &str = "x-ratelimit-remaining";

const RATE_LIMIT_RESET: &str = "x-ratelimit-reset";

/// Why a call to GitHub failed.
#[derive(Debug, thiserror::Error)]
pub enum GitHubError {
    /// The call couldn't be made.
    #[error(transparent)]
    Http(#[from] HttpError),

    /// GitHub kept failing, with server errors, network errors or timeouts, until the call's
    /// retries ran out.
    #[error("{path}")]
    Unavailable {
        path: String,

        #[source]
        error: HttpError,
    },

    /// There's no token to call GitHub with.
    #[error(transparent)]
    Token(#[from] TokenError),

    /// The API's base URL, with a path, isn't a URL.
    #[error("not a URL: {0}")]
    BadUrl(String),

    /// GitHub answered with an error that retrying won't fix, such as a missing pull request
    /// or a bad token.
    #[error("{path}: HTTP {status}: {message}")]
    Status {
        path: String,
        status: u16,
        message: String,
    },

    /// GitHub's answer isn't one the call can read.
    #[error("{path}: {reason}")]
    Malformed { path: String, reason: String },
}

impl GitHubError {
    /// Whether GitHub is down, as a call whose retries ran out finds, or the command that
    /// prints its token is failing, so that a source polls again rather than failing.
    pub fn is_outage(&self) -> bool {
        match self {
            Self::Unavailable { .. } => true,
            Self::Token(error) => error.is_outage(),
            _ => false,
        }
    }

    /// How far the call got on the network. A command that prints no token says nothing of
    /// it.
    pub fn reach(&self) -> Reach {
        match self {
            Self::Http(error) | Self::Unavailable { error, .. } => error.reach(),
            Self::BadUrl(_) | Self::Token(_) => Reach::Unknown,
            Self::Malformed { .. } | Self::Status { .. } => Reach::Reached,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct User {
    pub login: String,
}

/// A comment on a pull request's conversation.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct IssueComment {
    pub id: u64,
    pub user: Option<User>,

    #[serde(default)]
    pub body: Option<String>,

    pub created_at: Time,
    pub html_url: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Review {
    pub id: u64,
    pub user: Option<User>,

    #[serde(default)]
    pub body: Option<String>,

    /// `APPROVED`, `CHANGES_REQUESTED`, `COMMENTED`, `DISMISSED` or `PENDING`.
    pub state: String,

    /// When it was submitted; `None` while pending.
    #[serde(default)]
    pub submitted_at: Option<Time>,

    pub html_url: String,
}

/// A comment on a pull request's diff. Each belongs to a review, even a lone reply in a
/// thread.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ReviewComment {
    pub id: u64,
    pub pull_request_review_id: u64,
    pub user: Option<User>,
    pub body: String,
    pub path: String,

    /// `None` once the diff has moved on.
    pub line: Option<u64>,

    #[serde(default)]
    pub in_reply_to_id: Option<u64>,

    pub html_url: String,
}

/// Something done to a pull request, such as closing it, as its issue events list it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct IssueEvent {
    pub id: u64,

    /// Such as `closed`, `merged`, `reopened` or `labeled`.
    pub event: String,

    pub actor: Option<User>,
    pub created_at: Time,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct CommitDetails {
    pub message: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Commit {
    pub commit: CommitDetails,

    /// The GitHub account of whoever committed it, when GitHub can match one. A commit GitHub
    /// made, such as one from its web editor, is `web-flow`'s.
    pub committer: Option<User>,
}

/// One check on a commit, such as a CI job.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CheckRun {
    /// Newer runs have higher IDs.
    pub id: u64,

    pub name: String,

    /// `queued`, `in_progress` or `completed`, among others.
    pub status: String,

    /// Once completed: `success`, `failure`, `cancelled`, `skipped`, `neutral`,
    /// `timed_out` or `action_required`, among others.
    #[serde(default)]
    pub conclusion: Option<String>,

    #[serde(default)]
    pub started_at: Option<Time>,

    #[serde(default)]
    pub completed_at: Option<Time>,

    #[serde(default)]
    pub app: Option<App>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct App {
    pub name: String,

    /// Its name in URLs, such as `github-actions`.
    #[serde(default)]
    pub slug: Option<String>,
}

/// One app's checks on a commit, such as a GitHub Actions workflow run. It stays incomplete
/// until every one of its checks has run, including those not created yet.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CheckSuite {
    /// `queued`, `pending`, `in_progress` or `completed`, among others.
    pub status: String,

    /// Once completed: such as `success`, `failure`, `startup_failure` or
    /// `action_required`.
    #[serde(default)]
    pub conclusion: Option<String>,

    pub latest_check_runs_count: u64,
    pub created_at: Time,
    pub updated_at: Time,

    #[serde(default)]
    pub app: Option<App>,
}

/// A commit status, as older CI integrations report results.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Status {
    pub context: String,

    /// `pending`, `success`, `failure` or `error`.
    pub state: String,

    pub updated_at: Time,
}

#[derive(Deserialize)]
struct CheckRunsPage {
    check_runs: Vec<CheckRun>,
}

#[derive(Deserialize)]
struct CheckSuitesPage {
    check_suites: Vec<CheckSuite>,
}

#[derive(Deserialize)]
struct CombinedStatus {
    statuses: Vec<Status>,
}

#[derive(Deserialize)]
struct PullHead {
    sha: String,
}

#[derive(Deserialize)]
struct Pull {
    head: PullHead,
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    message: String,
}

/// Whether `response` is GitHub's rate limiting: a 429, or a 403 that says so in its headers
/// or its message.
fn is_rate_limited(response: &Response) -> bool {
    let is_forbidden_by_limit = response.status == StatusCode::FORBIDDEN
        && (response.header(RATE_LIMIT_REMAINING) == Some("0")
            || response.headers.contains_key(RETRY_AFTER)
            || response.text().to_lowercase().contains("rate limit"));

    response.status == StatusCode::TOO_MANY_REQUESTS || is_forbidden_by_limit
}

/// The wait until an exhausted rate limit resets, by GitHub's clock when it gives its `Date`,
/// if `response` names the reset.
fn until_reset(response: &Response) -> Option<Duration> {
    let reset: f64 = response.header(RATE_LIMIT_RESET)?.trim().parse().ok()?;

    let now = response
        .header(DATE.as_str())
        .and_then(|date| DateTime::parse_from_rfc2822(date).ok())
        .map_or_else(Utc::now, |date| date.with_timezone(&Utc));

    let seconds = reset - now.timestamp_millis() as f64 / 1000.0;

    Some(Duration::try_from_secs_f64(seconds).unwrap_or(Duration::ZERO))
}

/// GitHub's rules for retrying: rate limiting, however long it lasts, server errors, and a
/// 401 a few times, since GitHub now and then briefly rejects a valid token.
pub struct RateLimits;

impl Retry for RateLimits {
    fn is_rate_limited(&self, response: &Response) -> bool {
        is_rate_limited(response)
    }

    fn is_flaky(&self, response: &Response) -> bool {
        is_refused(response)
    }

    /// At least the backoff: GitHub's `Retry-After` when it gave one, or else on a rate limit,
    /// until it resets when it's exhausted, or a minute otherwise.
    fn delay(&self, response: &Response, backoff: Duration) -> Duration {
        let is_limited = is_rate_limited(response);
        let is_exhausted = is_limited && response.header(RATE_LIMIT_REMAINING) == Some("0");

        if let Some(retry_after) = http::retry_after(response) {
            backoff.max(retry_after)
        } else if let Some(reset) = until_reset(response).filter(|_| is_exhausted) {
            backoff.max(reset)
        } else if is_limited {
            backoff.max(SECONDARY_LIMIT_WAIT)
        } else {
            backoff
        }
    }
}

/// Whether `response` refuses the call's token, as a bad or expired one.
fn is_refused(response: &Response) -> bool {
    response.status == StatusCode::UNAUTHORIZED
}

/// `content` read as JSON of type `T`, for the call to `url`.
fn parse<T: DeserializeOwned>(url: &Url, content: &[u8]) -> Result<T, GitHubError> {
    serde_json::from_slice(content).map_err(|error| GitHubError::Malformed {
        path: url.path().to_owned(),
        reason: error.to_string(),
    })
}

/// A list page's items.
fn read_list<T: DeserializeOwned>(content: &[u8]) -> Result<Vec<T>, serde_json::Error> {
    serde_json::from_slice(content)
}

/// A source's client for the GitHub REST API, which shares its connections and its token
/// with those of the run's other GitHub sources, and asks again conditionally for what its
/// cache holds. Rate limiting is waited out, server errors, network errors and timeouts are
/// retried within a budget, and then are a [`GitHubError::Unavailable`]. A call answered
/// with a 401 is made again with another token, if a command prints one, and is otherwise
/// retried a few times. Each retry is logged as a warning. Any other error response is a
/// [`GitHubError::Status`], except a 422 for a pull request's head (see
/// [`Client::fetch_head`]).
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    tokens: Arc<Tokens>,
    budget: Budget,
    cache: Cache,
}

impl Client {
    /// A client calling the API at `base_url`, or else GitHub's, with a token of
    /// `tokens`, each call retrying GitHub failing within `budget`. Its cache is empty, and
    /// lasts as long as it does.
    pub fn new(
        tokens: Tokens,
        base_url: Option<&str>,
        budget: Budget,
    ) -> Result<Self, GitHubError> {
        let base_url = base_url.unwrap_or(BASE_URL);

        Url::parse(base_url).map_err(|_| GitHubError::BadUrl(base_url.to_owned()))?;

        Ok(Self {
            http: http::client(READ_TIMEOUT)?,
            base_url: base_url.to_owned(),
            tokens: Arc::new(tokens),
            budget,
            cache: Cache::default(),
        })
    }

    /// This client for the source that `cache` belongs to.
    pub fn with_cache(&self, cache: Cache) -> Self {
        Self {
            http: self.http.clone(),
            base_url: self.base_url.clone(),
            tokens: Arc::clone(&self.tokens),
            budget: self.budget,
            cache,
        }
    }

    /// Ends a poll that succeeded, whose responses alone are kept to ask again with, by the
    /// next run too.
    pub async fn settle(&self) {
        self.cache.settle().await;
    }

    /// The URL of `path` under the base URL, with `query`.
    fn url(&self, path: &str, query: &[(&str, String)]) -> Result<Url, GitHubError> {
        let joined = http::join(&self.base_url, path);
        let mut url = Url::parse(&joined).map_err(|_| GitHubError::BadUrl(joined))?;

        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }

        Ok(url)
    }

    /// GETs `url` in the media type `accept`, conditionally on `etag` if given, until it
    /// doesn't fail transiently, or GitHub has failed through the budget. An error response is
    /// a [`GitHubError::Status`].
    async fn get(
        &self,
        url: &Url,
        accept: &str,
        etag: Option<&str>,
    ) -> Result<Response, GitHubError> {
        let mut request = self
            .http
            .get(url.clone())
            .header(ACCEPT, accept)
            .header("X-GitHub-Api-Version", API_VERSION);

        if let Some(etag) = etag {
            request = request.header(IF_NONE_MATCH, etag);
        }

        let response = self
            .tokens
            .send(request, &RateLimits, self.budget, is_refused)
            .await
            .map_err(|error| match error {
                CallError::Token(error) => GitHubError::Token(error),
                CallError::Http(error @ HttpError::OutOfRetries { .. }) => {
                    GitHubError::Unavailable {
                        path: url.path().to_owned(),
                        error,
                    }
                }
                CallError::Http(error) => GitHubError::Http(error),
            })?;

        if response.status.is_client_error() || response.status.is_server_error() {
            let body: Option<ErrorBody> = serde_json::from_slice(&response.body).ok();

            return Err(GitHubError::Status {
                path: url.path().to_owned(),
                status: response.status.as_u16(),
                message: body.map(|body| body.message).unwrap_or_default(),
            });
        }

        Ok(response)
    }

    /// An object, or one page of a list, asked for conditionally on its cached `ETag`, in
    /// the media type `accept`, and read by `read`.
    async fn get_conditionally<T: DeserializeOwned + Serialize>(
        &self,
        path: &str,
        query: &[(&str, String)],
        accept: &str,
        read: impl Fn(&[u8]) -> Result<T, serde_json::Error>,
    ) -> Result<T, GitHubError> {
        let url = self.url(path, query)?;

        let malformed = |reason: String| GitHubError::Malformed {
            path: url.path().to_owned(),
            reason,
        };

        // One whose content doesn't read isn't asked for conditionally, as a 304 would leave
        // nothing to go by.
        let cached = self.cache.find(url.as_str()).and_then(|page| {
            let content: T = serde_json::from_value(page.content.clone()).ok()?;

            Some((page, content))
        });

        let etag = cached.as_ref().map(|(page, _content)| page.etag.as_str());
        let response = self.get(&url, accept, etag).await?;

        if response.status == StatusCode::NOT_MODIFIED {
            let (page, content) = cached
                .ok_or_else(|| malformed("a 304 to a request that named no ETag".to_owned()))?;

            self.cache.keep(url.as_str(), page);

            Ok(content)
        } else {
            let content = read(&response.body).map_err(|error| malformed(error.to_string()))?;

            if let Some(etag) = response.header(ETAG.as_str()) {
                let page = Page {
                    etag: etag.to_owned(),
                    content: serde_json::to_value(&content)
                        .map_err(|error| malformed(error.to_string()))?,
                };

                self.cache.keep(url.as_str(), page);
            }

            Ok(content)
        }
    }

    /// A paged list, read page by page up to its first short page, each page's items read by
    /// `read`. Pages are counted rather than followed by their `Link` headers, which GitHub
    /// leaves out of a 304.
    async fn fetch_pages<T: DeserializeOwned + Serialize>(
        &self,
        path: &str,
        query: &[(&str, String)],
        read: fn(&[u8]) -> Result<Vec<T>, serde_json::Error>,
    ) -> Result<Vec<T>, GitHubError> {
        let mut items = Vec::new();
        let mut page = 1;

        loop {
            let mut query = query.to_vec();
            query.push(("per_page", PAGE_SIZE.to_string()));
            query.push(("page", page.to_string()));

            let batch = self.get_conditionally(path, &query, JSON, read).await?;
            let is_last = batch.len() < PAGE_SIZE;

            items.extend(batch);

            if is_last {
                break Ok(items);
            }

            page += 1;
        }
    }

    /// GitHub's clock, from the `Date` of a call that doesn't count against the rate limit.
    pub async fn fetch_time(&self) -> Result<Time, GitHubError> {
        let url = self.url("rate_limit", &[])?;
        let response = self.get(&url, JSON, None).await?;

        let date = response
            .header(DATE.as_str())
            .and_then(|date| DateTime::parse_from_rfc2822(date).ok())
            .ok_or_else(|| GitHubError::Malformed {
                path: url.path().to_owned(),
                reason: "no Date header".to_owned(),
            })?;

        Ok(Time::of(date.with_timezone(&Utc)))
    }

    /// A pull request's conversation comments updated at or after `since`, oldest first.
    pub async fn fetch_issue_comments(
        &self,
        repo: &str,
        number: u64,
        since: Time,
    ) -> Result<Vec<IssueComment>, GitHubError> {
        self.fetch_pages(
            &format!("repos/{repo}/issues/{number}/comments"),
            &[("since", since.to_string())],
            read_list,
        )
        .await
    }

    /// A pull request's reviews, oldest first.
    pub async fn fetch_reviews(&self, repo: &str, number: u64) -> Result<Vec<Review>, GitHubError> {
        self.fetch_pages(
            &format!("repos/{repo}/pulls/{number}/reviews"),
            &[],
            read_list,
        )
        .await
    }

    /// The SHA of a pull request's head commit, asked for in a form whose `ETag` changes only
    /// when the head does, so an unchanged head costs a free 304.
    pub async fn fetch_head(&self, repo: &str, number: u64) -> Result<String, GitHubError> {
        let path = format!("repos/{repo}/commits/refs/pull/{number}/head");

        let read = |content: &[u8]| Ok(String::from_utf8_lossy(content).trim().to_owned());

        let sha = match self.get_conditionally(&path, &[], SHA, read).await {
            Ok(sha) => sha,

            // GitHub answers 422 both for a number that names no pull request and, for a few
            // seconds after a pull request opens, until it has created the head ref. The pull
            // request itself fails for a missing one, and gives a new one's head.
            Err(GitHubError::Status { status: 422, .. }) => {
                let url = self.url(&format!("repos/{repo}/pulls/{number}"), &[])?;
                let response = self.get(&url, JSON, None).await?;
                let pull: Pull = parse(&url, &response.body)?;

                pull.head.sha
            }
            Err(error) => return Err(error),
        };

        Ok(sha)
    }

    /// What has been done to a pull request, such as closing it, oldest first.
    pub async fn fetch_issue_events(
        &self,
        repo: &str,
        number: u64,
    ) -> Result<Vec<IssueEvent>, GitHubError> {
        self.fetch_pages(
            &format!("repos/{repo}/issues/{number}/events"),
            &[],
            read_list,
        )
        .await
    }

    /// The latest run of each check in each check suite on a commit. A check whose workflow
    /// ran again for the commit appears once per run.
    pub async fn fetch_check_runs(
        &self,
        repo: &str,
        sha: &str,
    ) -> Result<Vec<CheckRun>, GitHubError> {
        self.fetch_pages(
            &format!("repos/{repo}/commits/{sha}/check-runs"),
            &[],
            |content| serde_json::from_slice::<CheckRunsPage>(content).map(|page| page.check_runs),
        )
        .await
    }

    /// The check suites on a commit: one per app, or per workflow run.
    pub async fn fetch_check_suites(
        &self,
        repo: &str,
        sha: &str,
    ) -> Result<Vec<CheckSuite>, GitHubError> {
        self.fetch_pages(
            &format!("repos/{repo}/commits/{sha}/check-suites"),
            &[],
            |content| {
                serde_json::from_slice::<CheckSuitesPage>(content).map(|page| page.check_suites)
            },
        )
        .await
    }

    /// The latest status of each context on a commit.
    pub async fn fetch_statuses(&self, repo: &str, sha: &str) -> Result<Vec<Status>, GitHubError> {
        self.fetch_pages(
            &format!("repos/{repo}/commits/{sha}/status"),
            &[],
            |content| {
                serde_json::from_slice::<CombinedStatus>(content).map(|status| status.statuses)
            },
        )
        .await
    }

    /// A commit, listed on its own so as to leave out its diff.
    pub async fn fetch_commit(&self, repo: &str, sha: &str) -> Result<Commit, GitHubError> {
        let query = [("sha", sha.to_owned()), ("per_page", "1".to_owned())];
        let url = self.url(&format!("repos/{repo}/commits"), &query)?;
        let response = self.get(&url, JSON, None).await?;
        let commits: Vec<Commit> = parse(&url, &response.body)?;

        commits
            .into_iter()
            .next()
            .ok_or_else(|| GitHubError::Malformed {
                path: url.path().to_owned(),
                reason: format!("no commit {sha}"),
            })
    }

    /// Every comment on a pull request's diff, oldest first.
    pub async fn fetch_review_comments(
        &self,
        repo: &str,
        number: u64,
    ) -> Result<Vec<ReviewComment>, GitHubError> {
        self.fetch_pages(
            &format!("repos/{repo}/pulls/{number}/comments"),
            &[],
            read_list,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use bytes::Bytes;
    use reqwest::header::HeaderMap;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers;

    use crate::github::fake;
    use crate::github::fake::FakeGitHub;
    use crate::source;

    fn fixed() -> Tokens {
        Tokens::Fixed("ghp-test".to_owned())
    }

    fn response(status: u16, headers: &[(&'static str, &'static str)], body: &str) -> Response {
        let mut map = HeaderMap::new();

        for (name, value) in headers {
            map.insert(*name, value.parse().unwrap());
        }

        Response {
            status: StatusCode::from_u16(status).unwrap(),
            headers: map,
            body: Bytes::from(body.to_owned()),
        }
    }

    /// 1000 seconds after the epoch.
    const DATE: &str = "Thu, 01 Jan 1970 00:16:40 GMT";

    #[test]
    fn rate_limits_tell_a_rate_limit_from_a_refusal() {
        let refused = response(403, &[], r#"{"message": "Resource not accessible"}"#);
        let limited = response(403, &[], r#"{"message": "API rate limit exceeded"}"#);

        assert!(!RateLimits.is_transient(&refused));
        assert!(RateLimits.is_transient(&limited));
        assert!(RateLimits.is_rate_limited(&limited));
        assert!(RateLimits.is_rate_limited(&response(429, &[], "")));
        assert!(RateLimits.is_transient(&response(502, &[], "")));
        assert!(!RateLimits.is_rate_limited(&response(502, &[], "")));
        assert!(!RateLimits.is_transient(&response(404, &[], "")));
        assert!(!RateLimits.is_transient(&response(401, &[], "")));
        assert!(RateLimits.is_flaky(&response(401, &[], "")));
    }

    #[test]
    fn rate_limits_wait_as_github_asks() {
        let backoff = Duration::from_secs(4);

        let delays: Vec<u64> = [
            response(403, &[("retry-after", "7")], ""),
            response(429, &[("retry-after", "1")], ""),
            response(
                403,
                &[
                    ("date", DATE),
                    (RATE_LIMIT_REMAINING, "0"),
                    (RATE_LIMIT_RESET, "1060"),
                ],
                "",
            ),
            response(
                403,
                &[
                    ("date", DATE),
                    (RATE_LIMIT_REMAINING, "0"),
                    (RATE_LIMIT_RESET, "900"),
                ],
                "",
            ),
            response(429, &[], ""),
            response(
                403,
                &[],
                r#"{"message": "You have exceeded a secondary rate limit."}"#,
            ),
            response(502, &[], ""),
            response(
                401,
                &[
                    ("date", DATE),
                    (RATE_LIMIT_REMAINING, "0"),
                    (RATE_LIMIT_RESET, "4000"),
                ],
                "",
            ),
        ]
        .iter()
        .map(|response| RateLimits.delay(response, backoff).as_secs())
        .collect();

        assert_eq!(delays, vec![7, 4, 60, 4, 60, 60, 4, 4]);
    }

    #[tokio::test]
    async fn fetch_issue_comments_reads_every_page() {
        let fake = FakeGitHub::start().await;

        fake.with(|pull| {
            for second in 1..=201 {
                pull.comment(second, "octocat", &format!("at {second}"));
            }
        });

        let comments = fake
            .client()
            .fetch_issue_comments(fake::REPO, fake::PULL, fake::at(2))
            .await
            .unwrap();

        let pages: Vec<String> = fake
            .served()
            .iter()
            .map(|served| served.query["page"].clone())
            .collect();
        assert_eq!(comments.len(), 200);
        assert_eq!(comments[0].body.as_deref(), Some("at 2"));
        assert_eq!(pages, vec!["1", "2", "3"]);
    }

    #[tokio::test]
    async fn fetch_reviews_asks_again_conditionally() {
        let fake = FakeGitHub::start().await;

        fake.with(|pull| {
            for second in 1..=150 {
                pull.review(second, &format!("at {second}"));
            }
        });

        let client = fake.client();
        client.fetch_reviews(fake::REPO, fake::PULL).await.unwrap();

        fake.with(|pull| {
            for second in 151..=200 {
                pull.review(second, &format!("at {second}"));
            }
        });

        let reviews = client.fetch_reviews(fake::REPO, fake::PULL).await.unwrap();

        let served: Vec<(bool, u16)> = fake
            .served()
            .iter()
            .map(|served| (served.is_conditional, served.status))
            .collect();
        assert_eq!(reviews.len(), 200);
        assert_eq!(
            served,
            vec![
                (false, 200),
                (false, 200),
                (true, 304),
                (true, 200),
                (false, 200)
            ]
        );
    }

    #[tokio::test]
    async fn fetch_issue_comments_asks_unconditionally_after_new_parameters() {
        let fake = FakeGitHub::start().await;
        fake.with(|pull| pull.comment(1, "octocat", "hello"));

        let client = fake.client();
        let since = [fake::at(0), fake::at(1)];

        for since in since {
            client
                .fetch_issue_comments(fake::REPO, fake::PULL, since)
                .await
                .unwrap();
        }

        assert!(!fake.served()[1].is_conditional);
    }

    #[tokio::test]
    async fn fetch_time_reads_githubs_clock() {
        let fake = FakeGitHub::start().await;
        fake.with(|pull| pull.now = Some(fake::at(7)));

        let now = fake.client().fetch_time().await.unwrap();

        assert_eq!(now, fake::at(7));
    }

    #[tokio::test]
    async fn fetch_reviews_fails_on_an_error() {
        let fake = FakeGitHub::start().await;

        let fetched = fake
            .client()
            .fetch_reviews(fake::REPO, fake::PULL + 1)
            .await;

        let error = fetched.unwrap_err().to_string();
        assert_eq!(
            error,
            "/repos/octo-org/octo-repo/pulls/27/reviews: HTTP 404: Not Found"
        );
    }

    #[tokio::test]
    async fn fetch_head_reads_a_new_pull_requests_head() {
        let fake = FakeGitHub::start().await;

        fake.with(|pull| {
            pull.push(
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                Some("octocat"),
                "Fix it",
            );
            pull.is_head_ref_missing = true;
        });

        let head = fake
            .client()
            .fetch_head(fake::REPO, fake::PULL)
            .await
            .unwrap();

        let paths: Vec<String> = fake
            .served()
            .into_iter()
            .map(|served| served.path)
            .collect();
        assert_eq!(head, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        assert_eq!(
            paths,
            vec![
                "/repos/octo-org/octo-repo/commits/refs/pull/26/head",
                "/repos/octo-org/octo-repo/pulls/26",
            ]
        );
    }

    #[tokio::test]
    async fn fetch_reviews_retries_rate_limits() {
        let server = MockServer::start().await;

        let answers = [
            ResponseTemplate::new(403)
                .insert_header(RATE_LIMIT_REMAINING, "0")
                .insert_header("retry-after", "0"),
            ResponseTemplate::new(200).set_body_string("[]"),
        ];

        for (i, answer) in answers.into_iter().enumerate() {
            Mock::given(matchers::path("/repos/octo-org/octo-repo/pulls/26/reviews"))
                .respond_with(answer)
                .up_to_n_times(1)
                .with_priority(u8::try_from(i + 1).unwrap())
                .mount(&server)
                .await;
        }

        let client = Client::new(fixed(), Some(&server.uri()), Budget::default()).unwrap();

        let reviews = client.fetch_reviews(fake::REPO, fake::PULL).await.unwrap();

        assert!(reviews.is_empty());
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn fetch_reviews_waits_out_rate_limiting_past_its_retries() {
        let fake = FakeGitHub::start().await;

        fake.with(|pull| {
            pull.review(1, "Looks good.");
            pull.limited = 7;
        });

        let reviews = fake.client().fetch_reviews(fake::REPO, fake::PULL).await;

        assert_eq!(reviews.unwrap().len(), 1);
        assert_eq!(fake.served().len(), 8);
    }

    #[tokio::test]
    async fn fetch_reviews_fails_as_an_outage_once_its_retries_run_out() {
        let fake = FakeGitHub::start().await;
        fake.with(|pull| pull.failing = 6);

        let error = fake
            .client()
            .fetch_reviews(fake::REPO, fake::PULL)
            .await
            .unwrap_err();

        assert!(error.is_outage());
        assert_eq!(
            source::chain(&error),
            "/repos/octo-org/octo-repo/pulls/26/reviews: HTTP 503, after 5 retries"
        );
        assert_eq!(fake.served().len(), 6);
    }

    #[tokio::test]
    async fn get_sends_githubs_headers() {
        let server = MockServer::start().await;

        Mock::given(matchers::header("authorization", "Bearer ghp-test"))
            .and(matchers::header("accept", JSON))
            .and(matchers::header("x-github-api-version", API_VERSION))
            .respond_with(ResponseTemplate::new(200).set_body_string("[]"))
            .mount(&server)
            .await;

        let client = Client::new(
            fixed(),
            Some(&format!("{}/api/v3/", server.uri())),
            Budget::default(),
        )
        .unwrap();

        let reviews = client.fetch_reviews(fake::REPO, fake::PULL).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        assert!(reviews.is_empty());
        assert_eq!(
            requests[0].url.path(),
            "/api/v3/repos/octo-org/octo-repo/pulls/26/reviews"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn get_tells_a_network_that_drops_every_packet_from_a_slow_answer() {
        let (_server, url) = http::testing::silent_server().await;
        let client = Client::new(fixed(), Some(&url), Budget::default()).unwrap();

        let error = client
            .fetch_reviews(fake::REPO, fake::PULL)
            .await
            .unwrap_err();

        assert!(error.is_outage());
        assert_eq!(error.reach(), Reach::Unconnected);
    }
}
