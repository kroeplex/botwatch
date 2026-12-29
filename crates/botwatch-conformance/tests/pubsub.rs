//! The Pub/Sub source, against fakes of Pub/Sub's REST API and of an OAuth token endpoint:
//! its credentials, where a fresh source starts, its events, redeliveries, `include` and
//! `fields`, its delay, going down, the errors that fail it, creating its subscription, a
//! newer run's takeover, and what a peek makes of it.

use botwatch_conformance::adc;
use botwatch_conformance::adc::TokenEndpoint;
use botwatch_conformance::clock;
use botwatch_conformance::config;
use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::harness::STATE;
use botwatch_conformance::process;
use botwatch_conformance::process::Finished;
use botwatch_conformance::pubsub::Call;
use botwatch_conformance::pubsub::Message;
use botwatch_conformance::pubsub::PubSub;
use botwatch_conformance::record;
use botwatch_conformance::record::Record;
use chrono::DateTime;
use chrono::Utc;
use nix::sys::signal::Signal;

/// The subscription each test watches.
const SUBSCRIPTION: &str = "projects/my-project/subscriptions/botwatch-alerts";

/// The topic [`SUBSCRIPTION`] is attached to.
const TOPIC: &str = "projects/my-project/topics/alerts";

/// The source key of a Pub/Sub source on [`SUBSCRIPTION`].
const KEY: &str = "pubsub:projects/my-project/subscriptions/botwatch-alerts";

/// The OAuth scope a Pub/Sub source's token is granted for.
const SCOPE: &str = "https://www.googleapis.com/auth/pubsub";

/// Google's side of a test: the token endpoint the runs are authorized by, and Pub/Sub, with
/// [`SUBSCRIPTION`] on [`TOPIC`].
struct Google {
    tokens: TokenEndpoint,
    pubsub: PubSub,
}

/// Serves Google's side of a test, with the harness's runs pointed at it.
fn serve_google(harness: &Harness) -> Google {
    let tokens = TokenEndpoint::start();
    let pubsub = PubSub::start();

    tokens.authorize(harness);
    harness.set_env("BOTWATCH_PUBSUB_API_URL", pubsub.url());
    pubsub.serve(SUBSCRIPTION, TOPIC);

    Google { tokens, pubsub }
}

/// A Pub/Sub source on [`SUBSCRIPTION`].
fn source() -> serde_json::Value {
    serde_json::json!({"type": "pubsub", "subscription": SUBSCRIPTION})
}

/// A message with the ID `id`, published `published` seconds into Pub/Sub's clock, whose
/// payload is `value` as JSON.
fn json_message(id: &str, published: u32, value: &serde_json::Value) -> Message {
    Message::new(id, published, value.to_string().as_bytes())
}

/// The records of a run of `source` alone, waiting up to `quiet_timeout` for it.
fn report(harness: &Harness, source: &serde_json::Value, quiet_timeout: &str) -> Vec<Record> {
    harness.watch_alone(source, quiet_timeout).records()
}

/// Configures `sources`, waiting up to `quiet_timeout` for them and lingering `linger` after
/// the first event.
fn configure_lingering(
    harness: &Harness,
    sources: &[serde_json::Value],
    quiet_timeout: &str,
    linger: &str,
) {
    let mut watching = config::watching(sources, quiet_timeout);
    watching["linger"] = serde_json::json!(linger);

    harness.configure(&watching);
}

/// A peek at the config and the state file, looking for up to `timeout`.
fn peek(harness: &Harness, timeout: &str) -> Finished {
    harness.run(&[
        "peek",
        "--config",
        CONFIG,
        "--state",
        STATE,
        "--timeout",
        timeout,
    ])
}

/// Each record's event type and its `reason`, as a peek gives a source it left unchecked.
fn reasons(records: &[Record]) -> Vec<(&str, &str)> {
    records
        .iter()
        .map(|record| (record.kind(), record.event["reason"].as_str().unwrap_or("")))
        .collect()
}

/// The authorization each request to `pubsub` carried.
fn authorizations(pubsub: &PubSub) -> Vec<Option<String>> {
    pubsub
        .exchanges()
        .iter()
        .map(|exchange| exchange.request.header("authorization").map(str::to_owned))
        .collect()
}

/// The `started` of the source on [`SUBSCRIPTION`] in the state file.
fn started(harness: &Harness) -> DateTime<Utc> {
    let started = harness.source_state(KEY)["started"].clone();
    let started = started.as_str().expect("a time is a string");

    DateTime::parse_from_rfc3339(started)
        .expect("a source's start is RFC 3339")
        .to_utc()
}

/// Asserts that a peek prints the pending message `1001` alone, as a record that would wake
/// the caller, without a `seq`, and exits 0.
fn assert_peek_prints_the_pending_message(harness: &Harness) {
    let finished = peek(harness, "10s");

    finished.assert_code(0);
    let records = finished.records();

    assert_eq!(
        record::kinds_and_ids(&records),
        [("pubsub.message_received", "1001")]
    );
    assert!(records[0].wake);
    assert_eq!(records[0].seq, None);
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_needs_a_state_file() {
    Harness::test(|harness| {
        let _google = serve_google(harness);

        harness.configure(&config::watching(&[source()], config::ASLEEP));
        let finished = harness.run(&["run", "--config", CONFIG]);

        finished.assert_code(2);
        assert_eq!(finished.stdout, "");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_reads_with_a_token_from_a_jwt_bearer_grant() {
    Harness::test(|harness| {
        let google = serve_google(harness);

        report(harness, &source(), config::ASLEEP);

        let grants = google.tokens.grants();

        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0]["grant_type"], adc::JWT_BEARER);

        let claims = adc::claims(&grants[0]);
        let bearer = Some(format!("Bearer {}", adc::token(1)));
        let sent = authorizations(&google.pubsub);

        assert_eq!(claims["iss"], adc::CLIENT_EMAIL);
        assert_eq!(claims["scope"], SCOPE);
        assert!(!sent.is_empty());
        assert!(sent.iter().all(|sent| *sent == bearer), "{sent:?}");
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_refreshes_its_token_after_a_401() {
    Harness::test(|harness| {
        let google = serve_google(harness);

        google.pubsub.fail(SUBSCRIPTION, Call::Get, 401, Some(1));
        harness.configure(&config::watching(&[source()], config::AWAKE));
        let running = harness.start_watch(&[]);

        process::wait_for("the source to start", || harness.has_state_for(KEY));
        running.signal(Signal::SIGTERM);

        let finished = running.wait();

        finished.assert_code(143);
        assert_eq!(finished.records(), []);
        assert_eq!(google.tokens.grants().len(), 2);

        let lookups = google.pubsub.requests_to(SUBSCRIPTION, "");
        let sent: Vec<_> = lookups
            .iter()
            .map(|request| request.header("authorization"))
            .collect();
        let first = format!("Bearer {}", adc::token(1));
        let second = format!("Bearer {}", adc::token(2));

        assert_eq!(sent, [Some(first.as_str()), Some(second.as_str())]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_fails_after_three_tries_find_no_credentials() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let missing = harness.path("no-such-key.json");

        harness.set_env(
            "GOOGLE_APPLICATION_CREDENTIALS",
            missing.to_str().expect("the scratch path is UTF-8"),
        );
        let records = report(harness, &source(), config::AWAKE);

        assert_eq!(
            record::kinds_and_sources(&records),
            [("botwatch.source_failed", KEY)]
        );
        assert!(records[0].wake);
        assert_eq!(google.tokens.grants().len(), 0);
        assert_eq!(google.pubsub.exchanges().len(), 0);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_starts_a_fresh_source_from_the_opening_calls_date() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let closed = serde_json::json!({"alert": "disk-full", "state": "closed"});
        let open = serde_json::json!({"alert": "disk-full", "state": "open"});
        let resolved = serde_json::json!({"alert": "disk-full", "state": "resolved"});

        google.pubsub.set_clock(60);
        google
            .pubsub
            .publish(SUBSCRIPTION, json_message("1001", 30, &closed));
        google
            .pubsub
            .publish(SUBSCRIPTION, json_message("1002", 60, &open));
        google
            .pubsub
            .publish(SUBSCRIPTION, json_message("1003", 90, &resolved));
        let records = report(harness, &source(), config::AWAKE);

        // Only what was published before the source started is dropped, so a message
        // published in the same instant is reported.
        assert_eq!(
            record::kinds_and_ids(&records),
            [
                ("pubsub.message_received", "1002"),
                ("pubsub.message_received", "1003"),
            ],
        );
        assert_eq!(started(harness), clock::instant(60));
        assert_eq!(
            google.pubsub.acknowledged(SUBSCRIPTION),
            ["1001", "1002", "1003"]
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_reports_json_number_text_and_empty_payloads() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let messages = [
            Message::new("1001", 61, br#"{"level": "error"}"#).with_attribute("severity", "high"),
            Message::new("1002", 62, b"123"),
            Message::new("1003", 63, b"disk full on web-1"),
            Message::new("1004", 64, b"").with_attribute("severity", "low"),
        ];

        for message in messages {
            google.pubsub.publish(SUBSCRIPTION, message);
        }

        let records = report(harness, &source(), config::AWAKE);
        let data: Vec<_> = records
            .iter()
            .map(|record| record.event["data"].clone())
            .collect();

        assert_eq!(
            record::kinds_and_ids(&records),
            [
                ("pubsub.message_received", "1001"),
                ("pubsub.message_received", "1002"),
                ("pubsub.message_received", "1003"),
                ("pubsub.message_received", "1004"),
            ],
        );
        assert_eq!(
            data,
            [
                serde_json::json!({"level": "error"}),
                serde_json::json!(123),
                serde_json::json!("disk full on web-1"),
                serde_json::json!(""),
            ],
        );
        assert_eq!(
            records[0].event["attributes"],
            serde_json::json!({"severity": "high"})
        );
        assert_eq!(records[1].event["attributes"], serde_json::json!({}));
        assert_eq!(records[0].event.get("error"), None);
        assert_eq!(records[0].time(), clock::instant(61));
        assert_eq!(records[3].time(), clock::instant(64));
    });
}

/// The record of a run that reports the message `1001`, saving it, and is killed before its
/// acknowledgement lands, which leaves the message leased until its lease lapses.
fn report_and_die_before_acknowledging(harness: &Harness, pubsub: &PubSub) -> Record {
    let alert = serde_json::json!({"alert": "disk-full", "state": "open"});

    pubsub.stall(SUBSCRIPTION, Call::Acknowledge);
    pubsub.publish(SUBSCRIPTION, json_message("1001", 90, &alert));
    harness.configure(&config::watching(&[source()], config::AWAKE));
    let mut running = harness.start_watch(&[]);
    let reported = running.next_record();

    running.signal(Signal::SIGKILL);

    running.wait().assert_code(137);
    assert_eq!(reported.id(), "1001");
    assert_eq!(pubsub.acknowledged(SUBSCRIPTION), Vec::<String>::new());

    pubsub.release(SUBSCRIPTION, Call::Acknowledge);

    reported
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_drops_a_redelivery_it_has_seen_while_its_buffered_event_replays() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let reported = report_and_die_before_acknowledging(harness, &google.pubsub);

        google.pubsub.lapse_leases(SUBSCRIPTION);

        // Long enough for the redelivery to be pulled and dropped after the replay wakes.
        configure_lingering(harness, &[source()], config::ASLEEP, "2s");
        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(
            record::kinds_and_ids(&records),
            [("pubsub.message_received", "1001")]
        );
        assert!(records[0].replay);
        assert_eq!(records[0].seq(), reported.seq());
        assert_eq!(google.pubsub.acknowledged(SUBSCRIPTION), ["1001"]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_drops_a_redelivery_it_has_seen_while_it_holds_a_newer_message() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let reported = report_and_die_before_acknowledging(harness, &google.pubsub);
        let mut delayed = source();
        delayed["delay"] = serde_json::json!("3s");

        google.pubsub.publish(
            SUBSCRIPTION,
            json_message("1002", 120, &serde_json::json!({"alert": "cpu-high"})),
        );
        harness.configure(&config::watching(&[delayed], config::AWAKE));
        let running = harness.start_watch(&["--ack", &reported.seq().to_string()]);

        // Every lease lapses once the run has saved that it holds the newer message, so both
        // come again well before the delay is up: the one it has seen, and the one it holds.
        process::wait_for("the run to hold the newer message", || {
            harness.source_state(KEY)["held_since"].is_string()
        });
        google.pubsub.lapse_leases(SUBSCRIPTION);

        let finished = running.wait();

        finished.assert_code(0);
        assert_eq!(
            record::kinds_and_ids(&finished.records()),
            [("pubsub.message_received", "1002")]
        );
        assert_eq!(google.pubsub.acknowledged(SUBSCRIPTION), ["1001", "1002"]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_include_and_fields_cut_the_view_acknowledging_the_rest_at_once() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let messages = [
            json_message(
                "1001",
                61,
                &serde_json::json!({"level": "error", "host": "web-1"}),
            )
            .with_attribute("severity", "high")
            .with_attribute("project", "web"),
            json_message(
                "1002",
                62,
                &serde_json::json!({"level": "info", "host": "web-2"}),
            )
            .with_attribute("severity", "low"),
            json_message(
                "1003",
                63,
                &serde_json::json!({"level": "fatal", "host": "db-1"}),
            )
            .with_attribute("severity", "critical"),
        ];
        let mut filtered = source();
        filtered["include"] = serde_json::json!([{"attributes.severity": "high|critical"}]);
        filtered["fields"] = serde_json::json!(["attributes.severity", "data.level"]);

        for message in messages {
            google.pubsub.publish(SUBSCRIPTION, message);
        }

        let records = report(harness, &filtered, config::AWAKE);

        assert_eq!(
            record::kinds_and_ids(&records),
            [
                ("pubsub.message_received", "1001"),
                ("pubsub.message_received", "1003"),
            ],
        );
        assert_eq!(
            records[0].event["attributes"],
            serde_json::json!({"severity": "high"})
        );
        assert_eq!(
            records[0].event["data"],
            serde_json::json!({"level": "error"})
        );
        assert_eq!(
            google.pubsub.acknowledged(SUBSCRIPTION),
            ["1001", "1002", "1003"]
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_reports_all_but_the_messages_its_unless_matches() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let mut filtered = source();
        filtered["include"] = serde_json::json!([{"unless": {"data.type": "heartbeat"}}]);

        for (id, published, value) in [
            ("1001", 61, serde_json::json!({"type": "heartbeat"})),
            ("1002", 62, serde_json::json!({"type": "error"})),
            ("1003", 63, serde_json::json!({"level": "fatal"})),
        ] {
            google
                .pubsub
                .publish(SUBSCRIPTION, json_message(id, published, &value));
        }

        let records = report(harness, &filtered, config::AWAKE);

        assert_eq!(
            record::kinds_and_ids(&records),
            [
                ("pubsub.message_received", "1002"),
                ("pubsub.message_received", "1003"),
            ],
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_holds_messages_for_its_delay_from_held_since_across_a_hand_back() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let mut delayed = source();
        delayed["delay"] = serde_json::json!("10m");

        google.pubsub.publish(
            SUBSCRIPTION,
            json_message("1001", 90, &serde_json::json!({"alert": "disk-full"})),
        );
        harness.configure(&config::watching(&[delayed.clone()], config::AWAKE));
        let holding = harness.start_watch(&[]);

        process::wait_for("the run to hold the message", || {
            harness.source_state(KEY)["held_since"].is_string()
        });
        holding.signal(Signal::SIGTERM);

        let held = holding.wait();

        held.assert_code(143);
        assert_eq!(held.records(), []);
        assert_eq!(google.pubsub.handed_back(SUBSCRIPTION), ["1001"]);

        // A day before Pub/Sub's clock starts is past by either clock, so a run that keeps the
        // saved deadline reports at once, and one that starts a new delay holds until the test
        // times out.
        let mut state = harness.state();
        state["sources"][KEY]["held_since"] = serde_json::json!("2026-07-31T16:00:00Z");

        harness.replace_state(&state);
        let records = report(harness, &delayed, config::AWAKE);

        assert_eq!(
            record::kinds_and_ids(&records),
            [("pubsub.message_received", "1001")]
        );
        assert!(harness.source_state(KEY)["held_since"].is_null());
        assert_eq!(google.pubsub.acknowledged(SUBSCRIPTION), ["1001"]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_goes_down_once_when_it_cannot_open_and_recovers_within_the_run() {
    Harness::test(|harness| {
        let google = serve_google(harness);

        google.pubsub.fail(SUBSCRIPTION, Call::Get, 503, None);
        harness.configure(&config::watching(&[source()], config::AWAKE));
        let mut running = harness.start_watch(&[]);
        let down = running.next_record();

        google.pubsub.recover(SUBSCRIPTION, Call::Get);
        google.pubsub.publish(
            SUBSCRIPTION,
            json_message("1001", 90, &serde_json::json!({"alert": "disk-full"})),
        );
        let received = running.next_record();
        let finished = running.wait();

        finished.assert_code(0);
        assert_eq!(down.kind(), "botwatch.source_down");
        assert_eq!(down.source, KEY);
        assert!(!down.wake);
        assert!(down.event["error"].is_string());
        assert_eq!(received.kind(), "pubsub.message_received");
        assert_eq!(received.id(), "1001");
        assert_eq!(finished.records().len(), 2);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_fails_a_source_on_a_400_403_or_404() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let forbidden = "projects/my-project/subscriptions/botwatch-forbidden";
        let missing = "projects/my-project/subscriptions/botwatch-missing";
        let sources: Vec<_> = [SUBSCRIPTION, forbidden, missing]
            .iter()
            .map(|subscription| serde_json::json!({"type": "pubsub", "subscription": subscription}))
            .collect();

        google.pubsub.fail(SUBSCRIPTION, Call::Pull, 400, None);
        google.pubsub.serve(forbidden, TOPIC);
        google.pubsub.fail(forbidden, Call::Get, 403, None);
        google.pubsub.serve_missing(missing);
        configure_lingering(harness, &sources, config::AWAKE, config::AWAKE);
        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(
            record::kinds_and_sources(&records),
            [
                ("botwatch.source_failed", KEY),
                (
                    "botwatch.source_failed",
                    "pubsub:projects/my-project/subscriptions/botwatch-forbidden"
                ),
                (
                    "botwatch.source_failed",
                    "pubsub:projects/my-project/subscriptions/botwatch-missing"
                ),
            ],
        );
        assert!(records.iter().all(|record| record.wake));
    });
}

/// The subscription opens each time, which doesn't show that it can be pulled from.
#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_that_opens_but_cannot_be_pulled_from_wakes_the_caller_once() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        google.pubsub.fail(SUBSCRIPTION, Call::Pull, 403, None);

        let first = report(harness, &source(), config::AWAKE);
        harness.configure(&config::watching(&[source()], config::ASLEEP));
        let second = harness.watch(&["--ack", &first[0].seq().to_string()]);

        assert!(first[0].wake);
        second.assert_code(0);
        assert_eq!(
            record::kinds_and_sources(&second.records()),
            [("botwatch.source_failed", KEY)]
        );
        assert!(!second.records()[0].wake);
        assert!(second.elapsed >= config::ASLEEP_FOR);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_creates_a_missing_subscription_on_its_topic() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let missing = "projects/my-project/subscriptions/botwatch-new";
        let created = serde_json::json!({
            "type": "pubsub",
            "subscription": missing,
            "topic": TOPIC,
        });

        google.pubsub.serve_missing(missing);
        let records = report(harness, &created, config::ASLEEP);

        assert_eq!(records, []);
        assert_eq!(
            google.pubsub.creations(missing),
            [serde_json::json!({
                "topic": TOPIC,
                "ackDeadlineSeconds": 60,
                "messageRetentionDuration": "604800s",
                "expirationPolicy": {"ttl": "2678400s"},
            })],
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_fails_on_a_subscription_attached_to_another_topic() {
    Harness::test(|harness| {
        let _google = serve_google(harness);
        let mut elsewhere = source();
        elsewhere["topic"] = serde_json::json!("projects/my-project/topics/budgets");

        let records = report(harness, &elsewhere, config::ASLEEP);

        assert_eq!(
            record::kinds_and_sources(&records),
            [("botwatch.source_failed", KEY)]
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_hands_back_what_it_holds_to_a_newer_run_that_takes_over() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let mut delayed = source();
        delayed["delay"] = serde_json::json!("10m");

        google.pubsub.publish(
            SUBSCRIPTION,
            json_message("1001", 90, &serde_json::json!({"alert": "disk-full"})),
        );
        harness.configure(&config::watching(&[delayed], config::AWAKE));
        let older = harness.start_watch(&[]);

        process::wait_for("the older run to hold the message", || {
            harness.source_state(KEY)["held_since"].is_string()
        });

        let finished = harness.watch_alone(&source(), config::AWAKE);

        older.wait().assert_code(143);
        assert_eq!(
            record::kinds_and_ids(&finished.records()),
            [("pubsub.message_received", "1001")]
        );
        assert_eq!(google.pubsub.handed_back(SUBSCRIPTION), ["1001"]);
        assert_eq!(google.pubsub.acknowledged(SUBSCRIPTION), ["1001"]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_peek_prints_a_pending_message_and_hands_it_back() {
    Harness::test(|harness| {
        let google = serve_google(harness);

        google.pubsub.publish(
            SUBSCRIPTION,
            json_message("1001", 90, &serde_json::json!({"alert": "disk-full"})),
        );
        harness.configure(&config::watching(&[source()], config::AWAKE));

        assert_peek_prints_the_pending_message(harness);
        assert_peek_prints_the_pending_message(harness);

        let pulls = google.pubsub.requests_to(SUBSCRIPTION, ":pull");

        assert_eq!(
            google.pubsub.acknowledged(SUBSCRIPTION),
            Vec::<String>::new()
        );
        assert_eq!(google.pubsub.handed_back(SUBSCRIPTION), ["1001", "1001"]);
        assert!(
            pulls
                .iter()
                .all(|request| request.json()["returnImmediately"] == true)
        );
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_peek_finds_nothing_on_an_empty_subscription() {
    Harness::test(|harness| {
        let _google = serve_google(harness);

        harness.configure(&config::watching(&[source()], config::AWAKE));
        let finished = peek(harness, "10s");

        finished.assert_code(1);
        assert_eq!(finished.records(), []);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_peek_never_creates_a_missing_subscription() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let missing = "projects/my-project/subscriptions/botwatch-new";
        let created = serde_json::json!({
            "type": "pubsub",
            "subscription": missing,
            "topic": TOPIC,
        });

        google.pubsub.serve_missing(missing);
        harness.configure(&config::watching(&[created], config::AWAKE));
        let finished = peek(harness, "10s");
        let lookups = google.pubsub.requests_to(missing, "");

        finished.assert_code(4);
        assert_eq!(
            reasons(&finished.records()),
            [("botwatch.source_unchecked", "missing_subscription")]
        );
        assert!(!lookups.is_empty());
        assert!(lookups.iter().all(|request| request.method == "GET"));
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_peek_leaves_a_subscription_with_a_dead_letter_policy_unpulled() {
    Harness::test(|harness| {
        let google = serve_google(harness);

        google.pubsub.add_dead_letter_policy(SUBSCRIPTION);
        harness.configure(&config::watching(&[source()], config::AWAKE));
        let finished = peek(harness, "10s");

        finished.assert_code(4);
        assert_eq!(
            reasons(&finished.records()),
            [("botwatch.source_unchecked", "dead_letter_policy")]
        );
        assert_eq!(google.pubsub.requests_to(SUBSCRIPTION, ":pull").len(), 0);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn pubsub_peek_reports_a_pull_in_flight_at_its_timeout_cut_off() {
    Harness::test(|harness| {
        let google = serve_google(harness);

        google.pubsub.stall(SUBSCRIPTION, Call::Pull);
        harness.configure(&config::watching(&[source()], config::AWAKE));
        let finished = peek(harness, "2s");

        finished.assert_code(4);
        assert_eq!(
            reasons(&finished.records()),
            [("botwatch.source_unchecked", "cut_off")]
        );
    });
}
