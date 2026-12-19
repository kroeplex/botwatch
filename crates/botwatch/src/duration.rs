//! Durations as a config writes them, such as `500ms`, `5s`, `55m`, `1h` or `3d`.

use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;

/// A duration as a config writes it.
static DURATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(\d+)(?:\.(\d+))?(ms|s|m|h|d)\z").unwrap());

/// The longest `quiet_after`, so that adding it to a time can't overflow.
pub const MAX_QUIET_AFTER: Duration = Duration::from_secs(36_500 * 86_400);

/// The units a duration is written in, largest first, with their size in milliseconds. Days
/// are read but never written, so a config rewritten by a command reads in an older botwatch.
const WRITTEN_UNITS: [(&str, u128); 4] = [("h", 3_600_000), ("m", 60_000), ("s", 1000), ("ms", 1)];

/// Text that isn't a duration such as `5s`.
#[derive(Debug, thiserror::Error)]
pub enum DurationError {
    /// It doesn't read as a duration.
    #[error("not a duration such as 5s or 55m: {0:?}")]
    Malformed(String),

    /// It has a fraction of a millisecond.
    #[error("not a whole number of milliseconds: {0}")]
    Fractional(String),

    /// It's too long to represent.
    #[error("duration too long: {0}")]
    TooLong(String),
}

/// A duration, read and written as a config writes it.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Span(pub Duration);

fn unit_millis(unit: &str) -> u128 {
    match unit {
        "ms" => 1,
        "s" => 1000,
        "m" => 60_000,
        "h" => 3_600_000,
        _ => 86_400_000,
    }
}

/// The milliseconds `whole.fraction` units of `unit_size` milliseconds come to, if whole.
fn to_millis(whole: &str, fraction: &str, unit_size: u128) -> Option<Option<u128>> {
    let whole: u128 = whole.parse().ok()?;
    let scale = 10u128.checked_pow(u32::try_from(fraction.len()).ok()?)?;
    let fraction: u128 = if fraction.is_empty() {
        0
    } else {
        fraction.parse().ok()?
    };
    let numerator = whole
        .checked_mul(scale)?
        .checked_add(fraction)?
        .checked_mul(unit_size)?;

    let millis = if numerator % scale == 0 {
        Some(numerator / scale)
    } else {
        None
    };

    Some(millis)
}

impl FromStr for Span {
    type Err = DurationError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let captures = DURATION
            .captures(text)
            .ok_or_else(|| DurationError::Malformed(text.to_owned()))?;

        let fraction = captures.get(2).map_or("", |fraction| fraction.as_str());
        let millis = to_millis(&captures[1], fraction, unit_millis(&captures[3]))
            .ok_or_else(|| DurationError::TooLong(text.to_owned()))?
            .ok_or_else(|| DurationError::Fractional(text.to_owned()))?;

        let millis = u64::try_from(millis).map_err(|_| DurationError::TooLong(text.to_owned()))?;

        Ok(Self(Duration::from_millis(millis)))
    }
}

impl fmt::Display for Span {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let millis = self.0.as_millis();

        let (unit, size) = WRITTEN_UNITS
            .into_iter()
            .find(|(_unit, size)| millis.is_multiple_of(*size))
            .unwrap_or(("ms", 1));

        if millis == 0 {
            formatter.write_str("0s")
        } else {
            write!(formatter, "{}{unit}", millis / size)
        }
    }
}

impl Serialize for Span {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Span {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;

        text.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(text: &str) -> Duration {
        text.parse::<Span>().unwrap().0
    }

    #[test]
    fn from_str_reads_every_unit() {
        assert_eq!(span("500ms"), Duration::from_millis(500));
        assert_eq!(span("5s"), Duration::from_secs(5));
        assert_eq!(span("55m"), Duration::from_secs(55 * 60));
        assert_eq!(span("1h"), Duration::from_secs(3600));
        assert_eq!(span("3d"), Duration::from_secs(3 * 86_400));
        assert_eq!(span("1.5s"), Duration::from_millis(1500));
    }

    #[test]
    fn from_str_refuses_fractions_of_a_millisecond_and_junk() {
        assert!(matches!(
            "0.0005s".parse::<Span>(),
            Err(DurationError::Fractional(_))
        ));
        assert!(matches!(
            "5 s".parse::<Span>(),
            Err(DurationError::Malformed(_))
        ));
        assert!(matches!(
            "-5s".parse::<Span>(),
            Err(DurationError::Malformed(_))
        ));
    }

    #[test]
    fn display_writes_the_largest_unit_up_to_hours() {
        assert_eq!(Span(Duration::from_secs(3 * 86_400)).to_string(), "72h");
        assert_eq!(Span(Duration::from_secs(90)).to_string(), "90s");
        assert_eq!(Span(Duration::from_millis(1500)).to_string(), "1500ms");
        assert_eq!(Span(Duration::ZERO).to_string(), "0s");
    }
}
