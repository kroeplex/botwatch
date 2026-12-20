//! What the spec's sources share: the pace of the activity at each, how often those that read
//! an API poll, and how soon a quiet source is reported.

use std::time::Duration;

/// How many steps the activity at each source takes.
pub const STEPS: u64 = 12;

/// How long each step of the activity comes after the last: long enough that runs, which save
/// each source's start before it polls, poll while the activity goes on.
pub const STEP: Duration = Duration::from_millis(100);

/// How often the Slack and GitHub sources poll.
pub const POLL: Duration = Duration::from_millis(5);

/// How long the thread and the pull request can go without events before they're reported
/// quiet.
pub const QUIET_AFTER: Duration = Duration::from_millis(50);

/// Waits for the activity's next step.
pub async fn step() {
    tokio::time::sleep(STEP).await;
}
