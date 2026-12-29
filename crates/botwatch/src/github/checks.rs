//! The conclusion a head commit's checks have reached, from its check runs, check suites and
//! commit statuses.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Duration;

use serde::Deserialize;
use serde::Serialize;

use crate::github::api::CheckRun;
use crate::github::api::CheckSuite;
use crate::github::api::Status;
use crate::github::events::Conclusion;
use crate::time::Time;

const FAILED_CONCLUSIONS: [&str; 3] = ["failure", "timed_out", "action_required"];

/// The conclusions of a check suite that failed before running any checks, such as a
/// workflow whose file is broken.
const FAILED_SUITE_CONCLUSIONS: [&str; 3] = ["failure", "timed_out", "startup_failure"];

const FAILED_STATES: [&str; 2] = ["failure", "error"];

/// How long a queued check suite with no checks may still be about to start some, from its last
/// update. An app can create a suite that never runs any, and it stays queued for good. But
/// re-running a workflow empties its suite too, and some ten seconds pass before it lists its
/// jobs again, the passed ones included.
const EMPTY_SUITE_GRACE: Duration = Duration::from_secs(60);

/// The `slug` of the app whose checks are GitHub Actions jobs.
const ACTIONS: &str = "github-actions";

/// The latest start and the latest finish among the failed runs of a GitHub Actions job. A run
/// that's copied into another attempt of its workflow keeps both, but not its ID.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JobTimes {
    pub started_at: Time,
    pub finished_at: Time,
}

impl JobTimes {
    fn of(run: &CheckRun) -> Option<Self> {
        let finished_at = run.completed_at?;

        Some(Self {
            started_at: run.started_at.unwrap_or(finished_at),
            finished_at,
        })
    }

    pub fn latest(self, other: Self) -> Self {
        Self {
            started_at: self.started_at.max(other.started_at),
            finished_at: self.finished_at.max(other.finished_at),
        }
    }

    /// Whether the job has been run again since `before`, which takes a finished workflow.
    /// Two workflows can have a job of the same name for the same commit, and the second one
    /// to fail wasn't run again: it started before the first one finished.
    pub fn is_rerun_of(self, before: Self) -> bool {
        self.started_at > before.finished_at
    }
}

/// Checks that failed or were cancelled, by name. Another app's check or a status comes with
/// `None`: whether it ran again doesn't matter, as some apps report the same failure over and
/// over.
pub type Failures = BTreeMap<String, Option<JobTimes>>;

/// The checks' conclusion, and what it's made of.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Verdict {
    pub conclusion: Conclusion,

    /// The checks and statuses that failed or were cancelled.
    pub failed: Failures,

    /// The checks and statuses still running, by name, when a failure is reached before they
    /// finish.
    pub pending: Vec<String>,

    /// When the conclusion was reached: a failure's first failing check, otherwise the last
    /// check, status or suite to finish. By GitHub's clock, except a check run's
    /// `completed_at`, which its app sets.
    pub reached_at: Time,
}

/// Whether `suite` is empty: it has no checks yet.
fn is_empty(suite: &CheckSuite) -> bool {
    suite.latest_check_runs_count == 0
}

/// Whether a check suite may yet add checks or results: any suite not completed, unless it
/// has sat queued with no checks past its grace, and a completed one with no checks awaiting
/// approval to run.
fn is_running(suite: &CheckSuite, now: Time) -> bool {
    match suite.status.as_str() {
        "completed" => suite.conclusion.as_deref() == Some("action_required") && is_empty(suite),
        "queued" if is_empty(suite) => now.since(suite.updated_at) < EMPTY_SUITE_GRACE,
        _ => true,
    }
}

/// Whether `run` is a GitHub Actions job.
fn is_job(run: &CheckRun) -> bool {
    run.app
        .as_ref()
        .is_some_and(|app| app.slug.as_deref() == Some(ACTIONS))
}

fn is_failed(run: &CheckRun) -> bool {
    run.status == "completed"
        && run
            .conclusion
            .as_deref()
            .is_some_and(|conclusion| FAILED_CONCLUSIONS.contains(&conclusion))
}

fn is_cancelled(run: &CheckRun) -> bool {
    run.conclusion.as_deref() == Some("cancelled")
}

/// Each failure, by name, and when it finished: a failed check's run, a failed status, and
/// an empty suite that failed to start. A later kind replaces an earlier of the same name.
fn failures(
    latest: &BTreeMap<&str, &CheckRun>,
    suites: &[CheckSuite],
    statuses: &[Status],
    now: Time,
) -> BTreeMap<String, Time> {
    let mut failures = BTreeMap::new();

    for run in latest.values() {
        if is_failed(run) {
            failures.insert(run.name.clone(), run.completed_at.unwrap_or(now));
        }
    }

    for status in statuses {
        if FAILED_STATES.contains(&status.state.as_str()) {
            failures.insert(status.context.clone(), status.updated_at);
        }
    }

    for suite in suites {
        let is_failed = is_empty(suite)
            && suite
                .conclusion
                .as_deref()
                .is_some_and(|conclusion| FAILED_SUITE_CONCLUSIONS.contains(&conclusion));

        if is_failed {
            let name = suite
                .app
                .as_ref()
                .map_or("check suite", |app| app.name.as_str());

            failures.insert(name.to_owned(), suite.updated_at);
        }
    }

    failures
}

/// When the last check, status or suite finished, or `now` if none has, counting an empty
/// queued suite as finished when its grace ends, since that's when it stops holding back a
/// success.
fn finished_at(
    latest: &BTreeMap<&str, &CheckRun>,
    suites: &[CheckSuite],
    statuses: &[Status],
    now: Time,
) -> Time {
    let runs = latest.values().filter_map(|run| run.completed_at);

    let finished_statuses = statuses
        .iter()
        .filter(|status| status.state != "pending")
        .map(|status| status.updated_at);

    let completed_suites = suites
        .iter()
        .filter(|suite| suite.status == "completed")
        .map(|suite| suite.updated_at);

    let graces = suites
        .iter()
        .filter(|suite| suite.status == "queued" && is_empty(suite))
        .filter_map(|suite| suite.updated_at.checked_add(EMPTY_SUITE_GRACE));

    runs.chain(finished_statuses)
        .chain(completed_suites)
        .chain(graces)
        .max()
        .unwrap_or(now)
}

/// The checks' conclusion, or `None` while it isn't known yet: while they are still running
/// without a failure, or when there are none.
pub fn conclude(
    runs: &[CheckRun],
    suites: &[CheckSuite],
    statuses: &[Status],
    now: Time,
) -> Option<Verdict> {
    // Only each check's newest run counts, as a workflow can run again for the same commit.
    let mut by_id: Vec<&CheckRun> = runs.iter().collect();
    by_id.sort_by_key(|run| run.id);

    let latest: BTreeMap<&str, &CheckRun> = by_id
        .into_iter()
        .map(|run| (run.name.as_str(), run))
        .collect();

    let failures = failures(&latest, suites, statuses, now);

    let cancellations: BTreeSet<String> = latest
        .values()
        .filter(|run| is_cancelled(run))
        .map(|run| run.name.clone())
        .collect();

    // Of all the runs, since two workflow runs can have a job of the same name, and GitHub
    // lists only one of them while the other is run again.
    let times = |name: &str| {
        runs.iter()
            .filter(|run| run.name == name && is_job(run))
            .filter(|run| is_failed(run) || is_cancelled(run))
            .filter_map(JobTimes::of)
            .reduce(JobTimes::latest)
    };

    let pending: BTreeSet<String> = latest
        .values()
        .filter(|run| run.status != "completed")
        .map(|run| run.name.clone())
        .chain(
            statuses
                .iter()
                .filter(|status| status.state == "pending")
                .map(|status| status.context.clone()),
        )
        .collect();

    // A check suite still running means more checks may come, such as jobs that wait for
    // others, so the checks haven't finished even when every check created so far has.
    let is_running = !pending.is_empty() || suites.iter().any(|suite| is_running(suite, now));

    let failed: Failures = failures
        .keys()
        .chain(&cancellations)
        .map(|name| (name.clone(), times(name)))
        .collect();

    let first_failure = failures.values().min().copied();

    if let Some(reached_at) = first_failure {
        Some(Verdict {
            conclusion: Conclusion::Failure,
            failed,
            pending: pending.into_iter().collect(),
            reached_at,
        })
    } else if is_running || (runs.is_empty() && statuses.is_empty()) {
        None
    } else {
        let conclusion = if cancellations.is_empty() {
            Conclusion::Success
        } else {
            Conclusion::Cancelled
        };

        Some(Verdict {
            conclusion,
            failed,
            pending: Vec::new(),
            reached_at: finished_at(&latest, suites, statuses, now),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::github::api::App;

    fn at(second: u64) -> Time {
        Time::parse("2026-08-01T16:00:00Z")
            .unwrap()
            .checked_add(Duration::from_secs(second))
            .unwrap()
    }

    fn run(name: &str, conclusion: Option<&str>, id: u64) -> CheckRun {
        CheckRun {
            id,
            name: name.to_owned(),
            status: if conclusion.is_some() {
                "completed"
            } else {
                "in_progress"
            }
            .to_owned(),
            conclusion: conclusion.map(str::to_owned),
            started_at: Some(at(80 + id)),
            completed_at: conclusion.map(|_| at(90 + id)),
            app: None,
        }
    }

    /// `run`, as a GitHub Actions job.
    fn job(name: &str, conclusion: Option<&str>, id: u64) -> CheckRun {
        CheckRun {
            app: Some(App {
                name: "GitHub Actions".to_owned(),
                slug: Some(ACTIONS.to_owned()),
            }),
            ..run(name, conclusion, id)
        }
    }

    fn passed(name: &str) -> CheckRun {
        run(name, Some("success"), 1)
    }

    /// When the checks are concluded, after every run.
    const NOW: u64 = 4000;

    /// A suite created `age` seconds before the checks are concluded.
    fn suite(status: &str, runs: u64, conclusion: Option<&str>, age: u64) -> CheckSuite {
        CheckSuite {
            status: status.to_owned(),
            conclusion: conclusion.map(str::to_owned),
            latest_check_runs_count: runs,
            created_at: at(NOW - age),
            updated_at: at(NOW - age),
            app: Some(App {
                name: "CI".to_owned(),
                slug: None,
            }),
        }
    }

    fn status(context: &str, state: &str) -> Status {
        Status {
            context: context.to_owned(),
            state: state.to_owned(),
            updated_at: at(99),
        }
    }

    type Concluded = Option<(Conclusion, Vec<String>, Vec<String>)>;

    /// The conclusion, failed and pending checks that `conclude` reaches.
    fn concluded(runs: &[CheckRun], suites: &[CheckSuite], statuses: &[Status]) -> Concluded {
        conclude(runs, suites, statuses, at(NOW)).map(|verdict| {
            let failed = verdict.failed.into_keys().collect();

            (verdict.conclusion, failed, verdict.pending)
        })
    }

    fn verdict(conclusion: Conclusion, failed: &[&str], pending: &[&str]) -> Concluded {
        let names = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();

        Some((conclusion, names(failed), names(pending)))
    }

    #[test]
    fn conclude_waits_for_checks() {
        assert_eq!(concluded(&[], &[], &[]), None);
        assert_eq!(
            concluded(&[passed("test")], &[suite("in_progress", 1, None, 0)], &[]),
            None
        );
        assert_eq!(
            concluded(&[passed("test")], &[], &[status("ci/legacy", "pending")]),
            None
        );
    }

    #[test]
    fn conclude_succeeds_once_everything_has() {
        let runs = [passed("test"), run("lint", Some("success"), 2)];

        assert_eq!(
            concluded(&runs, &[suite("completed", 2, None, 0)], &[]),
            verdict(Conclusion::Success, &[], &[])
        );
    }

    #[test]
    fn conclude_fails_as_soon_as_a_check_fails() {
        let runs = [run("test", Some("failure"), 1), run("lint", None, 2)];

        assert_eq!(
            concluded(&runs, &[suite("in_progress", 2, None, 0)], &[]),
            verdict(Conclusion::Failure, &["test"], &["lint"])
        );
        assert_eq!(
            concluded(&[], &[], &[status("ci/legacy", "error")]),
            verdict(Conclusion::Failure, &["ci/legacy"], &[])
        );
    }

    #[test]
    fn conclude_reports_a_cancellation() {
        let runs = [
            run("test", Some("cancelled"), 1),
            run("lint", Some("success"), 2),
        ];

        assert_eq!(
            concluded(&runs, &[suite("completed", 2, None, 0)], &[]),
            verdict(Conclusion::Cancelled, &["test"], &[])
        );
    }

    #[test]
    fn conclude_counts_only_a_checks_newest_run() {
        let runs = [
            run("test", Some("failure"), 1),
            run("test", Some("success"), 2),
        ];
        let suites = [
            suite("completed", 1, None, 0),
            suite("completed", 1, None, 0),
        ];

        assert_eq!(
            concluded(&runs, &suites, &[]),
            verdict(Conclusion::Success, &[], &[])
        );
    }

    #[test]
    fn conclude_gives_an_empty_queued_suite_a_grace() {
        let fresh = [suite("queued", 0, None, 10)];
        let stale = [suite("queued", 0, None, 3600)];
        let waiting = [suite("pending", 0, None, 3600)];

        assert_eq!(concluded(&[passed("test")], &fresh, &[]), None);
        assert_eq!(
            concluded(&[passed("test")], &stale, &[]),
            verdict(Conclusion::Success, &[], &[])
        );
        assert_eq!(concluded(&[passed("test")], &waiting, &[]), None);
    }

    #[test]
    fn conclude_waits_for_a_rerun_to_list_its_jobs() {
        let emptied = |age| CheckSuite {
            created_at: at(0),
            ..suite("queued", 0, None, age)
        };

        // One re-run while the poll was going on, and one ten seconds before.
        let during = CheckSuite {
            updated_at: at(NOW + 1),
            ..emptied(0)
        };
        assert_eq!(concluded(&[passed("docs")], &[during], &[]), None);
        assert_eq!(concluded(&[passed("docs")], &[emptied(10)], &[]), None);

        // Once the wait is over, that's when the checks finished.
        let success = conclude(&[passed("docs")], &[emptied(60)], &[], at(NOW)).unwrap();
        assert_eq!(success.conclusion, Conclusion::Success);
        assert_eq!(success.reached_at, at(NOW));
    }

    #[test]
    fn conclude_reads_an_empty_completed_suite() {
        let broken = [suite("completed", 0, Some("startup_failure"), 0)];
        let awaiting_approval = [suite("completed", 0, Some("action_required"), 0)];

        assert_eq!(
            concluded(&[passed("test")], &broken, &[]),
            verdict(Conclusion::Failure, &["CI"], &[])
        );
        assert_eq!(concluded(&[passed("test")], &awaiting_approval, &[]), None);
    }

    #[test]
    fn conclude_times_a_failure_by_its_first_and_a_success_by_its_last() {
        let failed = [
            run("lint", Some("failure"), 1),
            run("test", Some("failure"), 5),
        ];
        let passed = [
            run("lint", Some("success"), 1),
            run("test", Some("success"), 5),
        ];

        let failure = conclude(&failed, &[], &[], at(NOW)).unwrap();
        let success = conclude(&passed, &[], &[], at(NOW)).unwrap();

        assert_eq!(failure.reached_at, at(91));
        assert_eq!(success.reached_at, at(95));
    }

    #[test]
    fn conclude_times_a_job_by_the_last_of_its_runs_to_fail() {
        let older = job("test", Some("failure"), 9);
        let newer = CheckRun {
            id: 10,
            ..job("test", Some("failure"), 1)
        };
        let passed = CheckRun {
            id: 8,
            ..job("test", Some("success"), 11)
        };

        let verdict = conclude(&[older, newer, passed], &[], &[], at(NOW)).unwrap();

        let times = JobTimes {
            started_at: at(89),
            finished_at: at(99),
        };
        assert_eq!(verdict.failed, [("test".to_owned(), Some(times))].into());
    }

    #[test]
    fn conclude_times_only_the_jobs_that_failed_or_were_cancelled() {
        let runs = [
            job("build", Some("success"), 1),
            job("test", Some("failure"), 2),
            job("macos", Some("cancelled"), 3),
            run("coverage", Some("failure"), 4),
        ];

        let verdict = conclude(&runs, &[], &[status("ci/legacy", "error")], at(NOW)).unwrap();

        let times = |id: u64| JobTimes {
            started_at: at(80 + id),
            finished_at: at(90 + id),
        };
        let expected = [
            ("ci/legacy", None),
            ("coverage", None),
            ("macos", Some(times(3))),
            ("test", Some(times(2))),
        ];
        assert_eq!(
            verdict.failed,
            expected
                .into_iter()
                .map(|(name, times)| (name.to_owned(), times))
                .collect()
        );
    }
}
