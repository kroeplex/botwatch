//! The config's `tokens`: the command that prints Slack's or GitHub's token, against a
//! fake of each that accepts one token at a time. When it runs, what it takes over from
//! the environment, a token that expires partway through a run, a command that fails, and
//! what it printed staying out of everything botwatch writes.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use botwatch_conformance::config;
use botwatch_conformance::fake::Fake;
use botwatch_conformance::fake::Response;
use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::harness::STATE;
use botwatch_conformance::process;
use botwatch_conformance::process::Finished;
use botwatch_conformance::record;
use botwatch_conformance::record::Record;

/// The first token a test's command prints.
const TOKEN: &str = "test-token-1";

/// The token its command prints once the first has expired.
const RENEWED: &str = "test-token-2";

/// The token in the environment, which a command's takes the place of.
const FROM_ENVIRONMENT: &str = "test-token-from-the-environment";

const REPO: &str = "octo-org/octo-repo";

/// The source key of the GitHub source on pull request 26.
const PULL_KEY: &str = "github:octo-org/octo-repo#26";

const HEAD: &str = "6dcb09b5b57875f334f61aebed695e2e4193db5e";

/// The source key of the Slack source on the conversation C0123456789.
const CONVERSATION_KEY: &str = "slack:C0123456789";

/// The `ts` a Slack source starts after.
const EARLIER: &str = "1785600000.000100";

/// The `ts` of the one message on a fake Slack.
const POSTED: &str = "1785600060.000200";

/// A shell command that notes its PID in `pid` and prints no token, for at most 90s,
/// until it's sent SIGTERM, when it takes a moment, writes `tidied` and exits.
const TIDYING: &str = r#"
trap 'sleep 0.3; echo > tidied; exit 0' TERM
echo $$ > pid
i=0
while [ "$i" -lt 90 ]; do
    sleep 1
    i=$((i + 1))
done
"#;

/// A fake service that accepts one token at a time, and refuses every other as its API
/// does.
struct Service {
    fake: Fake,
    accepted: Arc<Mutex<String>>,
    refusal: Response,
}

impl Service {
    /// A service that accepts [`TOKEN`], and answers any other with `refusal`.
    fn start(refusal: Response) -> Self {
        Self {
            fake: Fake::start(),
            accepted: Arc::new(Mutex::new(TOKEN.to_owned())),
            refusal,
        }
    }

    /// Accepts `token` alone from now on, so that the one before it has expired.
    fn accept(&self, token: &str) {
        token.clone_into(&mut self.accepted.lock().expect("no test thread panicked"));
    }

    /// Answers requests to `path` that carry the token it accepts with `response`.
    fn serve(&self, path: &str, response: Response) {
        let accepted = Arc::clone(&self.accepted);
        let refusal = self.refusal.clone();

        self.fake.serve_with(path, move |request| {
            let token = accepted.lock().expect("no test thread panicked").clone();
            let is_accepted =
                request.header("authorization") == Some(format!("Bearer {token}").as_str());

            std::future::ready(if is_accepted {
                response.clone()
            } else {
                refusal.clone()
            })
        });
    }

    /// The tokens it has been called with, in order, each run of the same one as one.
    fn tokens(&self) -> Vec<String> {
        let mut tokens: Vec<String> = self
            .fake
            .requests()
            .iter()
            .map(|request| {
                let authorization = request.header("authorization").unwrap_or_default();

                authorization.trim_start_matches("Bearer ").to_owned()
            })
            .collect();

        tokens.dedup();

        tokens
    }
}

/// A fake GitHub with the pull requests 26 and 27, with the harness's runs pointed at it.
struct GitHub(Service);

impl GitHub {
    fn start(harness: &Harness) -> Self {
        let bad_credentials = serde_json::json!({"message": "Bad credentials"});
        let service = Service::start(Response::json(&bad_credentials).with_status(401));

        harness.set_env("BOTWATCH_GITHUB_API_URL", service.fake.url());
        harness.set_env("GITHUB_TOKEN", "");
        harness.set_env(config::RETRY_BACKOFF, config::BRIEF_BACKOFF);

        let github = Self(service);
        github.serve_comments(&[]);

        let empty = |name: &str| Response::json(&serde_json::json!({name: []}));

        for (list, name) in [
            ("check-runs", "check_runs"),
            ("check-suites", "check_suites"),
            ("status", "statuses"),
        ] {
            let path = format!("/repos/{REPO}/commits/{HEAD}/{list}");

            github.0.serve(&path, empty(name));
        }

        for pull in [26, 27] {
            let head = format!("/repos/{REPO}/commits/refs/pull/{pull}/head");

            github.0.serve(&head, Response::text(HEAD));

            for list in ["reviews", "comments"] {
                let path = format!("/repos/{REPO}/pulls/{pull}/{list}");

                github
                    .0
                    .serve(&path, Response::json(&serde_json::json!([])));
            }

            let events = format!("/repos/{REPO}/issues/{pull}/events");

            github
                .0
                .serve(&events, Response::json(&serde_json::json!([])));
        }

        github
    }

    /// Serves `comments`, as many minutes after 2026-08-01T16:00:00Z as each says, on both
    /// pull requests, with GitHub's clock half an hour in.
    fn serve_comments(&self, comments: &[u32]) {
        let comments: Vec<serde_json::Value> = comments
            .iter()
            .map(|minutes| {
                serde_json::json!({
                    "id": minutes,
                    "user": {"login": "octocat", "type": "User"},
                    "body": "Ready for review.",
                    "created_at": format!("2026-08-01T16:{minutes:02}:00Z"),
                    "html_url": format!("https://github.com/{REPO}/pull/26#issuecomment-1"),
                })
            })
            .collect();

        self.0.serve(
            "/rate_limit",
            Response::json(&serde_json::json!({}))
                .with_header("date", "Sat, 01 Aug 2026 16:30:00 GMT"),
        );

        for pull in [26, 27] {
            self.0.serve(
                &format!("/repos/{REPO}/issues/{pull}/comments"),
                Response::json(&serde_json::json!(comments)),
            );
        }
    }
}

/// A source on the pull request `number`, from just before any comment, polled often.
fn pull(number: u64) -> serde_json::Value {
    serde_json::json!({
        "type": "github",
        "repo": REPO,
        "pull": number,
        "start_after": "2026-08-01T16:00:00Z",
        "poll_interval": config::POLL,
    })
}

/// A fake Slack with one message in every conversation, with the harness's runs pointed at
/// it, that refuses a token with `error`.
fn start_slack(harness: &Harness, error: &str) -> Service {
    let service = Service::start(Response::json(&serde_json::json!({
        "ok": false,
        "error": error,
    })));

    harness.set_env("BOTWATCH_SLACK_API_URL", service.fake.url());
    harness.set_env("SLACK_TOKEN", "");

    service.serve(
        "/conversations.history",
        Response::json(&serde_json::json!({
            "ok": true,
            "messages": [
                {"type": "message", "ts": POSTED, "user": "U0GRACE", "text": "Ready for review."},
            ],
            "has_more": false,
        })),
    );

    service
}

/// A source on the top level of the conversation `id`, from before its message, polled
/// often.
fn conversation(id: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "slack",
        "conversation": id,
        "start_after": EARLIER,
        "poll_interval": config::POLL,
    })
}

/// A shell command for the token of `kind` that notes each of its runs, and prints the file
/// `<kind>-token` beside the config.
fn printing(kind: &str) -> serde_json::Value {
    let script = format!("echo run >> {kind}-runs; cat {kind}-token");

    serde_json::json!(["sh", "-c", script])
}

/// Has [`printing`]'s command for `kind` print `token` from now on.
fn set_token(harness: &Harness, kind: &str, token: &str) {
    harness.write(&format!("{kind}-token"), &format!("{token}\n"));
}

/// How many times [`printing`]'s command for `kind` has run.
fn runs(harness: &Harness, kind: &str) -> usize {
    std::fs::read_to_string(harness.path(&format!("{kind}-runs")))
        .unwrap_or_default()
        .lines()
        .count()
}

/// Configures `sources`, with the token commands `tokens`, waiting up to `quiet_timeout`.
fn configure(
    harness: &Harness,
    tokens: &serde_json::Value,
    sources: &[serde_json::Value],
    quiet_timeout: &str,
) {
    let mut watching = config::watching(sources, quiet_timeout);
    watching["tokens"] = tokens.clone();

    harness.configure(&watching);
}

/// Runs what's configured to its end, expecting it to end normally.
fn watch(harness: &Harness) -> Finished {
    let finished = harness.watch(&[]);

    finished.assert_code(0);

    finished
}

/// The error of the one record among `records`, of the event type `kind`.
fn only_error<'a>(records: &'a [Record], kind: &str) -> &'a str {
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].kind(), kind, "{records:?}");

    records[0].event["error"]
        .as_str()
        .expect("the event says what went wrong")
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_command_prints_the_token_once_for_every_source_of_its_type() {
    Harness::test(|harness| {
        let github = GitHub::start(harness);
        let slack = start_slack(harness, "invalid_auth");

        harness.set_env("GITHUB_TOKEN", FROM_ENVIRONMENT);
        harness.set_env("SLACK_TOKEN", FROM_ENVIRONMENT);
        harness.write("github-token", &format!("\n  {TOKEN} \n\n"));
        set_token(harness, "slack", TOKEN);
        github.serve_comments(&[10]);

        let sources = [
            pull(26),
            pull(27),
            conversation("C0123456789"),
            conversation("C0123456780"),
        ];
        let mut watching = config::watching(&sources, config::AWAKE);
        watching["tokens"] =
            serde_json::json!({"github": printing("github"), "slack": printing("slack")});
        watching["linger"] = serde_json::json!("2s");
        harness.configure(&watching);
        let records = watch(harness).records();

        assert_eq!(
            record::kinds_and_sources(&records),
            [
                ("github.comment_posted", PULL_KEY),
                ("github.comment_posted", "github:octo-org/octo-repo#27"),
                ("slack.message_posted", "slack:C0123456780"),
                ("slack.message_posted", CONVERSATION_KEY),
            ],
        );
        assert_eq!(github.0.tokens(), [TOKEN]);
        assert_eq!(slack.tokens(), [TOKEN]);
        assert_eq!(runs(harness, "github"), 1);
        assert_eq!(runs(harness, "slack"), 1);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_command_does_not_run_while_no_source_needs_its_token() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", "{\"id\": 1}\n");
        let tokens = serde_json::json!({"github": printing("github"), "slack": printing("slack")});

        configure(
            harness,
            &tokens,
            &[config::file_from_start(&log)],
            config::AWAKE,
        );
        let records = watch(harness).records();

        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(runs(harness, "github"), 0);
        assert_eq!(runs(harness, "slack"), 0);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_type_without_a_command_still_needs_its_variable() {
    Harness::test(|harness| {
        let _github = GitHub::start(harness);
        let _slack = start_slack(harness, "invalid_auth");
        let sources = [pull(26), conversation("C0123456789")];

        configure(
            harness,
            &serde_json::json!({"github": printing("github")}),
            &sources,
            config::AWAKE,
        );
        let finished = harness.watch(&[]);

        finished.assert_code(2);
        assert!(
            finished.stderr.contains("set SLACK_TOKEN"),
            "{}",
            finished.stderr
        );
        assert_eq!(runs(harness, "github"), 0);
    });
}

/// Two sources share each token, and the second expires as the first did.
#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_run_goes_on_through_every_token_that_expires_fetching_each_once() {
    Harness::test(|harness| {
        let github = GitHub::start(harness);
        let last = "test-token-3";

        set_token(harness, "github", TOKEN);
        configure(
            harness,
            &serde_json::json!({"github": printing("github")}),
            &[pull(26), pull(27)],
            config::AWAKE,
        );
        let running = harness.start_watch(&[]);
        let is_watching = || {
            harness.has_state_for(PULL_KEY) && harness.has_state_for("github:octo-org/octo-repo#27")
        };

        process::wait_for("the sources to start", is_watching);

        set_token(harness, "github", RENEWED);
        github.0.accept(RENEWED);
        process::wait_for("the second token", || {
            github
                .0
                .tokens()
                .last()
                .is_some_and(|token| token == RENEWED)
        });

        // Long enough for both sources to have polled with it.
        std::thread::sleep(Duration::from_secs(1));

        set_token(harness, "github", last);
        github.serve_comments(&[20]);
        github.0.accept(last);
        let finished = running.wait();

        finished.assert_code(0);
        let records = finished.records();

        assert!(!records.is_empty());
        assert!(
            records
                .iter()
                .all(|record| record.kind() == "github.comment_posted"),
            "{records:?}"
        );
        assert_eq!(runs(harness, "github"), 3);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn slack_goes_on_with_another_token_whichever_way_it_refuses_the_last() {
    for error in [
        "account_inactive",
        "invalid_auth",
        "not_authed",
        "token_expired",
        "token_revoked",
    ] {
        Harness::test(|harness| {
            let slack = start_slack(harness, error);

            // The first token has already expired.
            slack.accept(RENEWED);
            harness.write(
                "print-token",
                &format!("test -e printed && echo {RENEWED} || echo {TOKEN}\ntouch printed\n"),
            );
            configure(
                harness,
                &serde_json::json!({"slack": ["sh", "print-token"]}),
                &[conversation("C0123456789")],
                config::AWAKE,
            );
            let records = watch(harness).records();

            assert_eq!(
                record::kinds_and_ids(&records),
                [("slack.message_posted", POSTED)],
                "{error}"
            );
            assert_eq!(slack.tokens(), [TOKEN, RENEWED], "{error}");
        });
    }
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_source_fails_once_the_command_has_no_token_that_is_accepted() {
    // The same token again, and a new one refused too.
    for second in [TOKEN, RENEWED] {
        Harness::test(|harness| {
            let github = GitHub::start(harness);
            let slack = start_slack(harness, "token_expired");
            let script = |kind: &str| {
                format!(
                    "test -e {kind}-runs && echo {second} || echo {TOKEN}; echo run >> {kind}-runs"
                )
            };

            github.0.accept("test-token-of-no-one");
            slack.accept("test-token-of-no-one");
            configure(
                harness,
                &serde_json::json!({
                    "github": ["sh", "-c", script("github")],
                    "slack": ["sh", "-c", script("slack")],
                }),
                &[pull(26), conversation("C0123456789")],
                config::ASLEEP,
            );
            let records = watch(harness).records();
            let errors: Vec<&str> = records
                .iter()
                .filter_map(|record| record.event["error"].as_str())
                .collect();

            assert_eq!(
                record::kinds_and_sources(&records),
                [
                    ("botwatch.source_failed", PULL_KEY),
                    ("botwatch.source_failed", CONVERSATION_KEY),
                ],
                "{records:?}"
            );
            assert!(
                errors
                    .iter()
                    .any(|error| error.ends_with("HTTP 401: Bad credentials")),
                "{errors:?}"
            );
            assert!(
                errors.contains(&"conversations.history: token_expired"),
                "{errors:?}"
            );
            assert_eq!(runs(harness, "github"), 2);
            assert_eq!(runs(harness, "slack"), 2);
        });
    }
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_command_that_fails_takes_its_source_down_until_it_prints_a_token() {
    Harness::test(|harness| {
        let github = GitHub::start(harness);

        github.serve_comments(&[10]);
        configure(
            harness,
            &serde_json::json!({"github": [
                "sh", "-c", "test -e github-token || { echo 'not signed in' >&2; exit 4; }; cat github-token",
            ]}),
            &[pull(26)],
            config::AWAKE,
        );
        let mut running = harness.start_watch(&[]);
        let down = running.next_record();

        set_token(harness, "github", TOKEN);
        let finished = running.wait();

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(down.kind(), "botwatch.source_down");
        assert_eq!(down.source, PULL_KEY);
        assert_eq!(
            down.event["error"],
            "tokens.github: sh: exit status 4: not signed in"
        );
        assert_eq!(records.len(), 2, "{records:?}");
        assert_eq!(records[1].kind(), "github.comment_posted");
        assert_eq!(github.0.tokens(), [TOKEN]);
    });
}

/// The first token has expired by the time the command fails.
#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_command_that_fails_to_renew_a_token_takes_its_source_down_until_it_does() {
    Harness::test(|harness| {
        let github = GitHub::start(harness);

        set_token(harness, "github", TOKEN);
        configure(
            harness,
            &serde_json::json!({"github": printing("github")}),
            &[pull(26)],
            config::AWAKE,
        );
        let mut running = harness.start_watch(&[]);
        process::wait_for("the source to start", || harness.has_state_for(PULL_KEY));

        std::fs::remove_file(harness.path("github-token")).expect("removing the token");
        github.serve_comments(&[20]);
        github.0.accept(RENEWED);
        let down = running.next_record();

        set_token(harness, "github", RENEWED);
        let finished = running.wait();

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(down.kind(), "botwatch.source_down");
        assert_eq!(records.len(), 2, "{records:?}");
        assert_eq!(records[1].kind(), "github.comment_posted");
        assert_eq!(github.0.tokens(), [TOKEN, RENEWED]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_failing_command_runs_again_no_sooner_than_a_poll_and_not_for_each_source() {
    Harness::test(|harness| {
        let _github = GitHub::start(harness);
        let sources: Vec<serde_json::Value> = (1..=6)
            .map(|number| {
                let mut source = pull(number);
                source["poll_interval"] = serde_json::json!("1s");

                source
            })
            .collect();

        // There's no `github-token` for it to print.
        configure(
            harness,
            &serde_json::json!({"github": printing("github")}),
            &sources,
            "3s",
        );
        let finished = watch(harness);
        let records = finished.records();
        let polls = usize::try_from(finished.elapsed.as_secs()).expect("a short run") + 1;
        let runs = runs(harness, "github");

        assert_eq!(records.len(), 6, "{records:?}");
        assert!(
            records
                .iter()
                .all(|record| record.kind() == "botwatch.source_down"),
            "{records:?}"
        );
        assert!((2..=polls).contains(&runs), "{runs} runs in {polls} polls");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_command_that_cannot_start_fails_its_source() {
    Harness::test(|harness| {
        let _github = GitHub::start(harness);

        configure(
            harness,
            &serde_json::json!({"github": ["botwatch-no-such-command", "token"]}),
            &[pull(26)],
            config::ASLEEP,
        );
        let records = watch(harness).records();
        let error = only_error(&records, "botwatch.source_failed");

        assert!(
            error.starts_with("tokens.github: cannot start botwatch-no-such-command: "),
            "{error}"
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn what_a_command_prints_is_nowhere_in_what_botwatch_writes() {
    let too_much = "leaked-token".repeat(10_000);

    for (output, script, reason) in [
        ("", "cat output", "printed no token"),
        (" \n\n", "cat output", "printed no token"),
        (
            "leaked-token\nleaked-token\n",
            "cat output",
            "printed more than one line, not just a token",
        ),
        (
            "a leaked-token",
            "cat output",
            "printed a space or another character that can't be in a token",
        ),
        (
            "leaked-token\u{e9}",
            "cat output",
            "printed a space or another character that can't be in a token",
        ),
        ("leaked-token", "cat output; exit 3", "exit status 3"),
        (&too_much, "cat output", "printed more than 65536 bytes"),
    ] {
        Harness::test(|harness| {
            let github = GitHub::start(harness);

            harness.set_env("BOTWATCH_LOG", "trace");
            harness.write("output", output);
            configure(
                harness,
                &serde_json::json!({"github": ["sh", "-c", script]}),
                &[pull(26)],
                config::ASLEEP,
            );
            let finished = watch(harness);
            let records = finished.records();
            let state = std::fs::read_to_string(harness.path(STATE)).unwrap_or_default();

            assert_eq!(
                only_error(&records, "botwatch.source_down"),
                format!("tokens.github: sh: {reason}")
            );
            assert_eq!(github.0.tokens(), [""; 0]);

            for written in [&finished.stdout, &finished.stderr, &state] {
                assert!(!written.contains("leaked"), "{written}");
            }
        });
    }
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_printed_token_is_in_no_log_and_no_commands_environment() {
    Harness::test(|harness| {
        let github = GitHub::start(harness);
        let slack = start_slack(harness, "invalid_auth");

        // It prints its environment once both services have been called.
        let mut environment = config::command(
            "environment",
            &[
                "sh",
                "-c",
                "while ! test -e called; do sleep 0.05; done; env",
            ],
        );
        environment["start_after"] = serde_json::json!("");

        let mut quiet_conversation = conversation("C0123456789");
        quiet_conversation["start_after"] = serde_json::json!(POSTED);

        harness.set_env("BOTWATCH_LOG", "trace");
        set_token(harness, "github", TOKEN);
        set_token(harness, "slack", TOKEN);
        configure(
            harness,
            &serde_json::json!({"github": printing("github"), "slack": printing("slack")}),
            &[pull(26), quiet_conversation, environment],
            config::AWAKE,
        );
        let running = harness.start_watch(&[]);

        process::wait_for("a call to each service", || {
            !github.0.tokens().is_empty() && !slack.tokens().is_empty()
        });
        harness.write("called", "");
        let finished = running.wait();

        finished.assert_code(0);
        let records = finished.records();
        let state = std::fs::read_to_string(harness.path(STATE)).expect("reading the state file");

        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].source, "command:environment");
        assert!(
            records[0].event["output"]
                .as_str()
                .is_some_and(|output| output.contains("PATH=")),
            "{records:?}"
        );

        for written in [&finished.stdout, &finished.stderr, &state] {
            assert!(!written.contains(TOKEN), "{written}");
        }
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_run_that_ends_stops_a_command_still_running_and_lets_it_tidy_up() {
    Harness::test(|harness| {
        let _github = GitHub::start(harness);

        configure(
            harness,
            &serde_json::json!({"github": ["sh", "-c", TIDYING]}),
            &[pull(26)],
            config::ASLEEP,
        );
        let finished = watch(harness);
        let pid = std::fs::read_to_string(harness.path("pid")).expect("the command started");
        let pid = pid.trim().parse().expect("a PID is a number");

        assert_eq!(finished.records(), []);
        process::wait_for("the command to be gone", || !process::is_running(pid));
        assert!(harness.path("tidied").exists());
    });
}

/// Peeks at what's configured for up to three seconds.
fn peek(harness: &Harness) -> Finished {
    harness.run(&[
        "peek",
        "--config",
        CONFIG,
        "--state",
        STATE,
        "--timeout",
        "3s",
    ])
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_peek_reads_with_the_token_its_command_prints() {
    Harness::test(|harness| {
        let github = GitHub::start(harness);

        github.serve_comments(&[10]);
        configure(
            harness,
            &serde_json::json!({"github": printing("github")}),
            &[pull(26)],
            config::ASLEEP,
        );
        let failing = peek(harness);
        let failed_runs = runs(harness, "github");

        set_token(harness, "github", TOKEN);
        let found = peek(harness);

        failing.assert_code(4);
        assert_eq!(
            record::kinds_and_sources(&failing.records()),
            [
                ("botwatch.source_down", PULL_KEY),
                ("botwatch.source_unchecked", PULL_KEY),
            ],
        );
        found.assert_code(0);
        assert_eq!(
            record::kinds_and_sources(&found.records()),
            [("github.comment_posted", PULL_KEY)],
        );
        assert_eq!(runs(harness, "github"), failed_runs + 1);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn the_editing_commands_keep_the_token_commands_and_show_prints_them() {
    Harness::test(|harness| {
        let tokens = serde_json::json!({"github": ["gh", "auth", "token"]});

        harness.write(
            CONFIG,
            "tokens:\n  github: [gh, auth, token]\nsources: []\n",
        );

        for line in [
            "add --config watch.yaml github octo-org/octo-repo#26",
            "add --config watch.yaml file log.jsonl",
            "remove --config watch.yaml github:octo-org/octo-repo#26",
            "defaults --config watch.yaml github --poll-interval 2m",
        ] {
            let arguments: Vec<&str> = line.split_whitespace().collect();

            harness.run(&arguments).assert_code(0);
            assert_eq!(harness.yaml(CONFIG)["tokens"], tokens, "{line}");
        }

        let table = harness.run(&["show", "--config", CONFIG]);
        let shown = harness.run(&["show", "--config", CONFIG, "--json"]);
        let shown: serde_json::Value =
            serde_json::from_str(&shown.stdout).expect("show --json prints one JSON object");

        table.assert_code(0);
        assert!(
            table
                .stdout
                .contains("token for github from [\"gh\", \"auth\", \"token\"]\n"),
            "{}",
            table.stdout
        );
        assert_eq!(
            shown["tokens"],
            serde_json::json!({"slack": null, "github": ["gh", "auth", "token"]})
        );
    });
}

/// A token pasted in place of its command isn't printed back.
#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn a_config_is_refused_for_a_token_command_that_is_not_one_naming_its_key() {
    Harness::test(|harness| {
        for (written, key) in [
            ("tokens: test-token-pasted", "tokens"),
            ("tokens: {github: test-token-pasted}", "tokens.github"),
            ("tokens: {github: []}", "tokens.github"),
            ("tokens: {github: null}", "tokens.github"),
            (
                "tokens: {github: [head, -1, test-token-pasted]}",
                "tokens.github",
            ),
            (
                "tokens: {github: [\"test-token-pasted\\0\"]}",
                "tokens.github",
            ),
            ("tokens: {slack: {command: [cat, token]}}", "tokens.slack"),
            ("tokens: {file: [cat, token]}", "tokens.file"),
            ("tokens: {gitlab: [cat, token]}", "tokens.gitlab"),
        ] {
            harness.write(CONFIG, &format!("{written}\nsources: []\n"));

            for command in ["show", "run"] {
                let finished = harness.run(&[command, "--config", CONFIG]);

                finished.assert_code(2);
                assert!(finished.stderr.contains(key), "{}", finished.stderr);
                assert!(!finished.stderr.contains("pasted"), "{}", finished.stderr);
            }
        }
    });
}
