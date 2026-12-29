//! HTTP calls for the API clients, over reqwest on rustls: each response is read whole, rate
//! limiting is waited out, the API failing is retried within a budget, and flaky errors a few
//! times, by rules each service sets. A caller that counts its own failures makes single
//! attempts instead.

use std::borrow::Cow;
use std::time::Duration;

use bytes::Bytes;
use reqwest::Request;
use reqwest::RequestBuilder;
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use reqwest::header::RETRY_AFTER;

use crate::network::Reach;
use crate::source;

/// The wait before a call's first retry, doubling per retry up to [`MAX_BACKOFF`].
pub const INITIAL_BACKOFF: Duration = Duration::from_secs(1);

pub const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// How many times one call retries flaky failures, in all.
pub const MAX_FLAKY_RETRIES: u32 = 3;

/// How many times a call within a [`Budget`] retries the API failing: after 1s, 2s, 4s, 8s
/// and 16s, with the default budget.
pub const MAX_RETRIES: u32 = 5;

/// How long a call waits to connect. It's less than any client waits for a response, since that
/// wait starts with the call too, and if it ended first, a network that drops every packet would
/// look like a service that never answers.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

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
    /// Whether `response` is rate limiting, which a call waits out however long it takes,
    /// spending none of its budget: by default, a 429.
    fn is_rate_limited(&self, response: &Response) -> bool {
        response.status == StatusCode::TOO_MANY_REQUESTS
    }

    /// Whether `response` failed in a way worth retrying: by default, rate limiting or a
    /// server error. Anything but rate limiting is the API failing, which spends a retry of a
    /// call's budget, if it has one.
    fn is_transient(&self, response: &Response) -> bool {
        self.is_rate_limited(response) || response.status.is_server_error()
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

    /// What `response` failed with, as a retry is logged and a call that gives up says: by
    /// default, its status.
    fn describe(&self, response: &Response) -> String {
        format!("HTTP {}", response.status.as_u16())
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

    /// The API kept failing until the call's budget ran out, the last time for `reason`.
    #[error("{reason}, after {MAX_RETRIES} retries")]
    OutOfRetries { reason: String, reach: Reach },
}

impl HttpError {
    /// How far the call got on the network, at its last attempt.
    pub fn reach(&self) -> Reach {
        match self {
            Self::OutOfRetries { reach, .. } => *reach,
            Self::Client(_) | Self::Unsendable(_) | Self::Unrepeatable => Reach::Unknown,
        }
    }
}

/// An HTTP client on rustls that gives up on connecting after [`CONNECT_TIMEOUT`], and on a
/// response after `read_timeout` without a byte of it.
pub fn client(read_timeout: Duration) -> Result<reqwest::Client, HttpError> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(read_timeout)
        .build()
        .map_err(HttpError::Client)
}

/// What one attempt at a call produced: a response, or the network failing.
pub type Outcome = Result<Response, reqwest::Error>;

/// How far an attempt that failed with `error` got on the network. Looking up the host's name,
/// and TLS, are part of connecting.
pub fn reach_of(error: &reqwest::Error) -> Reach {
    if error.is_connect() {
        Reach::Unconnected
    } else {
        Reach::Reached
    }
}

/// What a call does after an attempt.
#[derive(Debug)]
enum Verdict {
    Settle(Response),
    Retry {
        wait: Duration,
        reason: String,
    },

    /// The API failing has spent the call's budget, the last time for `reason`.
    GiveUp {
        reason: String,
        reach: Reach,
    },
}

/// What a call may spend on retrying the API failing, with server errors, network errors
/// and timeouts: [`MAX_RETRIES`] retries, the first after `backoff` and each later one after
/// twice the wait before it. Rate limiting, which a call waits out, spends none of it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Budget {
    /// The wait before the first retry.
    pub backoff: Duration,
}

impl Default for Budget {
    /// Retries after 1s, 2s, 4s, 8s and 16s.
    fn default() -> Self {
        Self {
            backoff: INITIAL_BACKOFF,
        }
    }
}

/// How far a call's retries have got.
#[derive(Debug)]
struct Retries {
    /// The wait before the next retry of rate limiting or a flaky error, doubling with each
    /// retry up to [`MAX_BACKOFF`].
    backoff: Duration,

    flaky: u32,
    budget: Budget,

    /// How many retries of the API failing it has made.
    failing: u32,
}

impl Retries {
    /// Retries within `budget`.
    fn within(budget: Budget) -> Self {
        Self {
            backoff: budget.backoff,
            flaky: 0,
            budget,
            failing: 0,
        }
    }

    /// The wait before the next retry of the API failing: the budget's first wait, doubled for
    /// each retry it has made, so that rate limiting can't stretch it.
    fn failing_backoff(&self) -> Duration {
        self.budget.backoff * 2u32.pow(self.failing)
    }

    /// A retry of the API failing, as `reason` says, after `wait`, or giving up once the
    /// budget's retries are spent, this attempt having got as far as `reach`.
    fn spend(&mut self, wait: Duration, reason: String, reach: Reach) -> Verdict {
        if self.failing >= MAX_RETRIES {
            Verdict::GiveUp { reason, reach }
        } else {
            self.failing += 1;

            Verdict::Retry { wait, reason }
        }
    }

    /// Whether to settle on `outcome`, retry it, and after how long, or give up, by `retry`'s
    /// rules.
    fn judge(&mut self, outcome: Outcome, retry: &impl Retry) -> Verdict {
        let verdict = match outcome {
            Err(error) => self.spend(
                self.failing_backoff(),
                source::chain(&error),
                reach_of(&error),
            ),
            Ok(response) if retry.is_rate_limited(&response) => Verdict::Retry {
                wait: retry.delay(&response, self.backoff),
                reason: retry.describe(&response),
            },
            Ok(response) if retry.is_transient(&response) => {
                let wait = retry.delay(&response, self.failing_backoff());

                self.spend(wait, retry.describe(&response), Reach::Reached)
            }
            Ok(response) if retry.is_flaky(&response) && self.flaky < MAX_FLAKY_RETRIES => {
                self.flaky += 1;

                Verdict::Retry {
                    wait: retry.delay(&response, self.backoff),
                    reason: retry.describe(&response),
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

/// Sends `request` until `retries` settle on a response, by `retry`'s rules, and returns it,
/// which may be an error response. Each retry is logged as a warning.
async fn send_with(
    request: RequestBuilder,
    retry: &impl Retry,
    mut retries: Retries,
) -> Result<Response, HttpError> {
    let (client, request) = request.build_split();
    let request = request.map_err(HttpError::Unsendable)?;
    let url = request.url().clone();

    loop {
        let copy = request.try_clone().ok_or(HttpError::Unrepeatable)?;
        let outcome = execute(&client, copy).await?;

        match retries.judge(outcome, retry) {
            Verdict::Settle(response) => break Ok(response),
            Verdict::GiveUp { reason, reach } => {
                break Err(HttpError::OutOfRetries { reason, reach });
            }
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

/// Sends `request` until it doesn't fail transiently, by `retry`'s rules, and returns the
/// response, which may be an error response. The API failing is retried only within `budget`,
/// and then fails, so that a caller can tell an outage, while rate limiting is waited out.
/// Each retry is logged as a warning.
pub async fn send_within(
    request: RequestBuilder,
    retry: &impl Retry,
    budget: Budget,
) -> Result<Response, HttpError> {
    send_with(request, retry, Retries::within(budget)).await
}

/// Sends `request` as [`send_within`] does, but returns a flaky error at once, for a caller
/// with something better to try first than the same request again.
pub async fn send_without_flaky_retries(
    request: RequestBuilder,
    retry: &impl Retry,
    budget: Budget,
) -> Result<Response, HttpError> {
    let retries = Retries {
        flaky: MAX_FLAKY_RETRIES,
        ..Retries::within(budget)
    };

    send_with(request, retry, retries).await
}

#[cfg(test)]
pub(crate) mod testing {
    use tokio::net::TcpListener;

    /// A server that never says a word, as if the network dropped every packet, for as long as
    /// the listener lives, and its URL. Connecting to it never ends, since TLS never starts.
    pub(crate) async fn silent_server() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}/", listener.local_addr().unwrap());

        (listener, url)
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

    /// The wait before the retry `verdict` makes, or `None` if it makes none.
    fn wait(verdict: Verdict) -> Option<Duration> {
        match verdict {
            Verdict::Retry { wait, .. } => Some(wait),
            Verdict::Settle(_) | Verdict::GiveUp { .. } => None,
        }
    }

    /// A budget whose first retry waits `millis` milliseconds.
    fn budget(millis: u64) -> Budget {
        Budget {
            backoff: Duration::from_millis(millis),
        }
    }

    /// The waits before each retry of `statuses`, answered in turn, up to the first settled.
    fn waits(statuses: &[u16]) -> Vec<Option<Duration>> {
        let mut retries = Retries::within(Budget::default());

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
        let client = client(Duration::from_secs(5)).unwrap();

        client.get(join(
            &format!("{}/api/", server.uri()),
            "repos/kroeplex/botwatch",
        ))
    }

    #[test]
    fn judge_doubles_the_backoff_up_to_its_cap() {
        let waits = waits(&[429; 9]);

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
        let waits = waits(&[401, 429, 401, 401, 401]);

        let expected: Vec<Option<Duration>> = [Some(1), Some(2), Some(4), Some(8), None]
            .into_iter()
            .map(|seconds| seconds.map(Duration::from_secs))
            .collect();
        assert_eq!(waits, expected);
    }

    #[test]
    fn judge_gives_up_on_the_api_failing_once_its_budget_is_spent() {
        let mut retries = Retries::within(Budget::default());
        let mut judge = |status: u16| retries.judge(Ok(response(status, &[])), &Rules);

        let waits: Vec<Option<Duration>> = [503, 502, 500, 503, 504]
            .into_iter()
            .map(|status| wait(judge(status)))
            .collect();
        let last = judge(503);

        let expected: Vec<Option<Duration>> = [1, 2, 4, 8, 16]
            .into_iter()
            .map(|seconds| Some(Duration::from_secs(seconds)))
            .collect();
        assert_eq!(waits, expected);
        assert!(matches!(last, Verdict::GiveUp { reason, .. } if reason == "HTTP 503"));
    }

    #[test]
    fn judge_waits_out_rate_limiting_without_spending_its_budget() {
        let mut retries = Retries::within(budget(10));
        let limited = response(429, &[("retry-after", "2")]);

        let limits: Vec<Option<Duration>> = (0..=MAX_RETRIES)
            .map(|_| wait(retries.judge(Ok(limited.clone()), &Rules)))
            .collect();
        let failures: Vec<Option<Duration>> = (0..=MAX_RETRIES)
            .map(|_| wait(retries.judge(Ok(response(503, &[])), &Rules)))
            .collect();

        let expected: Vec<Option<Duration>> = [10, 20, 40, 80, 160]
            .into_iter()
            .map(|millis| Some(Duration::from_millis(millis)))
            .chain([None])
            .collect();
        assert_eq!(limits, vec![Some(Duration::from_secs(2)); 6]);
        assert_eq!(failures, expected);
    }

    #[test]
    fn judge_waits_as_long_as_retry_after_asks() {
        let mut retries = Retries::within(Budget::default());

        let limited = response(429, &[("retry-after", "7")]);

        assert_eq!(
            wait(retries.judge(Ok(limited), &Rules)),
            Some(Duration::from_secs(7))
        );
    }

    #[test]
    fn judge_waits_at_least_the_backoff() {
        let mut retries = Retries::within(Budget::default());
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
        let client = client(Duration::from_millis(200)).unwrap();
        let request = client.get(format!("{}/api/repos/kroeplex/botwatch", server.uri()));

        let outcome = attempt(request).await.unwrap();

        assert!(outcome.is_err_and(|error| error.is_timeout()));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn send_within_retries_until_the_server_answers() {
        let server = server(&[
            ResponseTemplate::new(502),
            ResponseTemplate::new(429),
            ResponseTemplate::new(200).set_body_string(r#"{"id": 1296269}"#),
        ])
        .await;

        let response = send_within(get(&server), &Hasty, budget(1)).await.unwrap();

        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(response.text(), r#"{"id": 1296269}"#);
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn send_within_returns_a_lasting_flaky_error() {
        let server = server(&vec![ResponseTemplate::new(401); 5]).await;

        let response = send_within(get(&server), &Hasty, budget(1)).await.unwrap();

        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn send_within_retries_the_network_failing() {
        let server = server(&[
            ResponseTemplate::new(200).set_delay(Duration::from_secs(5)),
            ResponseTemplate::new(200),
        ])
        .await;
        let client = client(Duration::from_millis(200)).unwrap();
        let request = client.get(format!("{}/api/repos/kroeplex/botwatch", server.uri()));

        let response = send_within(request, &Hasty, budget(1)).await.unwrap();

        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn send_within_gives_up_once_the_api_has_failed_through_its_budget() {
        let server = server(&vec![ResponseTemplate::new(503); 7]).await;

        let sent = send_within(get(&server), &Rules, budget(1)).await;

        let Err(HttpError::OutOfRetries { reason, reach }) = sent else {
            panic!("answered, or failed otherwise");
        };
        assert_eq!(reason, "HTTP 503");
        assert_eq!(reach, Reach::Reached);
        assert_eq!(server.received_requests().await.unwrap().len(), 6);
    }

    #[tokio::test]
    async fn send_within_returns_once_the_api_recovers() {
        let mut answers = vec![ResponseTemplate::new(503); 5];
        answers.push(ResponseTemplate::new(200).set_body_string(r#"{"id": 1296269}"#));
        let server = server(&answers).await;

        let response = send_within(get(&server), &Rules, budget(1)).await.unwrap();

        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(server.received_requests().await.unwrap().len(), 6);
    }

    #[tokio::test]
    async fn send_within_gives_up_on_the_network_failing_through_its_budget() {
        let slow = ResponseTemplate::new(200).set_delay(Duration::from_secs(5));
        let server = server(&vec![slow; 6]).await;
        let client = client(Duration::from_millis(100)).unwrap();
        let request = client.get(format!("{}/api/repos/kroeplex/botwatch", server.uri()));

        let sent = send_within(request, &Rules, budget(1)).await;

        assert_eq!(
            sent.map_err(|error| error.reach()).unwrap_err(),
            Reach::Reached
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 6);
    }

    /// Neither a host that refuses connections nor one whose name isn't found is reached.
    #[tokio::test]
    async fn send_within_tells_a_service_it_never_reached() {
        let client = client(Duration::from_secs(5)).unwrap();

        for url in [
            "http://127.0.0.1:9/rate_limit",
            "http://api.github.invalid/rate_limit",
        ] {
            let sent = send_within(client.get(url), &Rules, budget(1)).await;

            assert_eq!(
                sent.map_err(|error| error.reach()).unwrap_err(),
                Reach::Unconnected
            );
        }
    }

    #[test]
    fn out_of_retries_says_how_the_api_last_failed() {
        let error = HttpError::OutOfRetries {
            reason: "HTTP 503".to_owned(),
            reach: Reach::Reached,
        };

        assert_eq!(error.to_string(), "HTTP 503, after 5 retries");
    }

    #[tokio::test]
    async fn send_within_refuses_a_malformed_url() {
        let client = client(Duration::from_secs(5)).unwrap();

        let sent = send_within(
            client.get("ftp://api.github.com/rate_limit"),
            &Hasty,
            budget(1),
        )
        .await;

        assert!(matches!(sent, Err(HttpError::Unsendable(_))));
    }

    #[tokio::test]
    async fn send_within_refuses_a_redirect_loop() {
        let server = MockServer::start().await;
        let redirect =
            ResponseTemplate::new(302).insert_header("location", "/api/repos/kroeplex/botwatch");

        Mock::given(matchers::path("/api/repos/kroeplex/botwatch"))
            .respond_with(redirect)
            .mount(&server)
            .await;

        // Bounded, so a loop that's retried fails the test rather than hanging it.
        let sent = tokio::time::timeout(
            Duration::from_secs(5),
            send_within(get(&server), &Hasty, budget(1)),
        )
        .await;

        assert!(matches!(sent, Ok(Err(HttpError::Unsendable(error))) if error.is_redirect()));
    }
}
