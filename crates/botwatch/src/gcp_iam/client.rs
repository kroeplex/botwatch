//! The IAM policy client, on the shared HTTP client: transient failures are retried without
//! limit, and an authentication failure, a 401, missing credentials or a rejected refresh,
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
use crate::http::HttpError;
use crate::http::Response;
use crate::http::Retry;
use crate::source;

/// How long a call may take to connect, and to answer.
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// The header naming the project billed for a call.
const QUOTA_PROJECT: &str = "x-goog-user-project";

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

/// An error response as text, such as `HTTP 403: permission denied`.
fn describe(response: &Response) -> String {
    let status = response.status;

    gcp::describe_error(
        status.as_u16(),
        status.canonical_reason().unwrap_or_default(),
        &response.body,
    )
}

/// What one authorized call came to: its response, settled by its retries, or why it
/// couldn't be authorized.
type Authorized = Result<Response, CredentialsError>;

/// An authentication failure, if `authorized` is one: why, the status if the API answered,
/// and whether it counts towards the third in a row, as all but an unreachable refresh do.
fn auth_failure(authorized: &Authorized) -> Option<(String, Option<u16>, bool)> {
    match authorized {
        Ok(response) if response.status == StatusCode::UNAUTHORIZED => {
            Some((describe(response), Some(response.status.as_u16()), true))
        }
        Ok(_response) => None,
        Err(error) => Some((
            error.to_string(),
            None,
            !matches!(error, CredentialsError::Unreachable(_)),
        )),
    }
}

/// An async client for reading IAM policies.
pub struct IamClient {
    http: reqwest::Client,
    resource_manager_url: String,
    storage_url: String,
    authorizer: Arc<dyn Authorizer>,

    /// The wait before trying an authentication failure again, doubling each time.
    first_backoff: Duration,
}

impl IamClient {
    /// A client authorized by `authorizer`, reading projects through Resource Manager at
    /// `resource_manager_url` and buckets through Cloud Storage at `storage_url`.
    pub fn new(
        authorizer: Arc<dyn Authorizer>,
        resource_manager_url: &str,
        storage_url: &str,
    ) -> Result<Self, HttpError> {
        Ok(Self {
            http: http::client(TIMEOUT, TIMEOUT)?,
            resource_manager_url: resource_manager_url.to_owned(),
            storage_url: storage_url.to_owned(),
            authorizer,
            first_backoff: http::INITIAL_BACKOFF,
        })
    }

    /// The call for `resource`'s policy, authorized by `authorization`, retried until it
    /// doesn't fail transiently.
    async fn send(
        &self,
        resource: &str,
        authorization: &Authorization,
    ) -> Result<Response, IamError> {
        let built = api::policy_request(resource, &self.resource_manager_url, &self.storage_url)
            .ok_or_else(|| {
                IamError::Unsendable(format!("not a project or a bucket: {resource}"))
            })?;

        let mut request = match built {
            PolicyRequest::Post { url, body } => self
                .http
                .post(url)
                .header(CONTENT_TYPE, "application/json")
                .body(body.to_string()),
            PolicyRequest::Get { url } => self.http.get(url),
        };

        request = request.bearer_auth(&authorization.token);

        if let Some(project) = &authorization.quota_project {
            request = request.header(QUOTA_PROJECT, project);
        }

        http::send(request, &IamRetry)
            .await
            .map_err(|error| IamError::Unsendable(format!("{resource}: {}", source::chain(&error))))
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
        let mut failures = 0;
        let mut backoff = self.first_backoff;
        let mut authorized = self.try_authorized(&resource, false).await?;

        while let Some((reason, status, is_counted)) = auth_failure(&authorized) {
            failures += u32::from(is_counted);

            if failures == MAX_AUTH_FAILURES {
                let message = format!("{resource}: {reason}");

                return Err(match status {
                    Some(status) => IamError::Status { status, message },
                    None => IamError::Credentials(message),
                });
            }

            tracing::warn!(
                "{resource}: {reason}; retrying in {:.1}s",
                backoff.as_secs_f64()
            );

            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(http::MAX_BACKOFF);

            authorized = self.try_authorized(&resource, status.is_some()).await?;
        }

        let response = authorized.map_err(|error| IamError::Credentials(error.to_string()))?;

        if response.status.is_client_error() || response.status.is_server_error() {
            return Err(IamError::Status {
                status: response.status.as_u16(),
                message: format!("{resource}: {}", describe(&response)),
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

        IamClient {
            first_backoff: Duration::from_millis(1),
            ..IamClient::new(
                credentials,
                &base_url,
                &format!("{}/storage/v1", server.uri()),
            )
            .unwrap()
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
        let unreachable = CredentialsError::Unreachable("connection refused".to_owned());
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
