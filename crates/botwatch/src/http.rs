//! HTTP calls for the API clients, over reqwest on rustls: each response is read whole,
//! transient failures are retried without limit, and flaky ones a few times, by rules each
//! service sets. A caller that counts its own failures makes single attempts instead.

use std::borrow::Cow;
use std::error::Error;
use std::time::Duration;

use bytes::Bytes;
use reqwest::Request;
use reqwest::RequestBuilder;
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use reqwest::header::RETRY_AFTER;

/// The wait before a call's first retry, doubling per retry up to [`MAX_BACKOFF`].
pub const INITIAL_BACKOFF: Duration = Duration::from_secs(1);

pub const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// How many times one call retries flaky failures, in all.
pub const MAX_FLAKY_RETRIES: u32 = 3;

const USER_AGENT: &str = concat!("botwatch/", env!("CARGO_PKG_VERSION"));

/// A response, its body read whole.
#[derive(Clone, Debug)]
pub struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Response {
    /// A header's value, if it has one that's text.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    /// The body as text, with anything that isn't UTF-8 replaced.
    pub fn text(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.body)
    }
}

/// A response's `Retry-After`, if it gives one in seconds.
pub fn retry_after(response: &Response) -> Option<Duration> {
    let seconds = response.header(RETRY_AFTER.as_str())?.trim().parse().ok()?;

    Duration::try_from_secs_f64(seconds).ok()
}

/// A service's rules for which responses a call retries, and how long it waits first. The
/// network failing is always retried, after the backoff.
pub trait Retry: Sync {
    /// Whether `response` failed in a way worth retrying without limit: by default, rate
    /// limiting or a server error.
    fn is_transient(&self, response: &Response) -> bool {
        response.status == StatusCode::TOO_MANY_REQUESTS || response.status.as_u16() >= 500
    }

    /// Whether `response` is a flaky error, usually brief but possibly lasting, which a call
    /// retries at most [`MAX_FLAKY_RETRIES`] times. One that's also transient counts as
    /// transient.
    fn is_flaky(&self, _response: &Response) -> bool {
        false
    }

    /// How long to wait before retrying after `response`, `backoff` being the call's current
    /// backoff: by default its `Retry-After`, where that's longer than the backoff.
    fn delay(&self, response: &Response, backoff: Duration) -> Duration {
        retry_after(response).unwrap_or_default().max(backoff)
    }
}

/// `path` under `base_url`, whether or not that ends in a slash.
pub fn join(base_url: &str, path: &str) -> String {
    format!("{}/{}", base_url.trim_end_matches('/'), path)
}

/// Why a call couldn't be made.
#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    /// The HTTP client couldn't be set up, as when TLS can't start.
    #[error("setting up an HTTP client")]
    Client(#[source] reqwest::Error),

    /// The request can't be sent, and retrying won't change that, as with a malformed URL or a
    /// redirect loop.
    #[error("sending a request")]
    Unsendable(#[source] reqwest::Error),

    /// The request streams its body, so it can't be sent again.
    #[error("a request with a streamed body can't be retried")]
    Unrepeatable,
}

/// An HTTP client on rustls that gives up on connecting after `connect_timeout`, and on a
/// response after `read_timeout` without a byte of it.
pub fn client(
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<reqwest::Client, HttpError> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(connect_timeout)
        .read_timeout(read_timeout)
        .build()
        .map_err(HttpError::Client)
}

/// What one attempt at a call produced: a response, or the network failing.
pub type Outcome = Result<Response, reqwest::Error>;

/// `error` and each error under it, joined, since reqwest's own message leaves out the cause.
fn chain(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();

    while let Some(cause) = source {
        text = format!("{text}: {cause}");
        source = cause.source();
    }

    text
}

/// What a call does after an attempt.
#[derive(Debug)]
enum Verdict {
    Settle(Response),
    Retry { wait: Duration, reason: String },
}

/// How far a call's retries have got.
#[derive(Debug)]
struct Retries {
    backoff: Duration,
    flaky: u32,
}

impl Retries {
    fn new() -> Self {
        Self {
            backoff: INITIAL_BACKOFF,
            flaky: 0,
        }
    }

    /// Whether to settle on `outcome` or retry it, and after how long, by `retry`'s rules.
    fn judge(&mut self, outcome: Outcome, retry: &impl Retry) -> Verdict {
        let verdict = match outcome {
            Err(error) => Verdict::Retry {
                wait: self.backoff,
                reason: chain(&error),
            },
            Ok(response) if retry.is_transient(&response) => Verdict::Retry {
                wait: retry.delay(&response, self.backoff),
                reason: format!("HTTP {}", response.status.as_u16()),
            },
            Ok(response) if retry.is_flaky(&response) && self.flaky < MAX_FLAKY_RETRIES => {
                self.flaky += 1;

                Verdict::Retry {
                    wait: retry.delay(&response, self.backoff),
                    reason: format!("HTTP {}", response.status.as_u16()),
                }
            }
            Ok(response) => Verdict::Settle(response),
        };

        if matches!(verdict, Verdict::Retry { .. }) {
            self.backoff = (self.backoff * 2).min(MAX_BACKOFF);
        }

        verdict
    }
}

/// Sends `request` once on `client`: its response, read whole, or the network failing. A
/// request that can't be sent at all fails.
async fn execute(client: &reqwest::Client, request: Request) -> Result<Outcome, HttpError> {
    let outcome = match client.execute(request).await {
        Ok(response) => {
            let status = response.status();
            let headers = response.headers().clone();

            response.bytes().await.map(|body| Response {
                status,
                headers,
                body,
            })
        }
        Err(error) if error.is_builder() || error.is_redirect() => {
            return Err(HttpError::Unsendable(error));
        }
        Err(error) => Err(error),
    };

    Ok(outcome)
}

/// One attempt at `request`, with no retry, for a caller that counts its own failures: its
/// response, read whole, whatever its status, or the network failing, as when it times out.
/// A request that can't be sent at all fails.
pub async fn attempt(request: RequestBuilder) -> Result<Outcome, HttpError> {
    let (client, request) = request.build_split();

    execute(&client, request.map_err(HttpError::Unsendable)?).await
}

/// Sends `request` until it doesn't fail transiently, by `retry`'s rules, and returns the
/// response, which may be an error response. Each retry is logged as a warning.
pub async fn send(request: RequestBuilder, retry: &impl Retry) -> Result<Response, HttpError> {
    let (client, request) = request.build_split();
    let request = request.map_err(HttpError::Unsendable)?;
    let url = request.url().clone();
    let mut retries = Retries::new();

    loop {
        let copy = request.try_clone().ok_or(HttpError::Unrepeatable)?;
        let outcome = execute(&client, copy).await?;

        match retries.judge(outcome, retry) {
            Verdict::Settle(response) => break Ok(response),
            Verdict::Retry { wait, reason } => {
                tracing::warn!(
                    "{} {}: {reason}; retrying in {:.1}s",
                    url.host_str().unwrap_or_default(),
                    url.path(),
                    wait.as_secs_f64(),
                );

                tokio::time::sleep(wait).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers;

    /// The default rules, with 401 flaky.
    struct Rules;

    impl Retry for Rules {
        fn is_flaky(&self, response: &Response) -> bool {
            response.status == StatusCode::UNAUTHORIZED
        }
    }

    /// [`Rules`], without waiting, so a test retries at once.
    struct Hasty;

    impl Retry for Hasty {
        fn is_flaky(&self, response: &Response) -> bool {
            Rules.is_flaky(response)
        }

        fn delay(&self, _response: &Response, _backoff: Duration) -> Duration {
            Duration::ZERO
        }
    }

    fn response(status: u16, headers: &[(&'static str, &'static str)]) -> Response {
        let mut map = HeaderMap::new();

        for (name, value) in headers {
            map.insert(*name, value.parse().unwrap());
        }

        Response {
            status: StatusCode::from_u16(status).unwrap(),
            headers: map,
            body: Bytes::new(),
        }
    }

    fn wait(verdict: Verdict) -> Option<Duration> {
        match verdict {
            Verdict::Retry { wait, .. } => Some(wait),
            Verdict::Settle(_) => None,
        }
    }

    /// The waits before each retry of `statuses`, answered in turn, up to the first settled.
    fn waits(statuses: &[u16]) -> Vec<Option<Duration>> {
        let mut retries = Retries::new();

        statuses
            .iter()
            .map(|status| wait(retries.judge(Ok(response(*status, &[])), &Rules)))
            .collect()
    }

    async fn server(answers: &[ResponseTemplate]) -> MockServer {
        let server = MockServer::start().await;

        for (i, answer) in answers.iter().enumerate() {
            Mock::given(matchers::path("/api/repos/kroeplex/botwatch"))
                .respond_with(answer.clone())
                .up_to_n_times(1)
                .with_priority(u8::try_from(i + 1).unwrap())
                .mount(&server)
                .await;
        }

        server
    }

    fn get(server: &MockServer) -> RequestBuilder {
        let client = client(Duration::from_secs(5), Duration::from_secs(5)).unwrap();

        client.get(join(
            &format!("{}/api/", server.uri()),
            "repos/kroeplex/botwatch",
        ))
    }

    #[test]
    fn judge_doubles_the_backoff_up_to_its_cap() {
        let waits = waits(&[503; 9]);

        let seconds: Vec<Option<Duration>> = [1, 2, 4, 8, 16, 32, 60, 60, 60]
            .into_iter()
            .map(|seconds| Some(Duration::from_secs(seconds)))
            .collect();
        assert_eq!(waits, seconds);
    }

    #[test]
    fn judge_settles_on_success_and_on_other_errors() {
        assert_eq!(waits(&[429, 200]), vec![Some(INITIAL_BACKOFF), None]);
        assert_eq!(waits(&[404]), vec![None]);
    }

    #[test]
    fn judge_retries_a_flaky_error_three_times_in_all() {
        let waits = waits(&[401, 503, 401, 401, 401]);

        let expected: Vec<Option<Duration>> = [Some(1), Some(2), Some(4), Some(8), None]
            .into_iter()
            .map(|seconds| seconds.map(Duration::from_secs))
            .collect();
        assert_eq!(waits, expected);
    }

    #[test]
    fn judge_waits_as_long_as_retry_after_asks() {
        let mut retries = Retries::new();

        let limited = response(429, &[("retry-after", "7")]);

        assert_eq!(
            wait(retries.judge(Ok(limited), &Rules)),
            Some(Duration::from_secs(7))
        );
    }

    #[test]
    fn judge_waits_at_least_the_backoff() {
        let mut retries = Retries::new();
        let unavailable = response(503, &[("retry-after", "0")]);

        assert_eq!(
            wait(retries.judge(Ok(unavailable), &Rules)),
            Some(INITIAL_BACKOFF)
        );
    }

    #[test]
    fn retry_after_ignores_a_date_and_junk() {
        let fractional = response(503, &[("retry-after", "1.5")]);
        let dated = response(503, &[("retry-after", "Wed, 21 Oct 2026 07:28:00 GMT")]);
        let negative = response(503, &[("retry-after", "-3")]);

        assert_eq!(retry_after(&fractional), Some(Duration::from_millis(1500)));
        assert_eq!(retry_after(&dated), None);
        assert_eq!(retry_after(&negative), None);
    }

    #[test]
    fn join_takes_a_base_url_with_or_without_its_slash() {
        assert_eq!(
            join("http://127.0.0.1:8080/api/", "rate_limit"),
            "http://127.0.0.1:8080/api/rate_limit"
        );
        assert_eq!(
            join("https://api.github.com", "rate_limit"),
            "https://api.github.com/rate_limit"
        );
    }

    #[tokio::test]
    async fn attempt_returns_the_network_failing_without_retrying() {
        let server = server(&[
            ResponseTemplate::new(200).set_delay(Duration::from_secs(5)),
            ResponseTemplate::new(200),
        ])
        .await;
        let client = client(Duration::from_secs(5), Duration::from_millis(200)).unwrap();
        let request = client.get(format!("{}/api/repos/kroeplex/botwatch", server.uri()));

        let outcome = attempt(request).await.unwrap();

        assert!(outcome.is_err_and(|error| error.is_timeout()));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn send_retries_until_the_server_answers() {
        let server = server(&[
            ResponseTemplate::new(502),
            ResponseTemplate::new(429),
            ResponseTemplate::new(200).set_body_string(r#"{"id": 1296269}"#),
        ])
        .await;

        let response = send(get(&server), &Hasty).await.unwrap();

        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(response.text(), r#"{"id": 1296269}"#);
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn send_returns_a_lasting_flaky_error() {
        let server = server(&vec![ResponseTemplate::new(401); 5]).await;

        let response = send(get(&server), &Hasty).await.unwrap();

        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn send_retries_the_network_failing() {
        let server = server(&[
            ResponseTemplate::new(200).set_delay(Duration::from_secs(5)),
            ResponseTemplate::new(200),
        ])
        .await;
        let client = client(Duration::from_secs(5), Duration::from_millis(200)).unwrap();
        let request = client.get(format!("{}/api/repos/kroeplex/botwatch", server.uri()));

        let response = send(request, &Hasty).await.unwrap();

        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn send_refuses_a_malformed_url() {
        let client = client(Duration::from_secs(5), Duration::from_secs(5)).unwrap();

        let sent = send(client.get("ftp://api.github.com/rate_limit"), &Hasty).await;

        assert!(matches!(sent, Err(HttpError::Unsendable(_))));
    }

    #[tokio::test]
    async fn send_refuses_a_redirect_loop() {
        let server = MockServer::start().await;
        let redirect =
            ResponseTemplate::new(302).insert_header("location", "/api/repos/kroeplex/botwatch");

        Mock::given(matchers::path("/api/repos/kroeplex/botwatch"))
            .respond_with(redirect)
            .mount(&server)
            .await;

        // Bounded, so a loop that's retried fails the test rather than hanging it.
        let sent = tokio::time::timeout(Duration::from_secs(5), send(get(&server), &Hasty)).await;

        assert!(matches!(sent, Ok(Err(HttpError::Unsendable(error))) if error.is_redirect()));
    }
}
