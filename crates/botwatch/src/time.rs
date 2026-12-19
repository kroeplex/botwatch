//! Times by the local clock, kept to the millisecond a state file keeps, and written in RFC
//! 3339 in UTC, such as `2026-08-01T16:00:00.000Z`.

use std::fmt;
use std::time::Duration;

use chrono::DateTime;
use chrono::SecondsFormat;
use chrono::TimeDelta;
use chrono::Utc;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;

/// A time that isn't RFC 3339 text, or is out of range.
#[derive(Debug, thiserror::Error)]
#[error("not an RFC 3339 time such as 2026-08-01T16:00:00Z: {0}")]
pub struct TimeError(String);

/// A time in UTC, to the millisecond.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Time(DateTime<Utc>);

impl Time {
    /// The local clock, to the millisecond, so that what a run computes from it matches what
    /// the next run computes from the saved copy.
    pub fn now() -> Self {
        Self::of(Utc::now())
    }

    /// `time`, cut to the millisecond.
    pub fn of(time: DateTime<Utc>) -> Self {
        let millis = time.timestamp_millis();

        // A time a whole number of milliseconds since the epoch is always in range.
        Self(DateTime::from_timestamp_millis(millis).unwrap_or(time))
    }

    /// Parses RFC 3339 text, in any offset, as a time in UTC.
    pub fn parse(text: &str) -> Result<Self, TimeError> {
        let parsed = DateTime::parse_from_rfc3339(text).map_err(|_| TimeError(text.to_owned()))?;

        Ok(Self::of(parsed.with_timezone(&Utc)))
    }

    /// Milliseconds since the Unix epoch.
    pub fn millis(self) -> i64 {
        self.0.timestamp_millis()
    }

    /// This time plus `duration`, or `None` past the end of time.
    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        let delta = TimeDelta::from_std(duration).ok()?;

        self.0.checked_add_signed(delta).map(Self)
    }

    /// How long after `earlier` this time is, or zero if it isn't.
    pub fn since(self, earlier: Self) -> Duration {
        (self.0 - earlier.0).to_std().unwrap_or(Duration::ZERO)
    }

    /// The time as `botwatch show` prints it, such as `2026-08-01 16:00:00`.
    pub fn to_seconds_text(self) -> String {
        self.0.format("%Y-%m-%d %H:%M:%S").to_string()
    }
}

impl fmt::Display for Time {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0.to_rfc3339_opts(SecondsFormat::Millis, true))
    }
}

impl Serialize for Time {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Time {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;

        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_writes_milliseconds_and_z() {
        let time = Time::parse("2026-08-01T18:00:00.123456+02:00").unwrap();

        assert_eq!(time.to_string(), "2026-08-01T16:00:00.123Z");
    }

    #[test]
    fn parse_takes_whole_seconds() {
        let time = Time::parse("2026-08-01T16:00:00Z").unwrap();

        assert_eq!(time.to_string(), "2026-08-01T16:00:00.000Z");
    }

    #[test]
    fn parse_refuses_junk() {
        assert!(Time::parse("yesterday").is_err());
    }

    #[test]
    fn since_is_zero_for_a_later_time() {
        let early = Time::parse("2026-08-01T16:00:00Z").unwrap();
        let late = Time::parse("2026-08-01T16:00:05Z").unwrap();

        assert_eq!(late.since(early), Duration::from_secs(5));
        assert_eq!(early.since(late), Duration::ZERO);
    }
}
