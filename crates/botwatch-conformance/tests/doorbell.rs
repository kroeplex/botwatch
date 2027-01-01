//! The doorbell, against fakes of Pub/Sub's REST API, Slack's Web API and an OAuth token
//! endpoint: the ring subscription it creates, a ring waking the Slack source it names, a run
//! ending at its quiet timeout however its pulls fare, and `botwatch.doorbell_failed` when it
//! goes down.

use std::time::Duration;

use botwatch_conformance::adc::TokenEndpoint;
use botwatch_conformance::config;
use botwatch_conformance::fake::Fake;
use botwatch_conformance::fake::Response;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::process;
use botwatch_conformance::process::Finished;
use botwatch_conformance::pubsub::Call;
use botwatch_conformance::pubsub::Message;
use botwatch_conformance::pubsub::PubSub;
use botwatch_conformance::record;

/// The doorbell's subscription.
const RINGS: &str = "projects/my-project/subscriptions/botwatch-doorbell";

/// The topic the publisher rings.
const RING_TOPIC: &str = "projects/app-project/topics/slack-doorbells";

/// The conversation a ring wakes.
const RUNG: &str = "C0123456789";

/// A conversation no ring wakes.
const QUIET: &str = "C0987654321";

/// The `ts` of each conversation's message from before the runs.
const EARLIER: &str = "1785600000.000100";

/// The `ts` of the message a ring announces.
const ANNOUNCED: &str = "1785600060.000200";

/// Google's and Slack's sides of a test: the token endpoint the runs are authorized by,
/// Pub/Sub, with [`RINGS`] on [`RING_TOPIC`], and Slack.
struct Services {
    pubsub: PubSub,
    slack: Fake,
    _tokens: TokenEndpoint,
}

/// Serves Google's and Slack's sides of a test, with the harness's runs pointed at them.
fn serve(harness: &Harness) -> Services {
    let tokens = TokenEndpoint::start();
    let pubsub = PubSub::start();
    let slack = Fake::start();

    tokens.authorize(harness);
    harness.set_env("BOTWATCH_PUBSUB_API_URL", pubsub.url());
    harness.set_env("BOTWATCH_SLACK_API_URL", slack.url());
    harness.set_env("SLACK_TOKEN", "xoxb-test");
    pubsub.serve(RINGS, RING_TOPIC);

    Services {
        pubsub,
        slack,
        _tokens: tokens,
    }
}

/// A message posted at `ts`.
fn message(ts: &str) -> serde_json::Value {
    serde_json::json!({"type": "message", "ts": ts, "user": "U0ADA", "text": "Deployed 2.4.1."})
}

/// Serves `ts`s, oldest first, as messages making up the whole of `conversation`'s top level.
fn serve_history(slack: &Fake, conversation: &str, ts: &[&str]) {
    let messages: Vec<_> = ts.iter().rev().map(|ts| message(ts)).collect();
    let page = serde_json::json!({
        "ok": true,
        "messages": messages,
        "has_more": false,
        "response_metadata": {"next_cursor": ""},
    });

    slack.serve_where(
        "/conversations.history",
        &[("channel", conversation)],
        Response::json(&page),
    );
}

/// How many times `conversation`'s top level has been read.
fn reads_of(slack: &Fake, conversation: &str) -> usize {
    slack
        .requests()
        .iter()
        .filter(|request| request.parameter("channel") == Some(conversation))
        .count()
}

/// A Slack source on `conversation`'s top level that, while the doorbell is up, polls on a
/// ring at once, and otherwise every 10m.
fn top_level(conversation: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "slack",
        "conversation": conversation,
        "poll_interval": "10m",
        "active_poll_interval": config::POLL,
    })
}

/// A config watching `sources` with a doorbell on [`RINGS`], whose safety net is 10m, waiting
/// up to `quiet_timeout` for an event.
fn ringing(sources: &[serde_json::Value], quiet_timeout: &str) -> serde_json::Value {
    let mut watching = config::watching(sources, quiet_timeout);
    watching["doorbell"] = serde_json::json!({
        "poll_interval": "10m",
        "pubsub": {"topic": RING_TOPIC, "subscription": RINGS},
    });

    watching
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn doorbell_creates_its_ring_subscription_with_its_retention_and_ttl() {
    Harness::test(|harness| {
        let services = serve(harness);

        services.pubsub.serve_missing(RINGS);
        serve_history(&services.slack, RUNG, &[EARLIER]);
        harness.configure(&ringing(&[top_level(RUNG)], config::ASLEEP));
        let finished = harness.watch(&[]);

        finished.assert_code(0);
        assert_eq!(finished.records(), []);
        assert_eq!(
            services.pubsub.creations(RINGS),
            [serde_json::json!({
                "topic": RING_TOPIC,
                "ackDeadlineSeconds": 60,
                "messageRetentionDuration": "259200s",
                "expirationPolicy": {"ttl": "345600s"},
            })],
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn doorbell_ring_wakes_the_slack_source_it_names() {
    Harness::test(|harness| {
        let services = serve(harness);
        let ring = Message::new("ring-1", 120, b"")
            .with_attribute("botwatch", "1")
            .with_attribute("type", "slack")
            .with_attribute("conversation", RUNG)
            .with_attribute("ts", ANNOUNCED);
        let mut watching = ringing(&[top_level(RUNG), top_level(QUIET)], config::AWAKE);
        watching["linger"] = serde_json::json!("1s");

        serve_history(&services.slack, RUNG, &[EARLIER]);
        serve_history(&services.slack, QUIET, &[EARLIER]);
        harness.configure(&watching);
        let mut running = harness.start_watch(&[]);

        process::wait_for("both sources to start", || {
            harness.has_state_for(&format!("slack:{RUNG}"))
                && harness.has_state_for(&format!("slack:{QUIET}"))
        });

        let quiet_reads = reads_of(&services.slack, QUIET);

        serve_history(&services.slack, RUNG, &[EARLIER, ANNOUNCED]);
        services.pubsub.publish(RINGS, ring);
        let posted = running.next_record();
        let finished = running.wait();

        finished.assert_code(0);
        assert_eq!(
            record::kinds_and_ids(std::slice::from_ref(&posted)),
            [("slack.message_posted", ANNOUNCED)]
        );
        assert_eq!(posted.source, format!("slack:{RUNG}"));
        assert_eq!(reads_of(&services.slack, QUIET), quiet_reads);
        assert_eq!(services.pubsub.acknowledged(RINGS), ["ring-1"]);
    });
}

/// How long past its quiet timeout a run with a doorbell may take to end: its start, the
/// doorbell's opening, and its close.
const ENDS_WITHIN: Duration = Duration::from_secs(5);

/// Asserts that `finished`, a run of [`config::ASLEEP`], ended normally at its quiet timeout
/// with nothing to report.
fn assert_ends_quiet(finished: &Finished) {
    let elapsed = finished.elapsed;

    finished.assert_code(0);
    assert_eq!(finished.records(), []);
    assert!(elapsed >= config::ASLEEP_FOR, "{elapsed:?}");
    assert!(elapsed < config::ASLEEP_FOR + ENDS_WITHIN, "{elapsed:?}");
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn doorbell_run_ends_at_its_quiet_timeout_with_nothing_to_report() {
    Harness::test(|harness| {
        let services = serve(harness);

        serve_history(&services.slack, RUNG, &[EARLIER]);
        harness.configure(&ringing(&[top_level(RUNG)], config::ASLEEP));
        let finished = harness.watch(&[]);

        assert_ends_quiet(&finished);
        assert!(!services.pubsub.requests_to(RINGS, "").is_empty());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn doorbell_run_ends_at_its_quiet_timeout_while_its_pulls_fail() {
    Harness::test(|harness| {
        let services = serve(harness);

        services.pubsub.fail(RINGS, Call::Pull, 503, None);
        serve_history(&services.slack, RUNG, &[EARLIER]);
        harness.configure(&ringing(&[top_level(RUNG)], config::ASLEEP));
        let finished = harness.watch(&[]);

        assert_ends_quiet(&finished);
        assert!(!services.pubsub.requests_to(RINGS, ":pull").is_empty());
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn doorbell_reports_doorbell_failed_when_it_goes_down() {
    Harness::test(|harness| {
        let services = serve(harness);

        services.pubsub.fail(RINGS, Call::Get, 403, None);
        serve_history(&services.slack, RUNG, &[EARLIER]);
        harness.configure(&ringing(&[top_level(RUNG)], config::ASLEEP));
        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].kind(), "botwatch.doorbell_failed");
        assert_eq!(records[0].source, "botwatch:doorbell");
        assert!(!records[0].wake);
        assert!(records[0].event["error"].is_string());
        assert!(reads_of(&services.slack, RUNG) >= 1);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn config_refuses_a_pubsub_source_that_rings() {
    Harness::test(|harness| {
        let ring_entry = serde_json::json!({
            "type": "pubsub",
            "subscription": RINGS,
            "topic": RING_TOPIC,
            "rings": "slack",
            "safety_net": "10m",
        });
        harness.configure(&config::watching(
            &[top_level(RUNG), ring_entry],
            config::AWAKE,
        ));

        let finished = harness.watch(&[]);

        finished.assert_code(2);
        assert_eq!(finished.records(), []);
        assert!(finished.stderr.contains("rings"), "{}", finished.stderr);
    });
}
