//! The Slack Web API over HTTP, at Slack's base URL or a test's, called with a bot or user
//! token, and with another once Slack refuses one that a command printed. Rate limiting is
//! waited out, honouring `Retry-After`, and server errors, Slack's own codes for failing,
//! network errors and timeouts are retried within a budget.

use std::time::Duration;

use futures::future::BoxFuture;
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::Value;

use crate::http;
use crate::http::Budget;
use crate::http::HttpError;
use crate::http::Response;
use crate::http::Retry;
use crate::slack::api::Method;
use crate::slack::api::Params;
use crate::slack::api::SlackApi;
use crate::slack::api::SlackError;
use crate::token::CallError;
use crate::token::Tokens;

/// The Web API's base URL, unless a test gives its own.
pub const BASE_URL: &str = "https://slack.com/api/";

/// How long a call waits for each part of its response.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// The codes of an `ok: false` answer that say Slack itself is failing, as its methods'
/// error lists describe them, which a call retries as it does a server error.
const FAILING: [&str; 3] = ["fatal_error", "internal_error", "service_unavailable"];

/// The code of an `ok: false` answer that says the call is rate limited.
const RATE_LIMITED: &str = "ratelimited";

/// The codes of an `ok: false` answer that refuse the call's token, as one that has
/// expired, been revoked or belongs to an account that's gone, which another token may
/// put right.
const REFUSED: [&str; 5] = [
    "account_inactive",
    "invalid_auth",
    "not_authed",
    "token_expired",
    "token_revoked",
];

/// Whether an answer is `ok`, and if not, why.
#[derive(Deserialize)]
struct Answered {
    ok: bool,

    #[serde(default)]
    error: String,
}

/// The code of `response`'s answer, if it's `ok: false`.
fn error_code(response: &Response) -> Option<String> {
    let answered: Answered = serde_json::from_slice(&response.body).ok()?;

    (!answered.ok).then_some(answered.error)
}

/// Whether `response` refuses the call's token.
fn is_refused(response: &Response) -> bool {
    error_code(response).is_some_and(|code| REFUSED.contains(&code.as_str()))
}

/// Slack's rules for retrying, as 0.x's: rate limiting and server errors, after Slack's
/// `Retry-After` when it gives one, even if that's sooner than the backoff, and otherwise the
/// backoff. An `ok: false` answer whose code says Slack is rate limiting the call, or failing,
/// counts as that whatever its status.
struct Rules;

impl Retry for Rules {
    fn is_rate_limited(&self, response: &Response) -> bool {
        response.status == StatusCode::TOO_MANY_REQUESTS
            || error_code(response).as_deref() == Some(RATE_LIMITED)
    }

    fn is_transient(&self, response: &Response) -> bool {
        self.is_rate_limited(response)
            || response.status.is_server_error()
            || error_code(response).is_some_and(|code| FAILING.contains(&code.as_str()))
    }

    fn delay(&self, response: &Response, backoff: Duration) -> Duration {
        http::retry_after(response).unwrap_or(backoff)
    }

    /// Its status, and the code of an `ok: false` answer.
    fn describe(&self, response: &Response) -> String {
        let status = format!("HTTP {}", response.status.as_u16());

        match error_code(response) {
            Some(code) => format!("{status}: {code}"),
            None => status,
        }
    }
}

/// The Slack Web API, called over HTTP.
pub struct WebApi {
    http: reqwest::Client,
    base_url: String,
    tokens: Tokens,
    budget: Budget,
}

impl WebApi {
    /// The API at `base_url`, or else Slack's own, called with a token of `tokens`, each
    /// call retrying the API failing within `budget`.
    pub fn new(tokens: Tokens, base_url: Option<&str>, budget: Budget) -> Result<Self, HttpError> {
        Ok(Self {
            http: http::client(READ_TIMEOUT)?,
            base_url: base_url.unwrap_or(BASE_URL).to_owned(),
            tokens,
            budget,
        })
    }

    async fn fetch(&self, method: Method, params: Params) -> Result<Value, SlackError> {
        let name = method.as_str();

        let request = self
            .http
            .get(http::join(&self.base_url, name))
            .query(&params);

        let response = self
            .tokens
            .send(request, &Rules, self.budget, is_refused)
            .await
            .map_err(|error| match error {
                CallError::Token(error) => SlackError::Token(error),
                CallError::Http(error) => SlackError::Http {
                    method: name,
                    error,
                },
            })?;

        if !response.status.is_success() {
            return Err(SlackError::Status {
                method: name,
                status: response.status.as_u16(),
            });
        }

        serde_json::from_slice(&response.body).map_err(|error| SlackError::Malformed {
            method: name,
            error,
        })
    }
}

impl SlackApi for WebApi {
    fn call(&self, method: Method, params: Params) -> BoxFuture<'_, Result<Value, SlackError>> {
        Box::pin(self.fetch(method, params))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers;

    use crate::network::Reach;
    use crate::source;

    fn params() -> Params {
        vec![
            ("channel", "C0123456789".to_owned()),
            ("limit", "200".to_owned()),
        ]
    }

    fn fixed() -> Tokens {
        Tokens::Fixed("xoxb-test".to_owned())
    }

    /// The API at `server`, retrying after a millisecond, doubling.
    fn hasty(server: &MockServer) -> WebApi {
        let budget = Budget {
            backoff: Duration::from_millis(1),
        };

        WebApi::new(fixed(), Some(&server.uri()), budget).unwrap()
    }

    /// Answers `conversations.history` with `answer` `times` times, and then with an empty
    /// page.
    async fn answer_history(server: &MockServer, answer: &Value, times: u64) {
        Mock::given(matchers::path("/conversations.history"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .up_to_n_times(times)
            .with_priority(1)
            .mount(server)
            .await;

        Mock::given(matchers::path("/conversations.history"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .with_priority(2)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn call_gets_the_method_with_its_token_and_params() {
        let server = MockServer::start().await;
        let answer = serde_json::json!({"ok": true, "messages": []});

        Mock::given(matchers::method("GET"))
            .and(matchers::path("/slack/conversations.history"))
            .and(matchers::header("authorization", "Bearer xoxb-test"))
            .and(matchers::query_param("channel", "C0123456789"))
            .and(matchers::query_param("limit", "200"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&answer))
            .mount(&server)
            .await;

        let api = WebApi::new(
            fixed(),
            Some(&format!("{}/slack", server.uri())),
            Budget::default(),
        )
        .unwrap();

        let answered = api.call(Method::History, params()).await.unwrap();

        assert_eq!(answered, answer);
    }

    #[tokio::test]
    async fn call_fails_on_an_error_status_and_a_body_that_isnt_json() {
        let server = MockServer::start().await;

        Mock::given(matchers::path("/conversations.history"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        Mock::given(matchers::path("/conversations.replies"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>"))
            .mount(&server)
            .await;

        let api = WebApi::new(fixed(), Some(&server.uri()), Budget::default()).unwrap();

        let missing = api.call(Method::History, params()).await.unwrap_err();
        let garbled = api.call(Method::Replies, params()).await.unwrap_err();

        assert!(matches!(missing, SlackError::Status { status: 404, .. }));
        assert!(matches!(garbled, SlackError::Malformed { .. }));
    }

    #[tokio::test]
    async fn call_fails_as_an_outage_once_its_retries_run_out() {
        let server = MockServer::start().await;

        Mock::given(matchers::path("/conversations.history"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;

        let error = hasty(&server)
            .call(Method::History, params())
            .await
            .unwrap_err();

        assert!(error.is_outage());
        assert_eq!(
            source::chain(&error),
            "calling conversations.history: HTTP 503, after 5 retries"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 6);
    }

    #[tokio::test]
    async fn call_fails_as_an_outage_when_slack_answers_that_it_is_failing() {
        let server = MockServer::start().await;
        let unavailable = serde_json::json!({"ok": false, "error": "service_unavailable"});
        answer_history(&server, &unavailable, 6).await;

        let error = hasty(&server)
            .call(Method::History, params())
            .await
            .unwrap_err();

        assert!(error.is_outage());
        assert_eq!(
            source::chain(&error),
            "calling conversations.history: HTTP 200: service_unavailable, after 5 retries"
        );
    }

    #[tokio::test]
    async fn call_retries_slack_failing_until_it_recovers() {
        let server = MockServer::start().await;
        let internal = serde_json::json!({"ok": false, "error": "internal_error"});
        answer_history(&server, &internal, 3).await;

        let answered = hasty(&server).call(Method::History, params()).await;

        assert_eq!(answered.unwrap(), serde_json::json!({"ok": true}));
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn call_waits_out_a_ratelimited_answer_past_its_retries() {
        let server = MockServer::start().await;
        let limited = serde_json::json!({"ok": false, "error": "ratelimited"});
        answer_history(&server, &limited, 7).await;

        let answered = hasty(&server).call(Method::History, params()).await;

        assert_eq!(answered.unwrap(), serde_json::json!({"ok": true}));
        assert_eq!(server.received_requests().await.unwrap().len(), 8);
    }

    #[tokio::test]
    async fn call_returns_any_other_error_answer_at_once() {
        let server = MockServer::start().await;
        let refused = serde_json::json!({"ok": false, "error": "not_in_channel"});
        answer_history(&server, &refused, 1).await;

        let answered = hasty(&server).call(Method::History, params()).await;

        assert_eq!(answered.unwrap(), refused);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn call_retries_rate_limiting_after_its_retry_after_even_if_sooner_than_the_backoff() {
        let server = MockServer::start().await;
        let answer = serde_json::json!({"ok": true, "messages": []});

        Mock::given(matchers::path("/conversations.history"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;

        Mock::given(matchers::path("/conversations.history"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&answer))
            .with_priority(2)
            .mount(&server)
            .await;

        let api = WebApi::new(fixed(), Some(&server.uri()), Budget::default()).unwrap();

        let started = std::time::Instant::now();
        let answered = api.call(Method::History, params()).await.unwrap();

        assert_eq!(answered, answer);
        assert!(started.elapsed() < http::INITIAL_BACKOFF);
    }

    #[tokio::test(start_paused = true)]
    async fn call_tells_a_network_that_drops_every_packet_from_a_slow_answer() {
        let (_server, url) = http::testing::silent_server().await;
        let api = WebApi::new(fixed(), Some(&url), Budget::default()).unwrap();

        let error = api.call(Method::History, params()).await.unwrap_err();

        assert!(error.is_outage());
        assert_eq!(error.reach(), Reach::Unconnected);
    }
}
