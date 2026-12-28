//! What the Google Cloud API clients share: the authorization their calls carry, the errors
//! getting it fails with, and reading Google's responses.

use std::fmt;

use chrono::DateTime;
use chrono::Utc;
use futures::future::BoxFuture;
use reqwest::RequestBuilder;
use serde::Deserialize;

use crate::http::Response;
use crate::network::Reach;
use crate::time::Time;

/// The header naming the project billed for a call.
const QUOTA_PROJECT: &str = "x-goog-user-project";

/// How many authentication failures in a row fail a source or the doorbell: 401s, each
/// refreshing the credentials, missing credentials, and for a `gcp_iam` source, rejected
/// refreshes.
pub const MAX_AUTH_FAILURES: u32 = 3;

/// Why credentials couldn't be had.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CredentialsError {
    /// None were found, and the next call looks for them again.
    #[error("credentials: {0}")]
    Missing(String),

    /// They couldn't be refreshed for a network failure, such as an unreachable token
    /// endpoint, having got as far as `reach`.
    #[error("credentials: {reason}")]
    Unreachable { reason: String, reach: Reach },

    /// They couldn't be refreshed otherwise, such as when the token endpoint rejected them.
    #[error("credentials: {0}")]
    Rejected(String),
}

/// What authorizes a call to a Google Cloud API: its bearer token, and the quota project
/// the credentials name, if any.
#[derive(Clone, Eq, PartialEq)]
pub struct Authorization {
    /// The access token, sent as `Authorization: Bearer <token>`.
    pub token: String,

    /// The project billed for the call, sent as `x-goog-user-project`.
    pub quota_project: Option<String>,
}

impl fmt::Debug for Authorization {
    /// Its quota project, and never its token.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Authorization")
            .field("token", &"<redacted>")
            .field("quota_project", &self.quota_project)
            .finish()
    }
}

/// Where a client gets its calls' authorization, refreshing it as needed, and at once when
/// asked to `refresh`, such as after the API has rejected it.
pub trait Authorizer: Send + Sync {
    /// The authorization for the next call.
    fn authorize(&self, refresh: bool) -> BoxFuture<'_, Result<Authorization, CredentialsError>>;
}

#[derive(Default, Deserialize)]
struct ErrorMessage {
    #[serde(default)]
    message: String,
}

#[derive(Default, Deserialize)]
struct ErrorBody {
    #[serde(default)]
    error: ErrorMessage,
}

/// An error response as text: `HTTP <status>: <message>`, the message from Google's JSON
/// body, or `reason`, the status line's, when the body isn't Google's JSON, as for an HTML
/// page from a front end.
pub fn describe_error(status: u16, reason: &str, body: &[u8]) -> String {
    let body = if body.is_empty() {
        b"{}".as_slice()
    } else {
        body
    };

    let message = serde_json::from_slice::<ErrorBody>(body)
        .map_or_else(|_| reason.to_owned(), |parsed| parsed.error.message);

    format!("HTTP {status}: {message}")
}

/// An error response as text, as [`describe_error`] has it, from its status and body.
pub fn describe(response: &Response) -> String {
    let status = response.status;

    describe_error(
        status.as_u16(),
        status.canonical_reason().unwrap_or_default(),
        &response.body,
    )
}

/// `request`, carrying `authorization`: its bearer token, and its quota project, if any.
pub fn authorized(request: RequestBuilder, authorization: &Authorization) -> RequestBuilder {
    let request = request.bearer_auth(&authorization.token);

    match &authorization.quota_project {
        Some(project) => request.header(QUOTA_PROJECT, project),
        None => request,
    }
}

/// A response's `Date` header as a time, if it has one that parses.
pub fn read_date(header: Option<&str>) -> Option<Time> {
    let parsed = DateTime::parse_from_rfc2822(header?.trim()).ok()?;

    Some(Time::of(parsed.with_timezone(&Utc)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_error_reads_googles_message() {
        let body = br#"{"error": {"code": 403, "message": "permission denied", "status": "PERMISSION_DENIED"}}"#;

        assert_eq!(
            describe_error(403, "Forbidden", body),
            "HTTP 403: permission denied"
        );
    }

    #[test]
    fn describe_error_falls_back_to_the_status_line() {
        let page = b"<html><body>Bad Gateway</body></html>";

        assert_eq!(
            describe_error(502, "Bad Gateway", page),
            "HTTP 502: Bad Gateway"
        );
        assert_eq!(
            describe_error(500, "Internal Server Error", b""),
            "HTTP 500: "
        );
    }

    #[test]
    fn read_date_parses_an_http_date() {
        let date = read_date(Some("Sat, 01 Aug 2026 16:00:00 GMT"));

        assert_eq!(date, Some(Time::parse("2026-08-01T16:00:00Z").unwrap()));
        assert_eq!(read_date(Some("yesterday")), None);
        assert_eq!(read_date(None), None);
    }

    #[test]
    fn debug_redacts_the_token() {
        let authorization = Authorization {
            token: "ya29.a0AfB_byC3".to_owned(),
            quota_project: Some("my-project".to_owned()),
        };

        let shown = format!("{authorization:?}");

        assert!(!shown.contains("ya29"));
        assert!(shown.contains("my-project"));
    }
}
