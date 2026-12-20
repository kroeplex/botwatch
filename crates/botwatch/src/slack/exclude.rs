//! Rules for the messages a Slack source skips, posted or edited, such as the caller's own:
//! skipped messages still advance the source, and announcements are never skipped.

use fancy_regex::Regex;
use serde::Deserialize;
use serde::Serialize;
use serde::Serializer;

use crate::slack::events::MessageFields;
use crate::slack::events::SlackEvent;

/// A regular expression searched for anywhere in a message's text, in the syntax of Python's
/// `re`, as 0.x read it, lookarounds and backreferences included.
#[derive(Clone, Debug)]
pub struct Search(Regex);

impl Search {
    /// The expression as written.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Whether it's found in `text`. One that can't be searched for in it, as when the search
    /// backtracks without end, isn't found, with a warning, so the message is reported.
    pub fn is_found(&self, text: &str) -> bool {
        self.0.is_match(text).unwrap_or_else(|error| {
            tracing::warn!("searching a message for {}: {error}", self.as_str());

            false
        })
    }
}

impl PartialEq for Search {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for Search {}

impl Serialize for Search {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// A rule's fields as a config writes them, before they're checked.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    #[serde(default)]
    user: Option<String>,

    #[serde(default)]
    bot_id: Option<String>,

    #[serde(default)]
    username: Option<String>,

    #[serde(default)]
    text: Option<String>,
}

/// A rule that isn't one.
#[derive(Debug, thiserror::Error)]
pub enum RuleError {
    /// It sets no field, so it would skip every message.
    #[error("an exclude rule needs at least one field")]
    Empty,

    /// Its `text` doesn't compile. The cause is in the message, since serde shows only that.
    #[error("not a regular expression: {0}")]
    Text(fancy_regex::Error),
}

/// Matches a message, posted or edited, when every field it sets matches it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "Written")]
pub struct ExcludeRule {
    /// The author's user ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,

    /// The ID of the app integration that posted it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,

    /// The display name an app set when posting with `chat:write.customize`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,

    /// Searched for anywhere in the message's raw Slack text, where `&`, `<` and `>` arrive
    /// as `&amp;`, `&lt;` and `&gt;`. Anchor it with `^`, and set flags inline, such as
    /// `(?i)`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<Search>,
}

impl TryFrom<Written> for ExcludeRule {
    type Error = RuleError;

    fn try_from(written: Written) -> Result<Self, RuleError> {
        let fields = [
            &written.user,
            &written.bot_id,
            &written.username,
            &written.text,
        ];

        let is_empty = fields
            .into_iter()
            .all(|field| field.as_deref().is_none_or(str::is_empty));

        if is_empty {
            return Err(RuleError::Empty);
        }

        let text = written
            .text
            .map(|text| Regex::new(&text).map(Search))
            .transpose()
            .map_err(RuleError::Text)?;

        Ok(Self {
            user: written.user,
            bot_id: written.bot_id,
            username: written.username,
            text,
        })
    }
}

/// Whether `expected`, if set, is `actual`.
fn is_unset_or(expected: Option<&String>, actual: Option<&String>) -> bool {
    expected.is_none_or(|expected| actual == Some(expected))
}

impl ExcludeRule {
    /// Whether it matches `message`.
    pub fn matches(&self, message: &MessageFields) -> bool {
        is_unset_or(self.user.as_ref(), message.user.as_ref())
            && is_unset_or(self.bot_id.as_ref(), message.bot_id.as_ref())
            && is_unset_or(self.username.as_ref(), message.username.as_ref())
            && self
                .text
                .as_ref()
                .is_none_or(|text| text.is_found(&message.text))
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

    #[test]
    fn matches_reads_pythons_lookarounds() {
        let operators_only = rule(serde_json::json!({
            "user": "U0123BOT",
            "text": "^(?!\\[_Operator_ )",
        }))
        .unwrap();

        assert!(operators_only.matches(&message("U0123BOT", None, "on it")));
        assert!(!operators_only.matches(&message("U0123BOT", None, "[_Operator_ o5xzj] on it")));
    }

    #[test]
    fn deserialize_refuses_an_empty_rule_a_bad_regex_and_an_unknown_field() {
        assert!(rule(serde_json::json!({})).is_err());
        assert!(rule(serde_json::json!({"user": ""})).is_err());
        assert!(rule(serde_json::json!({"text": "("})).is_err());
        assert!(rule(serde_json::json!({"user": "U0123BOT", "type": "slack"})).is_err());
    }

    #[test]
    fn serialize_writes_the_rule_as_given() {
        let written = serde_json::json!({"user": "U0123BOT", "text": "^\\[bot\\]"});

        let rule = rule(written.clone()).unwrap();

        assert_eq!(serde_json::to_value(rule).unwrap(), written);
    }
}
