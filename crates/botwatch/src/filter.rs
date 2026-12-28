//! The include and fields layer: selecting records by their fields, and cutting them down to
//! the fields kept, for the file and command sources.

use std::collections::BTreeMap;
use std::fmt;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde_json::Map;
use serde_json::Value;

use crate::pattern;
use crate::rule::Rule;
use crate::rule::RuleFields;
use crate::source;

/// A JSON object, as a record is.
pub type Object = Map<String, Value>;

/// Dotted object keys, such as `message.stop_reason`. A path doesn't go into arrays, and a
/// key that contains `.` can't be addressed.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct FieldPath(String);

/// Text that isn't a field path.
#[derive(Debug, thiserror::Error)]
#[error("not a field path such as message.role: {0:?}")]
pub struct FieldPathError(String);

impl FieldPath {
    /// Parses a dotted path, refusing one with an empty key.
    pub fn parse(text: &str) -> Result<Self, FieldPathError> {
        let is_valid = !text.is_empty() && text.split('.').all(|key| !key.is_empty());

        if is_valid {
            Ok(Self(text.to_owned()))
        } else {
            Err(FieldPathError(text.to_owned()))
        }
    }

    /// The path as written.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The value at this path in `record`, through objects only, if it exists.
    pub fn look_up<'record>(&self, record: &'record Object) -> Option<&'record Value> {
        let mut keys = self.0.split('.');
        let first = keys.next().and_then(|key| record.get(key));

        keys.fold(first, |value, key| value?.as_object()?.get(key))
    }
}

impl fmt::Display for FieldPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Serialize for FieldPath {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for FieldPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;

        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// A scalar as the text a pattern or a value is matched as: a string as it is, and a number,
/// boolean or null as its JSON text. An object or array has none.
pub fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Null | Value::Bool(_) | Value::Number(_) => Some(value.to_string()),
        Value::Array(_) | Value::Object(_) => None,
    }
}

/// A regular expression, in the `regex` crate's syntax, that a value must match in full.
/// One written as a number, boolean or null is taken as its JSON text, such as `false`, and
/// written back as a string.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct Pattern(pattern::Pattern);

/// A pattern that isn't a valid regular expression, or isn't a scalar.
#[derive(Debug, thiserror::Error)]
pub enum PatternError {
    /// It's an object or an array.
    #[error("a pattern is text, a number, a boolean or null, not {0}")]
    NotScalar(Value),

    /// It doesn't compile.
    #[error(transparent)]
    Invalid(#[from] pattern::PatternError),
}

impl Pattern {
    /// Compiles `text` to match in full.
    pub fn new(text: &str) -> Result<Self, PatternError> {
        Ok(Self(pattern::Pattern::whole(text)?))
    }

    /// The pattern as written.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Whether a scalar `value` matches in full; an object or array never does.
    pub fn matches(&self, value: &Value) -> bool {
        scalar_text(value).is_some_and(|text| self.0.is_match(&text))
    }
}

impl<'de> Deserialize<'de> for Pattern {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;

        let text = scalar_text(&value)
            .ok_or_else(|| serde::de::Error::custom(PatternError::NotScalar(value.clone())))?;

        Self::new(&text).map_err(|error| serde::de::Error::custom(source::chain(&error)))
    }
}

/// What a rule, or an exception to one, says of a record: field paths, each with the pattern
/// its value must match in full.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct IncludeFields(BTreeMap<FieldPath, Pattern>);

impl RuleFields for IncludeFields {
    const SETTING: &'static str = "include";
    const TAKES_BLANKS: bool = true;

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl IncludeFields {
    /// Whether every path exists in `record` and its value matches.
    fn matches(&self, record: &Object) -> bool {
        self.0.iter().all(|(path, pattern)| {
            path.look_up(record)
                .is_some_and(|value| pattern.matches(value))
        })
    }
}

/// A rule for the records to report. Its `unless` is never a record's own field of that name,
/// though a longer path, such as `unless.reason`, can go through one.
pub type IncludeRule = Rule<IncludeFields>;

impl IncludeRule {
    /// Whether it matches `record`.
    pub fn matches(&self, record: &Object) -> bool {
        self.fields.matches(record) && !self.is_excepted(|exception| exception.matches(record))
    }
}

/// Which records a source reports, and what of each.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Filter {
    /// The records to report: those matching any rule, or every record without any.
    pub include: Vec<IncludeRule>,

    /// The paths kept in each record reported, each nested as it was; `None` keeps the whole
    /// record.
    pub fields: Option<Vec<FieldPath>>,
}

impl Filter {
    /// Whether `record` matches any rule, or there are none.
    pub fn includes(&self, record: &Object) -> bool {
        self.include.is_empty() || self.include.iter().any(|rule| rule.matches(record))
    }

    /// `record` with just the values at the kept fields, each nested as it was, or the whole
    /// of it without any. A path that's missing, or runs through an array or a scalar, is left
    /// out.
    pub fn cut(&self, record: &Object) -> Object {
        match &self.fields {
            None => record.clone(),
            Some(fields) => {
                let mut kept = Object::new();

                for path in fields {
                    if let Some(value) = path.look_up(record) {
                        insert_nested(&mut kept, path.as_str(), value.clone());
                    }
                }

                kept
            }
        }
    }

    /// `record` cut to the kept fields, if it's included.
    pub fn select(&self, record: &Object) -> Option<Object> {
        self.includes(record).then(|| self.cut(record))
    }
}

/// Puts `value` into `target` at the dotted `path`, creating the objects above it.
fn insert_nested(target: &mut Object, path: &str, value: Value) {
    match path.split_once('.') {
        None => {
            target.insert(path.to_owned(), value);
        }
        Some((key, rest)) => {
            let child = target
                .entry(key.to_owned())
                .or_insert_with(|| Value::Object(Object::new()));

            if let Value::Object(child) = child {
                insert_nested(child, rest, value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(json: &str) -> Object {
        serde_json::from_str(json).unwrap()
    }

    fn filter(include: &str, fields: Option<&[&str]>) -> Filter {
        Filter {
            include: serde_json::from_str(include).unwrap(),
            fields: fields.map(|fields| {
                fields
                    .iter()
                    .map(|field| FieldPath::parse(field).unwrap())
                    .collect()
            }),
        }
    }

    #[test]
    fn includes_matches_a_rule_in_full() {
        let filter = filter(r#"[{"message.role": "assist.*"}]"#, None);

        assert!(filter.includes(&object(r#"{"message": {"role": "assistant"}}"#)));
        assert!(!filter.includes(&object(r#"{"message": {"role": "the assistant"}}"#)));
        assert!(!filter.includes(&object(r#"{"message": "assistant"}"#)));
    }

    #[test]
    fn deserialize_refuses_a_lookahead_saying_so() {
        let error = serde_json::from_str::<IncludeRule>(r#"{"type": "(?!progress).*"}"#)
            .unwrap_err()
            .to_string();

        assert!(error.contains("lookarounds aren't supported"), "{error}");
    }

    #[test]
    fn includes_matches_scalars_as_json_text() {
        let filter = filter(r#"[{"isSidechain": false, "turn": 3}]"#, None);

        assert!(filter.includes(&object(r#"{"isSidechain": false, "turn": 3}"#)));
        assert!(!filter.includes(&object(r#"{"isSidechain": "no", "turn": 3}"#)));
    }

    #[test]
    fn includes_takes_any_rule_or_everything_without_rules() {
        let filter = filter(r#"[{"type": "user"}, {"type": "assistant"}]"#, None);

        assert!(filter.includes(&object(r#"{"type": "assistant"}"#)));
        assert!(Filter::default().includes(&object(r#"{"type": "system"}"#)));
    }

    #[test]
    fn includes_leaves_out_what_an_unless_matches_in_full() {
        let filter = filter(r#"[{"unless": {"type": "heartbeat"}}]"#, None);

        assert!(filter.includes(&object(r#"{"type": "error"}"#)));
        assert!(filter.includes(&object(r#"{"type": "heartbeat_lost"}"#)));
        assert!(!filter.includes(&object(r#"{"type": "heartbeat"}"#)));

        // A record without the field isn't a heartbeat.
        assert!(filter.includes(&object(r#"{"level": "error"}"#)));
    }

    #[test]
    fn includes_leaves_out_what_any_exception_in_a_list_matches() {
        let filter = filter(
            r#"[{"type": "build", "unless": [{"status": "passed"}, {"branch": "tmp/.*", "status": "failed"}]}]"#,
            None,
        );

        assert!(filter.includes(&object(r#"{"type": "build", "status": "failed"}"#)));
        assert!(!filter.includes(&object(r#"{"type": "build", "status": "passed"}"#)));
        assert!(!filter.includes(&object(
            r#"{"type": "build", "status": "failed", "branch": "tmp/retry"}"#
        )));
        assert!(!filter.includes(&object(r#"{"type": "deploy", "status": "failed"}"#)));
    }

    #[test]
    fn includes_leaves_out_a_null_or_empty_value_that_an_unless_names() {
        let filter = filter(r#"[{"unless": [{"owner": null}, {"title": ""}]}]"#, None);

        assert!(!filter.includes(&object(r#"{"owner": null, "title": "Fix the cart"}"#)));
        assert!(!filter.includes(&object(r#"{"owner": "octocat", "title": ""}"#)));
        assert!(filter.includes(&object(r#"{"owner": "octocat", "title": "Fix the cart"}"#)));
    }

    #[test]
    fn includes_takes_a_record_that_one_rule_leaves_out_and_another_matches() {
        let filter = filter(
            r#"[{"unless": {"type": "heartbeat"}}, {"late": true}]"#,
            None,
        );

        assert!(filter.includes(&object(r#"{"type": "heartbeat", "late": true}"#)));
        assert!(!filter.includes(&object(r#"{"type": "heartbeat", "late": false}"#)));
    }

    #[test]
    fn cut_keeps_nested_fields_and_skips_missing_ones() {
        let filter = filter(
            "[]",
            Some(&["message.role", "uuid", "message.content.text"]),
        );

        let cut = filter.cut(&object(
            r#"{"uuid": "a1", "message": {"role": "user", "content": [1]}, "extra": 1}"#,
        ));

        assert_eq!(
            cut,
            object(r#"{"message": {"role": "user"}, "uuid": "a1"}"#)
        );
    }

    /// The error that reading `json` as a rule fails with.
    fn error(json: &str) -> String {
        serde_json::from_str::<IncludeRule>(json)
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn deserialize_refuses_a_pattern_as_an_unless_saying_what_it_takes() {
        let error = error(r#"{"type": "build", "unless": "failed"}"#);

        assert!(
            error.starts_with(
                r#"in the `unless` of {"type":"build","unless":"failed"}: it takes a mapping of fields, or a list of them, not "failed""#
            ),
            "{error}"
        );
    }

    #[test]
    fn deserialize_refuses_an_unless_with_no_field_a_bad_path_or_a_lookahead() {
        let empty = error(r#"{"type": "build", "unless": {}}"#);
        let bad_path = error(r#"{"unless": {"a..b": "x"}}"#);
        let lookahead = error(r#"{"unless": {"type": "(?!heartbeat).*"}}"#);

        assert!(
            empty.contains("an exception needs at least one field"),
            "{empty}"
        );
        assert!(
            bad_path.starts_with("in the `unless` of ") && bad_path.contains("not a field path"),
            "{bad_path}"
        );
        assert!(
            lookahead.starts_with("in the `unless` of ")
                && lookahead.contains("lookarounds aren't supported"),
            "{lookahead}"
        );
    }

    #[test]
    fn deserialize_reads_a_path_through_an_object_called_unless() {
        let filter = filter(r#"[{"unless.reason": "holiday"}]"#, None);

        assert!(filter.includes(&object(r#"{"unless": {"reason": "holiday"}}"#)));
        assert!(!filter.includes(&object(r#"{"unless": {"reason": "weekend"}}"#)));
    }

    #[test]
    fn serialize_writes_the_rule_as_given() {
        let as_given = [
            serde_json::json!({"type": "assistant", "message.stop_reason": "end_turn"}),
            serde_json::json!({"type": "build", "unless": {"status": "passed"}}),
            serde_json::json!({"unless": [{"type": "heartbeat"}, {"type": "progress"}]}),
        ];

        for written in as_given {
            let rule: IncludeRule = serde_json::from_value(written.clone()).unwrap();

            assert_eq!(serde_json::to_value(&rule).unwrap(), written);
        }
    }

    #[test]
    fn deserialize_refuses_an_empty_rule_and_a_bad_path() {
        assert!(serde_json::from_str::<IncludeRule>("{}").is_err());
        assert!(serde_json::from_str::<IncludeRule>(r#"{"a..b": "x"}"#).is_err());
    }
}
