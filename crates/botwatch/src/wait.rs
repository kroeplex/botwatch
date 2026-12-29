//! What joins the rounds of one `wait`, each an ordinary run: whether one has left the caller
//! something to read, which ends the wait, and which sources it has said are broken, so that
//! it says so of each once, and not once a round.

use std::collections::BTreeSet;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::process::Process;
use crate::record;
use crate::record::Record;
use crate::state::Waited;

/// How far apart, on average, a changed config may cut rounds short. One may come early, so that
/// a file that was read half written is soon read whole. Each round reads every source as it
/// starts, so a config that keeps changing would otherwise have Slack called far more often
/// than one run calls it. A run polls a quiet conversation this often, so that way, it's called
/// no more than twice as often.
pub const CUTS_APART: Duration = Duration::from_secs(30);

/// A wait, as its rounds see it.
#[derive(Clone, Debug, Default)]
pub struct Wait {
    /// Whom it's for, if that's known, so that the owner's next wait can acknowledge what this
    /// one prints.
    pub owner: Option<Process>,

    /// Ends the round, once cancelled, as its quiet timeout does, unless something has woken
    /// the caller already.
    pub cut: CancellationToken,

    /// The failures printed that weren't news, by source and type.
    failures: BTreeSet<(String, String)>,

    /// The `seq` of the last record printed, if any.
    last: Option<u64>,

    /// Whether anything printed is for the caller to read.
    is_over: bool,
}

/// Whether `record` is for the caller to read. All that isn't is a failure that the caller
/// knows of, or that may pass. An event is, even one that wakes nobody by itself, such as a
/// report of threads dropped.
fn is_for_reading(record: &Record) -> bool {
    record.wake || record.replay || !record::is_failure(&record.event)
}

impl Wait {
    /// A wait for `owner`, if that's known.
    pub fn new(owner: Option<Process>) -> Self {
        Self {
            owner,
            ..Self::default()
        }
    }

    /// Whether the round that has ended left the caller something to read, so that the wait
    /// ends with it.
    pub fn is_over(&self) -> bool {
        self.is_over
    }

    /// Whether `record`, which a round is to print, says no more than one the wait has printed:
    /// that a source is broken, when that isn't news.
    fn is_repeat(&self, record: &Record) -> bool {
        let is_told = record::kind(&record.event).is_some_and(|kind| {
            self.failures
                .contains(&(record.source.clone(), kind.to_owned()))
        });

        is_told && !is_for_reading(record)
    }

    /// Takes in `record`, which a round is to print, unless that would say nothing new, and
    /// returns whether it is to be printed.
    pub(crate) fn admit(&mut self, record: &Record) -> bool {
        let is_admitted = !self.is_repeat(record);

        if is_admitted {
            self.is_over |= is_for_reading(record);
            self.last = Some(record.seq);
        }

        if record::is_failure(&record.event)
            && let Some(kind) = record::kind(&record.event)
        {
            self.failures
                .insert((record.source.clone(), kind.to_owned()));
        }

        is_admitted
    }

    /// What its owner's next wait may acknowledge, once a round has ended, if it's over.
    pub(crate) fn waited(&self) -> Option<Waited> {
        let (owner, seq) = self.owner.clone().zip(self.last)?;

        self.is_over.then_some(Waited { seq, owner })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    /// A record of the source `source`, of an event of the type `kind`, numbered `seq`.
    fn record(seq: u64, source: &str, kind: &str, (wake, replay): (bool, bool)) -> Record {
        Record {
            seq,
            replay,
            wake,
            source: source.to_owned(),
            event: json!({"type": kind, "error": format!("error {seq}")}),
        }
    }

    const NEWS: (bool, bool) = (true, false);
    const REPLAY: (bool, bool) = (false, true);
    const NEITHER: (bool, bool) = (false, false);

    fn owner() -> Process {
        Process {
            pid: 812,
            started: "1785600000.000200".to_owned(),
            name: "claude".to_owned(),
        }
    }

    #[test]
    fn admit_prints_a_failure_that_isnt_news_once() {
        let mut wait = Wait::new(Some(owner()));

        let admitted = [
            record(1, "a", record::SOURCE_DOWN, NEITHER),
            record(2, "a", record::SOURCE_DOWN, NEITHER),
            record(3, "a", record::SOURCE_FAILED, NEITHER),
            record(4, "b", record::SOURCE_DOWN, NEITHER),
            record(5, "a", record::SOURCE_FAILED, NEITHER),
        ]
        .map(|record| wait.admit(&record));

        assert_eq!(admitted, [true, false, true, true, false]);
        assert!(!wait.is_over());
        assert_eq!(wait.waited(), None);
    }

    #[test]
    fn admit_ends_the_wait_for_an_event_that_wakes_nobody() {
        let mut wait = Wait::new(Some(owner()));

        let is_admitted = wait.admit(&record(1, "a", record::THREADS_DROPPED, NEITHER));

        assert!(is_admitted);
        assert!(wait.is_over());
        assert_eq!(wait.waited().map(|waited| waited.seq), Some(1));
    }

    #[test]
    fn admit_prints_a_failure_again_as_news_or_until_its_acknowledged() {
        for mark in [NEWS, REPLAY] {
            let mut wait = Wait::new(Some(owner()));
            wait.admit(&record(1, "a", record::SOURCE_DOWN, NEITHER));

            let is_admitted = wait.admit(&record(2, "a", record::SOURCE_DOWN, mark));

            assert!(is_admitted, "{mark:?}");
            assert!(wait.is_over(), "{mark:?}");
        }
    }

    #[test]
    fn admit_prints_every_event() {
        let mut wait = Wait::default();

        let admitted = [NEWS, NEWS, REPLAY, REPLAY]
            .map(|mark| wait.admit(&record(1, "a", "file.record_appended", mark)));

        assert_eq!(admitted, [true; 4]);
    }

    #[test]
    fn waited_is_the_last_record_printed_and_whom_it_was_for() {
        let mut wait = Wait::new(Some(owner()));
        let mut unowned = Wait::new(None);

        for wait in [&mut wait, &mut unowned] {
            wait.admit(&record(1, "a", record::SOURCE_DOWN, NEITHER));
            wait.admit(&record(2, "b", "file.record_appended", NEWS));
            wait.admit(&record(3, "b", record::SOURCE_QUIET, NEITHER));
            wait.admit(&record(4, "a", record::SOURCE_DOWN, NEITHER));
        }

        let waited = Waited {
            seq: 3,
            owner: owner(),
        };

        assert_eq!(wait.waited(), Some(waited));
        assert_eq!(unowned.waited(), None);
    }
}
