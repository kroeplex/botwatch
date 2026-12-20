//! The Slack Web API over HTTP, at Slack's base URL or a test's, called with a bot or user
//! token. Rate limiting is waited out, honouring `Retry-After`, and server errors, network
//! errors and timeouts are retried within a budget.

use std::time::Duration;

use futures::future::BoxFuture;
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

/// The Web API's base URL, unless a test gives its own.
pub const BASE_URL: &str = "https://slack.com/api/";

/// How long a call waits to connect, and then for each part of its response.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Slack's rules for retrying, as 0.x's: rate limiting and server errors, after Slack's
/// `Retry-After` when it gives one, even if that's sooner than the backoff, and otherwise the
/// backoff.
struct Rules;

impl Retry for Rules {
    fn delay(&self, response: &Response, backoff: Duration) -> Duration {
        http::retry_after(response).unwrap_or(backoff)
    }
}

/// The Slack Web API, called over HTTP.
pub struct WebApi {
    http: reqwest::Client,
    base_url: String,
    token: String,
    budget: Budget,
}

impl WebApi {
    /// The API at `base_url`, or else Slack's own, called with `token`, each call retrying
    /// the API failing within `budget`.
    pub fn new(token: &str, base_url: Option<&str>, budget: Budget) -> Result<Self, HttpError> {
        Ok(Self {
            http: http::client(TIMEOUT, TIMEOUT)?,
            base_url: base_url.unwrap_or(BASE_URL).to_owned(),
            token: token.to_owned(),
            budget,
        })
    }

    async fn fetch(&self, method: Method, params: Params) -> Result<Value, SlackError> {
        let name = method.as_str();

        let request = self
            .http
            .get(http::join(&self.base_url, name))
            .bearer_auth(&self.token)
            .query(&params);

        let response = http::send_within(request, &Rules, self.budget)
            .await
            .map_err(|error| SlackError::Http {
                method: name,
                error,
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

    use crate::source;

    fn params() -> Params {
        vec![
            ("channel", "C0123456789".to_owned()),
            ("limit", "200".to_owned()),
        ]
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
            "xoxb-test",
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

        let api = WebApi::new("xoxb-test", Some(&server.uri()), Budget::default()).unwrap();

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

        let budget = Budget {
            backoff: Duration::from_millis(1),
        };
        let api = WebApi::new("xoxb-test", Some(&server.uri()), budget).unwrap();

        let error = api.call(Method::History, params()).await.unwrap_err();

        assert!(error.is_outage());
        assert_eq!(
            source::chain(&error),
            "calling conversations.history: HTTP 503, after 5 retries"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 6);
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

        let api = WebApi::new("xoxb-test", Some(&server.uri()), Budget::default()).unwrap();

        let started = std::time::Instant::now();
        let answered = api.call(Method::History, params()).await.unwrap();

        assert_eq!(answered, answer);
        assert!(started.elapsed() < http::INITIAL_BACKOFF);
    }
}
