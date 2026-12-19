//! The records a run prints on stdout, one JSON object per line.

use serde::Deserialize;

/// One line of a run's output.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Record {
    /// Absent only from a peek's new records, since a peek issues none.
    #[serde(default)]
    pub seq: Option<u64>,

    pub replay: bool,
    pub wake: bool,
    pub source: String,
    pub event: serde_json::Value,
}

impl Record {
    /// The event's `type`, such as `file.record_appended`.
    pub fn kind(&self) -> &str {
        self.event["type"]
            .as_str()
            .expect("every event has a string type")
    }

    /// The event's `id`, unique within its source.
    pub fn id(&self) -> &str {
        self.event["id"]
            .as_str()
            .expect("every event has a string id")
    }

    /// The record's `seq`, for a record that has one.
    pub fn seq(&self) -> u64 {
        self.seq.expect("a run's record has a seq")
    }
}

/// Every record in `stdout`, which holds nothing but JSON lines.
pub fn parse(stdout: &str) -> Vec<Record> {
    stdout
        .lines()
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|error| {
                panic!("stdout holds a line that isn't a record ({error}): {line}")
            })
        })
        .collect()
}
