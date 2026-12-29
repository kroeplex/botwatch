//! The Pub/Sub REST client, on the shared HTTP client. Each call is one attempt, since the
//! engine counts its failures itself, to tell a blip from a subscription that's down.

use std::error::Error;
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::future::BoxFuture;
use reqwest::Method;
use reqwest::StatusCode;
use reqwest::header::CONTENT_TYPE;
use reqwest::header::DATE;
use serde_json::Value;

use crate::gcp;
use crate::gcp::Authorizer;
use crate::gcp::CredentialsError;
use crate::http;
use crate::http::HttpError;
use crate::http::Response;
use crate::network::Reach;
use crate::pubsub::api;
use crate::pubsub::api::NewSubscription;
use crate::pubsub::api::PubSubApi;
use crate::pubsub::api::PubSubError;
use crate::pubsub::api::ReceivedMessage;
use crate::pubsub::api::Subscription;
use crate::source;

/// How long a call may wait for a byte of its response: long enough to outlast a pull that
/// Pub/Sub holds open until a message arrives, for which it documents no bound, so a hung one
/// shows here.
pub const READ_TIMEOUT: Duration = Duration::from_secs(120);

/// A credentials failure as the engine counts it: missing credentials towards the lasting
/// failure of a third in a row, and any other as transient.
fn credentials_error(error: CredentialsError) -> PubSubError {
    match error {
        CredentialsError::Missing(_) => PubSubError::MissingCredentials(error.to_string()),
        CredentialsError::Unreachable {
            reach: Reach::Unconnected,
            ..
        } => PubSubError::Unconnected(error.to_string()),
        CredentialsError::Unreachable { .. } | CredentialsError::Rejected(_) => {
            PubSubError::Failed(error.to_string())
        }
    }
}

/// Whether the OS failed `error`'s connection, as when TCP gives up on a peer it can no
/// longer reach, rather than the client's own timeout ending the call.
fn is_os_failure(error: &(dyn Error + 'static)) -> bool {
    std::iter::successors(Some(error), |&cause| cause.source()).any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|io_error| io_error.raw_os_error().is_some())
    })
}

/// The network failing on `call`: no connection made, the client's own timeout, such as a pull
/// that hung, or else a failure that may pass. reqwest counts the OS timing a connection out
/// as a timeout too, but that says nothing of how long the call had been failing, so it's one
/// that may pass.
fn network_error(call: &str, error: &reqwest::Error) -> PubSubError {
    let message = format!("{call}: {}", source::chain(error));

    if http::reach_of(error) == Reach::Unconnected {
        PubSubError::Unconnected(message)
    } else if error.is_timeout() && !is_os_failure(error) {
        PubSubError::Timeout(message)
    } else {
        PubSubError::Failed(message)
    }
}

/// An async client for the Pub/Sub REST API. After Pub/Sub rejects the credentials, with a
/// 401, its next call refreshes them first.
pub struct PubSubClient {
    http: reqwest::Client,
    base_url: String,
    authorizer: Arc<dyn Authorizer>,

    /// Whether Pub/Sub last rejected the credentials.
    is_rejected: AtomicBool,
}

impl PubSubClient {
    /// A client authorized by `authorizer`, calling the API at `base_url`.
    pub fn new(authorizer: Arc<dyn Authorizer>, base_url: &str) -> Result<Self, HttpError> {
        Ok(Self {
            http: http::client(READ_TIMEOUT)?,
            base_url: base_url.to_owned(),
            authorizer,
            is_rejected: AtomicBool::new(false),
        })
    }

    /// Sends one call, returning its response, or `None` for a 404 when `allow_not_found`.
    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        allow_not_found: bool,
    ) -> Result<Option<Response>, PubSubError> {
        let call = format!("{method} {path}");
        let refresh = self.is_rejected.swap(false, Ordering::SeqCst);

        let authorization = self
            .authorizer
            .authorize(refresh)
            .await
            .map_err(credentials_error)?;

        let mut request = gcp::authorized(
            self.http.request(method, http::join(&self.base_url, path)),
            &authorization,
        );

        if let Some(body) = body {
            request = request
                .header(CONTENT_TYPE, "application/json")
                .body(body.to_string());
        }

        let outcome = http::attempt(request).await.map_err(|error| {
            PubSubError::Unsendable(format!("{call}: {}", source::chain(&error)))
        })?;

        let response = outcome.map_err(|error| network_error(&call, &error))?;

        if response.status == StatusCode::UNAUTHORIZED {
            self.is_rejected.store(true, Ordering::SeqCst);
        }

        let is_error = response.status.is_client_error() || response.status.is_server_error();

        match response.status {
            StatusCode::NOT_FOUND if allow_not_found => Ok(None),
            status if is_error => Err(PubSubError::Status {
                status: status.as_u16(),
                message: format!("{call}: {}", gcp::describe(&response)),
            }),
            _ => Ok(Some(response)),
        }
    }

    /// Sends a call that a 404 fails, returning its response.
    async fn send_found(
        &self,
        method: Method,
        path: &str,
        body: Value,
    ) -> Result<Response, PubSubError> {
        let response = self.send(method, path, Some(body), false).await?;

        response.ok_or_else(|| PubSubError::Failed(format!("{path}: no response")))
    }

    async fn subscription_now(&self, name: String) -> Result<Option<Subscription>, PubSubError> {
        let response = self.send(Method::GET, &name, None, true).await?;

        response
            .map(|response| {
                let date = gcp::read_date(response.header(DATE.as_str()));

                api::parse_subscription(&format!("GET {name}"), &response.body, date)
            })
            .transpose()
    }

    async fn create_subscription_now(
        &self,
        name: String,
        settings: NewSubscription,
    ) -> Result<Subscription, PubSubError> {
        let response = self
            .send_found(Method::PUT, &name, api::create_body(&settings))
            .await?;

        let date = gcp::read_date(response.header(DATE.as_str()));

        api::parse_subscription(&format!("PUT {name}"), &response.body, date)
    }

    async fn pull_now(
        &self,
        name: String,
        max_messages: usize,
        return_immediately: bool,
    ) -> Result<Vec<ReceivedMessage>, PubSubError> {
        let path = format!("{name}:pull");

        let response = self
            .send_found(
                Method::POST,
                &path,
                api::pull_body(max_messages, return_immediately),
            )
            .await?;

        api::parse_pull(&format!("POST {path}"), &response.body)
    }

    async fn post_ack_ids(
        &self,
        path: String,
        ack_ids: Vec<String>,
        body: Value,
    ) -> Result<(), PubSubError> {
        if !ack_ids.is_empty() {
            self.send_found(Method::POST, &path, body).await?;
        }

        Ok(())
    }
}

impl PubSubApi for PubSubClient {
    fn subscription(
        &self,
        name: String,
    ) -> BoxFuture<'_, Result<Option<Subscription>, PubSubError>> {
        Box::pin(self.subscription_now(name))
    }

    fn create_subscription(
        &self,
        name: String,
        settings: NewSubscription,
    ) -> BoxFuture<'_, Result<Subscription, PubSubError>> {
        Box::pin(self.create_subscription_now(name, settings))
    }

    fn pull(
        &self,
        name: String,
        max_messages: usize,
        return_immediately: bool,
    ) -> BoxFuture<'_, Result<Vec<ReceivedMessage>, PubSubError>> {
        Box::pin(self.pull_now(name, max_messages, return_immediately))
    }

    fn acknowledge(
        &self,
        name: String,
        ack_ids: Vec<String>,
    ) -> BoxFuture<'_, Result<(), PubSubError>> {
        let body = api::acknowledge_body(&ack_ids);

        Box::pin(self.post_ack_ids(format!("{name}:acknowledge"), ack_ids, body))
    }

    fn modify_ack_deadline(
        &self,
        name: String,
        ack_ids: Vec<String>,
        deadline: Duration,
    ) -> BoxFuture<'_, Result<(), PubSubError>> {
        let body = api::modify_body(&ack_ids, deadline);

        Box::pin(self.post_ack_ids(format!("{name}:modifyAckDeadline"), ack_ids, body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Mutex;

    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers;

    use crate::gcp::Authorization;
    use crate::time::Time;

    const SUBSCRIPTION: &str = "projects/my-project/subscriptions/alerts";

    /// Credentials that are missing while it says so, and otherwise a test token, counting
    /// the refreshes asked for.
    #[derive(Default)]
    struct Credentials {
        missing: Mutex<u32>,
        refreshes: Mutex<u32>,
        failure: Option<CredentialsError>,
    }

    impl Authorizer for Credentials {
        fn authorize(
            &self,
            refresh: bool,
        ) -> BoxFuture<'_, Result<Authorization, CredentialsError>> {
            Box::pin(async move {
                *self.refreshes.lock().unwrap() += u32::from(refresh);

                let mut missing = self.missing.lock().unwrap();

                match (&self.failure, *missing) {
                    (Some(failure), _) => Err(failure.clone()),
                    (None, 0) => Ok(Authorization {
                        token: "ya29.test".to_owned(),
                        quota_project: Some("my-project".to_owned()),
                    }),
                    (None, _) => {
                        *missing -= 1;

                        Err(CredentialsError::Missing("none found".to_owned()))
                    }
                }
            })
        }
    }

    fn client(server: &MockServer, credentials: Arc<Credentials>) -> PubSubClient {
        PubSubClient::new(credentials, &format!("{}/v1/", server.uri())).unwrap()
    }

    #[tokio::test]
    async fn subscription_reads_pubsubs_clock_and_a_missing_one() {
        let server = MockServer::start().await;
        Mock::given(matchers::method("GET"))
            .and(matchers::path(format!("/v1/{SUBSCRIPTION}")))
            .and(matchers::header("authorization", "Bearer ya29.test"))
            .and(matchers::header("x-goog-user-project", "my-project"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("date", "Sat, 01 Aug 2026 16:00:00 GMT")
                    .set_body_string(format!(
                        r#"{{"name": "{SUBSCRIPTION}", "topic": "projects/app-project/topics/alerts"}}"#
                    )),
            )
            .mount(&server)
            .await;
        let client = client(&server, Arc::default());

        let found = client
            .subscription(SUBSCRIPTION.to_owned())
            .await
            .unwrap()
            .unwrap();
        let missing = client
            .subscription("projects/my-project/subscriptions/gone".to_owned())
            .await
            .unwrap();

        assert_eq!(found.topic, "projects/app-project/topics/alerts");
        assert_eq!(found.date, Time::parse("2026-08-01T16:00:00Z").ok());
        assert_eq!(missing, None);
    }

    #[tokio::test]
    async fn pull_and_acknowledge_send_their_bodies() {
        let server = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path(format!("/v1/{SUBSCRIPTION}:pull")))
            .and(matchers::body_json(serde_json::json!({"maxMessages": 100, "returnImmediately": true})))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"receivedMessages": [{"ackId": "RkhRSU5PSzgw", "message": {"data": "e30=", "messageId": "17284711290031", "publishTime": "2026-08-01T16:00:00Z"}}]}"#,
            ))
            .mount(&server)
            .await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path(format!("/v1/{SUBSCRIPTION}:acknowledge")))
            .and(matchers::body_json(
                serde_json::json!({"ackIds": ["RkhRSU5PSzgw"]}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path(format!(
                "/v1/{SUBSCRIPTION}:modifyAckDeadline"
            )))
            .and(matchers::body_json(
                serde_json::json!({"ackIds": ["RkhRSU5PSzgw"], "ackDeadlineSeconds": 0}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server, Arc::default());

        let pulled = client
            .pull(SUBSCRIPTION.to_owned(), 100, true)
            .await
            .unwrap();
        let ack_ids = vec![pulled[0].ack_id.clone()];
        client
            .acknowledge(SUBSCRIPTION.to_owned(), ack_ids.clone())
            .await
            .unwrap();
        client
            .modify_ack_deadline(SUBSCRIPTION.to_owned(), ack_ids, Duration::ZERO)
            .await
            .unwrap();
        client
            .acknowledge(SUBSCRIPTION.to_owned(), Vec::new())
            .await
            .unwrap();

        assert_eq!(pulled[0].data, b"{}");
    }

    #[tokio::test]
    async fn send_refreshes_rejected_credentials_and_reads_errors() {
        let server = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .respond_with(
                ResponseTemplate::new(401).set_body_string(r#"{"error": {"code": 401, "message": "Request had invalid authentication credentials."}}"#),
            )
            .mount(&server)
            .await;
        Mock::given(matchers::method("GET"))
            .respond_with(ResponseTemplate::new(502).set_body_string("<html>Bad Gateway</html>"))
            .mount(&server)
            .await;
        let credentials = Arc::new(Credentials::default());
        let client = client(&server, credentials.clone());

        let rejected = client.pull(SUBSCRIPTION.to_owned(), 1, false).await;
        let page = client.subscription(SUBSCRIPTION.to_owned()).await;

        let expected = PubSubError::Status {
            status: 401,
            message: format!(
                "POST {SUBSCRIPTION}:pull: HTTP 401: Request had invalid authentication credentials."
            ),
        };
        assert_eq!(rejected, Err(expected));
        assert_eq!(
            page.unwrap_err().to_string(),
            format!("GET {SUBSCRIPTION}: HTTP 502: Bad Gateway")
        );
        assert_eq!(*credentials.refreshes.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn send_tells_missing_credentials_from_a_failed_refresh() {
        let server = MockServer::start().await;
        let missing = Arc::new(Credentials {
            missing: Mutex::new(1),
            ..Credentials::default()
        });
        let unreachable = Arc::new(Credentials {
            failure: Some(CredentialsError::Unreachable {
                reason: "connection refused".to_owned(),
                reach: Reach::Unconnected,
            }),
            ..Credentials::default()
        });

        let looked = client(&server, missing)
            .pull(SUBSCRIPTION.to_owned(), 1, false)
            .await;
        let refreshed = client(&server, unreachable)
            .pull(SUBSCRIPTION.to_owned(), 1, false)
            .await;

        assert!(matches!(looked, Err(PubSubError::MissingCredentials(_))));
        assert!(matches!(refreshed, Err(PubSubError::Unconnected(_))));
    }

    #[tokio::test]
    async fn send_tells_a_service_it_never_reached() {
        let credentials: Arc<Credentials> = Arc::default();
        let client = PubSubClient::new(credentials, "http://127.0.0.1:9/v1/").unwrap();

        let pulled = client.pull(SUBSCRIPTION.to_owned(), 1, false).await;

        assert!(
            matches!(pulled, Err(PubSubError::Unconnected(message)) if message.starts_with("POST "))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn send_tells_a_network_that_drops_every_packet_from_a_slow_answer() {
        let (_server, url) = http::testing::silent_server().await;
        let client = PubSubClient::new(Arc::<Credentials>::default(), &url).unwrap();

        let pulled = client.pull(SUBSCRIPTION.to_owned(), 1, false).await;

        assert!(matches!(pulled, Err(PubSubError::Unconnected(_))));
    }

    /// A connection's failure as hyper reports one, caused by the OS's error.
    #[derive(Debug)]
    struct Connection(io::Error);

    impl std::fmt::Display for Connection {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("connection error")
        }
    }

    impl Error for Connection {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&self.0)
        }
    }

    #[tokio::test]
    async fn network_error_counts_only_the_clients_own_timeout_as_a_hang() {
        let server = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .mount(&server)
            .await;
        let http_client = http::client(Duration::from_millis(200)).unwrap();
        let path = format!("{SUBSCRIPTION}:pull");
        let request = http_client.post(format!("{}/v1/{path}", server.uri()));
        let call = format!("POST {path}");

        let hung = http::attempt(request).await.unwrap().unwrap_err();
        let refused = http::attempt(http_client.post("http://127.0.0.1:9/v1/"))
            .await
            .unwrap()
            .unwrap_err();
        let timed_out = Connection(io::Error::from_raw_os_error(libc::ETIMEDOUT));

        assert!(matches!(
            network_error(&call, &hung),
            PubSubError::Timeout(_)
        ));
        assert!(matches!(
            network_error(&call, &refused),
            PubSubError::Unconnected(_)
        ));
        assert!(!is_os_failure(&hung));
        assert!(is_os_failure(&refused));
        assert!(is_os_failure(&timed_out));
    }
}
