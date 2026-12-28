//! What every rule in a config is, whatever it's over: the fields an event has to match, and
//! an `unless` for the exceptions. A source's `exclude` rules say what it skips, and its
//! `include` rules what it reports.

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Map;
use serde_json::Value;

use crate::settings::InvalidSetting;

/// The key a rule holds its exceptions under.
const UNLESS: &str = "unless";

/// The fields that a rule can set, and so can each exception to it.
pub trait RuleFields: DeserializeOwned {
    /// The setting that holds rules over these fields, `exclude` or `include`.
    const SETTING: &'static str;

    /// Whether null and empty text are values that a field can match, rather than nothing.
    const TAKES_BLANKS: bool;

    /// Whether none is set, or only to empty text.
    fn is_empty(&self) -> bool;

    /// Checks that an event `rule` is about can have each field set here, whether these are
    /// the fields of `rule` itself or of an exception to it.
    fn check(&self, _rule: &Self) -> Result<(), InvalidSetting> {
        Ok(())
    }
}

/// The exceptions to a rule, written back as they were given.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Unless<F> {
    /// The one given as a mapping.
    One(F),

    /// Those given as a list, any of which is enough.
    Any(Vec<F>),
}

impl<F> Unless<F> {
    /// Each exception.
    fn exceptions(&self) -> &[F] {
        match self {
            Self::One(exception) => std::slice::from_ref(exception),
            Self::Any(exceptions) => exceptions,
        }
    }
}

/// An `unless` that isn't one.
#[derive(Debug, thiserror::Error)]
pub enum UnlessError {
    /// It, or an entry in its list, isn't a mapping.
    #[error("it takes a mapping of fields, or a list of them, not {0}")]
    NotFields(Value),

    /// It's an empty list.
    #[error("it needs at least one exception")]
    NoExceptions,

    /// An exception sets no field, so it would match everything.
    #[error("an exception needs at least one field")]
    Empty,

    /// An exception has exceptions.
    #[error("an exception can't have an `unless` of its own")]
    Nested,

    /// An exception has a field with nothing in it.
    #[error("`{0}` needs a value")]
    Blank(String),

    /// An exception's fields aren't the rule's.
    #[error(transparent)]
    Fields(#[from] serde_json::Error),

    /// An exception that no event the rule is about can match.
    #[error(transparent)]
    Invalid(#[from] InvalidSetting),
}

/// The name of the first field in `written` with nothing in it, null or empty text, if that
/// isn't a value the fields `F` can match. Such a field says nothing, or something no event
/// matches, so beside an `unless` it would quietly change what's skipped.
fn blank_field<F: RuleFields>(written: &Map<String, Value>) -> Option<&str> {
    let is_blank = |value: &Value| value.is_null() || value.as_str() == Some("");

    written
        .iter()
        .find(|(_name, value)| !F::TAKES_BLANKS && is_blank(value))
        .map(|(name, _value)| name.as_str())
}

/// The exception to `rule` that `written` gives.
fn parse_exception<F: RuleFields>(written: Value, rule: &F) -> Result<F, UnlessError> {
    let Value::Object(fields) = &written else {
        return Err(UnlessError::NotFields(written));
    };

    if fields.contains_key(UNLESS) {
        return Err(UnlessError::Nested);
    }

    let exception: F = serde_json::from_value(written.clone())?;

    if let Some(name) = blank_field::<F>(fields) {
        return Err(UnlessError::Blank(name.to_owned()));
    }

    if exception.is_empty() {
        return Err(UnlessError::Empty);
    }

    exception.check(rule)?;

    Ok(exception)
}

/// The exceptions to `rule` that `written`, its `unless`, gives.
fn parse_unless<F: RuleFields>(written: Value, rule: &F) -> Result<Unless<F>, UnlessError> {
    match written {
        Value::Array(entries) if entries.is_empty() => Err(UnlessError::NoExceptions),
        Value::Array(entries) => {
            let exceptions: Result<Vec<F>, UnlessError> = entries
                .into_iter()
                .map(|entry| parse_exception(entry, rule))
                .collect();

            exceptions.map(Unless::Any)
        }
        exception => parse_exception(exception, rule).map(Unless::One),
    }
}

/// A rule that isn't one.
#[derive(Debug, thiserror::Error)]
pub enum RuleError {
    /// It sets no field and has no exceptions, so it would match everything.
    #[error("an {0} rule needs at least one field")]
    Empty(&'static str),

    /// It has a field that events don't, or one that isn't written as its type.
    #[error(transparent)]
    Fields(#[from] serde_json::Error),

    /// It sets a field that no event it's about has.
    #[error(transparent)]
    Invalid(#[from] InvalidSetting),

    /// `rule`, as JSON, has an `unless`, and a field with nothing in it.
    #[error("in {rule}: `{name}` needs a value")]
    Blank { rule: String, name: String },

    /// The `unless` of `rule`, as JSON, isn't one. The cause is in the message, since serde
    /// shows only that.
    #[error("in the `unless` of {rule}: {error}")]
    Unless { rule: String, error: UnlessError },
}

/// Matches an event when every field it sets does, and none of its exceptions does. With no
/// field set, it matches everything but its exceptions.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Rule<F> {
    #[serde(flatten)]
    pub fields: F,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub unless: Option<Unless<F>>,
}

impl<F> Rule<F> {
    /// Each exception in its `unless`, or none without one.
    pub fn exceptions(&self) -> &[F] {
        self.unless.as_ref().map_or(&[], Unless::exceptions)
    }

    /// Whether any exception matches, as `matches` says of each.
    pub fn is_excepted(&self, matches: impl Fn(&F) -> bool) -> bool {
        self.exceptions().iter().any(matches)
    }
}

impl<F: RuleFields> Rule<F> {
    /// The rule that `written` gives.
    fn parse(written: Map<String, Value>) -> Result<Self, RuleError> {
        let mut own = written.clone();
        let unless = own.remove(UNLESS);
        let fields: F = serde_json::from_value(Value::Object(own.clone()))?;

        if unless.is_none() && fields.is_empty() {
            return Err(RuleError::Empty(F::SETTING));
        }

        if let (Some(_), Some(name)) = (&unless, blank_field::<F>(&own)) {
            return Err(RuleError::Blank {
                rule: Value::Object(written).to_string(),
                name: name.to_owned(),
            });
        }

        fields.check(&fields)?;

        let unless = unless
            .map(|unless| parse_unless(unless, &fields))
            .transpose()
            .map_err(|error| RuleError::Unless {
                rule: Value::Object(written).to_string(),
                error,
            })?;

        Ok(Self { fields, unless })
    }
}

impl<'de, F: RuleFields> Deserialize<'de> for Rule<F> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let written = Map::deserialize(deserializer)?;

        Self::parse(written).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fields of a rule over messages with an author and a text.
    #[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(deny_unknown_fields)]
    struct Said {
        #[serde(skip_serializing_if = "Option::is_none")]
        user: Option<String>,

        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    }

    impl RuleFields for Said {
        const SETTING: &'static str = "exclude";
        const TAKES_BLANKS: bool = false;

        fn is_empty(&self) -> bool {
            *self == Self::default()
        }
    }

    fn rule(written: &serde_json::Value) -> Result<Rule<Said>, serde_json::Error> {
        serde_json::from_value(written.clone())
    }

    /// The error a rule on the user `octocat` with `unless` as its `unless` fails with.
    fn unless_error(unless: serde_json::Value) -> String {
        rule(&serde_json::json!({"user": "octocat", "unless": unless}))
            .unwrap_err()
            .to_string()
    }

    fn said(user: Option<&str>, text: Option<&str>) -> Said {
        Said {
            user: user.map(str::to_owned),
            text: text.map(str::to_owned),
        }
    }

    #[test]
    fn deserialize_reads_the_fields_and_each_exception() {
        let one = rule(&serde_json::json!({"user": "octocat", "unless": {"text": "failed"}}));
        let listed = rule(&serde_json::json!({
            "unless": [{"text": "failed"}, {"user": "monalisa", "text": "deploy"}],
        }));
        let plain = rule(&serde_json::json!({"text": "retrying"}));

        let one = one.unwrap();
        assert_eq!(one.fields, said(Some("octocat"), None));
        assert_eq!(one.exceptions(), [said(None, Some("failed"))]);

        let listed = listed.unwrap();
        assert_eq!(listed.fields, said(None, None));
        assert_eq!(
            listed.exceptions(),
            [
                said(None, Some("failed")),
                said(Some("monalisa"), Some("deploy")),
            ]
        );

        assert_eq!(plain.unwrap().exceptions(), []);
    }

    #[test]
    fn serialize_writes_an_unless_as_given_a_mapping_or_a_list() {
        let as_given = [
            serde_json::json!({"user": "octocat", "unless": {"text": "failed"}}),
            serde_json::json!({"user": "octocat", "unless": [{"text": "failed"}]}),
            serde_json::json!({"unless": [{"user": "octocat"}, {"user": "monalisa"}]}),
            serde_json::json!({"user": "octocat"}),
        ];

        for written in as_given {
            let rewritten = serde_json::to_value(rule(&written).unwrap()).unwrap();

            assert_eq!(rewritten, written);
        }
    }

    #[test]
    fn deserialize_refuses_a_rule_without_a_field_or_an_exception() {
        let error = rule(&serde_json::json!({})).unwrap_err().to_string();

        assert_eq!(error, "an exclude rule needs at least one field");
    }

    #[test]
    fn deserialize_refuses_an_unless_that_isnt_a_mapping_or_a_list_naming_the_rule() {
        assert_eq!(
            unless_error(serde_json::json!("failed")),
            r#"in the `unless` of {"user":"octocat","unless":"failed"}: it takes a mapping of fields, or a list of them, not "failed""#
        );
        assert_eq!(
            unless_error(serde_json::json!([{"text": "failed"}, "deploy"])),
            r#"in the `unless` of {"user":"octocat","unless":[{"text":"failed"},"deploy"]}: it takes a mapping of fields, or a list of them, not "deploy""#
        );
    }

    /// As YAML reads `unless:` with nothing after it, which would otherwise skip everything
    /// the rest of the rule matches.
    #[test]
    fn deserialize_refuses_an_unless_of_nothing() {
        assert_eq!(
            unless_error(serde_json::Value::Null),
            r#"in the `unless` of {"user":"octocat","unless":null}: it takes a mapping of fields, or a list of them, not null"#
        );
    }

    #[test]
    fn deserialize_refuses_an_empty_unless() {
        assert_eq!(
            unless_error(serde_json::json!([])),
            r#"in the `unless` of {"user":"octocat","unless":[]}: it needs at least one exception"#
        );
    }

    #[test]
    fn deserialize_refuses_an_exception_without_a_field() {
        let alone = unless_error(serde_json::json!({}));
        let listed = unless_error(serde_json::json!([{"text": "failed"}, {}]));

        assert_eq!(
            alone,
            r#"in the `unless` of {"user":"octocat","unless":{}}: an exception needs at least one field"#
        );
        assert!(
            listed.ends_with(": an exception needs at least one field"),
            "{listed}"
        );
    }

    #[test]
    fn deserialize_refuses_a_field_with_nothing_in_it_beside_an_unless() {
        let error = |written| rule(&written).unwrap_err().to_string();

        let null = error(serde_json::json!({"user": null, "unless": {"text": "failed"}}));
        let empty = error(serde_json::json!({
            "user": "octocat",
            "text": "",
            "unless": {"text": "failed"},
        }));

        assert_eq!(
            null,
            r#"in {"user":null,"unless":{"text":"failed"}}: `user` needs a value"#
        );
        assert!(empty.ends_with(": `text` needs a value"), "{empty}");
    }

    #[test]
    fn deserialize_refuses_a_field_with_nothing_in_it_in_an_exception() {
        let null = unless_error(serde_json::json!([
            {"user": "monalisa"},
            {"user": null, "text": "deploy"},
        ]));
        let empty = unless_error(serde_json::json!({"user": "", "text": "failed"}));

        assert!(
            null.starts_with("in the `unless` of ") && null.ends_with(": `user` needs a value"),
            "{null}"
        );
        assert_eq!(
            empty,
            r#"in the `unless` of {"user":"octocat","unless":{"user":"","text":"failed"}}: `user` needs a value"#
        );
    }

    #[test]
    fn deserialize_reads_a_field_with_nothing_in_it_without_an_unless() {
        let null = rule(&serde_json::json!({"user": null, "text": "retrying"})).unwrap();
        let empty = rule(&serde_json::json!({"user": "", "text": "retrying"})).unwrap();

        assert_eq!(null.fields, said(None, Some("retrying")));
        assert_eq!(empty.fields, said(Some(""), Some("retrying")));
    }

    #[test]
    fn deserialize_refuses_an_unless_in_an_unless() {
        let error = unless_error(serde_json::json!({
            "text": "failed",
            "unless": {"text": "retrying"},
        }));

        assert!(
            error.ends_with(": an exception can't have an `unless` of its own"),
            "{error}"
        );
    }

    #[test]
    fn deserialize_refuses_an_unknown_field_in_an_unless_naming_it() {
        let error = unless_error(serde_json::json!({"channel": "C0123456789"}));

        assert_eq!(
            error,
            r#"in the `unless` of {"user":"octocat","unless":{"channel":"C0123456789"}}: unknown field `channel`, expected `user` or `text`"#
        );
    }
}
