//! YAML as botwatch reads and writes its config and state file. It reads every plain scalar
//! by YAML 1.1's rules, from the parser's events, before any field sees it, as 0.x does: `no`
//! is `false`, `0777` is 511, `1_000` is 1000 and `1e3` is text. It writes in block style,
//! quoting each string that YAML 1.1 or 1.2 would read as another type, so either reads it
//! back unchanged.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Map;
use serde_json::Number;
use serde_json::Value;
use yaml_rust2::Event;
use yaml_rust2::parser::MarkedEventReceiver;
use yaml_rust2::parser::Parser;
use yaml_rust2::scanner::Marker;
use yaml_rust2::scanner::TScalarStyle;

/// A YAML 1.1 boolean, as PyYAML resolves one.
static BOOL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\A(?:yes|Yes|YES|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF)\z",
    )
    .unwrap()
});

/// A YAML 1.1 integer: binary, octal with a leading zero, decimal, hex or sexagesimal.
static INT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\A(?:[-+]?0b[0-1_]+|[-+]?0[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+)\z",
    )
    .unwrap()
});

/// A YAML 1.1 float, which needs a dot, or is infinite or not a number.
static FLOAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\A(?:[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))\z",
    )
    .unwrap()
});

/// A YAML 1.1 null.
static NULL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A(?:~|null|Null|NULL|)\z").unwrap());

/// A YAML 1.1 timestamp, which 0.x reads as a time rather than text.
static TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\A(?:[0-9]{4}-[0-9]{1,2}-[0-9]{1,2}(?:(?:[Tt]|[ \t]+)[0-9]{1,2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]*)?(?:[ \t]*(?:Z|[-+][0-9]{1,2}(?::[0-9]{2})?))?)?)\z",
    )
    .unwrap()
});

/// A string safe to write plain: it starts with a letter, `_`, `/` or `.`, and holds no
/// space, no `#`, and no `:` before a space or at its end.
static PLAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[A-Za-z_/.][A-Za-z0-9_./@+=-]*(?::[A-Za-z0-9_./@+=-]+)*\z").unwrap()
});

/// YAML that couldn't be read.
#[derive(Debug, thiserror::Error)]
pub enum YamlError {
    /// It isn't YAML.
    #[error(transparent)]
    Scan(#[from] yaml_rust2::ScanError),

    /// It's YAML, but uses what botwatch doesn't read, such as a key that isn't a scalar.
    #[error("{0}")]
    Unsupported(String),

    /// It doesn't fit what was read from it.
    #[error(transparent)]
    Shape(#[from] serde_json::Error),
}

/// The integer a YAML 1.1 integer's text stands for, as PyYAML constructs it.
fn to_int(text: &str) -> Option<i64> {
    let digits = text.replace('_', "");
    let (sign, digits) = match digits.strip_prefix('-') {
        Some(rest) => (-1, rest.to_owned()),
        None => (1, digits.trim_start_matches('+').to_owned()),
    };

    let magnitude = if digits == "0" {
        Some(0)
    } else if let Some(binary) = digits.strip_prefix("0b") {
        i64::from_str_radix(binary, 2).ok()
    } else if let Some(hex) = digits.strip_prefix("0x") {
        i64::from_str_radix(hex, 16).ok()
    } else if let Some(octal) = digits.strip_prefix('0') {
        i64::from_str_radix(octal, 8).ok()
    } else if digits.contains(':') {
        digits.split(':').try_fold(0i64, |total, part| {
            total
                .checked_mul(60)?
                .checked_add(part.parse::<i64>().ok()?)
        })
    } else {
        digits.parse().ok()
    };

    magnitude.map(|magnitude| sign * magnitude)
}

/// The float a YAML 1.1 float's text stands for, or `None` for one JSON can't hold, such as
/// an infinity.
fn to_float(text: &str) -> Option<f64> {
    let digits = text.replace('_', "").to_lowercase();

    let value = if digits.contains(':') {
        let (sign, rest) = match digits.strip_prefix('-') {
            Some(rest) => (-1.0, rest),
            None => (1.0, digits.trim_start_matches('+')),
        };

        rest.split(':')
            .try_fold(0.0, |total, part| {
                Some(total * 60.0 + part.parse::<f64>().ok()?)
            })
            .map(|value| sign * value)
    } else {
        digits.parse::<f64>().ok()
    };

    value.filter(|value| value.is_finite())
}

/// A plain scalar resolved by YAML 1.1's rules. A timestamp stays text, which a time field
/// parses.
fn resolve(text: &str) -> Value {
    if NULL.is_match(text) {
        Value::Null
    } else if BOOL.is_match(text) {
        Value::Bool(
            matches!(text.chars().next(), Some('y' | 'Y' | 't' | 'T'))
                || text.eq_ignore_ascii_case("on"),
        )
    } else if let Some(int) = INT.is_match(text).then(|| to_int(text)).flatten() {
        Value::Number(int.into())
    } else if let Some(number) = FLOAT
        .is_match(text)
        .then(|| to_float(text).and_then(Number::from_f64))
        .flatten()
    {
        Value::Number(number)
    } else {
        Value::String(text.to_owned())
    }
}

/// A collection being read, with the anchor it's to be kept under.
enum Frame {
    Sequence(Vec<Value>, usize),
    Mapping(Map<String, Value>, Option<String>, usize),
}

/// Builds a JSON value from a YAML document's events.
#[derive(Default)]
struct Builder {
    stack: Vec<Frame>,
    anchors: BTreeMap<usize, Value>,
    root: Option<Value>,
    error: Option<String>,
}

impl Builder {
    /// Adds a finished value to the collection being read, or makes it the document.
    fn add(&mut self, value: Value) {
        match self.stack.last_mut() {
            None => self.root = Some(value),
            Some(Frame::Sequence(items, _anchor)) => items.push(value),
            Some(Frame::Mapping(map, key, _anchor)) => match key.take() {
                Some(key) => {
                    map.insert(key, value);
                }
                None => match value {
                    Value::String(text) => *key = Some(text),
                    Value::Null => *key = Some(String::new()),
                    Value::Bool(_) | Value::Number(_) => *key = Some(value.to_string()),
                    Value::Array(_) | Value::Object(_) => {
                        self.error = Some("a mapping key is a scalar".to_owned());
                    }
                },
            },
        }
    }

    /// Whether the next scalar is a mapping's key, which is read as its text.
    fn is_key_next(&self) -> bool {
        matches!(self.stack.last(), Some(Frame::Mapping(_, None, _)))
    }

    fn keep(&mut self, anchor: usize, value: &Value) {
        if anchor != 0 {
            self.anchors.insert(anchor, value.clone());
        }
    }
}

impl MarkedEventReceiver for Builder {
    fn on_event(&mut self, event: Event, _mark: Marker) {
        match event {
            Event::Scalar(text, style, anchor, tag) => {
                let is_text = style != TScalarStyle::Plain
                    || self.is_key_next()
                    || tag.is_some_and(|tag| tag.suffix == "str");

                let value = if is_text {
                    Value::String(text)
                } else {
                    resolve(&text)
                };

                self.keep(anchor, &value);
                self.add(value);
            }
            Event::SequenceStart(anchor, _tag) => {
                self.stack.push(Frame::Sequence(Vec::new(), anchor))
            }
            Event::MappingStart(anchor, _tag) => {
                self.stack.push(Frame::Mapping(Map::new(), None, anchor));
            }
            Event::SequenceEnd | Event::MappingEnd => {
                let (value, anchor) = match self.stack.pop() {
                    Some(Frame::Sequence(items, anchor)) => (Value::Array(items), anchor),
                    Some(Frame::Mapping(map, _key, anchor)) => (Value::Object(map), anchor),
                    None => (Value::Null, 0),
                };

                self.keep(anchor, &value);
                self.add(value);
            }
            Event::Alias(anchor) => {
                let value = self.anchors.get(&anchor).cloned().unwrap_or(Value::Null);
                self.add(value);
            }
            Event::Nothing
            | Event::StreamStart
            | Event::StreamEnd
            | Event::DocumentStart
            | Event::DocumentEnd => {}
        }
    }
}

/// A YAML document as a JSON value, each plain scalar resolved by YAML 1.1's rules; `null`
/// for an empty one.
pub fn parse(text: &str) -> Result<Value, YamlError> {
    let mut builder = Builder::default();
    Parser::new_from_str(text).load(&mut builder, false)?;

    match builder.error {
        Some(error) => Err(YamlError::Unsupported(error)),
        None => Ok(builder.root.unwrap_or(Value::Null)),
    }
}

/// A YAML document read as `T`.
pub fn from_str<T: DeserializeOwned>(text: &str) -> Result<T, YamlError> {
    Ok(serde_json::from_value(parse(text)?)?)
}

/// Whether `character` is one YAML can hold unescaped.
fn is_printable(character: char) -> bool {
    matches!(character, '\t' | '\n' | '\r' | ' '..='~' | '\u{85}' | '\u{a0}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..)
}

/// `text` as a double-quoted scalar, escaping what YAML can't hold as it is.
fn quote(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');

    for character in text.chars() {
        match character {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\t' => quoted.push_str("\\t"),
            '\r' => quoted.push_str("\\r"),
            ' '..='~' => quoted.push(character),
            _ if is_printable(character) && character != '\u{85}' => quoted.push(character),
            _ if u32::from(character) <= 0xffff => {
                quoted.push_str(&format!("\\u{:04x}", u32::from(character)));
            }
            _ => quoted.push_str(&format!("\\U{:08x}", u32::from(character))),
        }
    }

    quoted.push('"');

    quoted
}

/// Whether `text` would read back as itself written plain, in YAML 1.1 and 1.2 alike.
fn is_plain(text: &str) -> bool {
    PLAIN.is_match(text)
        && resolve(text) == Value::String(text.to_owned())
        && !TIMESTAMP.is_match(text)
        && !FLOAT.is_match(text)
        && !matches!(text, "y" | "Y" | "n" | "N" | "=" | "<<")
}

/// A number as YAML 1.1 reads it back: a float with a dot and a signed exponent.
fn number_text(number: &Number) -> String {
    let text = number.to_string();

    match (number.is_f64(), text.split_once('e')) {
        (true, Some((mantissa, exponent))) if !mantissa.contains('.') => {
            let exponent = exponent.trim_start_matches('+');
            let sign = if exponent.starts_with('-') { "" } else { "+" };

            format!("{mantissa}.0e{sign}{exponent}")
        }
        _ => text,
    }
}

/// A scalar, or an empty collection, as it's written on one line.
fn inline(value: &Value) -> Option<String> {
    match value {
        Value::Null => Some("null".to_owned()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Number(number) => Some(number_text(number)),
        Value::String(text) if is_plain(text) => Some(text.clone()),
        Value::String(text) => Some(quote(text)),
        Value::Array(items) if items.is_empty() => Some("[]".to_owned()),
        Value::Object(map) if map.is_empty() => Some("{}".to_owned()),
        Value::Array(_) | Value::Object(_) => None,
    }
}

/// Writes `map`'s entries at `indent`, the first on the line already begun when `is_begun`.
fn write_map(out: &mut String, map: &Map<String, Value>, indent: usize, mut is_begun: bool) {
    for (key, value) in map {
        if !is_begun {
            out.push_str(&" ".repeat(indent));
        }

        is_begun = false;

        let key = inline(&Value::String(key.clone())).unwrap_or_default();

        match (inline(value), value) {
            (Some(text), _) => out.push_str(&format!("{key}: {text}\n")),
            (None, Value::Array(items)) => {
                out.push_str(&format!("{key}:\n"));
                write_sequence(out, items, indent);
            }
            (None, Value::Object(inner)) => {
                out.push_str(&format!("{key}:\n"));
                write_map(out, inner, indent + 2, false);
            }
            (None, _) => {}
        }
    }
}

/// Writes `items` at `indent`, each after a `- `.
fn write_sequence(out: &mut String, items: &[Value], indent: usize) {
    for item in items {
        out.push_str(&" ".repeat(indent));
        out.push_str("- ");

        match (inline(item), item) {
            (Some(text), _) => out.push_str(&format!("{text}\n")),
            (None, Value::Object(map)) => write_map(out, map, indent + 2, true),
            (None, Value::Array(inner)) => {
                out.push('\n');
                write_sequence(out, inner, indent + 2);
            }
            (None, _) => {}
        }
    }
}

/// `value` as a YAML document in block style.
pub fn to_string<T: Serialize>(value: &T) -> Result<String, YamlError> {
    let value = serde_json::to_value(value)?;
    let mut out = String::new();

    match &value {
        Value::Object(map) if !map.is_empty() => write_map(&mut out, map, 0, false),
        Value::Array(items) if !items.is_empty() => write_sequence(&mut out, items, 0),
        scalar => {
            out.push_str(&inline(scalar).unwrap_or_default());
            out.push('\n');
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_resolves_plain_scalars_by_yaml_1_1() {
        let value = parse(
            "[no, yes, On, 0777, 1_000, 1e3, 1.5, '1:30', 1:30, ~, 2026-08-01T16:00:00Z, '0777']",
        )
        .unwrap();

        let expected = serde_json::json!([
            false,
            true,
            true,
            511,
            1000,
            "1e3",
            1.5,
            "1:30",
            90,
            null,
            "2026-08-01T16:00:00Z",
            "0777"
        ]);
        assert_eq!(value, expected);
    }

    #[test]
    fn is_plain_refuses_infinities_and_nans() {
        for text in [".inf", "-.Inf", "+.INF", ".nan", ".NaN", ".NAN"] {
            assert!(!is_plain(text), "{text}");
        }
    }

    #[test]
    fn parse_reads_keys_as_text_and_follows_aliases() {
        let value = parse("base: &base {poll_interval: 5s}\nno: *base\n").unwrap();

        assert_eq!(value["no"]["poll_interval"], "5s");
    }

    #[test]
    fn parse_takes_an_empty_document_as_null() {
        assert_eq!(parse("").unwrap(), Value::Null);
    }

    #[test]
    fn to_string_quotes_what_yaml_1_1_would_read_as_another_type() {
        let value = serde_json::json!({
            "sources": {"file:/home/me/session.jsonl": {"offset": 49, "start_hash": "4d88fab44cdf154e"}},
            "buffer": [{"seq": 1785600200041_u64, "event": {"id": "1:30", "time": "2026-08-01T16:00:00.000Z", "answer": "yes", "text": "a: b\n\u{7f}"}}],
            "empty": [],
            "ratio": 1e100,
        });

        let text = to_string(&value).unwrap();

        assert_eq!(parse(&text).unwrap(), value);
        assert!(text.contains("file:/home/me/session.jsonl:\n"));
        assert!(text.contains("id: \"1:30\""));
        assert!(text.contains("answer: \"yes\""));
        assert!(text.contains("ratio: 1.0e+100"));
    }
}
