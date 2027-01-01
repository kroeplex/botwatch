//! A GitHub source's events: what happened to its pull request, each with an `id` unique
//! within the source and stable across polls, and a `time` by GitHub's clock.

use serde::Deserialize;
use serde::Serialize;

use crate::time::Time;

/// A conclusion the head commit's checks reach.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Conclusion {
    Success,
    Failure,
    Cancelled,
}

impl Conclusion {
    /// The conclusion as an event's ID names it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Cancelled => "cancelled",
        }
    }
}

/// What a pull request's state changed to.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StateName {
    Merged,
    Closed,
    Reopened,
    ReadyForReview,
    ConvertedToDraft,
}

impl StateName {
    /// The state an issue event changes a pull request to, if it changes it.
    pub fn of(event: &str) -> Option<Self> {
        match event {
            "merged" => Some(Self::Merged),
            "closed" => Some(Self::Closed),
            "reopened" => Some(Self::Reopened),
            "ready_for_review" => Some(Self::ReadyForReview),
            "convert_to_draft" => Some(Self::ConvertedToDraft),
            _ => None,
        }
    }
}

/// One comment on the diff, in a review.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ReviewComment {
    pub id: u64,

    /// The file it's on.
    pub path: String,

    /// The line it's on, or `None` when the diff has moved on.
    pub line: Option<u64>,

    /// The comment it replies to, in the same thread.
    pub in_reply_to: Option<u64>,

    pub body: String,
    pub url: String,
}

/// The `type` of each GitHub event.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum EventType {
    #[serde(rename = "github.comment_posted")]
    CommentPosted,

    #[serde(rename = "github.review_submitted")]
    ReviewSubmitted,

    #[serde(rename = "github.head_changed")]
    HeadChanged,

    #[serde(rename = "github.state_changed")]
    StateChanged,

    #[serde(rename = "github.checks_concluded")]
    ChecksConcluded,
}

impl EventType {
    /// The type as an event's `type` names it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CommentPosted => "github.comment_posted",
            Self::ReviewSubmitted => "github.review_submitted",
            Self::HeadChanged => "github.head_changed",
            Self::StateChanged => "github.state_changed",
            Self::ChecksConcluded => "github.checks_concluded",
        }
    }
}

/// What happened, by the event's type.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum Detail {
    /// A comment was posted to the pull request's conversation.
    #[serde(rename = "github.comment_posted")]
    CommentPosted {
        /// The author's login; `None` for a deleted account.
        user: Option<String>,

        body: String,

        /// The comment on github.com.
        url: String,
    },

    /// A review was submitted. A lone reply on the diff is a review too, with one comment and
    /// no body.
    #[serde(rename = "github.review_submitted")]
    ReviewSubmitted {
        /// The reviewer's login; `None` for a deleted account.
        user: Option<String>,

        /// `APPROVED`, `CHANGES_REQUESTED`, `COMMENTED`, or `DISMISSED` for one dismissed
        /// before it was reported.
        state: String,

        body: String,
        url: String,

        /// Its comments on the diff, oldest first.
        comments: Vec<ReviewComment>,
    },

    /// The head moved to another commit: commits were pushed, or force-pushed.
    #[serde(rename = "github.head_changed")]
    HeadChanged {
        /// The login of the new head commit's committer: whoever made it, or rebased or
        /// amended it, and usually whoever pushed it. `web-flow` for a commit GitHub made;
        /// `None` when GitHub can't match the commit to an account.
        user: Option<String>,

        /// The head commit's SHA before.
        before: String,

        /// The head commit's SHA now.
        after: String,

        /// The new head commit's message.
        message: String,

        /// The changes between the two on github.com.
        url: String,
    },

    /// The pull request was merged, closed, reopened, marked ready for review, or converted to
    /// a draft. A merge also closes it, and that `closed` is left out.
    #[serde(rename = "github.state_changed")]
    StateChanged {
        /// Who did it; `None` for a deleted account.
        user: Option<String>,

        state: StateName,

        /// The pull request on github.com.
        url: String,
    },

    /// The head's checks reached a conclusion other than the last one reported or recorded
    /// for that head: one failed, or all finished. A re-run that turns a failure into a
    /// success is reported too.
    #[serde(rename = "github.checks_concluded")]
    ChecksConcluded {
        /// The SHA of the head commit the checks ran on.
        head: String,

        /// `failure` as soon as one check fails; otherwise, once all have finished,
        /// `cancelled` if one was cancelled, else `success`.
        conclusion: Conclusion,

        /// The names of the checks and statuses that failed or were cancelled.
        failed: Vec<String>,

        /// The names of the checks and statuses still running, when a failure is reported
        /// before they finish.
        pending: Vec<String>,

        /// The pull request's checks on github.com.
        url: String,
    },
}

/// Something that happened to a pull request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct GitHubEvent {
    pub id: String,
    pub time: Time,

    /// The repository's full name, such as `octo-org/octo-repo`.
    pub repo: String,

    /// The pull request's number.
    pub pull: u64,

    #[serde(flatten)]
    pub detail: Detail,
}

impl GitHubEvent {
    /// Its `type`.
    pub fn kind(&self) -> EventType {
        match self.detail {
            Detail::CommentPosted { .. } => EventType::CommentPosted,
            Detail::ReviewSubmitted { .. } => EventType::ReviewSubmitted,
            Detail::HeadChanged { .. } => EventType::HeadChanged,
            Detail::StateChanged { .. } => EventType::StateChanged,
            Detail::ChecksConcluded { .. } => EventType::ChecksConcluded,
        }
    }

    /// The login of whoever it's by, if it has one: a checks conclusion has none.
    pub fn user(&self) -> Option<&str> {
        match &self.detail {
            Detail::CommentPosted { user, .. }
            | Detail::ReviewSubmitted { user, .. }
            | Detail::HeadChanged { user, .. }
            | Detail::StateChanged { user, .. } => user.as_deref(),
            Detail::ChecksConcluded { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialize_writes_the_type_and_each_field() {
        let event = GitHubEvent {
            id: "event-1001".to_owned(),
            time: Time::parse("2026-08-01T16:00:04Z").unwrap(),
            repo: "octo-org/octo-repo".to_owned(),
            pull: 26,
            detail: Detail::StateChanged {
                user: None,
                state: StateName::ConvertedToDraft,
                url: "https://github.com/octo-org/octo-repo/pull/26".to_owned(),
            },
        };

        let expected = serde_json::json!({
            "type": "github.state_changed",
            "id": "event-1001",
            "time": "2026-08-01T16:00:04.000Z",
            "repo": "octo-org/octo-repo",
            "pull": 26,
            "user": null,
            "state": "converted_to_draft",
            "url": "https://github.com/octo-org/octo-repo/pull/26",
        });
        assert_eq!(serde_json::to_value(&event).unwrap(), expected);
    }

    #[test]
    fn event_type_names_each_type_as_serde_does() {
        let types = [
            EventType::CommentPosted,
            EventType::ReviewSubmitted,
            EventType::HeadChanged,
            EventType::StateChanged,
            EventType::ChecksConcluded,
        ];

        for kind in types {
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.as_str());
        }
    }
}
