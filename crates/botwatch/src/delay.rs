//! The capped delay a source can hold its events back for, so that a busy source wakes its
//! caller at most once per `delay`. New events never move the deadline, and the time holding
//! started, `held_since`, is kept in the source's state, so that the deadline outlives the run.

use std::time::Duration;

use crate::time::Time;

/// A source's state that can record when it started holding events back.
pub trait Held {
    /// When the source first found what it's holding back, if it holds anything.
    fn held_since(&self) -> Option<Time>;

    /// This state, holding since `held_since`, or holding nothing.
    fn with_held_since(self, held_since: Option<Time>) -> Self;
}

/// The capped delay.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Delay(pub Duration);

impl Delay {
    /// Whether it holds events at all: a zero delay reports each poll's at once.
    pub fn is_on(self) -> bool {
        !self.0.is_zero()
    }

    /// Whether events held since `held_since` are due by `now`.
    pub fn is_due(self, held_since: Option<Time>, now: Time) -> bool {
        held_since.is_some_and(|since| now.since(since) >= self.0)
    }

    /// How long until a source's next poll: `poll_interval`, or less, while it holds events,
    /// to poll once more as they fall due.
    pub fn wait(self, held_since: Option<Time>, poll_interval: Duration, now: Time) -> Duration {
        let until_due = held_since
            .and_then(|since| since.checked_add(self.0))
            .map_or(poll_interval, |due| due.since(now));

        poll_interval.min(until_due)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(text: &str) -> Time {
        Time::parse(text).unwrap()
    }

    #[test]
    fn is_due_counts_from_held_since() {
        let delay = Delay(Duration::from_secs(60));
        let since = time("2026-08-01T16:00:00Z");

        assert!(!delay.is_due(Some(since), time("2026-08-01T16:00:59Z")));
        assert!(delay.is_due(Some(since), time("2026-08-01T16:01:00Z")));
        assert!(!delay.is_due(None, time("2026-08-01T16:01:00Z")));
    }

    #[test]
    fn wait_shortens_to_the_deadline() {
        let delay = Delay(Duration::from_secs(60));
        let interval = Duration::from_secs(30);
        let since = time("2026-08-01T16:00:00Z");

        assert_eq!(
            delay.wait(Some(since), interval, time("2026-08-01T16:00:50Z")),
            Duration::from_secs(10)
        );
        assert_eq!(
            delay.wait(Some(since), interval, time("2026-08-01T16:02:00Z")),
            Duration::ZERO
        );
        assert_eq!(delay.wait(None, interval, since), interval);
    }
}
