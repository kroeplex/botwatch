//! A transcript's JSON lines, for a file source to read or a command to print.

use std::ops::RangeInclusive;

/// The line of a transcript's turn `number`, such as `{"turn": 1}`, 12 bytes for one digit.
pub fn turn(number: u64) -> String {
    format!(r#"{{"turn": {number}}}"#) + "\n"
}

/// The lines of the transcript's turns `numbers`, one after another.
pub fn turns(numbers: RangeInclusive<u64>) -> String {
    numbers.map(turn).collect()
}

/// Where the second of [`turns`]`(1..=2)` starts.
pub const SECOND: u64 = 12;

/// Where [`turns`]`(1..=2)` ends.
pub const END: u64 = 24;

/// `records` as JSON lines.
pub fn lines(records: &[serde_json::Value]) -> String {
    records.iter().map(|record| format!("{record}\n")).collect()
}
