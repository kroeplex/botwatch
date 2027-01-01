//! The migration from 0.x: a run on a state file 0.x wrote reads it by YAML 1.1's rules,
//! carries every stored state and the buffer, saves it in 1.0's form, and keeps the 0.x file
//! beside it. Each test's 0.x file is one 0.x wrote.

use botwatch_conformance::config;
use botwatch_conformance::fake::Fake;
use botwatch_conformance::fake::Response;
use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;
use botwatch_conformance::harness::STATE;
use botwatch_conformance::record::Record;

/// What 0.x saved after its runs of [`commands`]: `command:ids` knowing the ids `2e5`, which it
/// writes plain, and `a1`; `command:ci-status` having reported `in_progress` and then
/// `completed success`; and every event replayed by a run that ended normally but the last.
const COMMANDS_STATE: &str = r#"sources:
  command:ids:
    type: command
    command: 7ed5c0cda62c0e67
    ids:
    - 2e5
    - a1
    changes: 1
  command:ci-status:
    type: command
    command: ea64d4205de0a7a9
    output: 732d70299971d7289cf19414bcb69669d95cd5125d286b965163e24bab8caafc
    changes: 2
active:
  command:ids:
    at: '2026-12-20T07:36:25.884Z'
  command:ci-status:
    at: '2026-12-20T07:36:27.487Z'
buffer:
- seq: 1797752185860
  source: command:ids
  replayed: true
  event:
    type: command.record
    id: 1:2e5
    time: '2026-12-20T07:36:25.884Z'
    record:
      id: 2e5
- seq: 1797752185861
  source: command:ids
  replayed: true
  event:
    type: command.record
    id: 1:a1
    time: '2026-12-20T07:36:25.884Z'
    record:
      id: a1
- seq: 1797752185862
  source: command:ci-status
  replayed: true
  event:
    type: command.changed
    id: changed:1
    time: '2026-12-20T07:36:25.891Z'
    output: in_progress
- seq: 1797752185863
  source: command:ci-status
  event:
    type: command.changed
    id: changed:2
    time: '2026-12-20T07:36:27.487Z'
    output: completed success
next_seq: 1797752185864
generation: 210f1d3083b1c38f
"#;

/// The `seq` of the first event 0.x wrote in [`COMMANDS_STATE`].
const FIRST_SEQ: u64 = 1_797_752_185_860;

/// The `seq` 0.x would have given its next event in [`COMMANDS_STATE`].
const NEXT_SEQ: u64 = 1_797_752_185_864;

/// What 0.x saved for a Slack top level and a thread in it, before the thread was removed.
const SLACK_STATE: &str = r#"sources:
  slack:C0123456789:
    type: slack
    after: '1785600120.000300'
  slack:C0123456789/1785600060.000200:
    type: slack
    after: '1785600110.000500'
next_seq: 1785600200042
generation: 5f0c2e9a1b7d4c38
"#;

/// The conversation the Slack test watches.
const CONVERSATION: &str = "C0123456789";

/// The `ts` of the removed thread's first message.
const THREAD: &str = "1785600060.000200";

/// The newest `ts` in the removed thread that its source had read.
const THREAD_READ: &str = "1785600110.000500";

/// A reply in the removed thread posted since.
const REPLY: &str = "1785600180.000500";

/// The command sources 0.x wrote [`COMMANDS_STATE`] for, each reading a file of the harness's
/// through a variable, so that its command, and so its digest, is the same wherever it runs:
/// `ids`, a `json` poll of `ids.jsonl`, and `ci-status`, a text poll of `status.txt`.
fn commands(harness: &Harness) -> Vec<serde_json::Value> {
    let ids = harness.write(
        "ids.jsonl",
        "{\"id\": \"2e5\"}\n{\"id\": \"a1\"}\n{\"id\": \"b2\"}\n",
    );
    let status = harness.write("status.txt", "completed success\n");

    vec![
        serde_json::json!({
            "type": "command",
            "name": "ids",
            "format": "json",
            "cwd": "/",
            "env": {"IDS": ids},
            "argv": ["sh", "-c", "cat \"$IDS\""],
            "poll_interval": config::POLL,
            "start_after": [],
        }),
        serde_json::json!({
            "type": "command",
            "name": "ci-status",
            "cwd": "/",
            "env": {"STATUS": status},
            "argv": ["sh", "-c", "cat \"$STATUS\""],
            "poll_interval": config::POLL,
            "start_after": "",
        }),
    ]
}

/// Each record's `seq`, `replay`, `wake` and event id.
fn seqs_replays_wakes_and_ids(records: &[Record]) -> Vec<(u64, bool, bool, String)> {
    records
        .iter()
        .map(|record| {
            (
                record.seq(),
                record.replay,
                record.wake,
                record.id().to_owned(),
            )
        })
        .collect()
}

/// A fake Slack whose [`CONVERSATION`] shows the removed thread's first message with
/// [`REPLY`] as its latest reply, with the harness's runs pointed at it.
fn serve_slack(harness: &Harness) -> Fake {
    let fake = Fake::start();
    let parent = serde_json::json!({
        "type": "message",
        "ts": THREAD,
        "thread_ts": THREAD,
        "reply_count": 3,
        "latest_reply": REPLY,
        "user": "U0GRACE",
        "text": "Can someone review #26?",
    });
    let page = serde_json::json!({
        "ok": true,
        "messages": [parent],
        "has_more": false,
        "response_metadata": {"next_cursor": ""},
    });

    harness.set_env("BOTWATCH_SLACK_API_URL", fake.url());
    harness.set_env("SLACK_TOKEN", "xoxb-test");
    fake.serve_where(
        "/conversations.history",
        &[("channel", CONVERSATION)],
        Response::json(&page),
    );

    fake
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn migration_carries_a_0x_buffer_and_states_and_keeps_the_0x_file() {
    Harness::test(|harness| {
        let mut watching = config::watching(&commands(harness), config::AWAKE);
        watching["linger"] = serde_json::json!("2s");
        harness.configure(&watching);
        harness.write(STATE, COMMANDS_STATE);

        let finished = harness.watch(&["--ack", &FIRST_SEQ.to_string()]);

        finished.assert_code(0);
        let records = finished.records();
        let state = harness.state();
        let kept = std::fs::read_to_string(harness.path("state.yaml.0x")).unwrap_or_default();

        assert_eq!(
            seqs_replays_wakes_and_ids(&records),
            [
                (FIRST_SEQ + 1, true, false, "1:a1".to_owned()),
                (FIRST_SEQ + 2, true, false, "changed:1".to_owned()),
                (FIRST_SEQ + 3, true, true, "changed:2".to_owned()),
                (NEXT_SEQ, false, true, "2:b2".to_owned()),
            ],
        );
        assert_eq!(state["version"], 1);
        assert_eq!(
            state["sources"]["command:ids"]["ids"],
            serde_json::json!(["2e5", "a1", "b2"])
        );
        assert_eq!(kept, COMMANDS_STATE);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn migration_seeds_a_top_level_from_a_thread_removed_before_the_upgrade() {
    Harness::test(|harness| {
        let _slack = serve_slack(harness);
        let discovering = serde_json::json!({
            "type": "slack",
            "conversation": CONVERSATION,
            "poll_interval": config::POLL,
            "discover_threads": true,
        });
        harness.configure(&config::watching(&[discovering], config::AWAKE));
        harness.write(STATE, SLACK_STATE);

        let finished = harness.watch(&[]);

        finished.assert_code(0);
        let records = finished.records();

        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].kind(), "slack.thread_active");
        assert_eq!(records[0].id(), format!("{THREAD}/{REPLY}"));
        assert_eq!(records[0].event["since"], THREAD_READ);
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn peek_reads_a_0x_state_file_and_leaves_it_as_it_is() {
    Harness::test(|harness| {
        harness.configure(&config::watching(&commands(harness), config::AWAKE));
        harness.write(STATE, COMMANDS_STATE);

        let finished = harness.run(&["peek", "--config", CONFIG, "--state", STATE]);

        finished.assert_code(0);
        let records = finished.records();
        let state = std::fs::read_to_string(harness.path(STATE)).unwrap_or_default();

        assert_eq!(
            seqs_replays_wakes_and_ids(&records),
            [
                (FIRST_SEQ, true, false, "1:2e5".to_owned()),
                (FIRST_SEQ + 1, true, false, "1:a1".to_owned()),
                (FIRST_SEQ + 2, true, false, "changed:1".to_owned()),
                (FIRST_SEQ + 3, true, true, "changed:2".to_owned()),
            ],
        );
        assert_eq!(records[0].event["record"]["id"], "2e5");
        assert_eq!(state, COMMANDS_STATE);
        assert!(!harness.path("state.yaml.0x").exists());
    });
}
