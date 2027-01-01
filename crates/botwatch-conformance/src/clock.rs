//! A fake API's clock: times a few minutes after 2026-08-01T16:00:00Z, written as an API writes
//! them, in RFC 3339 or as an HTTP `Date`.

use chrono::DateTime;
use chrono::SecondsFormat;
use chrono::TimeDelta;
use chrono::Utc;

/// The instant `seconds` after 2026-08-01T16:00:00Z.
pub fn instant(seconds: u32) -> DateTime<Utc> {
    let start = DateTime::parse_from_rfc3339("2026-08-01T16:00:00Z")
        .expect("the start of a fake's clock is RFC 3339")
        .to_utc();

    start + TimeDelta::seconds(i64::from(seconds))
}

/// The time `seconds` after 2026-08-01T16:00:00Z, in RFC 3339, such as
/// `2026-08-01T16:01:30Z`.
pub fn at(seconds: u32) -> String {
    instant(seconds).to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The time `seconds` after 2026-08-01T16:00:00Z as an HTTP `Date`, such as
/// `Sat, 01 Aug 2026 16:01:30 GMT`.
pub fn http_date(seconds: u32) -> String {
    instant(seconds)
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string()
}
