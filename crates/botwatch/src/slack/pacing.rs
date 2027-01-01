//! How active a Slack source's conversation is, which paces its polls, and whether a thread
//! is still in view of the shared page.

use crate::slack::api::RecentHistory;
use crate::slack::ts::Ts;

/// Whether `recent` leaves the top level, or a thread, in view of the shared page: unless it
/// shows something, and the thread's first message is older than all of it. The message only
/// ever scrolls further out.
pub fn stays_in_view(recent: &RecentHistory, thread_ts: Option<Ts>) -> bool {
    thread_ts.is_none_or(|thread_ts| recent.messages.is_empty() || recent.covers(thread_ts))
}

/// The newest message a source can see without a call of its own: any message or reply in
/// `recent` while it's in view of the shared page, and otherwise its own newest, `after`.
pub fn newest_ts(recent: &RecentHistory, is_in_view: bool, after: Ts) -> Ts {
    let shared = recent
        .messages
        .iter()
        .filter(|_message| is_in_view)
        .map(|message| message.latest_ts());

    shared.fold(after, Ts::max)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeSet;

    use crate::slack::api::Message;
    use crate::slack::testing;

    fn message(ts: &str, latest_reply: Option<&str>) -> Message {
        Message {
            ts: testing::ts(ts),
            thread_ts: None,
            latest_reply: latest_reply.map(testing::ts),
            user: None,
            bot_id: None,
            username: None,
            subtype: None,
            text: String::new(),
            edited: None,
            blocks: BTreeSet::new(),
            has_attachment: false,
            has_file: false,
        }
    }

    fn page(messages: Vec<Message>) -> RecentHistory {
        RecentHistory {
            messages,
            is_complete: false,
            fetched_at: None,
        }
    }

    #[test]
    fn stays_in_view_until_a_page_shows_the_thread_is_older() {
        let recent = page(vec![message("1785600100.000000", None)]);
        let older = Some(testing::ts("1785600000.000000"));
        let newer = Some(testing::ts("1785600200.000000"));

        assert!(stays_in_view(&recent, None));
        assert!(!stays_in_view(&recent, older));
        assert!(stays_in_view(&recent, newer));
        assert!(stays_in_view(&page(Vec::new()), older));
    }

    #[test]
    fn newest_ts_counts_replies_while_in_view() {
        let recent = page(vec![
            message("1785600100.000000", Some("1785600300.000000")),
            message("1785600200.000000", None),
        ]);
        let after = testing::ts("1785600150.000000");

        assert_eq!(
            newest_ts(&recent, true, after),
            testing::ts("1785600300.000000")
        );
        assert_eq!(newest_ts(&recent, false, after), after);
    }
}
