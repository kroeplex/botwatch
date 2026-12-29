//! The output: one `Record` per line, and the events a run emits itself.

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::files;
use crate::time::Time;

/// The `type` of a source that failed.
pub const SOURCE_FAILED: &str = "botwatch.source_failed";

/// The `type` of a source gone down.
pub const SOURCE_DOWN: &str = "botwatch.source_down";

/// The `type` of a doorbell gone down.
pub const DOORBELL_FAILED: &str = "botwatch.doorbell_failed";

/// The `type` of a report that a source has gone quiet.
pub const SOURCE_QUIET: &str = "botwatch.source_quiet";

/// The `type` of a report that a Slack source has dropped threads it followed.
pub const THREADS_DROPPED: &str = "slack.threads_dropped";

/// The key a `botwatch.doorbell_failed` is written under, reserved for it.
pub const DOORBELL_KEY: &str = "botwatch:doorbell";

/// An event a run emits itself, under a source's key.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum RunEvent {
    /// A source failed. The run no longer reads it.
    #[serde(rename = "botwatch.source_failed")]
    SourceFailed {
        id: String,
        time: Time,
        error: String,
    },

    /// A source went down, and keeps trying.
    #[serde(rename = "botwatch.source_down")]
    SourceDown {
        id: String,
        time: Time,
        error: String,
    },

    /// The doorbell went down, or gave up for the run. Slack sources pace themselves without
    /// it until it comes back.
    #[serde(rename = "botwatch.doorbell_failed")]
    DoorbellFailed {
        id: String,
        time: Time,
        error: String,
    },

    /// A source has had no activity for its `quiet_after`, or for another since its last
    /// report. Its `id` and `time` are `due`.
    #[serde(rename = "botwatch.source_quiet")]
    SourceQuiet {
        id: String,
        time: Time,
        quiet_since: Time,
        due: Time,
    },
}

/// A fresh id for a failure, or one from the clock if the system has no randomness to give.
pub(crate) fn failure_id() -> String {
    files::fresh_id().unwrap_or_else(|_| format!("{:032x}", Time::now().millis()))
}

impl RunEvent {
    /// A source's failure, now, as `error` says.
    pub fn source_failed(error: String) -> Self {
        Self::SourceFailed {
            id: failure_id(),
            time: Time::now(),
            error,
        }
    }

    /// A source gone down, now, as `error` says.
    pub fn source_down(error: String) -> Self {
        Self::SourceDown {
            id: failure_id(),
            time: Time::now(),
            error,
        }
    }

    /// The event as the output and the buffer hold it.
    pub fn to_value(&self) -> Value {
        // A tagged enum of strings and times always serializes.
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// An event's `type`.
pub fn kind(event: &Value) -> Option<&str> {
    event.get("type").and_then(Value::as_str)
}

/// Whether `event` describes the run it happened in, so it's never buffered.
pub fn is_failure(event: &Value) -> bool {
    matches!(
        kind(event),
        Some(SOURCE_FAILED | SOURCE_DOWN | DOORBELL_FAILED)
    )
}

/// Whether `event`, new or replayed for the first time, wakes the caller whatever else is
/// going on: all but failures, which do only when they're news, and reports that a source has
/// gone quiet or has dropped threads.
pub fn wakes(event: &Value) -> bool {
    !is_failure(event) && !matches!(kind(event), Some(SOURCE_QUIET | THREADS_DROPPED))
}

/// One line of output.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Record {
    /// What the caller acknowledges, with `--ack`, to say it has handled this record and every
    /// one before it.
    pub seq: u64,

    /// Whether it repeats something that an earlier run wrote and that isn't acknowledged yet:
    /// a buffered event, or that a source is broken, as the caller was told.
    pub replay: bool,

    /// Whether it can end the wait: true for a new event, for a replay that hasn't woken the
    /// caller before, and for a source's failure that's news; false for a replay riding along,
    /// any other failure, and a report of a source gone quiet or of threads dropped.
    pub wake: bool,

    pub source: String,
    pub event: Value,
}

impl Record {
    /// The record as a line of JSON, ending in a newline.
    pub fn to_line(&self) -> String {
        // A record holds only JSON values, which always serialize.
        serde_json::to_string(self).unwrap_or_default() + "\n"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_value_writes_the_type_first() {
        let event = RunEvent::SourceFailed {
            id: "9f8e7d6c5b4a39281706f5e4d3c2b1a0".to_owned(),
            time: Time::parse("2026-08-01T16:00:00Z").unwrap(),
            error: "no such file".to_owned(),
        };

        let text = serde_json::to_string(&event.to_value()).unwrap();

        assert_eq!(
            text,
            r#"{"type":"botwatch.source_failed","id":"9f8e7d6c5b4a39281706f5e4d3c2b1a0","time":"2026-08-01T16:00:00.000Z","error":"no such file"}"#
        );
    }

    #[test]
    fn wakes_skips_failures_and_reports_of_quiet_and_of_threads_dropped() {
        let appended = serde_json::json!({"type": "file.record_appended"});
        let down = serde_json::json!({"type": "botwatch.source_down"});
        let quiet = serde_json::json!({"type": "botwatch.source_quiet"});
        let dropped = serde_json::json!({"type": "slack.threads_dropped"});

        assert!(wakes(&appended));
        assert!(!wakes(&down));
        assert!(!wakes(&quiet));
        assert!(!wakes(&dropped));
        assert!(is_failure(&down));
        assert!(!is_failure(&quiet));
        assert!(!is_failure(&dropped));
    }
}
