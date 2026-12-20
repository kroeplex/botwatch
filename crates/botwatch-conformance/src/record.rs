//! The records a run prints on stdout, one JSON object per line.

use chrono::DateTime;
use chrono::SubsecRound;
use chrono::Utc;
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

    /// When the event happened, its RFC 3339 `time` read to the millisecond, as 0.x writes
    /// it, so that a time written more precisely compares the same.
    pub fn time(&self) -> DateTime<Utc> {
        let text = self.event["time"]
            .as_str()
            .expect("an event's time is a string");
        let time = DateTime::parse_from_rfc3339(text).expect("an event's time is RFC 3339");

        time.to_utc().trunc_subsecs(3)
    }
}

/// Each record's event type and id.
pub fn kinds_and_ids(records: &[Record]) -> Vec<(&str, &str)> {
    records
        .iter()
        .map(|record| (record.kind(), record.id()))
        .collect()
}

/// Each record's event type and source key, sorted, for the records of several sources, which
/// interleave in no set order.
pub fn kinds_and_sources(records: &[Record]) -> Vec<(&str, &str)> {
    let mut kinds: Vec<_> = records
        .iter()
        .map(|record| (record.kind(), record.source.as_str()))
        .collect();

    kinds.sort_unstable();

    kinds
}

/// Each record's `seq`, `replay` and `wake`, which say whether it woke the caller.
pub fn wakes(records: &[Record]) -> Vec<(u64, bool, bool)> {
    records
        .iter()
        .map(|record| (record.seq(), record.replay, record.wake))
        .collect()
}

/// The record on `line`, one line of a run's stdout.
fn parse_line(line: &str) -> Record {
    serde_json::from_str(line)
        .map_err(|error| format!("{error}: {line}"))
        .expect("stdout holds nothing but records")
}

/// Every record in `stdout`, which holds nothing but JSON lines.
pub fn parse(stdout: &str) -> Vec<Record> {
    stdout.lines().map(parse_line).collect()
}
