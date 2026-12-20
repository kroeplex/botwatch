//! The git source: the commits that land on a ref of a local repository, its forced moves,
//! a ref that appears later, and a repository that's missing.

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use botwatch_conformance::config;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::process::Running;
use botwatch_conformance::record;
use botwatch_conformance::record::Record;

/// The ref each test watches.
const MAIN: &str = "refs/heads/main";

/// Runs git in `directory` with `arguments`, as a fixed author and without the user's own
/// config, returning its stdout, trimmed.
fn git(directory: &Path, arguments: &[&str]) -> String {
    let identity = [
        "-c",
        "user.name=Ada Lovelace",
        "-c",
        "user.email=ada@example.com",
    ];
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(directory)
        .args(identity)
        .args(arguments)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");

    let finished = Running::start(command).wait();

    finished.assert_code(0);

    finished.stdout.trim().to_owned()
}

/// Creates a repository at `name` in the scratch directory, on `main`, returning its path.
fn create_repository(harness: &Harness, name: &str) -> PathBuf {
    let path = harness.path(name);

    git(
        harness.root(),
        &["init", "--quiet", "--initial-branch=main", name],
    );

    path
}

/// Commits nothing but `subject` in `repo`, returning the commit's SHA.
fn commit(repo: &Path, subject: &str) -> String {
    git(
        repo,
        &["commit", "--quiet", "--allow-empty", "--message", subject],
    );

    git(repo, &["rev-parse", "HEAD"])
}

/// A git source on `reference` in `repo`, polled often.
fn source(repo: &Path, reference: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "git",
        "repo": repo,
        "ref": reference,
        "poll_interval": config::POLL,
    })
}

/// The records of a run of `source` alone, waiting up to `quiet_timeout` for it.
fn report(harness: &Harness, source: &serde_json::Value, quiet_timeout: &str) -> Vec<Record> {
    harness.watch_alone(source, quiet_timeout).records()
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn git_reports_each_commit_landing_on_its_ref_oldest_first() {
    Harness::test(|harness| {
        let repo = create_repository(harness, "repo");
        let base = commit(&repo, "Start the project");
        let first = commit(&repo, "Add the parser");
        let second = commit(&repo, "Fix the parser's off-by-one");
        let mut watched = source(&repo, MAIN);
        watched["start_after"] = serde_json::json!(base);

        let records = report(harness, &watched, config::AWAKE);

        assert_eq!(
            record::kinds_and_ids(&records),
            [
                ("git.commit_landed", first.as_str()),
                ("git.commit_landed", second.as_str()),
            ],
        );
        assert_eq!(records[0].source, format!("git:{}#{MAIN}", repo.display()));
        assert_eq!(records[0].event["sha"], first);
        assert_eq!(records[0].event["subject"], "Add the parser");
        assert_eq!(records[0].event["author"], "Ada Lovelace");
        assert_eq!(records[0].event["email"], "ada@example.com");
        assert!(records[0].event["time"].is_string());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn git_starts_a_fresh_source_at_the_refs_commit() {
    Harness::test(|harness| {
        let repo = create_repository(harness, "repo");
        let base = commit(&repo, "Start the project");
        let watched = source(&repo, MAIN);
        let key = format!("git:{}#{MAIN}", repo.display());

        let asleep = report(harness, &watched, config::ASLEEP);

        assert_eq!(asleep, []);
        assert_eq!(harness.source_state(&key)["cursor"], base);

        let landed = commit(&repo, "Add the parser");
        let records = report(harness, &watched, config::AWAKE);

        assert_eq!(
            record::kinds_and_ids(&records),
            [("git.commit_landed", landed.as_str())]
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn git_reports_a_forced_move_before_the_new_commits() {
    Harness::test(|harness| {
        let repo = create_repository(harness, "repo");
        let base = commit(&repo, "Start the project");
        let reported = commit(&repo, "Add the parser");
        let mut watched = source(&repo, MAIN);
        watched["start_after"] = serde_json::json!(reported);

        report(harness, &watched, config::ASLEEP);
        git(&repo, &["reset", "--quiet", "--hard", &base]);
        let rewritten = commit(&repo, "Add the parser, rewritten");

        let records = report(harness, &watched, config::AWAKE);

        assert_eq!(
            record::kinds_and_ids(&records),
            [
                ("git.ref_forced", "ref_forced:1"),
                ("git.commit_landed", rewritten.as_str()),
            ],
        );
        assert_eq!(records[0].event["before"], reported);
        assert_eq!(records[0].event["after"], rewritten);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn git_reports_a_rewind_as_a_forced_move_alone() {
    Harness::test(|harness| {
        let repo = create_repository(harness, "repo");
        let base = commit(&repo, "Start the project");
        let reported = commit(&repo, "Add the parser");
        let mut watched = source(&repo, MAIN);
        watched["start_after"] = serde_json::json!(reported);

        report(harness, &watched, config::ASLEEP);
        git(&repo, &["reset", "--quiet", "--hard", &base]);

        let records = report(harness, &watched, config::AWAKE);

        assert_eq!(
            record::kinds_and_ids(&records),
            [("git.ref_forced", "ref_forced:1")]
        );
        assert_eq!(records[0].event["before"], reported);
        assert_eq!(records[0].event["after"], base);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn git_waits_for_a_ref_that_appears_later_starting_at_its_first_commit() {
    Harness::test(|harness| {
        let repo = create_repository(harness, "repo");

        commit(&repo, "Start the project");
        let watched = source(&repo, "refs/heads/release");

        let before = report(harness, &watched, config::ASLEEP);

        assert_eq!(before, []);

        git(&repo, &["branch", "release"]);
        let appeared = report(harness, &watched, config::ASLEEP);

        assert_eq!(appeared, []);

        git(&repo, &["switch", "--quiet", "release"]);
        let landed = commit(&repo, "Prepare the release");
        let records = report(harness, &watched, config::AWAKE);

        assert_eq!(
            record::kinds_and_ids(&records),
            [("git.commit_landed", landed.as_str())]
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn git_fails_on_a_missing_repository() {
    Harness::test(|harness| {
        let watched = source(&harness.path("no-such-repo"), MAIN);

        let records = report(harness, &watched, config::ASLEEP);

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind(), "botwatch.source_failed");
        assert!(!records[0].wake);
        assert!(records[0].event["error"].is_string());
    });
}
