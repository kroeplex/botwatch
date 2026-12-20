//! Rules for the events a GitHub source skips, such as the caller's own. A skipped event still
//! advances its source.

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;

use crate::github::events::Detail;
use crate::github::events::EventType;
use crate::github::events::GitHubEvent;
use crate::pattern::Pattern;
use crate::settings::InvalidSetting;
use crate::source;

/// The types of event with no login for a rule's `user` to match.
const WITHOUT_USER: [EventType; 1] = [EventType::ChecksConcluded];

/// The types of event with no text for a rule's `text` to match.
const WITHOUT_TEXT: [EventType; 2] = [EventType::StateChanged, EventType::ChecksConcluded];

/// A regular expression searched for anywhere in a text, written as its pattern.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(transparent)]
pub struct Search(Pattern);

impl<'de> Deserialize<'de> for Search {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;

        Pattern::search(&text)
            .map(Self)
            .map_err(|error| serde::de::Error::custom(source::chain(&error)))
    }
}

/// An exclude rule as written, not yet checked.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    #[serde(rename = "type", default)]
    kind: Option<EventType>,

    #[serde(default)]
    user: Option<String>,

    #[serde(default)]
    text: Option<Search>,
}

/// Matches an event when every field set here matches it, such as the caller's own,
/// recognised by its type and login, or a text prefix. A rule that can't match anything,
/// with no field set or one its type lacks, doesn't parse.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(try_from = "Written")]
pub struct ExcludeRule {
    /// The event's type, such as `github.head_changed` for a push.
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<EventType>,

    /// The login of whoever posted the comment or review, committed the new head, or changed
    /// the state, in any case. A checks conclusion has no login, so it never matches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,

    /// Searched for anywhere in a comment's or review's Markdown body, or a new head commit's
    /// message. A review with comments but no body, such as a lone reply on the diff, matches
    /// when every one of its comments does. A state change or checks conclusion has no text,
    /// so it never matches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<Search>,
}

impl TryFrom<Written> for ExcludeRule {
    type Error = InvalidSetting;

    fn try_from(written: Written) -> Result<Self, InvalidSetting> {
        let is_set = |text: Option<&str>| text.is_some_and(|text| !text.is_empty());

        let pattern = written.text.as_ref().map(|search| search.0.as_str());
        let lacks = |types: &[EventType]| written.kind.is_some_and(|kind| types.contains(&kind));
        let kind = written.kind.map_or("", EventType::as_str);

        if written.kind.is_none() && !is_set(written.user.as_deref()) && !is_set(pattern) {
            Err(InvalidSetting(
                "an exclude rule needs at least one field".to_owned(),
            ))
        } else if written.user.is_some() && lacks(&WITHOUT_USER) {
            Err(InvalidSetting(format!(
                "a {kind} event has no user to match"
            )))
        } else if written.text.is_some() && lacks(&WITHOUT_TEXT) {
            Err(InvalidSetting(format!(
                "a {kind} event has no text to match"
            )))
        } else {
            Ok(Self {
                kind: written.kind,
                user: written.user,
                text: written.text,
            })
        }
    }
}

/// The texts of `event` that a rule's `text` is searched for in, every one of which must
/// match.
fn texts(event: &GitHubEvent) -> Vec<&str> {
    match &event.detail {
        Detail::ReviewSubmitted { body, comments, .. }
            if body.is_empty() && !comments.is_empty() =>
        {
            comments
                .iter()
                .map(|comment| comment.body.as_str())
                .collect()
        }
        Detail::CommentPosted { body, .. } | Detail::ReviewSubmitted { body, .. } => {
            vec![body.as_str()]
        }
        Detail::HeadChanged { message, .. } => vec![message.as_str()],
        Detail::StateChanged { .. } | Detail::ChecksConcluded { .. } => Vec::new(),
    }
}

impl ExcludeRule {
    fn matches_text(&self, event: &GitHubEvent) -> bool {
        self.text.as_ref().is_none_or(|search| {
            let texts = texts(event);

            !texts.is_empty() && texts.iter().all(|text| search.0.is_match(text))
        })
    }

    fn matches_user(&self, event: &GitHubEvent) -> bool {
        self.user.as_ref().is_none_or(|user| {
            event
                .user()
                .is_some_and(|login| login.to_lowercase() == user.to_lowercase())
        })
    }

    /// Whether the rule matches `event`.
    pub fn matches(&self, event: &GitHubEvent) -> bool {
        self.kind.is_none_or(|kind| event.kind() == kind)
            && self.matches_user(event)
            && self.matches_text(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::github::events::Conclusion;
    use crate::github::events::ReviewComment;
    use crate::time::Time;

    fn rule(yaml: &str) -> ExcludeRule {
        crate::yaml::from_str(yaml).unwrap()
    }

    fn event(detail: Detail) -> GitHubEvent {
        GitHubEvent {
            id: "comment-1001".to_owned(),
            time: Time::parse("2026-08-01T16:00:03Z").unwrap(),
            repo: "octo-org/octo-repo".to_owned(),
            pull: 26,
            detail,
        }
    }

    fn comment(user: &str, body: &str) -> GitHubEvent {
        event(Detail::CommentPosted {
            user: Some(user.to_owned()),
            body: body.to_owned(),
            url: "https://github.com/octo-org/octo-repo/pull/26#issuecomment-1001".to_owned(),
        })
    }

    fn reply(body: &str) -> ReviewComment {
        ReviewComment {
            id: 2002,
            path: "README.md".to_owned(),
            line: Some(1),
            in_reply_to: Some(2001),
            body: body.to_owned(),
            url: "https://github.com/octo-org/octo-repo/pull/26#discussion_r2002".to_owned(),
        }
    }

    fn review(body: &str, comments: Vec<ReviewComment>) -> GitHubEvent {
        event(Detail::ReviewSubmitted {
            user: Some("kroebot".to_owned()),
            state: "COMMENTED".to_owned(),
            body: body.to_owned(),
            url: "https://github.com/octo-org/octo-repo/pull/26#pullrequestreview-3003".to_owned(),
            comments,
        })
    }

    fn concluded() -> GitHubEvent {
        event(Detail::ChecksConcluded {
            head: "a".repeat(40),
            conclusion: Conclusion::Failure,
            failed: vec!["test".to_owned()],
            pending: Vec::new(),
            url: "https://github.com/octo-org/octo-repo/pull/26/checks".to_owned(),
        })
    }

    #[test]
    fn matches_needs_every_field_set_to_match() {
        let mine = rule("{type: github.comment_posted, user: KroeBot, text: '^🤖'}");

        assert!(mine.matches(&comment("kroebot", "🤖 **Claude:** done")));
        assert!(!mine.matches(&comment("octocat", "🤖 **Claude:** done")));
        assert!(!mine.matches(&comment("kroebot", "done")));
        assert!(!mine.matches(&review("🤖 **Claude:** done", Vec::new())));
    }

    #[test]
    fn matches_by_a_lookahead() {
        let not_tagged = rule(r"{text: '^(?!\[_Operator_ )'}");

        assert!(not_tagged.matches(&comment("kroebot", "Deploying 2.225.0 to stage")));
        assert!(!not_tagged.matches(&comment("kroebot", "[_Operator_ o5xzj_] Deploying")));
    }

    #[test]
    fn matches_a_bodiless_review_by_every_comment() {
        let mine = rule("{text: '^🤖'}");

        let all_mine = review("", vec![reply("🤖 fixed"), reply("🤖 also fixed")]);
        let one_not = review("", vec![reply("🤖 fixed"), reply("why?")]);

        assert!(mine.matches(&all_mine));
        assert!(!mine.matches(&one_not));
    }

    #[test]
    fn matches_a_checks_conclusion_by_type_alone() {
        assert!(rule("{type: github.checks_concluded}").matches(&concluded()));
        assert!(!rule("{text: fail}").matches(&concluded()));
        assert!(!rule("{user: kroebot}").matches(&concluded()));
    }

    #[test]
    fn deserialize_refuses_a_rule_that_cannot_match() {
        let errors: Vec<String> = [
            "{}",
            "{user: ''}",
            "{type: github.checks_concluded, user: kroebot}",
            "{type: github.state_changed, text: merged}",
        ]
        .into_iter()
        .map(|yaml| serde_json::from_value::<ExcludeRule>(crate::yaml::parse(yaml).unwrap()))
        .map(|parsed| parsed.unwrap_err().to_string())
        .collect();

        assert_eq!(
            errors,
            vec![
                "an exclude rule needs at least one field",
                "an exclude rule needs at least one field",
                "a github.checks_concluded event has no user to match",
                "a github.state_changed event has no text to match",
            ]
        );
    }

    #[test]
    fn serialize_writes_the_rule_as_given() {
        let written = serde_json::json!({"type": "github.comment_posted", "text": "^🤖"});

        let rule: ExcludeRule = serde_json::from_value(written.clone()).unwrap();

        assert_eq!(serde_json::to_value(&rule).unwrap(), written);
    }

    #[test]
    fn deserialize_refuses_a_bad_pattern_and_an_unknown_type() {
        let bad_pattern: Result<ExcludeRule, _> = crate::yaml::from_str("{text: '('}");
        let unknown: Result<ExcludeRule, _> = crate::yaml::from_str("{type: slack.posted}");

        assert!(bad_pattern.is_err());
        assert!(unknown.is_err());
    }
}
