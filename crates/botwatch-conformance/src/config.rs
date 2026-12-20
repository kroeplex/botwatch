//! Configs for the binary under test, built as JSON, which is YAML.

use std::path::Path;
use std::time::Duration;

/// How often a test's sources poll: often, so that a run notices a change soon.
pub const POLL: &str = "100ms";

/// A quiet timeout for a run that should end on an event, long enough that ending on it
/// instead fails the test.
pub const AWAKE: &str = "10m";

/// A quiet timeout for a run that should end on it, with nothing to wake it.
pub const ASLEEP: &str = "1s";

/// How long [`ASLEEP`] is.
pub const ASLEEP_FOR: Duration = Duration::from_secs(1);

/// A linger for a run that should end soon after its first event.
pub const LINGER: &str = "200ms";

/// The variable naming the wait before an API call's first retry, a test setting.
pub const RETRY_BACKOFF: &str = "BOTWATCH_RETRY_BACKOFF";

/// A wait before an API call's first retry short enough that its retries, doubling it, run out
/// in a third of a second rather than half a minute.
pub const BRIEF_BACKOFF: &str = "10ms";

/// How many requests to fail for an API that's down through two polls and then recovers: the
/// first two polls' failing call, each tried once and retried five times, which is 12, and
/// the first three tries of the third poll's, whose fourth succeeds within its budget.
pub const TWO_POLLS_DOWN: usize = 15;

/// A config watching `sources`, waiting up to `quiet_timeout` for an event.
pub fn watching(sources: &[serde_json::Value], quiet_timeout: &str) -> serde_json::Value {
    serde_json::json!({
        "quiet_timeout": quiet_timeout,
        "linger": LINGER,
        "sources": sources,
    })
}

/// A file source on `path`, read from its start.
pub fn file_from_start(path: &Path) -> serde_json::Value {
    serde_json::json!({"type": "file", "path": path, "start_after": 0, "poll_interval": POLL})
}

/// A file source on `path`, read from wherever a fresh source starts.
pub fn file(path: &Path) -> serde_json::Value {
    serde_json::json!({"type": "file", "path": path, "poll_interval": POLL})
}

/// A command source named `name`, polling `argv`.
pub fn command(name: &str, argv: &[&str]) -> serde_json::Value {
    serde_json::json!({"type": "command", "name": name, "argv": argv, "poll_interval": POLL})
}

/// `path` as a YAML scalar, quoted as JSON is.
pub fn quoted(path: &Path) -> String {
    serde_json::to_string(path).expect("a path serializes as a JSON string")
}

/// A config as YAML text, so that its scalars are read as written, waiting up to
/// `quiet_timeout` for its one source, the block mapping of `lines`.
pub fn as_yaml(quiet_timeout: &str, lines: &[String]) -> String {
    let header = [
        format!("quiet_timeout: {quiet_timeout}"),
        format!("linger: {LINGER}"),
        "sources:".to_owned(),
    ];
    let indent = |(i, line): (usize, &String)| {
        let marker = if i == 0 { "  - " } else { "    " };

        format!("{marker}{line}")
    };
    let source = lines.iter().enumerate().map(indent);

    header
        .into_iter()
        .chain(source)
        .map(|line| line + "\n")
        .collect()
}
