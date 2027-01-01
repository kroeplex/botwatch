//! What the spec's sources share: the pace of the activity at each, how often those that read
//! an API poll, and how soon a quiet source is reported.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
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

/// How many of the activity's steps are waiting for a run to save what they need, which the
/// caller reads to run patiently meanwhile.
#[derive(Clone, Default)]
pub struct Gates(Arc<AtomicUsize>);

impl Gates {
    /// Whether a step is waiting.
    pub fn is_waiting(&self) -> bool {
        self.0.load(Ordering::SeqCst) > 0
    }

    /// Waits until `is_open` holds, polling it, counted as waiting meanwhile.
    pub async fn wait_until(&self, is_open: impl Fn() -> bool) {
        self.0.fetch_add(1, Ordering::SeqCst);

        while !is_open() {
            tokio::time::sleep(POLL).await;
        }

        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
