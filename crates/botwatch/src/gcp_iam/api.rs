//! Reading a Google Cloud resource's IAM policy, as a trait its client implements: a
//! project's through Resource Manager v3's `projects.getIamPolicy`, and a bucket's through
//! the Cloud Storage JSON API's `buckets.getIamPolicy`; and the requests and responses those
//! calls make.

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::Value;

use crate::http;
use crate::network::Reach;
use crate::time::Time;

/// The OAuth scope the client's credentials need. The caller's IAM permissions, not the
/// scope, limit what it reads.
pub const SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";

/// Resource Manager's base URL, unless a test setting names a fake's.
pub const DEFAULT_RESOURCE_MANAGER_URL: &str = "https://cloudresourcemanager.googleapis.com/v3/";

/// The Cloud Storage JSON API's base URL, unless a test setting names a fake's.
pub const DEFAULT_STORAGE_URL: &str = "https://storage.googleapis.com/storage/v1/";

/// The policy version asked for, the one that returns conditional bindings whole.
pub const POLICY_VERSION: u32 = 3;

/// Why a policy couldn't be read.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum IamError {
    /// The API answered with an error status, such as 403 for a permission denied, or for a
    /// project that doesn't exist.
    #[error("{message}")]
    Status { status: u16, message: String },

    /// The API, or what refreshes the credentials, kept failing until the call's retries ran
    /// out, the last having got as far as `reach`, so that it may yet work.
    #[error("{message}")]
    Unavailable { message: String, reach: Reach },

    /// Credentials couldn't be had, the third time in a row.
    #[error("{0}")]
    Credentials(String),

    /// The API answered with nonsense.
    #[error("{0}")]
    Invalid(String),

    /// The request can't be sent, as with a malformed URL.
    #[error("{0}")]
    Unsendable(String),
}

impl IamError {
    /// The HTTP status of an error response, if it was one.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Status { status, .. } => Some(*status),
            Self::Unavailable { .. }
            | Self::Credentials(_)
            | Self::Invalid(_)
            | Self::Unsendable(_) => None,
        }
    }
}

/// A binding's condition, as the API returns it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct PolicyCondition {
    #[serde(default)]
    pub title: String,

    pub expression: String,
}

/// A role, the principals that hold it, and the condition it's under, if any, as the API
/// returns it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct PolicyBinding {
    pub role: String,

    #[serde(default)]
    pub members: Vec<String>,

    #[serde(default)]
    pub condition: Option<PolicyCondition>,
}

/// A resource's IAM policy, reduced to its bindings and `etag`; audit configs are ignored.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Policy {
    /// Changes on every write to the policy.
    pub etag: String,

    pub bindings: Vec<PolicyBinding>,

    /// When the API answered, by its response's `Date`, or else by the local clock.
    pub answered_at: Time,
}

/// Reads IAM policies. A client retries transient failures itself, a few times, and an
/// authentication failure, a 401, missing credentials or a rejected refresh, until the third
/// in a row.
pub trait IamApi: Send + Sync {
    /// The IAM policy of `resource`, `projects/<project-id>` or `buckets/<bucket>`, with its
    /// conditional bindings whole.
    fn fetch_policy(&self, resource: String) -> BoxFuture<'_, Result<Policy, IamError>>;
}

/// How a getIamPolicy call is made.
#[derive(Clone, Debug, PartialEq)]
pub enum PolicyRequest {
    /// Resource Manager's: a POST, with the policy version in its body.
    Post { url: String, body: Value },

    /// Cloud Storage's: a GET, with the policy version in its query.
    Get { url: String },
}

/// The getIamPolicy call for `resource`, by its collection, or `None` for another
/// collection, which the config rules out.
pub fn policy_request(
    resource: &str,
    resource_manager_url: &str,
    storage_url: &str,
) -> Option<PolicyRequest> {
    match resource.split_once('/') {
        Some(("projects", _project)) => Some(PolicyRequest::Post {
            url: http::join(resource_manager_url, &format!("{resource}:getIamPolicy")),
            body: serde_json::json!({"options": {"requestedPolicyVersion": POLICY_VERSION}}),
        }),
        Some(("buckets", bucket)) => Some(PolicyRequest::Get {
            url: http::join(
                storage_url,
                &format!("b/{bucket}/iam?optionsRequestedPolicyVersion={POLICY_VERSION}"),
            ),
        }),
        _ => None,
    }
}

/// Whether a response's status is worth retrying: rate limiting, a timeout, or a server
/// error.
pub fn is_transient(status: u16) -> bool {
    status == 408 || status == 429 || status >= 500
}

#[derive(Deserialize)]
struct PolicyBody {
    #[serde(default)]
    etag: String,

    #[serde(default)]
    bindings: Vec<PolicyBinding>,
}

/// The policy a response's body holds, answered at its `Date`, or else now.
pub fn parse_policy(body: &[u8], date: Option<Time>) -> Result<Policy, IamError> {
    let parsed: PolicyBody =
        serde_json::from_slice(body).map_err(|error| IamError::Invalid(error.to_string()))?;

    Ok(Policy {
        etag: parsed.etag,
        bindings: parsed.bindings,
        answered_at: date.unwrap_or_else(Time::now),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_request_reads_a_project_through_resource_manager() {
        let request = policy_request(
            "projects/my-project",
            "http://127.0.0.1:8080/v3",
            DEFAULT_STORAGE_URL,
        );

        let expected = PolicyRequest::Post {
            url: "http://127.0.0.1:8080/v3/projects/my-project:getIamPolicy".to_owned(),
            body: serde_json::json!({"options": {"requestedPolicyVersion": 3}}),
        };
        assert_eq!(request, Some(expected));
    }

    #[test]
    fn policy_request_reads_a_bucket_through_cloud_storage() {
        let request = policy_request(
            "buckets/my-bucket",
            DEFAULT_RESOURCE_MANAGER_URL,
            DEFAULT_STORAGE_URL,
        );

        let expected = PolicyRequest::Get {
            url: "https://storage.googleapis.com/storage/v1/b/my-bucket/iam?optionsRequestedPolicyVersion=3"
                .to_owned(),
        };
        assert_eq!(request, Some(expected));
        assert_eq!(
            policy_request(
                "folders/1234",
                DEFAULT_RESOURCE_MANAGER_URL,
                DEFAULT_STORAGE_URL
            ),
            None
        );
    }

    #[test]
    fn parse_policy_reads_bindings_and_conditions() {
        let body = br#"{
            "version": 3,
            "etag": "BwYUo2lXcBc=",
            "bindings": [
                {"role": "roles/viewer", "members": ["user:alice@example.com", "group:ops@example.com"]},
                {
                    "role": "roles/storage.admin",
                    "members": ["user:alice@example.com"],
                    "condition": {"expression": "request.time < timestamp('2027-06-01T00:00:00Z')"}
                }
            ],
            "auditConfigs": [{"service": "allServices"}]
        }"#;
        let date = Time::parse("2026-08-01T16:00:00Z").ok();

        let policy = parse_policy(body, date).unwrap();

        assert_eq!(policy.etag, "BwYUo2lXcBc=");
        assert_eq!(policy.bindings.len(), 2);
        assert_eq!(policy.bindings[1].condition.as_ref().unwrap().title, "");
        assert_eq!(Some(policy.answered_at), date);
        assert!(parse_policy(b"<html>", None).is_err());
    }

    #[test]
    fn is_transient_takes_rate_limits_timeouts_and_server_errors() {
        let transient: Vec<u16> = [400, 401, 403, 404, 408, 429, 500, 503]
            .into_iter()
            .filter(|status| is_transient(*status))
            .collect();

        assert_eq!(transient, [408, 429, 500, 503]);
    }
}
