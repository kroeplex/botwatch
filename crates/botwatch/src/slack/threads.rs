//! Thread discovery: how a conversation's top level finds replies in its threads that no
//! source watches, by a record per thread compared against the shared page, and a check of
//! each seeded thread that has scrolled off it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crate::slack::api::Client;
use crate::slack::api::Message;
use crate::slack::api::RecentHistory;
use crate::slack::api::SlackError;
use crate::slack::api::ThreadStart;
use crate::slack::events::SlackEvent;
use crate::slack::ts::Ts;

/// How many threads a discovering source keeps records for, the newest by `thread_ts`: as
/// many as the shared page shows.
pub const RECORDS: usize = 200;

/// Each thread's record, by its first message's `ts`: the newest `ts` in it the caller has
/// been told about.
pub type Records = BTreeMap<Ts, Ts>;

/// What a top level needs to discover threads, from whoever builds it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Discovery {
    /// The threads that sources of their own watch, which it never records.
    pub watched: BTreeSet<Ts>,

    /// Records to start from, such as a removed thread source's `after`.
    pub seeds: Records,
}

impl Discovery {
    /// The records to start from: those in `threads`, and the seeds over them, without
    /// watched threads.
    pub fn start(&self, threads: &Records) -> Records {
        threads
            .iter()
            .chain(&self.seeds)
            .filter(|(thread_ts, _ts)| !self.watched.contains(thread_ts))
            .map(|(thread_ts, ts)| (*thread_ts, *ts))
            .collect()
    }

    /// The seeds whose checks are pending as a source starts: those still `unchecked` from an
    /// earlier run, and the seeds, without watched threads.
    pub fn start_unchecked(&self, unchecked: &BTreeSet<Ts>) -> BTreeSet<Ts> {
        unchecked
            .iter()
            .chain(self.seeds.keys())
            .filter(|thread_ts| !self.watched.contains(thread_ts))
            .copied()
            .collect()
    }
}

/// A thread off the shared page, checked with one `conversations.replies` call for a reply
/// after `since`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Checked {
    pub since: Ts,

    /// What the call returned: `None` for a thread that's gone.
    pub thread: Option<ThreadStart>,
}

impl Checked {
    /// The newest reply the call returned after `since`, if any.
    pub fn newest(&self) -> Option<Ts> {
        self.thread
            .iter()
            .flat_map(|thread| &thread.replies)
            .map(|reply| reply.ts)
            .filter(|ts| *ts > self.since)
            .max()
    }
}

/// An announcement, with its place in the order announcements go out: oldest `latest_reply`
/// first, then by `thread_ts`.
type Ordered = ((Ts, Ts), SlackEvent);

/// The announcement of a reply up to `latest_reply` in the thread that `first` starts.
fn announce(first: &Message, conversation: &str, since: Ts, latest_reply: Ts) -> Ordered {
    let event = SlackEvent::ThreadActive {
        id: format!("{}/{latest_reply}", first.ts),
        time: latest_reply.time(),
        conversation: conversation.to_owned(),
        thread_ts: first.ts,
        since,
        latest_reply,
        user: first.user.clone(),
        bot_id: first.bot_id.clone(),
        username: first.username.clone(),
        text: first.text.clone(),
    };

    ((latest_reply, first.ts), event)
}

/// Whether a top-level message starts its own thread, or would: not a reply also sent to the
/// channel.
fn is_first_message(message: &Message) -> bool {
    message
        .thread_ts
        .is_none_or(|thread_ts| thread_ts == message.ts)
}

/// Whether a thread's first message is older than every message `recent` shows, while it's
/// incomplete. Missing from it isn't enough, since a new message and its first reply can ring
/// before the message is readable.
pub fn is_off_page(recent: &RecentHistory, thread_ts: Ts) -> bool {
    !recent.messages.is_empty() && !recent.covers(thread_ts)
}

/// What one poll shows discovery.
pub struct Shown<'poll> {
    /// The shared page the poll read.
    pub recent: &'poll RecentHistory,

    /// The conversation's ID.
    pub conversation: &'poll str,

    /// The poll's starting position.
    pub after: Ts,

    /// The messages after `after` the poll read, some perhaps beyond the page.
    pub new_messages: Vec<&'poll Message>,

    /// The threads that sources of their own watch.
    pub watched: &'poll BTreeSet<Ts>,

    /// The threads off the page the poll checked.
    pub checked: &'poll BTreeMap<Ts, Checked>,
}

/// Compares one first message against its record, recording it if it has none, and returns
/// its announcement, if it has a reply newer than its record, which then moves to it. One
/// newer than `after`, the poll's starting position, is first recorded at its own `ts`, and
/// any other, silently at its newest.
fn compare(
    records: &mut Records,
    message: &Message,
    conversation: &str,
    after: Ts,
) -> Option<Ordered> {
    let unrecorded = if message.ts > after {
        message.ts
    } else {
        message.latest_ts()
    };

    let recorded = *records.entry(message.ts).or_insert(unrecorded);

    let latest_reply = message
        .latest_reply
        .filter(|latest_reply| *latest_reply > recorded)?;

    records.insert(message.ts, latest_reply);

    Some(announce(message, conversation, recorded, latest_reply))
}

/// Returns the announcement of a thread off the page whose check showed a reply after its
/// `since`, if it did, and moves a record it has to that reply.
fn compare_checked(
    records: &mut Records,
    checked: &Checked,
    conversation: &str,
) -> Option<Ordered> {
    let thread = checked.thread.as_ref()?;
    let newest = checked.newest()?;

    if let Some(record) = records.get_mut(&thread.first.ts) {
        *record = (*record).max(newest);
    }

    Some(announce(&thread.first, conversation, checked.since, newest))
}

/// Compares the records of threads no source watches against what a poll shows: every first
/// message on the page or among its new messages that no source watches, and the threads off
/// the page that it checked. Returns the announcements, oldest `latest_reply` first, and the
/// records after them: those of watched threads dropped, those the page doesn't show
/// otherwise left alone, and only the newest [`RECORDS`] kept.
pub fn discover(threads: &Records, shown: &Shown<'_>) -> (Vec<SlackEvent>, Records) {
    let mut records: Records = threads
        .iter()
        .filter(|(thread_ts, _ts)| !shown.watched.contains(thread_ts))
        .map(|(thread_ts, ts)| (*thread_ts, *ts))
        .collect();

    let beyond_page = shown
        .new_messages
        .iter()
        .copied()
        .filter(|message| shown.recent.find(message.ts).is_none());

    let mut compared: Vec<&Message> = shown.recent.messages.iter().chain(beyond_page).collect();
    compared.sort_by_key(|message| message.ts);

    let mut announcements: Vec<Ordered> = Vec::new();

    for message in compared {
        if is_first_message(message) && !shown.watched.contains(&message.ts) {
            announcements.extend(compare(
                &mut records,
                message,
                shown.conversation,
                shown.after,
            ));
        }
    }

    for (thread_ts, checked) in shown.checked {
        if !shown.watched.contains(thread_ts) {
            announcements.extend(compare_checked(&mut records, checked, shown.conversation));
        }
    }

    announcements.sort_by_key(|(order, _announcement)| *order);

    let excess = records.len().saturating_sub(RECORDS);
    let kept = records.into_iter().skip(excess).collect();

    let events = announcements
        .into_iter()
        .map(|(_order, announcement)| announcement)
        .collect();

    (events, kept)
}

/// The threads off `recent` to check, each with the position to check it from: each of
/// `seeds` with a record, from its record.
pub fn sinces(threads: &Records, recent: &RecentHistory, seeds: &BTreeSet<Ts>) -> Records {
    seeds
        .iter()
        .filter_map(|thread_ts| Some((*thread_ts, *threads.get(thread_ts)?)))
        .filter(|(thread_ts, _since)| is_off_page(recent, *thread_ts))
        .collect()
}

/// Checks each thread in `sinces` for a reply after its position, with one
/// `conversations.replies` call each, oldest thread first.
pub async fn check(
    client: &Client,
    conversation: &str,
    sinces: &Records,
) -> Result<BTreeMap<Ts, Checked>, SlackError> {
    let mut checked = BTreeMap::new();

    for (thread_ts, since) in sinces {
        let thread = client
            .fetch_thread_start(conversation, *thread_ts, *since)
            .await?;

        checked.insert(
            *thread_ts,
            Checked {
                since: *since,
                thread,
            },
        );
    }

    Ok(checked)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::slack::testing;

    const CONVERSATION: &str = testing::CONVERSATION;

    fn message(ts: &str, latest_reply: Option<&str>) -> Message {
        Message {
            ts: testing::ts(ts),
            thread_ts: latest_reply.map(|_| testing::ts(ts)),
            latest_reply: latest_reply.map(testing::ts),
            user: Some(testing::USER.to_owned()),
            bot_id: None,
            username: None,
            subtype: None,
            text: "deploy?".to_owned(),
            edited: None,
        }
    }

    fn page(messages: Vec<Message>, is_complete: bool) -> RecentHistory {
        RecentHistory {
            messages,
            is_complete,
            fetched_at: None,
        }
    }

    fn records(entries: &[(&str, &str)]) -> Records {
        entries
            .iter()
            .map(|(thread_ts, ts)| (testing::ts(thread_ts), testing::ts(ts)))
            .collect()
    }

    /// What a poll with no checks and nothing beyond the page shows of `recent`.
    fn shown<'poll>(
        recent: &'poll RecentHistory,
        after: &str,
        watched: &'poll BTreeSet<Ts>,
        checked: &'poll BTreeMap<Ts, Checked>,
    ) -> Shown<'poll> {
        Shown {
            recent,
            conversation: CONVERSATION,
            after: testing::ts(after),
            new_messages: Vec::new(),
            watched,
            checked,
        }
    }

    fn latest_replies(announcements: &[SlackEvent]) -> Vec<(String, String)> {
        announcements
            .iter()
            .filter_map(|announcement| match announcement {
                SlackEvent::ThreadActive {
                    since,
                    latest_reply,
                    ..
                } => Some((since.to_string(), latest_reply.to_string())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn discover_announces_a_reply_once_from_the_threads_record() {
        let recent = page(
            vec![message("1785600000.000100", Some("1785600200.000000"))],
            true,
        );
        let threads = records(&[("1785600000.000100", "1785600100.000000")]);
        let (watched, checked) = (BTreeSet::new(), BTreeMap::new());
        let shown = shown(&recent, "1785600300.000000", &watched, &checked);

        let (first, after_first) = discover(&threads, &shown);
        let (second, _) = discover(&after_first, &shown);

        assert_eq!(
            latest_replies(&first),
            [(
                "1785600100.000000".to_owned(),
                "1785600200.000000".to_owned()
            )]
        );
        assert_eq!(
            after_first,
            records(&[("1785600000.000100", "1785600200.000000")])
        );
        assert!(second.is_empty());
    }

    #[test]
    fn discover_never_announces_or_records_a_watched_thread() {
        let recent = page(
            vec![message("1785600000.000100", Some("1785600200.000000"))],
            true,
        );
        let threads = records(&[("1785600000.000100", "1785600100.000000")]);
        let watched = BTreeSet::from([testing::ts("1785600000.000100")]);
        let checked = BTreeMap::new();

        let (announcements, kept) = discover(
            &threads,
            &shown(&recent, "1785600300.000000", &watched, &checked),
        );

        assert!(announcements.is_empty());
        assert!(kept.is_empty());
    }

    #[test]
    fn discover_records_a_new_message_at_its_own_ts_and_an_older_one_at_its_newest() {
        let recent = page(
            vec![
                message("1785600000.000100", Some("1785600050.000000")),
                message("1785600100.000000", Some("1785600150.000000")),
            ],
            true,
        );
        let (watched, checked) = (BTreeSet::new(), BTreeMap::new());

        let (announcements, kept) = discover(
            &Records::new(),
            &shown(&recent, "1785600090.000000", &watched, &checked),
        );

        assert_eq!(
            latest_replies(&announcements),
            [(
                "1785600100.000000".to_owned(),
                "1785600150.000000".to_owned()
            )]
        );
        assert_eq!(
            kept,
            records(&[
                ("1785600000.000100", "1785600050.000000"),
                ("1785600100.000000", "1785600150.000000"),
            ])
        );
    }

    #[test]
    fn discover_leaves_out_replies_sent_to_the_channel() {
        let broadcast = Message {
            thread_ts: Some(testing::ts("1785600000.000100")),
            subtype: Some("thread_broadcast".to_owned()),
            ..message("1785600100.000000", None)
        };
        let recent = page(vec![broadcast], true);
        let (watched, checked) = (BTreeSet::new(), BTreeMap::new());

        let (_, kept) = discover(
            &Records::new(),
            &shown(&recent, "1785600000.000000", &watched, &checked),
        );

        assert!(kept.is_empty());
    }

    #[test]
    fn discover_keeps_only_the_newest_records() {
        let threads: Records = (0..RECORDS as u64 + 5)
            .map(|second| {
                let ts = testing::ts(&format!("{}.000000", 1_785_600_000 + second));

                (ts, ts)
            })
            .collect();
        let recent = page(Vec::new(), false);
        let (watched, checked) = (BTreeSet::new(), BTreeMap::new());

        let (_, kept) = discover(
            &threads,
            &shown(&recent, "1785600000.000000", &watched, &checked),
        );

        assert_eq!(kept.len(), RECORDS);
        assert_eq!(
            kept.keys().next().copied(),
            Some(testing::ts("1785600005.000000"))
        );
    }

    #[test]
    fn discover_announces_a_checked_thread_with_a_reply_after_its_since() {
        let first = message("1785600000.000100", Some("1785600200.000000"));
        let checked = BTreeMap::from([(
            first.ts,
            Checked {
                since: testing::ts("1785600100.000000"),
                thread: Some(ThreadStart {
                    first: first.clone(),
                    replies: vec![message("1785600200.000000", None)],
                }),
            },
        )]);
        let threads = records(&[("1785600000.000100", "1785600100.000000")]);
        let recent = page(vec![message("1785601000.000000", None)], false);
        let watched = BTreeSet::new();

        let (announcements, kept) = discover(
            &threads,
            &shown(&recent, "1785601000.000000", &watched, &checked),
        );

        assert_eq!(
            latest_replies(&announcements),
            [(
                "1785600100.000000".to_owned(),
                "1785600200.000000".to_owned()
            )]
        );
        assert_eq!(
            kept,
            records(&[
                ("1785600000.000100", "1785600200.000000"),
                ("1785601000.000000", "1785601000.000000"),
            ])
        );
    }

    #[test]
    fn sinces_checks_only_seeds_off_the_page() {
        let threads = records(&[
            ("1785600000.000100", "1785600100.000000"),
            ("1785602000.000000", "1785602000.000000"),
        ]);
        let recent = page(vec![message("1785601000.000000", None)], false);
        let seeds = BTreeSet::from([
            testing::ts("1785600000.000100"),
            testing::ts("1785602000.000000"),
        ]);

        let sinces = sinces(&threads, &recent, &seeds);

        assert_eq!(
            sinces,
            records(&[("1785600000.000100", "1785600100.000000")])
        );
    }

    #[test]
    fn start_merges_seeds_over_records_without_watched_threads() {
        let discovery = Discovery {
            watched: BTreeSet::from([testing::ts("1785600300.000000")]),
            seeds: records(&[
                ("1785600100.000000", "1785600150.000000"),
                ("1785600300.000000", "1785600350.000000"),
            ]),
        };
        let threads = records(&[
            ("1785600100.000000", "1785600120.000000"),
            ("1785600200.000000", "1785600200.000000"),
        ]);

        let started = discovery.start(&threads);
        let unchecked = discovery.start_unchecked(&BTreeSet::new());

        assert_eq!(
            started,
            records(&[
                ("1785600100.000000", "1785600150.000000"),
                ("1785600200.000000", "1785600200.000000"),
            ])
        );
        assert_eq!(
            unchecked,
            BTreeSet::from([testing::ts("1785600100.000000")])
        );
    }
}
