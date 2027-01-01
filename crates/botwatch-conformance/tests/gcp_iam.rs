//! The `gcp_iam` source, against fakes of Resource Manager's and Cloud Storage's IAM policies
//! and of an OAuth token endpoint: a silent baseline, removals before additions, ids as 0.x
//! gives them, `start_after: []`, the errors that fail it, and those it retries.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use botwatch_conformance::adc;
use botwatch_conformance::adc::TokenEndpoint;
use botwatch_conformance::clock;
use botwatch_conformance::config;
use botwatch_conformance::fake::Fake;
use botwatch_conformance::fake::Request;
use botwatch_conformance::fake::Response;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::process;
use botwatch_conformance::record;
use botwatch_conformance::record::Record;
use nix::sys::signal::Signal;

/// The project whose policy tests watch.
const PROJECT: &str = "projects/my-project";

/// The source key of a source on [`PROJECT`].
const PROJECT_KEY: &str = "gcp_iam:projects/my-project";

/// Where Resource Manager answers for [`PROJECT`]'s policy.
const PROJECT_POLICY: &str = "/projects/my-project:getIamPolicy";

/// The bucket whose policy tests watch.
const BUCKET: &str = "buckets/my-bucket";

/// The source key of a source on [`BUCKET`].
const BUCKET_KEY: &str = "gcp_iam:buckets/my-bucket";

/// Where Cloud Storage answers for [`BUCKET`]'s policy.
const BUCKET_POLICY: &str = "/b/my-bucket/iam";

/// The OAuth scope a `gcp_iam` source's token is granted for.
const SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";

/// A condition that a grant lapses under.
const UNTIL_JUNE: &str = r#"request.time < timestamp("2027-06-01T00:00:00Z")"#;

/// A quiet timeout long enough for a source to fail on its third try, after backing off 1s
/// and 2s.
const FAILING: &str = "8s";

/// Google's side of a test: the token endpoint the runs are authorized by, and one fake
/// answering for both Resource Manager and Cloud Storage.
struct Google {
    tokens: TokenEndpoint,
    iam: Fake,
}

/// Serves Google's side of a test, with the harness's runs pointed at it.
fn serve_google(harness: &Harness) -> Google {
    let tokens = TokenEndpoint::start();
    let iam = Fake::start();

    tokens.authorize(harness);
    harness.set_env("BOTWATCH_RESOURCE_MANAGER_API_URL", iam.url());
    harness.set_env("BOTWATCH_STORAGE_API_URL", iam.url());

    Google { tokens, iam }
}

/// A binding of `role` to `members`.
fn binding(role: &str, members: &[&str]) -> serde_json::Value {
    serde_json::json!({"role": role, "members": members})
}

/// A binding of `role` to `members` under the condition [`UNTIL_JUNE`].
fn until_june(role: &str, members: &[&str]) -> serde_json::Value {
    let mut conditional = binding(role, members);
    conditional["condition"] = serde_json::json!({"title": "Until June", "expression": UNTIL_JUNE});

    conditional
}

/// A policy with `bindings`, at `etag`.
fn policy(etag: &str, bindings: &[serde_json::Value]) -> serde_json::Value {
    serde_json::json!({"version": 3, "etag": etag, "bindings": bindings})
}

/// `policy`, answered `seconds` into the fake's clock.
fn answered(policy: &serde_json::Value, seconds: u32) -> Response {
    Response::json(policy).with_header("date", &clock::http_date(seconds))
}

/// An error from Google, with its error body.
fn google_error(status: u16, reason: &str) -> Response {
    let body = serde_json::json!({
        "error": {
            "code": status,
            "message": format!("The request failed: {reason}"),
            "status": reason,
        },
    });

    Response::json(&body).with_status(status)
}

/// A `gcp_iam` source on `resource`, polled often.
fn source(resource: &str) -> serde_json::Value {
    serde_json::json!({"type": "gcp_iam", "resource": resource, "poll_interval": config::POLL})
}

/// A source on `resource` that reports every binding its first poll finds.
fn reporting_every_binding(resource: &str) -> serde_json::Value {
    let mut source = source(resource);
    source["start_after"] = serde_json::json!([]);

    source
}

/// The records of a run of `source` alone, waiting up to `quiet_timeout` for it.
fn report(harness: &Harness, source: &serde_json::Value, quiet_timeout: &str) -> Vec<Record> {
    harness.watch_alone(source, quiet_timeout).records()
}

/// Runs `source` alone until it has saved the bindings it starts from under `key`, its
/// baseline, then stops the run, which reports nothing.
fn start(harness: &Harness, source: &serde_json::Value, key: &str) {
    harness.configure(&config::watching(
        std::slice::from_ref(source),
        config::AWAKE,
    ));
    let running = harness.start_watch(&[]);

    process::wait_for("the source to start", || harness.has_state_for(key));
    running.signal(Signal::SIGTERM);

    let finished = running.wait();

    finished.assert_code(143);
    assert_eq!(finished.records(), []);
}

/// Asserts that `request` reads [`PROJECT`]'s policy at version 3, authorized by `bearer`.
fn assert_policy_call(request: &Request, bearer: &str) {
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, PROJECT_POLICY);
    assert_eq!(
        request.json(),
        serde_json::json!({"options": {"requestedPolicyVersion": 3}})
    );
    assert_eq!(request.header("authorization"), Some(bearer));
}

/// Each binding event's role, member and condition.
fn bindings(records: &[Record]) -> serde_json::Value {
    records
        .iter()
        .map(|record| {
            let event = &record.event;

            serde_json::json!([event["role"], event["member"], event["condition"]])
        })
        .collect()
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn gcp_iam_baselines_silently_then_reports_removals_before_additions() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let first = policy(
            "BwYxAAAAAAE=",
            &[
                binding(
                    "roles/viewer",
                    &["user:ada@example.com", "group:eng@example.com"],
                ),
                binding("roles/editor", &["user:grace@example.com"]),
            ],
        );
        let second = policy(
            "BwYxAAAAAAI=",
            &[
                binding("roles/viewer", &["group:eng@example.com"]),
                binding("roles/editor", &["user:grace@example.com"]),
                binding(
                    "roles/storage.objectViewer",
                    &["serviceAccount:ci@my-project.iam.gserviceaccount.com"],
                ),
            ],
        );

        google.iam.serve(PROJECT_POLICY, answered(&first, 60));
        start(harness, &source(PROJECT), PROJECT_KEY);

        assert_eq!(
            harness.source_state(PROJECT_KEY)["bindings"]
                .as_array()
                .map(Vec::len),
            Some(3)
        );

        google.iam.serve(PROJECT_POLICY, answered(&second, 120));
        let records = report(harness, &source(PROJECT), config::AWAKE);

        // Each digest is the first 16 hex digits of the SHA-256 of the binding's triple as
        // compact JSON, `["roles/viewer","user:ada@example.com",null]`, as 0.x computes it.
        assert_eq!(
            record::kinds_and_ids(&records),
            [
                ("gcp_iam.binding_removed", "removed:1:3763931320aca613"),
                ("gcp_iam.binding_added", "added:1:419e9fd314eea54c"),
            ],
        );
        assert_eq!(
            bindings(&records),
            serde_json::json!([
                ["roles/viewer", "user:ada@example.com", null],
                [
                    "roles/storage.objectViewer",
                    "serviceAccount:ci@my-project.iam.gserviceaccount.com",
                    null
                ],
            ]),
        );
        assert_eq!(records[0].source, PROJECT_KEY);
        assert_eq!(records[0].event["resource"], PROJECT);
        assert_eq!(records[0].event["etag"], "BwYxAAAAAAI=");
        assert_eq!(records[0].time(), clock::instant(120));
        assert_eq!(records[1].time(), clock::instant(120));
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn gcp_iam_reads_a_projects_policy_at_version_3_with_a_token_for_its_scope() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let viewers = policy(
            "BwYxAAAAAAE=",
            &[binding("roles/viewer", &["user:ada@example.com"])],
        );

        google.iam.serve(PROJECT_POLICY, answered(&viewers, 60));
        report(harness, &source(PROJECT), config::ASLEEP);

        let requests = google.iam.requests();
        let grants = google.tokens.grants();
        let bearer = format!("Bearer {}", adc::token(1));

        assert!(!requests.is_empty());
        assert_eq!(grants.len(), 1);
        assert_eq!(adc::claims(&grants[0])["scope"], SCOPE);

        for request in &requests {
            assert_policy_call(request, &bearer);
        }
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn gcp_iam_start_after_nothing_reports_every_binding_of_a_bucket() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let readers = policy(
            "CAE=",
            &[
                binding(
                    "roles/storage.objectViewer",
                    &["serviceAccount:ci@my-project.iam.gserviceaccount.com"],
                ),
                until_june("roles/storage.objectAdmin", &["user:ada@example.com"]),
            ],
        );

        google.iam.serve(BUCKET_POLICY, answered(&readers, 60));
        let records = report(harness, &reporting_every_binding(BUCKET), config::AWAKE);

        assert_eq!(
            record::kinds_and_ids(&records),
            [
                ("gcp_iam.binding_added", "added:1:947755c0c71bc5aa"),
                ("gcp_iam.binding_added", "added:1:419e9fd314eea54c"),
            ],
        );
        assert_eq!(
            bindings(&records),
            serde_json::json!([
                [
                    "roles/storage.objectAdmin",
                    "user:ada@example.com",
                    {"title": "Until June", "expression": UNTIL_JUNE}
                ],
                [
                    "roles/storage.objectViewer",
                    "serviceAccount:ci@my-project.iam.gserviceaccount.com",
                    null
                ],
            ]),
        );
        assert_eq!(records[0].source, BUCKET_KEY);
        assert_eq!(records[0].event["resource"], BUCKET);

        let requests = google.iam.requests();

        assert!(requests.iter().all(|request| request.method == "GET"
            && request.parameter("optionsRequestedPolicyVersion") == Some("3")));
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn gcp_iam_fails_on_a_403_or_404() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let sources = [source(PROJECT), source(BUCKET)];

        google
            .iam
            .serve(PROJECT_POLICY, google_error(403, "PERMISSION_DENIED"));
        google
            .iam
            .serve(BUCKET_POLICY, google_error(404, "NOT_FOUND"));
        let mut watching = config::watching(&sources, config::AWAKE);
        watching["linger"] = serde_json::json!(config::AWAKE);
        harness.configure(&watching);
        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(
            record::kinds_and_sources(&records),
            [
                ("botwatch.source_failed", BUCKET_KEY),
                ("botwatch.source_failed", PROJECT_KEY),
            ],
        );
        assert!(records.iter().all(|record| record.wake));
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn gcp_iam_retries_server_errors_and_rate_limits() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let viewers = policy(
            "BwYxAAAAAAE=",
            &[binding("roles/viewer", &["user:ada@example.com"])],
        );
        let calls = Arc::new(AtomicUsize::new(0));

        google.iam.serve_with(PROJECT_POLICY, move |_request| {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            let response = match call {
                0 => google_error(503, "UNAVAILABLE"),
                1 => google_error(429, "RESOURCE_EXHAUSTED"),
                _ => answered(&viewers, 60),
            };

            async move { response }
        });
        let records = report(harness, &reporting_every_binding(PROJECT), config::AWAKE);
        let statuses: Vec<_> = google
            .iam
            .exchanges()
            .iter()
            .map(|exchange| exchange.status)
            .take(3)
            .collect();

        assert_eq!(
            record::kinds_and_ids(&records),
            [("gcp_iam.binding_added", "added:1:3763931320aca613")]
        );
        assert_eq!(statuses, [503, 429, 200]);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn gcp_iam_reports_the_api_down_once_and_carries_on() {
    Harness::test(|harness| {
        let google = serve_google(harness);
        let viewers = policy(
            "BwYxAAAAAAE=",
            &[binding("roles/viewer", &["user:ada@example.com"])],
        );
        let calls = Arc::new(AtomicUsize::new(0));

        harness.set_env(config::RETRY_BACKOFF, config::BRIEF_BACKOFF);
        google.iam.serve_with(PROJECT_POLICY, move |_request| {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            let response = if call < config::TWO_POLLS_DOWN {
                google_error(503, "UNAVAILABLE")
            } else {
                answered(&viewers, 60)
            };

            async move { response }
        });
        let records = report(harness, &reporting_every_binding(PROJECT), config::AWAKE);

        assert_eq!(
            record::kinds_and_sources(&records),
            [
                ("botwatch.source_down", PROJECT_KEY),
                ("gcp_iam.binding_added", PROJECT_KEY),
            ]
        );
        assert!(!records[0].wake);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn gcp_iam_fails_on_a_third_401_in_a_row_refreshing_its_token_after_each() {
    Harness::test(|harness| {
        let google = serve_google(harness);

        google
            .iam
            .serve(PROJECT_POLICY, google_error(401, "UNAUTHENTICATED"));
        let records = report(harness, &source(PROJECT), FAILING);
        let sent: Vec<_> = google
            .iam
            .requests()
            .iter()
            .map(|request| request.header("authorization").map(str::to_owned))
            .collect();
        let expected: Vec<_> = (1..=3)
            .map(|number| Some(format!("Bearer {}", adc::token(number))))
            .collect();

        assert_eq!(
            record::kinds_and_sources(&records),
            [("botwatch.source_failed", PROJECT_KEY)]
        );
        assert_eq!(google.tokens.grants().len(), 3);
        assert_eq!(sent, expected);
    });
}
