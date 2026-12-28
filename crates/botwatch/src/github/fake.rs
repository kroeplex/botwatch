//! An in-memory GitHub pull request, served over HTTP the way GitHub answers the calls a
//! GitHub source makes: lists oldest first, in pages of `per_page`, with `ETag`s that turn a
//! repeated call into a 304, which carries no `Link` header. It can be down or rate limiting
//! for a while, and its client retries without waiting long.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use chrono::DateTime;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::Request;
use wiremock::Respond;
use wiremock::ResponseTemplate;
use wiremock::matchers;

use crate::github::api::Client;
use crate::http::Budget;
use crate::time::Time;
use crate::token::Tokens;

pub const REPO: &str = "octo-org/octo-repo";

pub const PULL: u64 = 26;

/// The pull request's head commit until something is pushed.
pub const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

const PULL_URL: &str = "https://github.com/octo-org/octo-repo/pull/26";

/// A time a few seconds into the pull request's life.
pub fn at(second: u64) -> Time {
    Time::parse("2026-08-01T16:00:00Z")
        .unwrap()
        .checked_add(Duration::from_secs(second))
        .unwrap()
}

/// One request the fake answered.
#[derive(Clone, Debug)]
pub struct Served {
    pub path: String,
    pub query: BTreeMap<String, String>,

    /// Whether it named an `ETag`.
    pub is_conditional: bool,

    pub status: u16,
}

/// Changes the pull request after each request is answered, given the request's path, to
/// change things mid-poll.
pub type Hook = Box<dyn FnMut(&mut Pull, &str) + Send>;

/// One pull request's comments, reviews, head, issue events and checks, and every request
/// answered.
#[derive(Default)]
pub struct Pull {
    /// GitHub's clock, as the `Date` header gives it.
    pub now: Option<Time>,

    comments: Vec<Value>,
    reviews: Vec<Value>,

    /// Each review's comments, by the review's ID.
    review_comments: BTreeMap<u64, Vec<Value>>,

    head: Option<String>,

    /// Whether GitHub has yet to create the head ref, as just after the pull request opens.
    pub is_head_ref_missing: bool,

    commits: BTreeMap<String, Value>,
    issue_events: Vec<Value>,
    check_runs: BTreeMap<String, Vec<Value>>,
    check_suites: BTreeMap<String, Vec<Value>>,
    statuses: BTreeMap<String, Vec<Value>>,

    pub served: Vec<Served>,
    pub after_each: Option<Hook>,

    /// How many more requests it answers with a 503, as GitHub down does.
    pub failing: u32,

    /// How many more requests it answers with a 429 that says to retry at once.
    pub limited: u32,

    last_id: u64,
}

impl Pull {
    fn now(&self) -> Time {
        self.now.unwrap_or_else(|| at(0))
    }

    pub fn head(&self) -> String {
        self.head.clone().unwrap_or_else(|| HEAD.to_owned())
    }

    fn take_id(&mut self) -> u64 {
        self.last_id += 1;

        1000 + self.last_id
    }

    pub fn comment(&mut self, second: u64, user: &str, body: &str) -> u64 {
        let id = self.take_id();

        self.comments.push(json!({
            "id": id,
            "user": {"login": user},
            "body": body,
            "created_at": at(second).to_string(),
            "html_url": format!("{PULL_URL}#issuecomment-{id}"),
        }));

        id
    }

    /// A pending review, which takes its ID now.
    pub fn start_review(&mut self, user: &str) -> u64 {
        let id = self.take_id();

        self.reviews.push(json!({
            "id": id,
            "user": {"login": user},
            "body": "",
            "state": "PENDING",
            "html_url": format!("{PULL_URL}#pullrequestreview-{id}"),
        }));
        self.review_comments.insert(id, Vec::new());

        id
    }

    pub fn add_review_comment(&mut self, review: u64, body: &str) {
        let id = self.take_id();

        let comment = json!({
            "id": id,
            "pull_request_review_id": review,
            "user": {"login": "reviewer"},
            "body": body,
            "path": "README.md",
            "line": 1,
            "html_url": format!("{PULL_URL}#discussion_r{id}"),
        });

        self.review_comments
            .entry(review)
            .or_default()
            .push(comment);
    }

    pub fn submit(&mut self, review: u64, second: u64, state: &str, body: &str) {
        let found = self
            .reviews
            .iter_mut()
            .find(|candidate| candidate["id"] == review)
            .unwrap();

        found["state"] = json!(state);
        found["body"] = json!(body);
        found["submitted_at"] = json!(at(second).to_string());
    }

    pub fn review(&mut self, second: u64, body: &str) {
        let review = self.start_review("reviewer");

        self.submit(review, second, "APPROVED", body);
    }

    /// Moves the head to `sha`, committed by `user`.
    pub fn push(&mut self, sha: &str, user: Option<&str>, message: &str) {
        self.head = Some(sha.to_owned());

        let committer = user.map(|login| json!({"login": login}));
        let commit = json!({"commit": {"message": message}, "committer": committer});

        self.commits.insert(sha.to_owned(), commit);
    }

    /// Records an issue event, such as `merged` or `labeled`, and returns its ID.
    pub fn act(&mut self, second: u64, event: &str, user: &str) -> u64 {
        let id = self.take_id();

        self.issue_events.push(json!({
            "id": id,
            "event": event,
            "actor": {"login": user},
            "created_at": at(second).to_string(),
        }));

        id
    }

    /// Sets a check on the head: completed with `conclusion`, or still running without one.
    pub fn check(&mut self, name: &str, conclusion: Option<&str>) {
        let id = self.take_id();
        let now = self.now().to_string();

        let run = json!({
            "id": id,
            "name": name,
            "status": if conclusion.is_some() { "completed" } else { "in_progress" },
            "conclusion": conclusion,
            "completed_at": conclusion.map(|_| now),
        });

        let runs = self.check_runs.entry(self.head()).or_default();
        runs.retain(|existing| existing["name"] != name);
        runs.push(run);
    }

    /// Sets the head's one check suite.
    pub fn suite(&mut self, status: &str, runs: u64) {
        let now = self.now().to_string();

        let suite = json!({
            "status": status,
            "conclusion": null,
            "latest_check_runs_count": runs,
            "created_at": now,
            "updated_at": now,
        });

        self.check_suites.insert(self.head(), vec![suite]);
    }

    /// Sets a commit status on the head.
    pub fn status(&mut self, context: &str, state: &str) {
        let status = json!({
            "context": context,
            "state": state,
            "updated_at": self.now().to_string(),
        });

        let statuses = self.statuses.entry(self.head()).or_default();
        statuses.retain(|existing| existing["context"] != context);
        statuses.push(status);
    }

    /// The list at `path`, if it's one.
    fn list(&self, path: &str, query: &BTreeMap<String, String>) -> Option<Vec<Value>> {
        let prefix = format!("/repos/{REPO}");

        if path == format!("{prefix}/issues/{PULL}/comments") {
            let since = Time::parse(&query["since"]).unwrap();

            Some(
                self.comments
                    .iter()
                    .filter(|comment| {
                        Time::parse(comment["created_at"].as_str().unwrap()).unwrap() >= since
                    })
                    .cloned()
                    .collect(),
            )
        } else if path == format!("{prefix}/pulls/{PULL}/reviews") {
            Some(self.reviews.clone())
        } else if path == format!("{prefix}/issues/{PULL}/events") {
            Some(self.issue_events.clone())
        } else if path == format!("{prefix}/pulls/{PULL}/comments") {
            let mut comments: Vec<Value> = self
                .reviews
                .iter()
                .filter(|review| !review["submitted_at"].is_null())
                .filter_map(|review| review["id"].as_u64())
                .flat_map(|id| self.review_comments.get(&id).cloned().unwrap_or_default())
                .collect();

            comments.sort_by_key(|comment| comment["id"].as_u64());

            Some(comments)
        } else {
            None
        }
    }

    /// A commit's check runs, check suites or combined status, by the path's last part.
    fn checks(&self, path: &str) -> Value {
        let mut parts = path.rsplit('/');
        let kind = parts.next().unwrap();
        let sha = parts.next().unwrap();

        let of =
            |by_sha: &BTreeMap<String, Vec<Value>>| by_sha.get(sha).cloned().unwrap_or_default();

        match kind {
            "check-runs" => json!({"check_runs": of(&self.check_runs)}),
            "check-suites" => json!({"check_suites": of(&self.check_suites)}),
            _ => json!({"statuses": of(&self.statuses)}),
        }
    }

    /// The answer to `request`, by its path, and its status: an outage or rate limiting while
    /// it has either.
    fn answer(
        &mut self,
        request: &Request,
        path: &str,
        query: &BTreeMap<String, String>,
    ) -> (u16, ResponseTemplate) {
        let prefix = format!("/repos/{REPO}");

        if self.failing > 0 {
            self.failing -= 1;

            json_answer(503, json!({"message": "Service Unavailable"}))
        } else if self.limited > 0 {
            self.limited -= 1;

            let (status, template) = json_answer(429, json!({"message": "Too Many Requests"}));

            (status, template.insert_header("Retry-After", "0"))
        } else if path == "/rate_limit" {
            let now = DateTime::from_timestamp_millis(self.now().millis()).unwrap();
            let date = now.format("%a, %d %b %Y %H:%M:%S GMT").to_string();

            let (status, template) = json_answer(200, json!({}));

            (status, template.insert_header("Date", date.as_str()))
        } else if path == format!("{prefix}/commits/refs/pull/{PULL}/head") {
            if self.is_head_ref_missing {
                json_answer(422, json!({"message": "No commit found for SHA"}))
            } else {
                serve_conditionally(request, self.head().into_bytes())
            }
        } else if path == format!("{prefix}/pulls/{PULL}") {
            json_answer(200, json!({"head": {"sha": self.head()}}))
        } else if path == format!("{prefix}/commits") {
            json_answer(200, json!([self.commits[&query["sha"]]]))
        } else if ["/check-runs", "/check-suites", "/status"]
            .iter()
            .any(|kind| path.ends_with(kind))
        {
            serve_conditionally(request, self.checks(path).to_string().into_bytes())
        } else if let Some(items) = self.list(path, query) {
            let page: usize = query.get("page").map_or(1, |page| page.parse().unwrap());
            let size: usize = query["per_page"].parse().unwrap();
            let from = ((page - 1) * size).min(items.len());
            let to = (page * size).min(items.len());
            let content = Value::from(items[from..to].to_vec()).to_string();

            serve_conditionally(request, content.into_bytes())
        } else {
            json_answer(404, json!({"message": "Not Found"}))
        }
    }
}

fn json_answer(status: u16, body: Value) -> (u16, ResponseTemplate) {
    (status, ResponseTemplate::new(status).set_body_json(body))
}

/// `content` with an `ETag`, or a bare 304 when the request names that `ETag`.
fn serve_conditionally(request: &Request, content: Vec<u8>) -> (u16, ResponseTemplate) {
    let digest = Sha256::digest(&content);
    let hex: String = digest
        .iter()
        .take(10)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let etag = format!("\"{hex}\"");

    let named = request
        .headers
        .get("If-None-Match")
        .and_then(|value| value.to_str().ok());

    if named == Some(etag.as_str()) {
        (
            304,
            ResponseTemplate::new(304).insert_header("ETag", etag.as_str()),
        )
    } else {
        let template = ResponseTemplate::new(200)
            .insert_header("ETag", etag.as_str())
            .set_body_raw(content, "application/json");

        (200, template)
    }
}

/// Answers each request from the pull request it shares with a test.
struct Responder(Arc<Mutex<Pull>>);

impl Respond for Responder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut pull = self.0.lock().unwrap();

        let path = request.url.path().to_owned();
        let query: BTreeMap<String, String> = request.url.query_pairs().into_owned().collect();
        let (status, answer) = pull.answer(request, &path, &query);

        pull.served.push(Served {
            path: path.clone(),
            query,
            is_conditional: request.headers.contains_key("If-None-Match"),
            status,
        });

        if let Some(mut hook) = pull.after_each.take() {
            hook(&mut pull, &path);
            pull.after_each = Some(hook);
        }

        answer
    }
}

/// A fake GitHub serving one pull request.
pub struct FakeGitHub {
    pub server: MockServer,
    pub pull: Arc<Mutex<Pull>>,
}

impl FakeGitHub {
    pub async fn start() -> Self {
        let server = MockServer::start().await;
        let pull = Arc::new(Mutex::new(Pull::default()));

        Mock::given(matchers::any())
            .respond_with(Responder(Arc::clone(&pull)))
            .mount(&server)
            .await;

        Self { server, pull }
    }

    /// Changes the pull request.
    pub fn with<T>(&self, change: impl FnOnce(&mut Pull) -> T) -> T {
        change(&mut self.pull.lock().unwrap())
    }

    /// The requests answered so far.
    pub fn served(&self) -> Vec<Served> {
        self.with(|pull| pull.served.clone())
    }

    /// A client of this fake, whose retries wait a millisecond, doubling.
    pub fn client(&self) -> Client {
        let budget = Budget {
            backoff: Duration::from_millis(1),
        };

        Client::new(
            Tokens::Fixed("ghp-test".to_owned()),
            Some(&self.server.uri()),
            budget,
        )
        .unwrap()
    }
}
