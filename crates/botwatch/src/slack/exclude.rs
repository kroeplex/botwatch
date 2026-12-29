//! Rules for the messages a Slack source skips, posted or edited, such as the caller's own:
//! skipped messages still advance the source, and announcements are never skipped.

use serde::Deserialize;
use serde::Serialize;

use crate::pattern::Search;
use crate::rule::Rule;
use crate::rule::RuleFields;
use crate::slack::events::MessageFields;
use crate::slack::events::SlackEvent;

/// What a rule, or an exception to one, says of a message, posted or edited.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExcludeFields {
    /// The author's user ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,

    /// The ID of the app integration that posted it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,

    /// The display name an app set when posting with `chat:write.customize`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,

    /// Searched for anywhere in the message's raw Slack text, where `&`, `<` and `>` arrive
    /// as `&amp;`, `&lt;` and `&gt;`. Anchor it with `^`, and set flags inline, such as
    /// `(?i)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<Search>,
}

impl RuleFields for ExcludeFields {
    const SETTING: &'static str = "exclude";
    const TAKES_BLANKS: bool = false;

    fn is_empty(&self) -> bool {
        let fields = [
            self.user.as_deref(),
            self.bot_id.as_deref(),
            self.username.as_deref(),
            self.text.as_ref().map(Search::as_str),
        ];

        fields
            .into_iter()
            .all(|field| field.is_none_or(str::is_empty))
    }
}

/// Whether `expected`, if set, is `actual`.
fn is_unset_or(expected: Option<&String>, actual: Option<&String>) -> bool {
    expected.is_none_or(|expected| actual == Some(expected))
}

impl ExcludeFields {
    /// Whether every field set matches `message`. One the message doesn't have, such as an
    /// app's post without a `user`, doesn't.
    fn matches(&self, message: &MessageFields) -> bool {
        is_unset_or(self.user.as_ref(), message.user.as_ref())
            && is_unset_or(self.bot_id.as_ref(), message.bot_id.as_ref())
            && is_unset_or(self.username.as_ref(), message.username.as_ref())
            && self
                .text
                .as_ref()
                .is_none_or(|text| text.is_match(&message.text))
    }
}

/// A rule for the messages to skip.
pub type ExcludeRule = Rule<ExcludeFields>;

impl ExcludeRule {
    /// Whether it matches `message`.
    pub fn matches(&self, message: &MessageFields) -> bool {
        self.fields.matches(message) && !self.is_excepted(|exception| exception.matches(message))
    }
}

/// Whether any of `rules` skips `event`: a posted or edited message one matches. An
/// announcement is never skipped.
pub fn is_excluded(rules: &[ExcludeRule], event: &SlackEvent) -> bool {
    event
        .message()
        .is_some_and(|message| rules.iter().any(|rule| rule.matches(message)))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::slack::ts::Ts;

    fn message(user: &str, bot_id: Option<&str>, text: &str) -> MessageFields {
        MessageFields {
            conversation: "C0123456789".to_owned(),
            ts: Ts::parse("1785600000.000200").unwrap(),
            thread_ts: None,
            user: Some(user.to_owned()),
            bot_id: bot_id.map(str::to_owned),
            username: None,
            subtype: None,
            text: text.to_owned(),
        }
    }

    fn rule(written: serde_json::Value) -> Result<ExcludeRule, serde_json::Error> {
        serde_json::from_value(written)
    }

    #[test]
    fn matches_when_every_field_set_matches() {
        let own = rule(serde_json::json!({"user": "U0123BOT", "text": "^\\[bot\\]"})).unwrap();

        assert!(own.matches(&message("U0123BOT", None, "[bot] on it")));
        assert!(!own.matches(&message("U0123BOT", None, "on it [bot]")));
        assert!(!own.matches(&message("U0456ABC", None, "[bot] on it")));
    }

    #[test]
    fn matches_searches_the_text_with_inline_flags() {
        let loud = rule(serde_json::json!({"text": "(?i)deploy"})).unwrap();
        let app = rule(serde_json::json!({"bot_id": "B0789XYZ"})).unwrap();

        assert!(loud.matches(&message("U0456ABC", None, "Starting a DEPLOY now")));
        assert!(app.matches(&message("U0456ABC", Some("B0789XYZ"), "hello")));
        assert!(!app.matches(&message("U0456ABC", None, "hello")));
    }

    /// A message an app posted as `username`, without a `user`, as a webhook's are.
    fn posted_as(username: &str, text: &str) -> MessageFields {
        MessageFields {
            user: None,
            username: Some(username.to_owned()),
            ..message("U0456ABC", Some("B0123CI"), text)
        }
    }

    #[test]
    fn matches_leaves_out_what_its_unless_matches() {
        let passing = rule(serde_json::json!({
            "username": "ci-bot",
            "unless": {"text": "failed"},
        }))
        .unwrap();

        assert!(passing.matches(&posted_as("ci-bot", "Build 118 passed")));
        assert!(!passing.matches(&posted_as("ci-bot", "Build 119 failed")));
        assert!(!passing.matches(&posted_as("deploy-bot", "Deployed 2.4.1")));
    }

    #[test]
    fn matches_leaves_out_only_what_every_field_of_an_exception_matches() {
        let unless_ada_asks = rule(serde_json::json!({
            "unless": {"user": "U0ADA", "text": "\\?"},
        }))
        .unwrap();

        assert!(!unless_ada_asks.matches(&message("U0ADA", None, "Is it out?")));
        assert!(unless_ada_asks.matches(&message("U0ADA", None, "It's out.")));
        assert!(unless_ada_asks.matches(&message("U0GRACE", None, "Is it out?")));
    }

    #[test]
    fn matches_leaves_out_what_any_exception_in_a_list_matches() {
        let minor = rule(serde_json::json!({
            "username": "ci-bot",
            "unless": [{"text": "failed"}, {"text": "deploy.*production"}],
        }))
        .unwrap();

        assert!(!minor.matches(&posted_as("ci-bot", "Build 119 failed")));
        assert!(!minor.matches(&posted_as("ci-bot", "Started a deploy to production")));
        assert!(minor.matches(&posted_as("ci-bot", "Started a deploy to staging")));
    }

    #[test]
    fn matches_everything_else_with_only_an_unless() {
        let others = rule(serde_json::json!({
            "unless": [{"user": "U0456ABC"}, {"user": "U0789DEF"}],
        }))
        .unwrap();

        assert!(!others.matches(&message("U0456ABC", None, "hello")));
        assert!(!others.matches(&message("U0789DEF", None, "hello")));
        assert!(others.matches(&message("U0GRACE", None, "hello")));

        // An app's post has no user to be one of the two.
        assert!(others.matches(&posted_as("ci-bot", "Build 118 passed")));
    }

    #[test]
    fn is_excluded_skips_what_one_rule_keeps_and_another_matches() {
        let rules = [
            rule(serde_json::json!({"username": "ci-bot", "unless": {"text": "failed"}})).unwrap(),
            rule(serde_json::json!({"text": "flaky"})).unwrap(),
        ];
        let event = |text| {
            let message = posted_as("ci-bot", text);

            SlackEvent::MessagePosted {
                id: message.ts.to_string(),
                time: message.ts.time(),
                message,
            }
        };

        let skipped = event("Build 119 failed on a flaky test");
        let kept = event("Build 120 failed");

        assert!(is_excluded(&rules, &skipped));
        assert!(!is_excluded(&rules, &kept));

        let [first, second] = rules;

        assert!(is_excluded(&[second.clone(), first.clone()], &skipped));
        assert!(!is_excluded(&[second, first], &kept));
    }

    /// Every text of up to `length` characters from `alphabet`.
    fn texts(alphabet: &[char], length: usize) -> Vec<String> {
        let mut texts = vec![String::new()];
        let mut longest = texts.clone();

        for _ in 0..length {
            longest = longest
                .iter()
                .flat_map(|text| alphabet.iter().map(move |next| format!("{text}{next}")))
                .collect();

            texts.extend(longest.iter().cloned());
        }

        texts
    }

    /// "Doesn't start with `[op `" as an `unless`, against the same spelled out a character at
    /// a time, as a pattern without one has to. Neither looks past a text's first four
    /// characters, nor tells apart those that `[op ` doesn't have, so the texts tried stand
    /// for every text: each of up to five characters, from those four and a few others.
    #[test]
    fn matches_the_same_messages_with_an_unless_as_with_its_pattern_spelled_out() {
        let spelled_out = rule(serde_json::json!({
            "text": r"^(?:$|[^\[]|\[(?:$|[^o]|o(?:$|[^p]|p(?:$|[^ ]))))",
        }))
        .unwrap();
        let with_unless = rule(serde_json::json!({"unless": {"text": r"^\[op "}})).unwrap();

        let texts = texts(&['[', 'o', 'p', ' ', 'O', '\n', '🤖'], 5);

        let differing: Vec<&String> = texts
            .iter()
            .filter(|text| {
                let message = message("U0123BOT", Some("B0123BOT"), text);

                spelled_out.matches(&message) != with_unless.matches(&message)
            })
            .collect();

        assert_eq!(texts.len(), 19_608);
        assert_eq!(differing, Vec::<&String>::new());
    }

    #[test]
    fn deserialize_refuses_a_lookaround_saying_so() {
        let error = rule(serde_json::json!({
            "user": "U0123BOT",
            "text": "^(?!\\[_Operator_ )",
        }))
        .unwrap_err()
        .to_string();

        assert!(error.contains("lookarounds aren't supported"), "{error}");
    }

    #[test]
    fn deserialize_refuses_an_empty_rule_a_bad_regex_and_an_unknown_field() {
        assert!(rule(serde_json::json!({})).is_err());
        assert!(rule(serde_json::json!({"user": ""})).is_err());
        assert!(rule(serde_json::json!({"text": "("})).is_err());
        assert!(rule(serde_json::json!({"user": "U0123BOT", "type": "slack"})).is_err());
    }

    #[test]
    fn deserialize_refuses_an_unless_with_an_empty_field_a_bad_regex_or_another_types_field() {
        let error = |unless: serde_json::Value| {
            rule(serde_json::json!({"bot_id": "B0123CI", "unless": unless}))
                .unwrap_err()
                .to_string()
        };

        let empty = error(serde_json::json!({"text": ""}));
        let lookahead = error(serde_json::json!({"text": "^(?!Build)"}));
        let githubs = error(serde_json::json!({"type": "github.comment_posted"}));

        assert!(
            empty.starts_with(r#"in the `unless` of {"bot_id":"B0123CI","unless":{"text":""}}: "#)
                && empty.ends_with("`text` needs a value"),
            "{empty}"
        );
        assert!(
            lookahead.starts_with("in the `unless` of ")
                && lookahead.contains("lookarounds aren't supported"),
            "{lookahead}"
        );
        assert!(
            githubs.starts_with("in the `unless` of ")
                && githubs.contains("unknown field `type`, expected one of `user`, `bot_id`"),
            "{githubs}"
        );
    }

    #[test]
    fn serialize_writes_the_rule_as_given() {
        let as_given = [
            serde_json::json!({"user": "U0123BOT", "text": "^\\[bot\\]"}),
            serde_json::json!({"username": "ci-bot", "unless": {"text": "failed"}}),
            serde_json::json!({"unless": [{"user": "U0456ABC"}, {"bot_id": "B0789XYZ"}]}),
        ];

        for written in as_given {
            let rule = rule(written.clone()).unwrap();

            assert_eq!(serde_json::to_value(rule).unwrap(), written);
        }
    }
}
