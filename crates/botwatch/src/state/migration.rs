//! The migration from 0.x: a state file 0.x wrote, which has no `version`, read by YAML 1.1's
//! rules, as 0.x's PyYAML wrote it, so that a scalar 0.x writes plain, such as a command id
//! `2e5`, reads as the text it was. A run saves what it reads in 1.0's form, keeping the 0.x
//! file beside it, for 0.x to pick up from where it left off.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;
use serde_json::Map;
use serde_json::Number;
use serde_json::Value;
use yaml_rust2::Event;
use yaml_rust2::parser::MarkedEventReceiver;
use yaml_rust2::parser::Parser;
use yaml_rust2::scanner::Marker;
use yaml_rust2::scanner::TScalarStyle;

use crate::files;
use crate::quiet::Activity;
use crate::state::Buffered;
use crate::state::StateFile;

/// What a migrated 0.x state file is kept under: its own name, then this.
const KEPT_SUFFIX: &str = ".0x";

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

/// A state file 0.x wrote that couldn't be read.
#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    /// It isn't YAML.
    #[error(transparent)]
    Scan(#[from] yaml_rust2::ScanError),

    /// It's YAML, but uses what 0.x never writes, such as a key that isn't a scalar.
    #[error("{0}")]
    Unsupported(String),

    /// It isn't a state file.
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
fn parse(text: &str) -> Result<Value, MigrationError> {
    let mut builder = Builder::default();
    Parser::new_from_str(text).load(&mut builder, false)?;

    match builder.error {
        Some(error) => Err(MigrationError::Unsupported(error)),
        None => Ok(builder.root.unwrap_or(Value::Null)),
    }
}

/// What 0.x wrote in a state file. Nothing adds to that any more, so a file with another field
/// is something else, which a run mustn't replace.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ZeroX {
    #[serde(default)]
    sources: BTreeMap<String, Value>,

    #[serde(default)]
    active: BTreeMap<String, Activity>,

    #[serde(default)]
    buffer: Vec<Buffered>,

    #[serde(default)]
    next_seq: Option<u64>,

    #[serde(default)]
    generation: Option<String>,
}

/// The state a state file 0.x wrote holds: each source's stored state, configured or not,
/// when each was last active, and the buffer, each event with its `seq`, id and `replayed`
/// mark, and `next_seq`.
pub fn read(text: &str) -> Result<StateFile, MigrationError> {
    let written: ZeroX = serde_json::from_value(parse(text)?)?;

    Ok(StateFile {
        sources: written.sources,
        active: written.active,
        buffer: written.buffer,
        next_seq: written.next_seq,
        generation: written.generation,
        ..StateFile::default()
    })
}

/// Where the 0.x state file at `path` is kept once a run has migrated it: beside it, with
/// `.0x` after its name, such as `state.yaml.0x`.
pub fn kept_path(path: &Path) -> PathBuf {
    files::suffixed(path, KEPT_SUFFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A state file as botwatch 0.x writes it, from 0.x's own runs of two command sources, a
    /// `json` poll whose ids include `2e5` and a text poll, with a Slack top level, a thread
    /// that's no longer configured and a GitHub pull request beside them.
    const ZERO_X_STATE: &str = r#"sources:
  command:ids:
    type: command
    command: 91aceb2e2ced1343
    ids:
    - 2e5
    - a1
    changes: 1
  command:ci-status:
    type: command
    command: eca20d3364c075bc
    output: 732d70299971d7289cf19414bcb69669d95cd5125d286b965163e24bab8caafc
    changes: 2
  slack:C0123456789:
    type: slack
    after: '1785600120.000300'
    reported:
      '1785600120.000300': null
      '1785600060.000200': '1785600090.000000'
    threads:
      '1785600000.000100': '1785600100.000400'
  slack:C0123456789/1785600060.000200:
    type: slack
    after: '1785600110.000500'
  github:octo-org/octo-repo#26:
    type: github
    after: '2026-08-01T16:00:00.000Z'
    seen:
      comment-1001: '2026-08-01T16:00:30.000Z'
    head: 4d88fab44cdf154e2b1a0f6a3c9b7e5d1f2a3b4c
    head_changes: 1
    checks: null
    checks_reports: 0
active:
  command:ids:
    at: '2026-12-20T07:21:04.254Z'
  command:ci-status:
    at: '2026-12-20T07:21:06.082Z'
buffer:
- seq: 1797751264238
  source: command:ids
  replayed: true
  event:
    type: command.record
    id: 1:2e5
    time: '2026-12-20T07:21:04.250Z'
    record:
      id: 2e5
- seq: 1797751264239
  source: command:ids
  replayed: true
  event:
    type: command.record
    id: 1:a1
    time: '2026-12-20T07:21:04.250Z'
    record:
      id: a1
- seq: 1797751264240
  source: command:ci-status
  replayed: true
  event:
    type: command.changed
    id: changed:1
    time: '2026-12-20T07:21:04.264Z'
    output: in_progress
- seq: 1797751264241
  source: command:ci-status
  event:
    type: command.changed
    id: changed:2
    time: '2026-12-20T07:21:06.081Z'
    output: completed success
next_seq: 1797751264242
generation: e9b8a2f08725653b
"#;

    #[test]
    fn parse_resolves_plain_scalars_by_yaml_1_1() {
        let value = parse(
            "[no, yes, On, 0777, 1_000, 1e3, 2e5, 1.5, '1:30', 1:30, ~, 2026-08-01T16:00:00Z, '0777']",
        )
        .unwrap();

        let expected = serde_json::json!([
            false,
            true,
            true,
            511,
            1000,
            "1e3",
            "2e5",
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
    fn parse_reads_keys_as_text_and_follows_aliases() {
        let value = parse("base: &base {poll_interval: 5s}\nno: *base\n").unwrap();

        assert_eq!(value["no"]["poll_interval"], "5s");
    }

    #[test]
    fn read_carries_every_stored_state_and_the_buffer() {
        let state = read(ZERO_X_STATE).unwrap();

        let keys: Vec<&str> = state.sources.keys().map(String::as_str).collect();
        let buffered: Vec<(u64, &str, bool)> = state
            .buffer
            .iter()
            .map(|entry| {
                let id = entry.event["id"].as_str().unwrap_or_default();

                (entry.seq, id, entry.replayed)
            })
            .collect();

        assert_eq!(
            keys,
            [
                "command:ci-status",
                "command:ids",
                "github:octo-org/octo-repo#26",
                "slack:C0123456789",
                "slack:C0123456789/1785600060.000200",
            ]
        );
        assert_eq!(
            state.sources["command:ids"]["ids"],
            serde_json::json!(["2e5", "a1"])
        );
        assert_eq!(
            state.sources["slack:C0123456789/1785600060.000200"]["after"],
            "1785600110.000500"
        );
        assert_eq!(
            buffered,
            [
                (1_797_751_264_238, "1:2e5", true),
                (1_797_751_264_239, "1:a1", true),
                (1_797_751_264_240, "changed:1", true),
                (1_797_751_264_241, "changed:2", false),
            ]
        );
        assert_eq!(state.buffer[0].event["record"]["id"], "2e5");
        assert_eq!(state.active.len(), 2);
        assert_eq!(state.next_seq, Some(1_797_751_264_242));
        assert_eq!(state.generation.as_deref(), Some("e9b8a2f08725653b"));
    }

    #[test]
    fn read_refuses_what_isnt_a_state_file() {
        let unknown = read("sources: {}\nlinger: 5s\n");
        let complex_key = read("? [a, b]\n: c\n");

        assert!(matches!(unknown, Err(MigrationError::Shape(_))));
        assert!(matches!(complex_key, Err(MigrationError::Unsupported(_))));
    }

    #[test]
    fn kept_path_adds_0x_to_the_name() {
        assert_eq!(
            kept_path(Path::new("/home/me/.botwatch/state.yaml")),
            Path::new("/home/me/.botwatch/state.yaml.0x")
        );
    }
}
