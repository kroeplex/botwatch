//! Rules for the events a GitHub source skips, such as the caller's own. A skipped event still
//! advances its source.

use serde::Deserialize;
use serde::Serialize;

use crate::github::events::Detail;
use crate::github::events::EventType;
use crate::github::events::GitHubEvent;
use crate::pattern::Search;
use crate::rule::Rule;
use crate::rule::RuleFields;
use crate::settings::InvalidSetting;

/// The fields besides `type` that an event of the type `kind` has for a rule to match.
const fn fields_of(kind: EventType) -> &'static [&'static str] {
    match kind {
        EventType::CommentPosted | EventType::ReviewSubmitted | EventType::HeadChanged => {
            &["user", "text"]
        }
        EventType::StateChanged => &["user"],
        EventType::ChecksConcluded => &[],
    }
}

/// Whether `event` is a review with neither a body nor a comment, as a bare approval is.
fn is_wordless(event: &GitHubEvent) -> bool {
    matches!(
        &event.detail,
        Detail::ReviewSubmitted { body, comments, .. } if body.is_empty() && comments.is_empty()
    )
}

/// What a rule, or an exception to one, says of an event, such as the caller's own,
/// recognised by its type and login, or a text prefix.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExcludeFields {
    /// The event's type, such as `github.head_changed` for a push.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<EventType>,

    /// The login of whoever posted the comment or review, committed the new head, or changed
    /// the state, in any case. A checks conclusion has no login.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,

    /// Searched for anywhere in a comment's or review's Markdown body, or a new head commit's
    /// message. A rule's matches a review without a body, such as a lone reply on the diff,
    /// when every one of its comments does. An exception's matches a review when its body or
    /// any of its comments does, and can't be judged of one with neither. Each leans towards
    /// reporting the review. A state change or checks conclusion has no text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<Search>,
}

impl ExcludeFields {
    /// The name of a field set here that events of the type `kind` lack, if any.
    fn lacking(&self, kind: EventType) -> Option<&'static str> {
        let fields = [("user", self.user.is_some()), ("text", self.text.is_some())];

        fields
            .into_iter()
            .find(|(name, is_set)| *is_set && !fields_of(kind).contains(name))
            .map(|(name, _is_set)| name)
    }

    /// Whether an exception with these fields can be judged of `event`. One about another
    /// type can: it doesn't match. Otherwise, the event has to have each field set here, and
    /// a review without a word has no `text`.
    fn can_judge(&self, event: &GitHubEvent) -> bool {
        let is_about_another = self.kind.is_some_and(|own| own != event.kind());
        let lacks_words = self.text.is_some() && is_wordless(event);

        is_about_another || (self.lacking(event.kind()).is_none() && !lacks_words)
    }
}

impl RuleFields for ExcludeFields {
    const SETTING: &'static str = "exclude";
    const TAKES_BLANKS: bool = false;

    fn is_empty(&self) -> bool {
        let texts = [self.user.as_deref(), self.text.as_ref().map(Search::as_str)];

        self.kind.is_none() && texts.into_iter().all(|text| text.is_none_or(str::is_empty))
    }

    /// Checks that an exception's type is its rule's, if both set one, and that the type set
    /// has each field set here.
    fn check(&self, rule: &Self) -> Result<(), InvalidSetting> {
        if let (Some(own), Some(rules)) = (self.kind, rule.kind)
            && own != rules
        {
            return Err(InvalidSetting(format!(
                "a rule for {} events can't have an exception for {} events",
                rules.as_str(),
                own.as_str()
            )));
        }

        let lack = self
            .kind
            .or(rule.kind)
            .and_then(|kind| Some((kind.as_str(), self.lacking(kind)?)));

        match lack {
            None => Ok(()),
            Some((kind, field)) => Err(InvalidSetting(format!(
                "a {kind} event has no {field} to match"
            ))),
        }
    }
}

/// What `event` says: its body or commit message, if its type has one, then each comment on
/// the diff, if it's a review.
fn texts(event: &GitHubEvent) -> Vec<&str> {
    match &event.detail {
        Detail::CommentPosted { body, .. } => vec![body.as_str()],
        Detail::ReviewSubmitted { body, comments, .. } => std::iter::once(body)
            .chain(comments.iter().map(|comment| &comment.body))
            .map(String::as_str)
            .collect(),
        Detail::HeadChanged { message, .. } => vec![message.as_str()],
        Detail::StateChanged { .. } | Detail::ChecksConcluded { .. } => Vec::new(),
    }
}

/// Whether `search` is found in the body of `event`, or in every comment of a review without
/// one, as a rule's `text` is.
fn is_throughout(search: &Search, event: &GitHubEvent) -> bool {
    match texts(event).as_slice() {
        [] => false,
        ["", comments @ ..] if !comments.is_empty() => {
            comments.iter().all(|comment| search.is_match(comment))
        }
        [body, ..] => search.is_match(body),
    }
}

/// Whether `search` is found in anything `event` says, as an exception's `text` is.
fn is_anywhere(search: &Search, event: &GitHubEvent) -> bool {
    texts(event).into_iter().any(|text| search.is_match(text))
}

impl ExcludeFields {
    fn matches_user(&self, event: &GitHubEvent) -> bool {
        self.user.as_ref().is_none_or(|user| {
            event
                .user()
                .is_some_and(|login| login.to_lowercase() == user.to_lowercase())
        })
    }

    /// Whether every field set matches `event`, its `text` as `is_found` finds it.
    fn matches(&self, event: &GitHubEvent, is_found: fn(&Search, &GitHubEvent) -> bool) -> bool {
        self.kind.is_none_or(|kind| event.kind() == kind)
            && self.matches_user(event)
            && self
                .text
                .as_ref()
                .is_none_or(|search| is_found(search, event))
    }
}

/// A rule for the events to skip.
pub type ExcludeRule = Rule<ExcludeFields>;

impl ExcludeRule {
    /// Whether `event` has each field that the rule sets itself, and each of its exceptions
    /// can be judged of it.
    fn applies_to(&self, event: &GitHubEvent) -> bool {
        self.fields.lacking(event.kind()).is_none()
            && self
                .exceptions()
                .iter()
                .all(|exception| exception.can_judge(event))
    }

    /// Whether the rule matches `event`. It leaves alone an event that lacks a field it
    /// names, or that an exception does without naming another type: whoever wrote "unless it
    /// mentions me" may not have thought of a merge or a bare approval, which have no text.
    /// An exception that names a type says which events it's about, and leaves the rest to
    /// the rule.
    pub fn matches(&self, event: &GitHubEvent) -> bool {
        self.applies_to(event)
            && self.fields.matches(event, is_throughout)
            && !self.is_excepted(|exception| exception.matches(event, is_anywhere))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::github::events::Conclusion;
    use crate::github::events::ReviewComment;
    use crate::github::events::StateName;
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

    fn merged(user: &str) -> GitHubEvent {
        event(Detail::StateChanged {
            user: Some(user.to_owned()),
            state: StateName::Merged,
            url: "https://github.com/octo-org/octo-repo/pull/26".to_owned(),
        })
    }

    fn pushed(user: &str, message: &str) -> GitHubEvent {
        event(Detail::HeadChanged {
            before: "a".repeat(40),
            after: "b".repeat(40),
            user: Some(user.to_owned()),
            message: message.to_owned(),
            url: "https://github.com/octo-org/octo-repo/compare/a...b".to_owned(),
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
    fn deserialize_refuses_a_lookahead_saying_so() {
        let error = crate::yaml::from_str::<ExcludeRule>(r"{text: '^(?!\[_Operator_ )'}")
            .unwrap_err()
            .to_string();

        assert!(error.contains("lookarounds aren't supported"), "{error}");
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
    fn matches_a_review_with_a_body_by_the_body_alone() {
        let mine = rule("{text: '^🤖'}");

        assert!(mine.matches(&review("🤖 two notes", vec![reply("why?")])));
        assert!(!mine.matches(&review("Two notes", vec![reply("🤖 fixed")])));
    }

    #[test]
    fn matches_leaves_out_what_its_unless_matches() {
        let quiet = rule("{user: ci-bot, unless: {text: failed}}");

        assert!(quiet.matches(&comment("ci-bot", "Build 118 passed")));
        assert!(!quiet.matches(&comment("CI-Bot", "Build 119 failed")));
        assert!(!quiet.matches(&comment("octocat", "Shipping it")));
        assert!(quiet.matches(&pushed("ci-bot", "Bump the version")));
        assert!(!quiet.matches(&pushed("ci-bot", "Retry the failed upload")));
    }

    #[test]
    fn matches_leaves_out_a_review_whose_body_or_any_comment_its_unless_matches() {
        let elsewhere = rule("{unless: {text: '@octo-agent'}}");
        let mention = || reply("@octo-agent, why?");

        assert!(!elsewhere.matches(&review("", vec![reply("Nice"), mention(), reply("Typo")])));
        assert!(!elsewhere.matches(&review("A few notes", vec![reply("Nice"), mention()])));
        assert!(!elsewhere.matches(&review("Over to @octo-agent", vec![reply("Nice")])));
        assert!(elsewhere.matches(&review("A few notes", vec![reply("Nice"), reply("Typo")])));
        assert!(elsewhere.matches(&review("", vec![reply("Nice")])));
    }

    #[test]
    fn matches_no_review_without_a_word_when_an_exception_names_a_text() {
        let wordless = review("", Vec::new());

        for unless in [
            "{text: '@octo-agent'}",
            "{type: github.review_submitted, text: '@octo-agent'}",
            "[{user: monalisa}, {text: '@octo-agent'}]",
        ] {
            let rule = rule(&format!("{{unless: {unless}}}"));

            assert!(!rule.matches(&wordless), "{unless}");
        }

        assert!(rule("{unless: {user: monalisa}}").matches(&wordless));
        assert!(
            rule("{unless: {type: github.comment_posted, text: '@octo-agent'}}").matches(&wordless)
        );
    }

    #[test]
    fn matches_a_review_without_a_word_by_the_rules_own_text() {
        let wordless = review("", Vec::new());

        assert!(rule("{text: '^$'}").matches(&wordless));
        assert!(rule("{text: '^$', unless: {user: monalisa}}").matches(&wordless));
        assert!(!rule("{text: '^🤖'}").matches(&wordless));
    }

    #[test]
    fn matches_everyone_else_with_only_an_unless_on_users() {
        let others = rule("{unless: [{user: monalisa}, {user: octocat}]}");

        let anonymous = event(Detail::CommentPosted {
            user: None,
            body: "Shipping it".to_owned(),
            url: "https://github.com/octo-org/octo-repo/pull/26#issuecomment-1002".to_owned(),
        });

        assert!(!others.matches(&comment("Monalisa", "Shipping it")));
        assert!(!others.matches(&merged("octocat")));
        assert!(others.matches(&comment("hubot", "Shipping it")));
        assert!(others.matches(&merged("hubot")));

        // A deleted account's comment has no login to be one of the two.
        assert!(others.matches(&anonymous));
    }

    #[test]
    fn matches_nothing_of_a_type_without_a_field_its_unless_names() {
        let unmentioned = rule("{unless: {text: '@octo-agent'}}");
        let others = rule("{unless: {user: monalisa}}");

        assert!(!unmentioned.matches(&merged("hubot")));
        assert!(!unmentioned.matches(&concluded()));
        assert!(!others.matches(&concluded()));
    }

    #[test]
    fn matches_nothing_of_a_type_without_a_field_any_exception_in_a_list_names() {
        let listed = rule("{unless: [{user: monalisa}, {text: '@octo-agent'}]}");

        assert!(!listed.matches(&merged("hubot")));
        assert!(listed.matches(&comment("hubot", "Shipping it")));
    }

    #[test]
    fn matches_other_types_whatever_an_exception_that_names_its_type_says() {
        let not_urgent = rule("{user: hubot, unless: {type: github.comment_posted, text: urgent}}");

        assert!(!not_urgent.matches(&comment("hubot", "urgent: the build is broken")));
        assert!(not_urgent.matches(&comment("hubot", "Coverage is up")));
        assert!(not_urgent.matches(&merged("hubot")));
        assert!(not_urgent.matches(&pushed("hubot", "urgent fix")));

        // The rule itself names a user, which checks don't have.
        assert!(!not_urgent.matches(&concluded()));

        let only_her_comments = rule("{unless: {type: github.comment_posted, user: monalisa}}");

        assert!(!only_her_comments.matches(&comment("monalisa", "Shipping it")));
        assert!(only_her_comments.matches(&merged("monalisa")));
        assert!(only_her_comments.matches(&concluded()));
    }

    #[test]
    fn matches_judges_each_exception_in_a_list_by_its_own_type() {
        let mixed =
            rule("{unless: [{type: github.comment_posted, text: urgent}, {user: monalisa}]}");
        let untyped_text =
            rule("{unless: [{type: github.comment_posted, user: monalisa}, {text: urgent}]}");

        // Neither exception matches hubot's merge, and both can be judged of it.
        assert!(mixed.matches(&merged("hubot")));
        assert!(!mixed.matches(&merged("monalisa")));

        // One without a type names a field that these lack.
        assert!(!mixed.matches(&concluded()));
        assert!(!untyped_text.matches(&merged("hubot")));
    }

    #[test]
    fn matches_every_other_type_with_an_unless_on_the_type() {
        let not_comments = rule("{unless: {type: github.comment_posted}}");

        assert!(!not_comments.matches(&comment("hubot", "Shipping it")));
        assert!(not_comments.matches(&merged("hubot")));
        assert!(not_comments.matches(&concluded()));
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

    /// The error that reading `yaml` as a rule fails with.
    fn error(yaml: &str) -> String {
        crate::yaml::from_str::<ExcludeRule>(yaml)
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn deserialize_refuses_an_exception_with_a_field_its_own_type_lacks() {
        let error = error("{unless: {type: github.state_changed, text: merged}}");

        assert_eq!(
            error,
            r#"in the `unless` of {"unless":{"type":"github.state_changed","text":"merged"}}: a github.state_changed event has no text to match"#
        );
    }

    #[test]
    fn deserialize_refuses_an_exception_with_a_field_the_rules_type_lacks() {
        let error = error("{type: github.checks_concluded, unless: [{user: monalisa}]}");

        assert_eq!(
            error,
            r#"in the `unless` of {"type":"github.checks_concluded","unless":[{"user":"monalisa"}]}: a github.checks_concluded event has no user to match"#
        );
    }

    #[test]
    fn deserialize_refuses_an_exception_for_another_type_than_its_rules() {
        let error = error(
            "{type: github.checks_concluded, unless: {type: github.comment_posted, user: monalisa}}",
        );

        assert!(
            error.starts_with("in the `unless` of ")
                && error.ends_with(
                    ": a rule for github.checks_concluded events can't have an exception for github.comment_posted events"
                ),
            "{error}"
        );
    }

    #[test]
    fn deserialize_reads_an_exception_for_the_same_type_as_its_rules() {
        let not_hers = rule(
            "{type: github.comment_posted, unless: {type: github.comment_posted, user: monalisa}}",
        );

        assert!(!not_hers.matches(&comment("monalisa", "Shipping it")));
        assert!(not_hers.matches(&comment("hubot", "Shipping it")));
    }

    #[test]
    fn deserialize_refuses_an_exception_with_an_empty_or_another_types_field() {
        let empty = error("{user: ci-bot, unless: {user: ''}}");
        let slacks = error("{user: ci-bot, unless: {bot_id: B0123CI}}");

        assert!(empty.ends_with(": `user` needs a value"), "{empty}");
        assert!(
            slacks.starts_with("in the `unless` of ")
                && slacks.contains("unknown field `bot_id`, expected one of `type`, `user`"),
            "{slacks}"
        );
    }

    #[test]
    fn serialize_writes_the_rule_as_given() {
        let as_given = [
            serde_json::json!({"type": "github.comment_posted", "text": "^🤖"}),
            serde_json::json!({"user": "ci-bot", "unless": {"text": "failed"}}),
            serde_json::json!({"unless": [{"type": "github.comment_posted", "user": "monalisa"}]}),
        ];

        for written in as_given {
            let rule: ExcludeRule = serde_json::from_value(written.clone()).unwrap();

            assert_eq!(serde_json::to_value(&rule).unwrap(), written);
        }
    }

    #[test]
    fn deserialize_refuses_a_bad_pattern_and_an_unknown_type() {
        let bad_pattern: Result<ExcludeRule, _> = crate::yaml::from_str("{text: '('}");
        let unknown: Result<ExcludeRule, _> = crate::yaml::from_str("{type: slack.posted}");

        assert!(bad_pattern.is_err());
        assert!(unknown.is_err());
    }
}
