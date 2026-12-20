//! Integers and booleans read as 0.x read them, through pydantic's lax mode, so that a file
//! means what it did there: a whole float, a boolean, or text such as `"26"`, `" 1_000 "` or
//! `"26.0"` reads as the integer it names, and `0` or `1`, or text such as `yes`, `off` or
//! `T`, as a boolean. Use them as `#[serde(deserialize_with = "lax::integer")]`.

use std::fmt;

use serde::Deserializer;
use serde::de::Error;
use serde::de::Unexpected;
use serde::de::Visitor;

/// `value` as an integer, if it's a whole number.
fn whole(value: f64) -> Option<i128> {
    let is_whole = value.is_finite() && value.fract() == 0.0 && value.abs() < 1e38;

    is_whole.then_some(value as i128)
}

/// Whether `digits` are decimal digits, with single underscores between them, as Python's
/// `int` reads them.
fn is_digits(digits: &str) -> bool {
    !digits.is_empty()
        && digits
            .split('_')
            .all(|group| !group.is_empty() && group.chars().all(|digit| digit.is_ascii_digit()))
}

/// The integer `text` names, as pydantic reads one: around any whitespace, with a sign, and
/// with single underscores between its digits, and optionally a `.` and zeros after them.
fn parse(text: &str) -> Option<i128> {
    let text = text.trim();

    let integral = match text.split_once('.') {
        Some((integral, zeros)) if !zeros.is_empty() && zeros.bytes().all(|zero| zero == b'0') => {
            integral
        }
        _ => text,
    };

    let digits = integral.strip_prefix(['+', '-']).unwrap_or(integral);

    is_digits(digits)
        .then(|| integral.replace('_', "").parse().ok())
        .flatten()
}

struct Integer;

impl Visitor<'_> for Integer {
    type Value = i128;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an integer")
    }

    fn visit_bool<E: Error>(self, value: bool) -> Result<i128, E> {
        Ok(i128::from(value))
    }

    fn visit_i64<E: Error>(self, value: i64) -> Result<i128, E> {
        Ok(i128::from(value))
    }

    fn visit_u64<E: Error>(self, value: u64) -> Result<i128, E> {
        Ok(i128::from(value))
    }

    fn visit_f64<E: Error>(self, value: f64) -> Result<i128, E> {
        whole(value).ok_or_else(|| E::invalid_value(Unexpected::Float(value), &self))
    }

    fn visit_str<E: Error>(self, value: &str) -> Result<i128, E> {
        parse(value).ok_or_else(|| E::invalid_value(Unexpected::Str(value), &self))
    }
}

/// An integer of type `T`, read as 0.x read one.
pub fn integer<'de, D: Deserializer<'de>, T: TryFrom<i128>>(
    deserializer: D,
) -> Result<T, D::Error> {
    let value = deserializer.deserialize_any(Integer)?;

    T::try_from(value).map_err(|_| D::Error::custom(format!("integer out of range: {value}")))
}

/// Text that pydantic reads as `true`, in any case.
const TRUE_TEXTS: [&str; 6] = ["1", "on", "t", "true", "y", "yes"];

/// Text that pydantic reads as `false`, in any case.
const FALSE_TEXTS: [&str; 6] = ["0", "off", "f", "false", "n", "no"];

/// The boolean `text` names, as pydantic reads one: in any case, without whitespace around it.
fn parse_boolean(text: &str) -> Option<bool> {
    let lower = text.to_ascii_lowercase();

    if TRUE_TEXTS.contains(&lower.as_str()) {
        Some(true)
    } else if FALSE_TEXTS.contains(&lower.as_str()) {
        Some(false)
    } else {
        None
    }
}

struct Boolean;

impl Visitor<'_> for Boolean {
    type Value = bool;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a boolean such as true or false")
    }

    fn visit_bool<E: Error>(self, value: bool) -> Result<bool, E> {
        Ok(value)
    }

    fn visit_i64<E: Error>(self, value: i64) -> Result<bool, E> {
        match value {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(E::invalid_value(Unexpected::Signed(value), &self)),
        }
    }

    fn visit_u64<E: Error>(self, value: u64) -> Result<bool, E> {
        match value {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(E::invalid_value(Unexpected::Unsigned(value), &self)),
        }
    }

    fn visit_f64<E: Error>(self, value: f64) -> Result<bool, E> {
        match whole(value) {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(E::invalid_value(Unexpected::Float(value), &self)),
        }
    }

    fn visit_str<E: Error>(self, value: &str) -> Result<bool, E> {
        parse_boolean(value).ok_or_else(|| E::invalid_value(Unexpected::Str(value), &self))
    }
}

/// A boolean, read as 0.x read one.
pub fn boolean<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    deserializer.deserialize_any(Boolean)
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    struct Pull {
        #[serde(deserialize_with = "integer")]
        pull: u64,
    }

    fn pull(json: serde_json::Value) -> Result<u64, serde_json::Error> {
        serde_json::from_value::<Pull>(serde_json::json!({"pull": json})).map(|pull| pull.pull)
    }

    #[derive(Debug, Deserialize)]
    struct Discovering {
        #[serde(deserialize_with = "boolean")]
        discover_threads: bool,
    }

    fn discover_threads(json: serde_json::Value) -> Result<bool, serde_json::Error> {
        serde_json::from_value::<Discovering>(serde_json::json!({"discover_threads": json}))
            .map(|discovering| discovering.discover_threads)
    }

    #[test]
    fn integer_reads_what_pydantic_reads() {
        let read: Vec<u64> = [
            serde_json::json!(26),
            serde_json::json!(26.0),
            serde_json::json!("26"),
            serde_json::json!(" 26 "),
            serde_json::json!("+26"),
            serde_json::json!("2_6"),
            serde_json::json!("26.0"),
            serde_json::json!("2_6.00"),
        ]
        .into_iter()
        .map(|json| pull(json).unwrap())
        .collect();

        assert_eq!(read, vec![26; 8]);
        assert_eq!(pull(serde_json::json!(true)).unwrap(), 1);
    }

    #[test]
    fn integer_refuses_what_pydantic_refuses() {
        for json in [
            serde_json::json!(26.5),
            serde_json::json!("0x1a"),
            serde_json::json!("2__6"),
            serde_json::json!("twenty-six"),
            serde_json::json!("2.6e1"),
            serde_json::json!("26."),
            serde_json::json!("26.5"),
            serde_json::json!(-26),
            serde_json::json!(null),
        ] {
            assert!(pull(json.clone()).is_err(), "{json} read");
        }
    }

    #[test]
    fn boolean_reads_what_pydantic_reads() {
        let read: Vec<bool> = [
            serde_json::json!(true),
            serde_json::json!(1),
            serde_json::json!(1.0),
            serde_json::json!("Yes"),
            serde_json::json!("on"),
            serde_json::json!("T"),
            serde_json::json!(false),
            serde_json::json!(0),
            serde_json::json!("OFF"),
            serde_json::json!("n"),
        ]
        .into_iter()
        .map(|json| discover_threads(json).unwrap())
        .collect();

        assert_eq!(
            read,
            [
                true, true, true, true, true, true, false, false, false, false
            ]
        );
    }

    #[test]
    fn boolean_refuses_what_pydantic_refuses() {
        for json in [
            serde_json::json!(2),
            serde_json::json!(1.5),
            serde_json::json!(" yes "),
            serde_json::json!(""),
            serde_json::json!("none"),
            serde_json::json!(null),
        ] {
            assert!(discover_threads(json.clone()).is_err(), "{json} read");
        }
    }
}
