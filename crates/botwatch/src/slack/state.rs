//! How far a Slack source has got, and the pure step that folds one poll's messages into it:
//! new messages reported oldest first, then edits to those it reported, within their edit
//! window.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Duration;

use serde::Deserialize;
use serde::Serialize;

use crate::delay::Held;
use crate::slack::api::Message;
use crate::slack::events::MessageFields;
use crate::slack::events::SlackEvent;
use crate::slack::threads::Records;
use crate::slack::ts::Ts;
use crate::source::Update;
use crate::time::Time;

/// How long, by the local clock, a reported message stays recorded past its edit window, so
/// that a little clock skew between here and Slack costs no edit.
const EDIT_WINDOW_MARGIN: Duration = Duration::from_secs(60);

/// How far a Slack source has got.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SlackState {
    /// The source reports only messages after this `ts`.
    pub after: Ts,

    /// Each message the source has reported that's still young enough to be edited within
    /// its edit window, by `ts`, with the `edited.ts` it was last read at, if it had been
    /// edited.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reported: BTreeMap<Ts, Option<Ts>>,

    /// For a top level that discovers threads, each top-level message no source watches,
    /// with the newest `ts` in its thread the caller has been told about.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub threads: Records,

    /// For a top level that discovers threads, the seeded threads in `threads` that no page
    /// showing messages has yet found on or off the page, so that a seed off the page is
    /// checked even if a run ends before its first poll.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unchecked: BTreeSet<Ts>,
}

impl SlackState {
    /// The state of a source that reports only messages after `after`.
    pub fn after(after: Ts) -> Self {
        Self {
            after,
            ..Self::default()
        }
    }

    /// Where the source is up to, for people.
    pub fn describe(&self) -> String {
        if self.after == Ts::EPOCH {
            "from the beginning".to_owned()
        } else {
            format!("after {} UTC", self.after.time().to_seconds_text())
        }
    }
}

impl Held for SlackState {
    fn held_since(&self) -> Option<Time> {
        None
    }

    fn with_held_since(self, _held_since: Option<Time>) -> Self {
        self
    }
}

/// What a poll compares against: the conversation, and the reported messages' window.
#[derive(Clone, Copy, Debug)]
pub struct Folding<'poll> {
    pub conversation: &'poll str,

    /// How long after a message's posting an edit to it is reported.
    pub edit_window: Duration,

    /// When what the poll compared `reported` against was fetched, by the local clock.
    pub fetched_at: Time,
}

/// `message` as an event carries it.
fn fields(message: &Message, conversation: &str) -> MessageFields {
    MessageFields {
        conversation: conversation.to_owned(),
        ts: message.ts,
        thread_ts: message.thread_ts,
        user: message.user.clone(),
        bot_id: message.bot_id.clone(),
        username: message.username.clone(),
        subtype: message.subtype.clone(),
        text: message.text.clone(),
    }
}

fn posted(message: &Message, conversation: &str) -> SlackEvent {
    SlackEvent::MessagePosted {
        id: message.ts.to_string(),
        time: message.ts.time(),
        message: fields(message, conversation),
    }
}

fn edited(message: &Message, edited_ts: Ts, conversation: &str) -> SlackEvent {
    SlackEvent::MessageEdited {
        id: format!("{}@{edited_ts}", message.ts),
        time: edited_ts.time(),
        message: fields(message, conversation),
        edited_ts,
    }
}

/// Microseconds in `duration`.
fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

/// Whether an edit was made within `window` of its message's posting.
fn is_within(edited_ts: Ts, ts: Ts, window: Duration) -> bool {
    edited_ts.micros().saturating_sub(ts.micros()) <= micros(window)
}

/// Whether a message posted at `ts` is still recorded, as of `fetched_at`: no more than a
/// margin past its edit window, unless that's zero, which records none.
fn is_recorded(ts: Ts, window: Duration, fetched_at: Time) -> bool {
    let fetched_at = u64::try_from(fetched_at.millis()).unwrap_or_default() * 1000;

    !window.is_zero()
        && fetched_at.saturating_sub(ts.micros()) <= micros(window + EDIT_WINDOW_MARGIN)
}

/// Each message `messages` show, by `ts`, at its newest edit: a message read twice counts as
/// the copy with the newer edit.
fn newest_copies(messages: &[Message]) -> BTreeMap<Ts, &Message> {
    let mut by_edit: Vec<&Message> = messages.iter().collect();
    by_edit.sort_by_key(|message| message.edited_ts());

    by_edit
        .into_iter()
        .map(|message| (message.ts, message))
        .collect()
}

/// Folds one poll's messages into `state`, and returns its events and the state after them,
/// without threads. Each message after `state.after` is reported, oldest first, with its text
/// as read, and recorded in `reported` at its edit, if any. Then each message in
/// `state.reported` that shows a newer edit is recorded at it, and the edit, if made within
/// the edit window of the posting, is reported, oldest edit first. Recorded messages are
/// dropped once `fetched_at` is more than a margin past their edit window.
pub fn fold(
    state: &SlackState,
    messages: &[Message],
    folding: Folding<'_>,
) -> Update<SlackState, SlackEvent> {
    let by_ts = newest_copies(messages);

    let new_messages: Vec<&Message> = by_ts
        .values()
        .copied()
        .filter(|message| message.ts > state.after)
        .collect();

    let mut edits: Vec<(&Message, Ts)> = by_ts
        .values()
        .copied()
        .filter_map(|message| {
            let recorded = state.reported.get(&message.ts)?;
            let edited_ts = message.edited_ts()?;

            recorded
                .is_none_or(|recorded| edited_ts > recorded)
                .then_some((message, edited_ts))
        })
        .collect();

    edits.sort_by_key(|(message, edited_ts)| (*edited_ts, message.ts));

    let mut recorded = state.reported.clone();
    recorded.extend(
        new_messages
            .iter()
            .map(|message| (message.ts, message.edited_ts())),
    );
    recorded.extend(
        edits
            .iter()
            .map(|(message, edited_ts)| (message.ts, Some(*edited_ts))),
    );

    let reported = recorded
        .into_iter()
        .filter(|(ts, _edited_ts)| is_recorded(*ts, folding.edit_window, folding.fetched_at))
        .collect();

    let after = new_messages
        .last()
        .map_or(state.after, |message| message.ts);

    let posts = new_messages
        .iter()
        .map(|message| posted(message, folding.conversation));

    let reported_edits = edits
        .iter()
        .filter(|(message, edited_ts)| is_within(*edited_ts, message.ts, folding.edit_window))
        .map(|(message, edited_ts)| edited(message, *edited_ts, folding.conversation));

    Update {
        events: posts.chain(reported_edits).collect(),
        state: SlackState {
            after,
            reported,
            ..SlackState::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::slack::api::Edited;
    use crate::slack::testing;

    const WINDOW: Duration = Duration::from_secs(15 * 60);

    fn message(ts: Ts, edited_ts: Option<Ts>) -> Message {
        Message {
            ts,
            thread_ts: None,
            latest_reply: None,
            user: Some(testing::USER.to_owned()),
            bot_id: None,
            username: None,
            subtype: None,
            text: edited_ts.map_or("hello".to_owned(), |edited_ts| {
                format!("edited at {edited_ts}")
            }),
            edited: edited_ts.map(|ts| Edited { ts }),
        }
    }

    fn folding(fetched_at: Time) -> Folding<'static> {
        Folding {
            conversation: testing::CONVERSATION,
            edit_window: WINDOW,
            fetched_at,
        }
    }

    /// Each event's `id`.
    fn ids(update: &Update<SlackState, SlackEvent>) -> Vec<String> {
        update
            .events
            .iter()
            .map(|event| match event {
                SlackEvent::MessagePosted { id, .. }
                | SlackEvent::MessageEdited { id, .. }
                | SlackEvent::ThreadActive { id, .. } => id.clone(),
            })
            .collect()
    }

    #[test]
    fn fold_reports_new_messages_oldest_first_and_records_them() {
        let first = testing::ago(30);
        let second = testing::ago(20);
        let state = SlackState::after(testing::ago(60));

        let update = fold(
            &state,
            &[message(second, None), message(first, None)],
            folding(Time::now()),
        );

        assert_eq!(ids(&update), [first.to_string(), second.to_string()]);
        assert_eq!(update.state.after, second);
        assert_eq!(
            update.state.reported,
            BTreeMap::from([(first, None), (second, None)])
        );
    }

    #[test]
    fn fold_reports_edits_after_posts_oldest_edit_first_and_once() {
        let (early, late) = (testing::ago(300), testing::ago(200));
        let state = SlackState {
            after: late,
            reported: BTreeMap::from([(early, None), (late, None)]),
            ..SlackState::default()
        };
        let new = testing::ago(10);
        let messages = [
            message(early, Some(testing::ago(20))),
            message(late, Some(testing::ago(30))),
            message(new, None),
        ];

        let update = fold(&state, &messages, folding(Time::now()));
        let again = fold(&update.state, &messages, folding(Time::now()));

        assert_eq!(
            ids(&update),
            [
                new.to_string(),
                format!("{late}@{}", messages[1].edited_ts().unwrap()),
                format!("{early}@{}", messages[0].edited_ts().unwrap()),
            ]
        );
        assert!(again.events.is_empty());
        assert_eq!(again.state, update.state);
    }

    #[test]
    fn fold_folds_a_message_read_twice_into_its_newest_edit() {
        let ts = testing::ago(300);
        let state = SlackState {
            after: ts,
            reported: BTreeMap::from([(ts, None)]),
            ..SlackState::default()
        };
        let (older, newer) = (testing::ago(100), testing::ago(50));

        let update = fold(
            &state,
            &[message(ts, Some(newer)), message(ts, Some(older))],
            folding(Time::now()),
        );

        assert_eq!(ids(&update), [format!("{ts}@{newer}")]);
        assert_eq!(update.state.reported, BTreeMap::from([(ts, Some(newer))]));
    }

    #[test]
    fn fold_puts_an_edit_made_before_its_post_in_the_post() {
        let ts = testing::ago(30);
        let edited_ts = testing::ago(20);

        let update = fold(
            &SlackState::after(testing::ago(60)),
            &[message(ts, Some(edited_ts))],
            folding(Time::now()),
        );

        assert_eq!(ids(&update), [ts.to_string()]);
        assert_eq!(
            update.state.reported,
            BTreeMap::from([(ts, Some(edited_ts))])
        );
    }

    #[test]
    fn fold_records_but_doesnt_report_an_edit_outside_its_window() {
        let ts = testing::ago(330);
        let edited_ts = testing::ago(10);
        let state = SlackState {
            after: ts,
            reported: BTreeMap::from([(ts, None)]),
            ..SlackState::default()
        };
        let narrow = Folding {
            edit_window: Duration::from_secs(5 * 60),
            ..folding(Time::now())
        };

        let update = fold(&state, &[message(ts, Some(edited_ts))], narrow);

        assert!(update.events.is_empty());
        assert_eq!(
            update.state.reported,
            BTreeMap::from([(ts, Some(edited_ts))])
        );
    }

    #[test]
    fn fold_ignores_messages_it_hasnt_reported() {
        let ts = testing::ago(300);
        let state = SlackState::after(ts);

        let update = fold(
            &state,
            &[message(ts, Some(testing::ago(10)))],
            folding(Time::now()),
        );

        assert!(update.events.is_empty());
        assert_eq!(update.state, state);
    }

    #[test]
    fn fold_keeps_a_message_a_minute_past_its_window() {
        let ts = testing::ts("1785600000.000000");
        let state = SlackState {
            after: ts,
            reported: BTreeMap::from([(ts, None)]),
            ..SlackState::default()
        };
        let kept_at = Time::parse("2026-08-01T16:16:00Z").unwrap();
        let dropped_at = Time::parse("2026-08-01T16:16:00.001Z").unwrap();

        let kept = fold(&state, &[], folding(kept_at));
        let dropped = fold(&state, &[], folding(dropped_at));

        assert_eq!(kept.state.reported.len(), 1);
        assert!(dropped.state.reported.is_empty());
    }

    #[test]
    fn fold_records_nothing_with_no_edit_window() {
        let ts = testing::ago(10);
        let none = Folding {
            edit_window: Duration::ZERO,
            ..folding(Time::now())
        };

        let update = fold(
            &SlackState::after(testing::ago(60)),
            &[message(ts, None)],
            none,
        );

        assert_eq!(ids(&update), [ts.to_string()]);
        assert!(update.state.reported.is_empty());
    }

    #[test]
    fn deserialize_reads_a_state_0x_wrote() {
        let written = serde_json::json!({
            "after": "1785600000.000200",
            "reported": {"1785600000.000100": null, "1785600000.000200": "1785600060.000000"},
            "threads": {"1785590000.000000": "1785590100.000000"},
            "unchecked": ["1785590000.000000"],
        });

        let state: SlackState = serde_json::from_value(written.clone()).unwrap();

        assert_eq!(state.after, testing::ts("1785600000.000200"));
        assert_eq!(serde_json::to_value(&state).unwrap(), written);
        assert_eq!(
            serde_json::to_value(SlackState::after(Ts::EPOCH)).unwrap(),
            serde_json::json!({"after": "0000000000.000000"})
        );
    }
}
