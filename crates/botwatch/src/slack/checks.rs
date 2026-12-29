//! The checks a conversation's top level makes of threads off its page: a few at a time, and
//! beside its polls, so that neither how many threads wait for one nor a call that Slack keeps
//! waiting holds up the top level's own messages.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;

use crate::driver::Condition;
use crate::slack::api::Client;
use crate::slack::api::SlackError;
use crate::slack::threads;
use crate::slack::threads::Checked;
use crate::slack::ts::Ts;
use crate::source;
use crate::source::Fault;

/// How many checks are under way at once. Each is a `conversations.replies` call, of which
/// Slack allows an app about 50 a minute, for the threads it watches too.
pub const AT_ONCE: usize = 3;

/// How long a poll that has nothing to deliver waits for the checks it starts, so that what
/// they show comes with that poll, unless Slack keeps a call waiting.
pub const WAIT: Duration = Duration::from_secs(5);

/// A check under way, and the thread it's of.
type Check = BoxFuture<'static, (Ts, Result<Checked, SlackError>)>;

/// The checks of one top level. They go on only while [`Self::settle`] or [`Self::ended`] is
/// awaited, so none makes a call before then. Either can be dropped at any time, and leaves
/// them under way.
#[derive(Default)]
pub struct Checks {
    under_way: FuturesUnordered<Check>,

    /// What those that ended came to, until a poll takes it.
    results: BTreeMap<Ts, Result<Checked, SlackError>>,

    /// Whether one has ended that has prompted no poll yet, nor been taken by one.
    has_ended: bool,

    /// The threads being checked, until a poll takes what their checks came to.
    threads: BTreeSet<Ts>,

    /// How many of each thread's checks an outage has failed in this run, since the last that
    /// showed it.
    outages: BTreeMap<Ts, u32>,

    /// The threads whose check failed otherwise, which are left for the next run.
    failed: BTreeSet<Ts>,

    /// Whether, as of the last poll, any thread waited for a check in this run.
    is_waiting: bool,

    /// Whether one has shown its thread in this run.
    has_worked: bool,

    /// Why the last one failed, if Slack was down for it.
    outage: Option<Fault>,
}

impl Checks {
    /// The threads whose rings another poll can't answer yet: those being checked, with no
    /// result, and those left for the next run.
    pub fn set_aside(&self) -> BTreeSet<Ts> {
        self.threads
            .iter()
            .filter(|thread_ts| !self.results.contains_key(thread_ts))
            .chain(&self.failed)
            .copied()
            .collect()
    }

    /// The threads whose check failed other than by an outage, which are left for the next
    /// run.
    pub fn failed(&self) -> &BTreeSet<Ts> {
        &self.failed
    }

    /// Starts checking threads of `sinces`, each from its position, as far as there's room:
    /// those that outages have failed the fewest checks of, in their order there. It passes
    /// over those being checked, and those left for the next run. Returns whether it started
    /// any.
    pub fn start(
        &mut self,
        client: &Arc<Client>,
        conversation: &str,
        sinces: impl IntoIterator<Item = (Ts, Ts)>,
    ) -> bool {
        let mut starting: Vec<(Ts, Ts)> = sinces
            .into_iter()
            .filter(|(thread_ts, _since)| !self.threads.contains(thread_ts))
            .filter(|(thread_ts, _since)| !self.failed.contains(thread_ts))
            .collect();

        starting.sort_by_key(|(thread_ts, _since)| self.outages.get(thread_ts).copied());
        starting.truncate(AT_ONCE.saturating_sub(self.threads.len()));

        let is_starting = !starting.is_empty();

        for (thread_ts, since) in starting {
            let client = Arc::clone(client);
            let conversation = conversation.to_owned();

            self.threads.insert(thread_ts);
            self.under_way.push(Box::pin(async move {
                let checked = threads::check(&client, &conversation, thread_ts, since).await;

                (thread_ts, checked)
            }));
        }

        is_starting
    }

    fn note(&mut self, (thread_ts, result): (Ts, Result<Checked, SlackError>)) {
        self.results.insert(thread_ts, result);
        self.has_ended = true;
    }

    /// Waits until every check under way has ended.
    pub async fn settle(&mut self) {
        while let Some(ended) = self.under_way.next().await {
            self.note(ended);
        }
    }

    /// Waits until a check ends that no poll has looked at, taking in those that end with it;
    /// with none under way, never. Each prompts one poll, and what it came to waits for a poll
    /// that gets as far as to take it.
    pub async fn ended(&mut self) {
        if !self.has_ended {
            match self.under_way.next().await {
                Some(ended) => self.note(ended),
                None => std::future::pending().await,
            }
        }

        while let Some(Some(ended)) = self.under_way.next().now_or_never() {
            self.note(ended);
        }

        self.has_ended = false;
    }

    /// Takes what the checks that ended showed, for a poll of `conversation` that found the
    /// threads `waiting` for one. A thread whose check met an outage waits on. Any other
    /// error leaves its thread for the next run, with a line in the log: one that's the whole
    /// conversation's fails the next read of its page too.
    pub fn take(&mut self, conversation: &str, waiting: &BTreeSet<Ts>) -> BTreeMap<Ts, Checked> {
        let results = std::mem::take(&mut self.results);
        let mut shown = BTreeMap::new();

        self.has_ended = false;

        if !results.is_empty() {
            self.outage = None;
        }

        for (thread_ts, result) in results {
            self.threads.remove(&thread_ts);

            match result {
                Ok(checked) => {
                    self.outages.remove(&thread_ts);
                    shown.insert(thread_ts, checked);
                }
                Err(error) if error.is_outage() => {
                    *self.outages.entry(thread_ts).or_default() += 1;
                    self.outage = Some(Fault::new(source::chain(&error), error.reach()));
                }
                Err(error) => {
                    threads::log_failed_check(conversation, thread_ts, &error);
                    self.failed.insert(thread_ts);
                }
            }
        }

        self.has_worked |= !shown.is_empty();
        self.is_waiting = !waiting.is_subset(&self.failed);

        shown
    }

    /// Whether the threads that wait can be checked, as far as the checks so far say.
    pub fn condition(&self) -> Condition {
        match &self.outage {
            Some(outage) if self.is_waiting => Condition::Down(outage.clone()),
            None if self.is_waiting && !self.has_worked => Condition::Unknown,
            _ => Condition::Working,
        }
    }
}
