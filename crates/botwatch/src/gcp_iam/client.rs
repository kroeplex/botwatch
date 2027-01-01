//! The IAM policy client, on the shared HTTP client: transient failures are retried within a
//! budget, and an authentication failure, a 401, missing credentials or a rejected refresh,
//! is tried again, refreshing after a 401, until the third in a row.

use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use reqwest::StatusCode;
use reqwest::header::CONTENT_TYPE;
use reqwest::header::DATE;

use crate::gcp;
use crate::gcp::Authorization;
use crate::gcp::Authorizer;
use crate::gcp::CredentialsError;
use crate::gcp::MAX_AUTH_FAILURES;
use crate::gcp_iam::api;
use crate::gcp_iam::api::IamApi;
use crate::gcp_iam::api::IamError;
use crate::gcp_iam::api::Policy;
use crate::gcp_iam::api::PolicyRequest;
use crate::http;
use crate::http::Budget;
use crate::http::HttpError;
use crate::http::Response;
use crate::http::Retry;
use crate::network::Reach;
use crate::source;

/// How long a call waits for each part of its response.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Retries rate limiting, a timeout and server errors, as well as the network failing, each
/// after the call's backoff.
struct IamRetry;

impl Retry for IamRetry {
    fn is_transient(&self, response: &Response) -> bool {
        api::is_transient(response.status.as_u16())
    }

    fn delay(&self, _response: &Response, backoff: Duration) -> Duration {
        backoff
    }
}

/// What one authorized call came to: its response, settled by its retries, or why it
/// couldn't be authorized.
type Authorized = Result<Response, CredentialsError>;

/// Why a call wasn't authorized.
enum AuthFailure {
    /// The API rejected the credentials, with a 401.
    Rejected,

    /// There were none, or their refresh was rejected.
    Missing,

    /// They couldn't be refreshed, having got as far as this on the network.
    Unreachable(Reach),
}

/// An authentication failure, if `authorized` is one, and what it says.
fn auth_failure(authorized: &Authorized) -> Option<(AuthFailure, String)> {
    match authorized {
        Ok(response) if response.status == StatusCode::UNAUTHORIZED => {
            Some((AuthFailure::Rejected, gcp::describe(response)))
        }
        Ok(_response) => None,
        Err(error @ CredentialsError::Unreachable { reach, .. }) => {
            Some((AuthFailure::Unreachable(*reach), error.to_string()))
        }
        Err(error) => Some((AuthFailure::Missing, error.to_string())),
    }
}

/// How often a call has failed to be authorized: in a row, and for a refresh that couldn't be
/// reached, in all, which the call's budget limits.
#[derive(Default)]
struct AuthFailures {
    count: u32,
    unreachable: u32,
}

impl AuthFailures {
    /// Counts `failure`, which `message` describes, failing once there have been too many.
    fn count(&mut self, failure: &AuthFailure, message: &str) -> Result<(), IamError> {
        match failure {
            AuthFailure::Unreachable(_) => self.unreachable += 1,
            AuthFailure::Rejected | AuthFailure::Missing => self.count += 1,
        }

        match failure {
            AuthFailure::Unreachable(reach) if self.unreachable > http::MAX_RETRIES => {
                Err(IamError::Unavailable {
                    message: format!("{message}, after {} retries", http::MAX_RETRIES),
                    reach: *reach,
                })
            }
            AuthFailure::Rejected if self.count == MAX_AUTH_FAILURES => Err(IamError::Status {
                status: StatusCode::UNAUTHORIZED.as_u16(),
                message: message.to_owned(),
            }),
            AuthFailure::Missing if self.count == MAX_AUTH_FAILURES => {
                Err(IamError::Credentials(message.to_owned()))
            }
            _ => Ok(()),
        }
    }
}

/// An async client for reading IAM policies.
pub struct IamClient {
    http: reqwest::Client,
    resource_manager_url: String,
    storage_url: String,
    authorizer: Arc<dyn Authorizer>,

    /// What a call may spend on retrying the API failing. An authentication failure is tried
    /// again after the same waits.
    budget: Budget,
}

impl IamClient {
    /// A client authorized by `authorizer`, reading projects through Resource Manager at
    /// `resource_manager_url` and buckets through Cloud Storage at `storage_url`, each call
    /// retrying the API failing within `budget`.
    pub fn new(
        authorizer: Arc<dyn Authorizer>,
        resource_manager_url: &str,
        storage_url: &str,
        budget: Budget,
    ) -> Result<Self, HttpError> {
        Ok(Self {
            http: http::client(READ_TIMEOUT)?,
            resource_manager_url: resource_manager_url.to_owned(),
            storage_url: storage_url.to_owned(),
            authorizer,
            budget,
        })
    }

    /// The call for `resource`'s policy, authorized by `authorization`, retried until it
    /// doesn't fail transiently, or has through the budget.
    async fn send(
        &self,
        resource: &str,
        authorization: &Authorization,
    ) -> Result<Response, IamError> {
        let built = api::policy_request(resource, &self.resource_manager_url, &self.storage_url)
            .ok_or_else(|| {
                IamError::Unsendable(format!("not a project or a bucket: {resource}"))
            })?;

        let request = match built {
            PolicyRequest::Post { url, body } => self
                .http
                .post(url)
                .header(CONTENT_TYPE, "application/json")
                .body(body.to_string()),
            PolicyRequest::Get { url } => self.http.get(url),
        };

        let request = gcp::authorized(request, authorization);

        http::send_within(request, &IamRetry, self.budget)
            .await
            .map_err(|error| {
                let message = format!("{resource}: {}", source::chain(&error));

                match error {
                    HttpError::OutOfRetries { reach, .. } => {
                        IamError::Unavailable { message, reach }
                    }
                    _ => IamError::Unsendable(message),
                }
            })
    }

    /// One authorized call for `resource`'s policy, or why it couldn't be authorized.
    async fn try_authorized(&self, resource: &str, refresh: bool) -> Result<Authorized, IamError> {
        let authorized = match self.authorizer.authorize(refresh).await {
            Ok(authorization) => Ok(self.send(resource, &authorization).await?),
            Err(error) => Err(error),
        };

        Ok(authorized)
    }

    /// The policy of `resource`, trying an authentication failure again until the third in a
    /// row.
    async fn fetch_now(&self, resource: String) -> Result<Policy, IamError> {
        let mut failures = AuthFailures::default();
        let mut backoff = self.budget.backoff;
        let mut authorized = self.try_authorized(&resource, false).await?;

        while let Some((failure, reason)) = auth_failure(&authorized) {
            let message = format!("{resource}: {reason}");

            failures.count(&failure, &message)?;

            tracing::warn!("{message}; retrying in {:.1}s", backoff.as_secs_f64());

            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(http::MAX_BACKOFF);

            let refresh = matches!(failure, AuthFailure::Rejected);

            authorized = self.try_authorized(&resource, refresh).await?;
        }

        let response = authorized.map_err(|error| IamError::Credentials(error.to_string()))?;

        if response.status.is_client_error() || response.status.is_server_error() {
            return Err(IamError::Status {
                status: response.status.as_u16(),
                message: format!("{resource}: {}", gcp::describe(&response)),
            });
        }

        let date = gcp::read_date(response.header(DATE.as_str()));

        api::parse_policy(&response.body, date)
            .map_err(|error| IamError::Invalid(format!("{resource}: {error}")))
    }
}

impl IamApi for IamClient {
    fn fetch_policy(&self, resource: String) -> BoxFuture<'_, Result<Policy, IamError>> {
        Box::pin(self.fetch_now(resource))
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

    use crate::time::Time;

    const POLICY: &str = r#"{"etag": "BwYUo2lXcBc=", "bindings": [{"role": "roles/viewer", "members": ["user:alice@example.com"]}]}"#;

    /// Credentials that fail as scripted, and then give a test token, counting the refreshes
    /// asked for.
    #[derive(Default)]
    struct Credentials {
        failures: Mutex<Vec<CredentialsError>>,
        refreshes: Mutex<u32>,
    }

    impl Authorizer for Credentials {
        fn authorize(
            &self,
            refresh: bool,
        ) -> BoxFuture<'_, Result<Authorization, CredentialsError>> {
            Box::pin(async move {
                *self.refreshes.lock().unwrap() += u32::from(refresh);

                match self.failures.lock().unwrap().pop() {
                    Some(failure) => Err(failure),
                    None => Ok(Authorization {
                        token: "ya29.test".to_owned(),
                        quota_project: None,
                    }),
                }
            })
        }
    }

    fn client(server: &MockServer, credentials: Arc<Credentials>) -> IamClient {
        let base_url = format!("{}/v3/", server.uri());

        IamClient::new(
            credentials,
            &base_url,
            &format!("{}/storage/v1", server.uri()),
            Budget {
                backoff: Duration::from_millis(1),
            },
        )
        .unwrap()
    }

    /// A refresh that couldn't connect.
    fn unreachable() -> CredentialsError {
        CredentialsError::Unreachable {
            reason: "connection refused".to_owned(),
            reach: Reach::Unconnected,
        }
    }

    fn response(status: u16) -> Response {
        Response {
            status: StatusCode::from_u16(status).unwrap(),
            headers: reqwest::header::HeaderMap::new(),
            body: bytes::Bytes::new(),
        }
    }

    #[tokio::test]
    async fn fetch_policy_reads_a_project_through_resource_manager() {
        let server = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/v3/projects/my-project:getIamPolicy"))
            .and(matchers::header("authorization", "Bearer ya29.test"))
            .and(matchers::body_json(
                serde_json::json!({"options": {"requestedPolicyVersion": 3}}),
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("date", "Sat, 01 Aug 2026 16:00:00 GMT")
                    .set_body_string(POLICY),
            )
            .mount(&server)
            .await;

        let policy = client(&server, Arc::default())
            .fetch_policy("projects/my-project".to_owned())
            .await
            .unwrap();

        assert_eq!(policy.etag, "BwYUo2lXcBc=");
        assert_eq!(policy.bindings[0].members, ["user:alice@example.com"]);
        assert_eq!(
            Some(policy.answered_at),
            Time::parse("2026-08-01T16:00:00Z").ok()
        );
    }

    #[tokio::test]
    async fn fetch_policy_reads_a_bucket_through_cloud_storage() {
        let server = MockServer::start().await;
        Mock::given(matchers::method("GET"))
            .and(matchers::path("/storage/v1/b/my-bucket/iam"))
            .and(matchers::query_param("optionsRequestedPolicyVersion", "3"))
            .respond_with(ResponseTemplate::new(200).set_body_string(POLICY))
            .mount(&server)
            .await;

        let policy = client(&server, Arc::default())
            .fetch_policy("buckets/my-bucket".to_owned())
            .await;

        assert!(policy.is_ok());
    }

    #[tokio::test]
    async fn fetch_policy_refreshes_after_a_401_and_fails_on_the_third() {
        let server = MockServer::start().await;
        Mock::given(matchers::path("/v3/projects/my-project:getIamPolicy"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_string(r#"{"error": {"message": "unauthenticated"}}"#),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(matchers::path("/v3/projects/my-project:getIamPolicy"))
            .respond_with(ResponseTemplate::new(200).set_body_string(POLICY))
            .up_to_n_times(1)
            .with_priority(2)
            .mount(&server)
            .await;
        Mock::given(matchers::path("/v3/projects/other-project:getIamPolicy"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_string(r#"{"error": {"message": "unauthenticated"}}"#),
            )
            .mount(&server)
            .await;
        let credentials = Arc::new(Credentials::default());
        let client = client(&server, credentials.clone());

        let recovered = client.fetch_policy("projects/my-project".to_owned()).await;
        let refreshes = *credentials.refreshes.lock().unwrap();
        let failed = client
            .fetch_policy("projects/other-project".to_owned())
            .await;

        let expected = IamError::Status {
            status: 401,
            message: "projects/other-project: HTTP 401: unauthenticated".to_owned(),
        };
        assert!(recovered.is_ok());
        assert_eq!(refreshes, 1);
        assert_eq!(failed, Err(expected));
    }

    #[tokio::test]
    async fn fetch_policy_counts_missing_credentials_but_not_an_unreachable_refresh() {
        let server = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(POLICY))
            .mount(&server)
            .await;
        let unreachable = unreachable();
        let missing = CredentialsError::Missing("none found".to_owned());
        let retried = Arc::new(Credentials {
            failures: Mutex::new(vec![
                unreachable.clone(),
                unreachable,
                missing.clone(),
                missing.clone(),
            ]),
            ..Credentials::default()
        });
        let failing = Arc::new(Credentials {
            failures: Mutex::new(vec![missing.clone(), missing.clone(), missing]),
            ..Credentials::default()
        });

        let recovered = client(&server, retried)
            .fetch_policy("projects/my-project".to_owned())
            .await;
        let failed = client(&server, failing)
            .fetch_policy("projects/my-project".to_owned())
            .await;

        assert!(recovered.is_ok());
        assert!(matches!(failed, Err(IamError::Credentials(_))));
    }

    #[tokio::test]
    async fn fetch_policy_fails_as_unavailable_once_its_retries_run_out() {
        let server = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let unrefreshed = Arc::new(Credentials {
            failures: Mutex::new(vec![unreachable(); 6]),
            ..Credentials::default()
        });

        let answered = client(&server, Arc::default())
            .fetch_policy("projects/my-project".to_owned())
            .await;
        let unanswered = client(&server, unrefreshed)
            .fetch_policy("projects/my-project".to_owned())
            .await;

        assert_eq!(
            answered,
            Err(IamError::Unavailable {
                message: "projects/my-project: HTTP 503, after 5 retries".to_owned(),
                reach: Reach::Reached,
            })
        );
        assert_eq!(
            unanswered,
            Err(IamError::Unavailable {
                message: "projects/my-project: credentials: connection refused, after 5 retries"
                    .to_owned(),
                reach: Reach::Unconnected,
            })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_policy_tells_a_network_that_drops_every_packet_from_a_slow_answer() {
        let (_server, url) = http::testing::silent_server().await;
        let credentials: Arc<Credentials> = Arc::default();
        let client = IamClient::new(credentials, &url, &url, Budget::default()).unwrap();

        let failed = client.fetch_policy("projects/my-project".to_owned()).await;

        assert!(matches!(
            failed,
            Err(IamError::Unavailable {
                reach: Reach::Unconnected,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn fetch_policy_fails_at_once_for_a_denial() {
        let server = MockServer::start().await;
        Mock::given(matchers::method("GET"))
            .respond_with(ResponseTemplate::new(404).set_body_string(
                r#"{"error": {"message": "The specified bucket does not exist."}}"#,
            ))
            .expect(1)
            .mount(&server)
            .await;

        let failed = client(&server, Arc::default())
            .fetch_policy("buckets/my-bucket".to_owned())
            .await;

        assert_eq!(failed.unwrap_err().status(), Some(404));
    }

    #[test]
    fn retry_takes_timeouts_rate_limits_and_server_errors_after_the_backoff() {
        let transient: Vec<u16> = [401, 403, 404, 408, 429, 500, 503]
            .into_iter()
            .filter(|status| IamRetry.is_transient(&response(*status)))
            .collect();

        assert_eq!(transient, [408, 429, 500, 503]);
        assert_eq!(
            IamRetry.delay(&response(429), Duration::from_secs(4)),
            Duration::from_secs(4)
        );
    }
}
