//! Configs for the binary under test, built as JSON, which is YAML.

use std::path::Path;

use serde_json::Value;
use serde_json::json;

/// How often a test's sources poll: often, so that a run notices a change soon.
pub const POLL: &str = "100ms";

/// A quiet timeout for a run that should end on an event, long enough that ending on it
/// instead fails the test.
pub const AWAKE: &str = "10m";

/// A quiet timeout for a run that should end on it, with nothing to wake it.
pub const ASLEEP: &str = "1s";

/// A linger for a run that should end soon after its first event.
pub const LINGER: &str = "200ms";

/// A config watching `sources`, waiting up to `quiet_timeout` for an event.
pub fn watching(sources: &[Value], quiet_timeout: &str) -> Value {
    json!({
        "quiet_timeout": quiet_timeout,
        "linger": LINGER,
        "sources": sources,
    })
}

/// A file source on `path`, read from its start.
pub fn file_from_start(path: &Path) -> Value {
    json!({"type": "file", "path": path, "start_after": 0, "poll_interval": POLL})
}

/// A file source on `path`, read from wherever a fresh source starts.
pub fn file(path: &Path) -> Value {
    json!({"type": "file", "path": path, "poll_interval": POLL})
}

/// A command source named `name`, polling `argv`.
pub fn command(name: &str, argv: &[&str]) -> Value {
    json!({"type": "command", "name": name, "argv": argv, "poll_interval": POLL})
}
