//! Slack message timestamps, such as `1785600000.000200`: seconds and microseconds since the
//! epoch. Within a conversation a `ts` is a message's ID, and its fixed width makes string
//! order time order.

use std::fmt;
use std::sync::LazyLock;

use chrono::DateTime;
use regex::Regex;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;

use crate::time::Time;

/// A `ts` as Slack writes it.
static TS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[0-9]{10}\.[0-9]{6}\z").unwrap());

/// How many microseconds a second has.
const MICROS: u64 = 1_000_000;

/// Text that isn't a Slack `ts`.
#[derive(Debug, thiserror::Error)]
#[error("not a Slack ts such as 1785600000.000200: {0:?}")]
pub struct TsError(String);

/// A Slack message timestamp, kept as microseconds since the epoch.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Ts(u64);

impl Ts {
    /// Before every message.
    pub const EPOCH: Self = Self(0);

    /// Parses a `ts`: ten digits of seconds, a dot, and six of microseconds.
    pub fn parse(text: &str) -> Result<Self, TsError> {
        let parsed = TS
            .is_match(text)
            .then(|| text.split_once('.'))
            .flatten()
            .and_then(|(seconds, micros)| {
                let seconds: u64 = seconds.parse().ok()?;
                let micros: u64 = micros.parse().ok()?;

                Some(Self(seconds * MICROS + micros))
            });

        parsed.ok_or_else(|| TsError(text.to_owned()))
    }

    /// Microseconds since the epoch.
    pub fn micros(self) -> u64 {
        self.0
    }

    /// The `ts` one microsecond before this one, or [`Self::EPOCH`] for it.
    pub fn just_before(self) -> Self {
        Self(self.0.saturating_sub(1))
    }

    /// The time it stands for, to the millisecond.
    pub fn time(self) -> Time {
        let micros = i64::try_from(self.0).unwrap_or(i64::MAX);

        // Ten digits of seconds are always within chrono's range.
        let time = DateTime::from_timestamp_micros(micros).unwrap_or_default();

        Time::of(time)
    }
}

impl fmt::Display for Ts {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:010}.{:06}", self.0 / MICROS, self.0 % MICROS)
    }
}

impl Serialize for Ts {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Ts {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;

        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_reads_seconds_and_microseconds() {
        let ts = Ts::parse("1785600000.000200").unwrap();

        assert_eq!(ts.micros(), 1_785_600_000_000_200);
        assert_eq!(ts.to_string(), "1785600000.000200");
        assert_eq!(Ts::EPOCH.to_string(), "0000000000.000000");
    }

    #[test]
    fn parse_refuses_a_malformed_ts() {
        for text in [
            "1785600000.0002",
            "1785600000",
            "785600000.000200",
            "1785600000.000200 ",
            "1785600000,000200",
            "",
        ] {
            assert!(Ts::parse(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn just_before_steps_back_a_microsecond() {
        let ts = Ts::parse("1785600001.000000").unwrap();

        assert_eq!(ts.just_before().to_string(), "1785600000.999999");
        assert_eq!(Ts::EPOCH.just_before(), Ts::EPOCH);
    }

    #[test]
    fn time_cuts_to_the_millisecond() {
        let ts = Ts::parse("1785600000.123456").unwrap();

        assert_eq!(ts.time().to_string(), "2026-08-01T16:00:00.123Z");
    }

    #[test]
    fn order_is_time_order() {
        let early = Ts::parse("1785600000.000200").unwrap();
        let late = Ts::parse("1785600000.000300").unwrap();

        assert!(early < late);
    }
}
