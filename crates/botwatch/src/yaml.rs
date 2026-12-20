//! YAML as botwatch reads and writes its config and state file: YAML 1.2, through
//! `serde_norway`, by way of a JSON value, so that a setting reads only a value of its own
//! type. `yes`, `off`, `0777` and `1_000` are strings, and `1e3` is a float. A config's merge
//! keys, `<<`, are applied; a state file's records keep a `<<` key as it is.

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// YAML that couldn't be read or written.
#[derive(Debug, thiserror::Error)]
pub enum YamlError {
    /// It isn't YAML, or a config's YAML uses what botwatch doesn't read, such as a key that
    /// isn't a string or a merge key on what isn't a mapping.
    #[error(transparent)]
    Syntax(#[from] serde_norway::Error),

    /// It doesn't fit what was read from it.
    #[error(transparent)]
    Shape(#[from] serde_json::Error),
}

/// A YAML document as a JSON value; `null` for an empty one.
pub fn parse(text: &str) -> Result<Value, YamlError> {
    Ok(serde_norway::from_str(text)?)
}

/// A YAML document read as `T`.
pub fn from_str<T: DeserializeOwned>(text: &str) -> Result<T, YamlError> {
    Ok(serde_json::from_value(parse(text)?)?)
}

/// A hand-written YAML document, such as a config, as a JSON value, with its merge keys,
/// `<<`, applied, so that a mapping can take settings from an anchored one; `null` for an
/// empty one. Each mapping key is a string.
pub fn parse_merged(text: &str) -> Result<Value, YamlError> {
    let mut document: serde_norway::Value = serde_norway::from_str(text)?;
    document.apply_merge()?;

    Ok(serde_norway::from_value(document)?)
}

/// `value` as a YAML document in block style, each string quoted where YAML 1.2 would read
/// it as another type.
pub fn to_string<T: Serialize>(value: &T) -> Result<String, YamlError> {
    let value = serde_json::to_value(value)?;

    Ok(serde_norway::to_string(&value)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_resolves_plain_scalars_by_yaml_1_2() {
        let value =
            parse("[no, yes, On, 0777, 1_000, 1e3, 1.5, 1:30, 0o17, ~, true, '26']").unwrap();

        let expected = serde_json::json!([
            "no", "yes", "On", "0777", "1_000", 1000.0, 1.5, "1:30", 15, null, true, "26"
        ]);
        assert_eq!(value, expected);
    }

    #[test]
    fn parse_reads_keys_as_text_and_follows_aliases() {
        let value = parse("base: &base {poll_interval: 5s}\nno: *base\n1: one\n").unwrap();

        assert_eq!(value["no"]["poll_interval"], "5s");
        assert_eq!(value["1"], "one");
    }

    #[test]
    fn parse_merged_applies_merge_keys_with_the_mappings_own_settings_first() {
        let value = parse_merged(
            "common: &common {poll_interval: 5s, delay: 1m}\nsources:\n  - <<: *common\n    type: file\n    delay: 2m\n",
        )
        .unwrap();

        assert_eq!(
            value["sources"][0],
            serde_json::json!({"type": "file", "poll_interval": "5s", "delay": "2m"})
        );
        assert_eq!(parse_merged("").unwrap(), Value::Null);
    }

    #[test]
    fn parse_merged_refuses_a_key_that_isnt_a_string_and_a_merge_of_a_scalar() {
        assert!(parse_merged("{1: one}").is_err());
        assert!(parse_merged("{<<: 3}").is_err());
    }

    #[test]
    fn parse_keeps_a_merge_key_as_a_key() {
        let value = parse("record: {<<: shifted}\n").unwrap();

        assert_eq!(value["record"]["<<"], "shifted");
    }

    #[test]
    fn parse_takes_an_empty_document_as_null() {
        assert_eq!(parse("").unwrap(), Value::Null);
        assert_eq!(parse("# nothing yet\n").unwrap(), Value::Null);
    }

    #[test]
    fn from_str_refuses_a_value_of_another_type() {
        let parsed: Result<u64, YamlError> = from_str("'26'");

        assert!(matches!(parsed, Err(YamlError::Shape(_))));
    }

    #[test]
    fn to_string_quotes_what_yaml_1_2_would_read_as_another_type() {
        let value = serde_json::json!({
            "sources": {"file:/home/me/session.jsonl": {"offset": 49, "start_hash": "4d88fab44cdf154e"}},
            "buffer": [{"seq": 1785600200041_u64, "event": {"id": "2e5", "time": "2026-08-01T16:00:00.000Z", "answer": "yes", "text": "a: b\n\u{7f}"}}],
            "empty": [],
            "ratio": 1e100,
        });

        let text = to_string(&value).unwrap();

        assert_eq!(parse(&text).unwrap(), value);
        assert!(text.contains("file:/home/me/session.jsonl:\n"));
        assert!(text.contains("id: '2e5'"));
        assert!(text.contains("answer: yes"));
    }
}
