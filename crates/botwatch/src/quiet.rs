//! Quiet sources: when each source was last active, and the report that one has gone quiet,
//! which the caller can act on by removing it.

use std::time::Duration;

use serde::Deserialize;
use serde::Serialize;

use crate::record::RunEvent;
use crate::time::Time;

/// When a source was last active, and when its last quiet report was made.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Activity {
    /// When it last delivered events, or else when a run first saw it.
    pub at: Time,

    /// When its last report was made, if ever. One made before `at` is from an earlier quiet
    /// stretch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported: Option<Time>,
}

impl Activity {
    /// Activity starting at `at`, never reported.
    pub fn at(at: Time) -> Self {
        Self { at, reported: None }
    }

    /// When its next report falls due: `quiet_after` after it went quiet, or after its last
    /// report, if that was made since. `None` past the end of time.
    pub fn due(&self, quiet_after: Duration) -> Option<Time> {
        let start = match self.reported {
            Some(reported) if reported >= self.at => reported,
            _ => self.at,
        };

        start.checked_add(quiet_after)
    }

    /// The report due by `now`, if one is.
    pub fn report(&self, quiet_after: Duration, now: Time) -> Option<RunEvent> {
        self.due(quiet_after)
            .filter(|due| *due <= now)
            .map(|due| RunEvent::SourceQuiet {
                id: due.to_string(),
                time: due,
                quiet_since: self.at,
                due,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(text: &str) -> Time {
        Time::parse(text).unwrap()
    }

    const DAY: Duration = Duration::from_secs(86_400);

    #[test]
    fn report_falls_due_after_quiet_after() {
        let activity = Activity::at(time("2026-08-01T16:00:00Z"));

        let early = activity.report(DAY, time("2026-08-02T15:59:59Z"));
        let due = activity.report(DAY, time("2026-08-02T16:00:00Z"));

        assert_eq!(early, None);
        assert_eq!(
            due,
            Some(RunEvent::SourceQuiet {
                id: "2026-08-02T16:00:00.000Z".to_owned(),
                time: time("2026-08-02T16:00:00Z"),
                quiet_since: time("2026-08-01T16:00:00Z"),
                due: time("2026-08-02T16:00:00Z"),
            })
        );
    }

    #[test]
    fn due_counts_from_a_report_made_since_the_activity() {
        let reported = Activity {
            at: time("2026-08-01T16:00:00Z"),
            reported: Some(time("2026-08-03T09:00:00Z")),
        };
        let active_since = Activity {
            at: time("2026-08-04T16:00:00Z"),
            reported: Some(time("2026-08-03T09:00:00Z")),
        };

        assert_eq!(reported.due(DAY), Some(time("2026-08-04T09:00:00Z")));
        assert_eq!(active_since.due(DAY), Some(time("2026-08-05T16:00:00Z")));
    }
}
