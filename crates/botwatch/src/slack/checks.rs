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

    /// Whether one has ended since a poll last began to look at them.
    has_ended: bool,

    /// The threads being checked, until a poll takes what their checks came to.
    threads: BTreeSet<Ts>,

    /// Whether, as of the last poll, any thread waited for a check.
    is_waiting: bool,

    /// Whether one has shown its thread in this run.
    has_worked: bool,

    /// Why the last one failed, if Slack was down for it.
    outage: Option<Fault>,
}

impl Checks {
    /// The threads being checked, with no result yet.
    pub fn under_way(&self) -> BTreeSet<Ts> {
        self.threads
            .iter()
            .filter(|thread_ts| !self.results.contains_key(thread_ts))
            .copied()
            .collect()
    }

    /// Starts checking the first threads of `sinces`, each from its position, that aren't
    /// being checked already, as far as there's room. Returns whether it started any.
    pub fn start(
        &mut self,
        client: &Arc<Client>,
        conversation: &str,
        sinces: impl IntoIterator<Item = (Ts, Ts)>,
    ) -> bool {
        let room = AT_ONCE.saturating_sub(self.threads.len());

        let starting: Vec<(Ts, Ts)> = sinces
            .into_iter()
            .filter(|(thread_ts, _since)| !self.threads.contains(thread_ts))
            .take(room)
            .collect();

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
    /// with none under way, never.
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
    }

    /// Takes what the checks that ended showed, for a poll that found `is_waiting`, whether
    /// any thread waits for one. A thread whose check met an outage waits on. Any other error
    /// fails the poll.
    pub fn take(&mut self, is_waiting: bool) -> Result<BTreeMap<Ts, Checked>, SlackError> {
        let results = std::mem::take(&mut self.results);
        let mut shown = BTreeMap::new();
        let mut outage = None;

        self.has_ended = false;
        self.is_waiting = is_waiting;

        for (thread_ts, result) in results {
            self.threads.remove(&thread_ts);

            match result {
                Ok(checked) => {
                    shown.insert(thread_ts, checked);
                }
                Err(error) if error.is_outage() => {
                    outage = Some(Fault::new(source::chain(&error), error.reach()));
                }
                Err(error) => return Err(error),
            }
        }

        self.has_worked |= !shown.is_empty();

        if outage.is_some() || !shown.is_empty() {
            self.outage = outage;
        }

        Ok(shown)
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
