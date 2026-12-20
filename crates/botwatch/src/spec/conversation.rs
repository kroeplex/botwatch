//! The spec's Slack conversation: a watched thread and the top level around it, which
//! discovers threads, posted to and edited over time, with the doorbell rung for each post and
//! edit, as a publisher rings it.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;
use serde_json::json;

use crate::duration::Span;
use crate::pubsub::testing::FakePubSub;
use crate::slack::testing;
use crate::slack::testing::CONVERSATION;
use crate::slack::testing::FakeSlack;
use crate::slack::testing::USER;
use crate::spec::activity;
use crate::spec::activity::POLL;
use crate::spec::activity::STEPS;
use crate::state::StateFile;
use crate::time::Time;

/// The first message of the watched thread.
pub const PARENT: &str = "1785600000.000000";

/// A top-level message, posted once the activity is over, whose first reply comes a run after
/// it's reported.
pub const REPORTED: u64 = STEPS + 1;

/// The doorbell's subscription.
pub const RINGS: &str = "projects/my-project/subscriptions/botwatch-rings";

/// The topic a publisher rings the doorbell on.
pub const RING_TOPIC: &str = "projects/app-project/topics/slack-rings";

/// How many messages a page of the fake Slack's holds: so few that the top level reads back
/// past its page, and a top-level message scrolls out of the shared page two posts later.
pub const PAGE_SIZE: usize = 2;

/// An edit window that reaches back to the long-past `ts` the spec posts at.
const EDIT_WINDOW: &str = "36500d";

/// The `ts` of message `number`.
pub fn message_ts(number: u64) -> String {
    format!("{}.000000", 1_785_600_000 + number)
}

/// The `ts` of the edits made at `step` of [`post_over_time`].
pub fn edited_ts(step: u64) -> String {
    format!("{}.000500", 1_785_600_000 + step)
}

/// Where message `number` is posted: odd ones in the thread, even ones at the top level.
pub fn thread_of(number: u64) -> Option<&'static str> {
    (number % 2 == 1).then_some(PARENT)
}

/// The steps of [`post_over_time`] that edit message `number`: the next two, while it lasts.
pub fn edit_steps(number: u64) -> Vec<u64> {
    (number + 1..=number + 2)
        .filter(|step| *step <= STEPS)
        .collect()
}

/// The top level's key.
pub fn top_key() -> String {
    format!("slack:{CONVERSATION}")
}

/// The thread's key.
pub fn thread_key() -> String {
    format!("slack:{CONVERSATION}/{PARENT}")
}

/// Whether the top level's state in `state` shows message `number` read at its last edit, or
/// unedited, if it never was.
fn has_read_last_edit(state: &StateFile, number: u64) -> bool {
    let last = edit_steps(number).last().map(|step| edited_ts(*step));

    state.sources.get(&top_key()).is_some_and(|stored| {
        stored["reported"]
            .get(message_ts(number))
            .is_some_and(|edited| edited.as_str() == last.as_deref())
    })
}

/// Whether the top level's state in `state` shows every top-level message read at its last
/// edit, so that no message has an edit left to report before more pushes it off the page.
pub fn is_caught_up(state: &StateFile) -> bool {
    (2..=STEPS)
        .step_by(2)
        .all(|number| has_read_last_edit(state, number))
}

/// The top-level message that posting top-level message `number` scrolls out of the shared
/// page, if any but the thread's first.
fn scrolled_out_by(number: u64) -> Option<u64> {
    number
        .checked_sub(2 * PAGE_SIZE as u64)
        .filter(|scrolled| *scrolled > 0)
}

/// Waits until the state file at `path` shows top-level message `number` read at its last
/// edit: the spec holds a message's edits to being reported while it's in the shared page,
/// so the activity scrolls it out only once a poll has read it there.
async fn wait_for_read(path: &Path, number: u64) {
    while !StateFile::load(path).is_ok_and(|state| has_read_last_edit(&state, number)) {
        tokio::time::sleep(POLL).await;
    }
}

/// A source watching edits to the conversation's top level, discovering threads, or with
/// `thread_ts`, that thread; from `start_after`, if given.
fn source(thread_ts: Option<&str>, start_after: Option<&str>) -> Value {
    let mut source = json!({
        "type": "slack",
        "conversation": CONVERSATION,
        "poll_interval": Span(POLL).to_string(),
        "edit_window": EDIT_WINDOW,
    });

    match thread_ts {
        Some(thread_ts) => source["thread_ts"] = json!(thread_ts),
        None => source["discover_threads"] = json!(true),
    }

    if let Some(start_after) = start_after {
        source["start_after"] = json!(start_after);
    }

    source
}

/// The top level, discovering threads, from `start_after`, if given.
pub fn top(start_after: Option<&str>) -> Value {
    source(None, start_after)
}

/// The thread, from `start_after`, if given.
pub fn thread(start_after: Option<&str>) -> Value {
    source(Some(PARENT), start_after)
}

/// The state of a source that has read up to the thread's first message.
pub fn saved_state() -> Value {
    json!({"type": "slack", "after": PARENT})
}

/// The doorbell, as the `doorbell` key sets it, its safety net as short as the Slack sources'
/// own poll interval, so that a ring changes only when they poll.
pub fn doorbell() -> Value {
    json!({
        "poll_interval": Span(POLL).to_string(),
        "pubsub": {"topic": RING_TOPIC, "subscription": RINGS},
    })
}

/// The doorbell, as a ring source among the sources, with the same safety net.
pub fn ring_source() -> Value {
    json!({
        "type": "pubsub",
        "subscription": RINGS,
        "topic": RING_TOPIC,
        "rings": "slack",
        "safety_net": Span(POLL).to_string(),
    })
}

/// Rings the doorbell for message `number`, or for its edit at `edited`, as a publisher rings
/// the one view of the conversation it's in, and returns the ring's message ID.
fn ring(pubsub: &FakePubSub, number: u64, edited: Option<&str>) -> String {
    let ts = message_ts(number);

    let mut attributes = vec![
        ("botwatch", "1"),
        ("type", "slack"),
        ("conversation", CONVERSATION),
        ("ts", ts.as_str()),
    ];

    if let Some(thread_ts) = thread_of(number) {
        attributes.push(("thread_ts", thread_ts));
    }

    if let Some(edited) = edited {
        attributes.push(("edited", edited));
    }

    pubsub.publish_to(RINGS, b"", &attributes, Time::now())
}

/// Posts message `number`, and edits each of the two before it, ringing the doorbell for each,
/// and returns the rings' message IDs.
fn post_step(slack: &FakeSlack, pubsub: &FakePubSub, number: u64) -> Vec<String> {
    let thread_ts = |number: u64| thread_of(number).map(testing::ts);

    slack.post(
        testing::ts(&message_ts(number)),
        thread_ts(number),
        USER,
        "Deploying the fix now",
    );

    let mut rings = vec![ring(pubsub, number, None)];

    for edited in number.saturating_sub(2).max(1)..number {
        let edited_ts = edited_ts(number);

        slack.edit(
            testing::ts(&message_ts(edited)),
            thread_ts(edited),
            testing::ts(&edited_ts),
        );
        rings.push(ring(pubsub, edited, Some(&edited_ts)));
    }

    rings
}

/// Posts a message every step, alternating between the thread and the top level, and edits
/// each at each of the next two steps, ringing the doorbell for each, as a publisher would.
/// It posts a top-level message only once the state file at `state_path` shows the one it
/// scrolls out of the shared page read at its last edit. Returns the rings' message IDs.
pub async fn post_over_time(
    slack: Arc<FakeSlack>,
    pubsub: Arc<FakePubSub>,
    state_path: PathBuf,
) -> Vec<String> {
    let mut rings = Vec::new();

    for number in 1..=STEPS {
        activity::step().await;

        if let Some(scrolled) = scrolled_out_by(number).filter(|_| thread_of(number).is_none()) {
            wait_for_read(&state_path, scrolled).await;
        }

        rings.extend(post_step(&slack, &pubsub, number));
    }

    rings
}
