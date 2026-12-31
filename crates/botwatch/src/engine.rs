//! The engine, under its run policy: replay the buffer, select over the sources until the run
//! departs, for an event or a source's failure that's news, saving each update with its
//! events in the buffer before writing them, one save at a time beside the select, then
//! report the sources gone quiet and make the final save. It has no process assumptions: exit
//! codes, stdout, signals and the lock belong to its caller.
//!
//! Held to the design spec "where a run ends never changes what is emitted".

use std::any::Any;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use futures::stream::SelectAll;
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::config::Ack;
use crate::config::Config;
use crate::config::ConfigError;
use crate::health::Failure;
use crate::health::Health;
use crate::health::Now;
use crate::health::Report;
use crate::network::Network;
use crate::network::Reach;
use crate::quiet::Activity;
use crate::record;
use crate::record::Record;
use crate::record::RunEvent;
use crate::registry;
use crate::registry::Keep;
use crate::registry::Registry;
use crate::registry::StartError;
use crate::registry::Watched;
use crate::service::Notice;
use crate::service::Reports;
use crate::service::Services;
use crate::source;
use crate::source::BoxSource;
use crate::source::Changes;
use crate::source::ErasedStep;
use crate::source::Fault;
use crate::source::SourceError;
use crate::source::Started;
use crate::source::Step;
use crate::source::Update;
use crate::state;
use crate::state::Buffered;
use crate::state::StateError;
use crate::state::StateFile;
use crate::state::StateStore;
use crate::state::Waited;
use crate::time::Time;
use crate::wait::Wait;
use crate::writer::OutputError;
use crate::writer::Writer;

/// How long a run waits, and what acknowledges its output.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Policy {
    /// How long it waits for an update with events.
    pub quiet_timeout: Duration,

    /// How much longer it collects events after the first.
    pub linger: Duration,

    pub ack: Ack,
}

/// Everything a run runs.
pub struct Run {
    pub policy: Policy,

    /// Every configured source, in the config's order.
    pub watched: Vec<Watched>,

    /// The sources built for them, by key.
    pub sources: Vec<(String, BoxSource)>,

    /// Stored states of sources no longer configured that a source type still needs kept.
    pub keep: Keep,

    /// The run's services, closed once every source is dropped.
    pub services: Services,
}

/// How a run ended, short of failing.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// It departed, wrote everything and made its final save, which it returns.
    Finished(StateFile),

    /// Its stop token ended it. Everything it wrote is already saved.
    Stopped,
}

/// Why a run failed. It makes no further save.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The state file couldn't be saved.
    #[error(transparent)]
    State(#[from] StateError),

    /// The output couldn't be written.
    #[error(transparent)]
    Output(#[from] OutputError),

    /// A save didn't finish.
    #[error("saving the state file")]
    Save(#[from] tokio::task::JoinError),
}

/// What a source's `next` resolved to, or the panic it raised.
pub(crate) type StepResult = Result<Result<ErasedStep, SourceError>, Box<dyn Any + Send>>;

/// A source's pending `next`, which owns the source until it resolves, and catches a panic.
pub(crate) type Pending = BoxFuture<'static, (String, BoxSource, StepResult)>;

/// `source`'s pending `next`, under `key`.
pub(crate) fn pend(key: String, mut source: BoxSource) -> Pending {
    let span = tracing::warn_span!("source", key = %key);

    Box::pin(async move {
        // `next` is called inside the guarded future, so a panic in the call itself, before
        // it returns a future, is caught too.
        let step = AssertUnwindSafe(async { source.next().instrument(span).await })
            .catch_unwind()
            .await;

        (key, source, step)
    })
}

/// What a panic said, as text.
pub(crate) fn panic_message(payload: &(dyn Any + Send)) -> String {
    let message = payload
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic".to_owned());

    format!("panicked: {message}")
}

/// A save in flight. Once it's been polled, it lands even if it's dropped.
pub(crate) type Saving = BoxFuture<'static, Result<(), RunError>>;

/// What a run saves its state file with, one state at a time: its store, on a blocking
/// thread, or a test's stand-in.
pub(crate) type Saver = Box<dyn FnMut(StateFile) -> Saving + Send>;

/// The local clock, or a test's stand-in, by which a source that breaks again may wake the
/// caller again.
pub(crate) type Clock = Box<dyn Fn() -> Time + Send>;

/// A saver that calls `save` on a blocking thread.
fn save_on_thread(
    save: impl FnMut(&StateFile) -> Result<(), StateError> + Send + 'static,
) -> Saver {
    let save = Arc::new(Mutex::new(save));

    Box::new(move |state| {
        let save = Arc::clone(&save);

        Box::pin(async move {
            let saving = tokio::task::spawn_blocking(move || {
                let mut save = save.lock().unwrap_or_else(PoisonError::into_inner);

                save(&state)
            });

            Ok(saving.await??)
        })
    })
}

/// What a save carries, to hand out once it lands: the records of an update or a report, to
/// write, and an update's source, to tell and resume.
struct Entry {
    records: Vec<Record>,
    source: Option<(String, BoxSource)>,
}

/// The run's state file as it goes, and its output. It's the run's only saver, and saves one
/// state at a time, beside the select: each update, with its events in the buffer, before
/// writing them, so whatever has been written is in the saved buffer until acknowledged.
/// What it takes in while a save is in flight rides the next, which saves the state as it
/// then stands.
struct Ledger<'wait> {
    /// The wait that the run is a round of, if it is.
    wait: Option<&'wait mut Wait>,

    watched: Vec<Watched>,
    keep: Keep,
    ack: Ack,
    loaded: StateFile,
    writer: Writer,

    /// What it saves with, for a run with a state file.
    saver: Option<Saver>,

    /// The save in flight, if any.
    saving: Option<Saving>,

    /// What the save in flight carries.
    carried: Vec<Entry>,

    /// What it has taken in since, for the next save.
    queued: Vec<Entry>,

    /// Every event saved or taken in and not yet acknowledged, in print order.
    buffer: Vec<Buffered>,

    /// The `seq` the next event takes, once the state file has issued one.
    next_seq: Option<u64>,

    /// The latest state of each configured source, and of each that another has started.
    latest: BTreeMap<String, Value>,

    /// Each configured source's activity: as loaded, or else from the run's start.
    active: BTreeMap<String, Activity>,

    /// The source that started each of those started beside it, whose activity theirs is.
    started_by: BTreeMap<String, String>,

    /// Each configured source's health, for a run with a state file. Without one, there's no
    /// telling whether a failure is news, so none is.
    health: BTreeMap<String, Health>,

    /// The failures the last save started has, or else those the run took from the state file.
    saved_failures: BTreeMap<String, Failure>,

    /// What the sources' reads say of the network.
    network: Network,

    clock: Clock,

    /// Whether a source's health has changed since the last save started, with nothing taken
    /// in to carry it.
    is_unsaved: bool,

    /// The sources that have taken in an update.
    started: BTreeSet<String>,

    /// The `seq` of each buffered event this run replays.
    replayed: BTreeSet<u64>,

    /// Whether it has written, or taken in to write, a record that wakes the caller.
    is_woken: bool,

    /// Whether one of those is of an outage, so that others are told along with it.
    is_outage_told: bool,
}

/// What time it is, by `clock`, by the run's own, and by how long the run has been online, as
/// `network` has it.
fn now_by(clock: &Clock, network: &Network) -> Now {
    let awake = Instant::now();

    Now {
        time: clock(),
        awake,
        online: network.online_for(awake),
        is_offline: network.is_offline(awake),
    }
}

/// The network as a run of `watched` finds it, `loaded` having which sources couldn't connect
/// at their last try.
fn load_network(watched: &[Watched], loaded: &StateFile) -> Network {
    let tries = watched
        .iter()
        .filter(|watched| watched.uses_network)
        .map(|watched| {
            let is_unconnected = loaded
                .failures
                .get(&watched.key)
                .is_some_and(|failure| failure.unconnected);

            let reach = if is_unconnected {
                Reach::Unconnected
            } else {
                Reach::Unknown
            };

            (watched.key.clone(), reach)
        })
        .collect();

    Network::new(tries, Instant::now())
}

/// The health of each of `watched`, as `loaded` has it, by `now`.
fn load_health(watched: &[Watched], loaded: &StateFile, now: Now) -> BTreeMap<String, Health> {
    watched
        .iter()
        .map(|watched| {
            let stored = loaded.failures.get(&watched.key);
            let health = Health::new(stored, watched.start_after.as_ref(), now);

            (watched.key.clone(), health)
        })
        .collect()
}

impl<'wait> Ledger<'wait> {
    fn new(
        run: &Run,
        loaded: StateFile,
        saver: Option<Saver>,
        writer: Writer,
        clock: Clock,
        wait: Option<&'wait mut Wait>,
    ) -> Self {
        let now = Time::now();

        let latest = run
            .watched
            .iter()
            .filter_map(|watched| {
                let stored = loaded.sources.get(&watched.key)?;

                Some((watched.key.clone(), stored.clone()))
            })
            .collect();

        let active = run
            .watched
            .iter()
            .map(|watched| {
                let activity = loaded
                    .active
                    .get(&watched.key)
                    .copied()
                    .unwrap_or_else(|| Activity::at(now));

                (watched.key.clone(), activity)
            })
            .collect();

        // Without a state file, no failure is news, so there's nothing to keep of the sources.
        let tracked: &[Watched] = if saver.is_some() { &run.watched } else { &[] };
        let network = load_network(tracked, &loaded);
        let health = load_health(tracked, &loaded, now_by(&clock, &network));

        let is_newly_owed = loaded
            .failures
            .values()
            .any(|failure| failure.unacknowledged.is_some());

        let mut ledger = Self {
            wait,
            watched: run.watched.clone(),
            keep: run.keep.clone(),
            ack: run.policy.ack,
            buffer: loaded.buffer.clone(),
            next_seq: loaded.next_seq,
            saved_failures: BTreeMap::new(),
            loaded,
            writer,
            is_unsaved: saver.is_some() && is_newly_owed,
            saver,
            saving: None,
            carried: Vec::new(),
            queued: Vec::new(),
            latest,
            active,
            started_by: BTreeMap::new(),
            health,
            network,
            clock,
            started: BTreeSet::new(),
            replayed: BTreeSet::new(),
            is_woken: false,
            is_outage_told: false,
        };

        ledger.saved_failures = ledger.kept_failures();

        ledger
    }

    /// Writes `record`, unless the run is a round of a wait that has said as much already.
    fn write(&mut self, record: &Record) {
        let is_printed = match &mut self.wait {
            Some(wait) => wait.admit(record),
            None => true,
        };

        if is_printed {
            self.writer.write(record.to_line());
        }
    }

    /// Writes the buffer, in order, noting what it replayed.
    fn replay(&mut self) {
        let buffer = self.buffer.clone();

        for entry in buffer {
            let wake = !entry.replayed && record::wakes(&entry.event);

            self.replayed.insert(entry.seq);
            self.is_woken |= wake;

            self.write(&Record {
                seq: entry.seq,
                replay: true,
                wake,
                source: entry.source,
                event: entry.event,
            });
        }
    }

    /// The `seq` the next event takes: from the clock in a state file that has issued none.
    fn next_seq(&self) -> u64 {
        self.next_seq.unwrap_or_else(state::clock_seq)
    }

    /// Whether the stored state of `key`, a source no longer configured, is still kept: until
    /// the source that needs it has taken in an update.
    fn is_kept(&self, key: &str) -> bool {
        self.keep
            .get(key)
            .is_some_and(|needed_by| !self.started.contains(needed_by))
    }

    /// The source states to save: the latest of each configured source, and of each that
    /// another has started, and the stored states their types still need kept.
    fn kept_sources(&self) -> BTreeMap<String, Value> {
        let mut sources: BTreeMap<String, Value> = self
            .loaded
            .sources
            .iter()
            .filter(|(key, _state)| self.is_kept(key))
            .map(|(key, state)| (key.clone(), state.clone()))
            .collect();

        sources.extend(self.latest.clone());

        sources
    }

    /// The activity to save: each configured source's, and each kept state's, so that a source
    /// removed and added again starts afresh.
    fn kept_active(&self) -> BTreeMap<String, Activity> {
        let mut kept: BTreeMap<String, Activity> = self
            .loaded
            .active
            .iter()
            .filter(|(key, _activity)| self.is_kept(key))
            .map(|(key, activity)| (key.clone(), *activity))
            .collect();

        kept.extend(self.active.clone());

        kept
    }

    /// The failures to save, of each configured source that has any to keep.
    fn kept_failures(&self) -> BTreeMap<String, Failure> {
        let now = self.now();

        self.health
            .iter()
            .filter_map(|(key, health)| {
                let is_unconnected = self.network.is_unconnected(key);

                Some((key.clone(), health.to_save(is_unconnected, now)?))
            })
            .collect()
    }

    /// The state file as the run has it, with everything it has taken in.
    fn snapshot(&self) -> StateFile {
        StateFile {
            sources: self.kept_sources(),
            active: self.kept_active(),
            failures: self.kept_failures(),
            buffer: self.buffer.clone(),
            next_seq: Some(self.next_seq()),
            waited: self.loaded.waited.clone(),
            generation: None,
        }
    }

    fn now(&self) -> Now {
        now_by(&self.clock, &self.network)
    }

    /// Issues a `seq` to each of `events`, by source key, and adds them, all but failures, to
    /// the buffer, returning their records, to write once they're saved. Whether they repeat
    /// something and wake the caller is as `report` has it, if they're of one.
    fn issue(&mut self, events: Vec<(String, Value)>, report: Option<&Report>) -> Vec<Record> {
        let first = self.next_seq();

        let records: Vec<Record> = (first..)
            .zip(events)
            .map(|(seq, (source, event))| Record {
                seq,
                replay: report.is_some_and(|report| report.replay),
                wake: report.map_or_else(|| record::wakes(&event), |report| report.wake),
                source,
                event,
            })
            .collect();

        self.is_woken = self.is_woken || records.iter().any(|record| record.wake);

        self.buffer.extend(
            records
                .iter()
                .filter(|record| !record::is_failure(&record.event))
                .map(|record| Buffered {
                    seq: record.seq,
                    source: record.source.clone(),
                    replayed: false,
                    event: record.event.clone(),
                }),
        );

        self.next_seq = Some(first + records.len() as u64);

        records
    }

    /// Takes in what the source `starter` does to those beside it, to save with its update:
    /// the state of each it starts, and none for each that's over. Returns the sources it
    /// starts.
    fn take_changes(&mut self, starter: &str, changes: Changes<Value>) -> Vec<(String, BoxSource)> {
        for key in &changes.ended {
            self.latest.remove(key);
            self.started_by.remove(key);
        }

        let mut started = Vec::new();

        for Started { key, state, source } in changes.started {
            self.latest.insert(key.clone(), state);
            self.started_by.insert(key.clone(), starter.to_owned());
            started.push((key, source));
        }

        started
    }

    /// Takes in `key`'s update, to save with its events in the buffer, holding its source
    /// until that save lands. Nothing else moves a source's state. An update with an event
    /// that wakes the caller is activity, the source's own or that of the source that started
    /// it, which restarts its quiet time. Returns the sources it starts.
    fn take_update(
        &mut self,
        key: String,
        mut source: BoxSource,
        update: Update<Value, Value>,
    ) -> Vec<(String, BoxSource)> {
        self.started.insert(key.clone());
        self.latest.insert(key.clone(), update.state);

        let active = self.started_by.get(&key).unwrap_or(&key);

        if update.events.iter().any(record::wakes)
            && let Some(activity) = self.active.get_mut(active)
        {
            activity.at = Time::now();
        }

        let started = self.take_changes(&key, source.changes());

        let events = update
            .events
            .into_iter()
            .map(|event| (key.clone(), event))
            .collect();

        let records = self.issue(events, None);

        self.queued.push(Entry {
            records,
            source: Some((key, source)),
        });

        started
    }

    /// Takes in `report`, if any, about `key`, to save its `seq`, and that the caller has been
    /// told if it's news, and then write it.
    fn write_report(&mut self, key: &str, report: Option<Report>) {
        if let Some(report) = report {
            let now = self.now();
            let event = (key.to_owned(), report.event.to_value());
            let records = self.issue(vec![event], Some(&report));

            if let Some(record) = records.first()
                && let Some(health) = self.health.get_mut(key)
            {
                health.take_written(&report, record.seq, now);
            }

            self.is_outage_told |=
                report.wake && matches!(report.event, RunEvent::SourceDown { .. });

            self.queued.push(Entry {
                records,
                source: None,
            });
        }
    }

    /// Takes in that a read of the source `key` failed, as `fault` says, and if `is_down`, has
    /// taken it down.
    fn take_fault(&mut self, key: &str, fault: Fault, is_down: bool) {
        self.network.note(key, fault.reach, Instant::now());

        let now = self.now();

        let report = match self.health.get_mut(key) {
            Some(health) if is_down => health.go_down(fault, now),
            Some(health) => health.take_failing(fault, now),
            None => is_down.then(|| Report {
                event: RunEvent::source_down(fault.error),
                replay: false,
                wake: false,
            }),
        };

        self.write_report(key, report);
    }

    /// Takes in that the source `key` has failed, as `error` says, its last read having got as
    /// far as `reach`, to write now, or if it's news too soon, once it may wake the caller.
    fn take_failure(&mut self, key: &str, error: String, reach: Reach) {
        self.network.note(key, reach, Instant::now());

        let now = self.now();

        let report = match self.health.get_mut(key) {
            Some(health) => health.fail(error, now),
            None => Some(Report {
                event: RunEvent::source_failed(error),
                replay: false,
                wake: false,
            }),
        };

        self.write_report(key, report);
    }

    /// Takes in what a service says, about `key`.
    fn take_notice(&mut self, key: &str, notice: Notice) {
        match notice {
            Notice::Failing(fault) => self.take_fault(key, fault, false),
            Notice::Down(fault) => self.take_fault(key, fault, true),
            Notice::Event(event) => {
                let report = Report {
                    event,
                    replay: false,
                    wake: false,
                };

                self.write_report(key, Some(report));
            }
        }
    }

    /// Takes in that a read of the source `key` has succeeded, and has left part of it unread.
    fn take_reached(&mut self, key: &str) {
        self.network.note(key, Reach::Reached, Instant::now());

        if let Some(health) = self.health.get_mut(key) {
            health.take_reached();
        }
    }

    /// Takes in that the source `key` works. If the state file has it as broken, it's saved at
    /// once, so that the source's next failure is news to the next run too.
    fn take_up(&mut self, key: &str) {
        self.network.note(key, Reach::Reached, Instant::now());

        if let Some(health) = self.health.get_mut(key) {
            health.take_up();
        }

        self.is_unsaved |= self.saved_failures.get(key).is_some_and(Failure::is_broken);
    }

    /// `source`'s next step to wait on, following it at once while it's broken, and otherwise
    /// as the network asks.
    fn resume(&self, key: String, mut source: BoxSource) -> Pending {
        let is_broken = self.health.get(&key).is_some_and(Health::is_broken);

        let from = if is_broken {
            Some(Instant::now())
        } else {
            self.network.ask_from(&key)
        };

        if let Some(from) = from {
            source.follow(from);
        }

        pend(key, source)
    }

    /// How long until how long an outage has lasted is next to be saved, if one is being
    /// counted.
    fn checkpoint_in(&self, now: Now) -> Option<Duration> {
        self.health
            .iter()
            .filter_map(|(key, health)| health.checkpoint_in(self.saved_failures.get(key), now))
            .min()
    }

    /// Takes in every failure that has become news, as the hour is up or the machine turns out
    /// to be online, with the outages told along with another, and notes whether how long an
    /// outage has lasted is due to be saved.
    fn review(&mut self) {
        let now = self.now();
        let is_outage_told = self.is_outage_told;

        let news: Vec<(String, Report)> = self
            .health
            .iter_mut()
            .filter_map(|(key, health)| {
                let joining = is_outage_told.then(|| health.join(now)).flatten();
                let report = joining
                    .or_else(|| health.catch_up(now))
                    .or_else(|| health.review(now))?;

                Some((key.clone(), report))
            })
            .collect();

        for (key, report) in news {
            self.write_report(&key, Some(report));
        }

        self.is_unsaved |= self.checkpoint_in(now).is_some_and(|wait| wait.is_zero());
    }

    /// When to [`Self::review`] next, if nothing else happens first, or `None` if there's no
    /// need. A checkpoint that waits for the save in flight goes out as that lands.
    fn next_review(&self) -> Option<Instant> {
        let now = self.now();
        let checkpoint = self.checkpoint_in(now).filter(|_wait| !self.is_unsaved);

        self.health
            .values()
            .filter_map(|health| health.next_review(now))
            .chain(checkpoint)
            .min()
            .map(|wait| Instant::now() + wait)
    }

    fn is_saving(&self) -> bool {
        self.saving.is_some()
    }

    /// Whether everything it has taken in is saved and handed out.
    fn is_settled(&self) -> bool {
        self.saving.is_none() && self.queued.is_empty() && !self.is_unsaved
    }

    /// Starts saving `state`, which a run without a state file has nowhere to save.
    fn save(&mut self, state: StateFile) {
        let saving: Saving = match &mut self.saver {
            Some(saver) => saver(state),
            None => Box::pin(futures::future::ready(Ok(()))),
        };

        self.saving = Some(saving);
    }

    /// Starts saving the state as it stands, carrying what it has taken in, unless a save is
    /// in flight already or there's nothing new to save.
    fn start(&mut self) {
        if self.saving.is_none() && (!self.queued.is_empty() || self.is_unsaved) {
            let snapshot = self.snapshot();

            self.saved_failures.clone_from(&snapshot.failures);
            self.save(snapshot);
            self.carried = std::mem::take(&mut self.queued);
            self.is_unsaved = false;
        }
    }

    /// Waits for the save in flight to land; with none in flight, never. Dropped before then,
    /// it leaves the save in flight.
    async fn landing(&mut self) -> Result<(), RunError> {
        let saved = match &mut self.saving {
            Some(saving) => saving.await,
            None => futures::future::pending().await,
        };

        self.saving = None;

        saved
    }

    /// Tells `source` its update is saved, returning it, unless it panics, which takes in its
    /// failure.
    fn tell(&mut self, key: String, mut source: BoxSource) -> Option<(String, BoxSource)> {
        match std::panic::catch_unwind(AssertUnwindSafe(|| source.saved())) {
            Ok(()) => Some((key, source)),
            Err(payload) => {
                let message = panic_message(payload.as_ref());

                tracing::error!("source {key} {message}");
                self.take_failure(&key, message, Reach::Unknown);

                None
            }
        }
    }

    /// Tells `entry`'s source, if any, that its update is saved, and then writes its records.
    /// Returns the source, unless it panicked as it was told.
    fn deliver(&mut self, entry: Entry) -> Option<(String, BoxSource)> {
        let told = entry
            .source
            .and_then(|(key, source)| self.tell(key, source));

        for record in &entry.records {
            self.write(record);
        }

        told
    }

    /// Hands out what the save that landed carried, in the order it was taken in. Returns the
    /// sources told, to resume.
    fn hand_out(&mut self) -> Vec<(String, BoxSource)> {
        let mut told = Vec::new();

        for entry in std::mem::take(&mut self.carried) {
            told.extend(self.deliver(entry));
        }

        told
    }

    /// Waits for the save in flight, if any, and hands out what it carried, dropping the
    /// sources told, as the run is ending.
    async fn settle(&mut self) -> Result<(), RunError> {
        if self.is_saving() {
            self.landing().await?;
            drop(self.hand_out());
        }

        Ok(())
    }

    /// Saves and hands out everything it has taken in, the save in flight first, as the run
    /// departs.
    async fn flush(&mut self) -> Result<(), RunError> {
        self.start();

        while self.is_saving() {
            self.settle().await?;
            self.start();
        }

        Ok(())
    }

    /// Saves and hands out everything it has taken in, as the run departs, and then every
    /// failure still held, without waking the caller, so that a run always says what's broken.
    async fn depart(&mut self) -> Result<(), RunError> {
        self.flush().await?;

        let held: Vec<(String, Report)> = self
            .health
            .iter_mut()
            .filter_map(|(key, health)| Some((key.clone(), health.release()?)))
            .collect();

        for (key, report) in held {
            self.write_report(&key, Some(report));
        }

        self.flush().await
    }

    /// Drops what it has taken in and not saved, with the sources it holds, which then treat
    /// their updates as unsaved.
    fn discard(&mut self) {
        self.queued.clear();
        self.carried.clear();
    }

    /// Once the run has written a record that wakes the caller, saves a report for each
    /// source with one due, with when it was made, and then writes them.
    async fn report_quiet(&mut self) -> Result<(), RunError> {
        let now = Time::now();

        let reports: Vec<(String, Value)> = self
            .watched
            .iter()
            .filter(|_watched| self.is_woken)
            .filter_map(|watched| {
                let quiet_after = watched.quiet_after?;
                let report = self.active.get(&watched.key)?.report(quiet_after, now)?;

                Some((watched.key.clone(), report.to_value()))
            })
            .collect();

        if !reports.is_empty() {
            for (key, _report) in &reports {
                if let Some(activity) = self.active.get_mut(key) {
                    activity.reported = Some(now);
                }
            }

            let records = self.issue(reports, None);

            self.queued.push(Entry {
                records,
                source: None,
            });
        }

        self.flush().await
    }

    /// The buffer as the final save keeps it: empty under `ack: exit`, and otherwise with
    /// each event this run replayed marked replayed.
    fn final_buffer(&self) -> Vec<Buffered> {
        match self.ack {
            Ack::Exit => Vec::new(),
            Ack::Explicit => self
                .buffer
                .iter()
                .map(|entry| Buffered {
                    replayed: entry.replayed || self.replayed.contains(&entry.seq),
                    ..entry.clone()
                })
                .collect(),
        }
    }

    /// The failures as the final save keeps them: under `ack: exit`, with each that this run
    /// told the caller of acknowledged.
    fn final_failures(&self) -> BTreeMap<String, Failure> {
        self.kept_failures()
            .into_iter()
            .map(|(key, failure)| {
                let failure = match self.ack {
                    Ack::Exit => failure.acknowledge(u64::MAX),
                    Ack::Explicit => failure,
                };

                (key, failure)
            })
            .collect()
    }

    /// What a wait has printed, as the final save keeps it: what this one has, if it's over.
    fn final_waited(&self) -> Option<Waited> {
        let printed = self.wait.as_ref().and_then(|wait| wait.waited());

        printed.or_else(|| self.loaded.waited.clone())
    }

    /// Ends the run normally, once every record is written, with its final save.
    async fn finish(&mut self) -> Result<StateFile, RunError> {
        let state = StateFile {
            buffer: self.final_buffer(),
            failures: self.final_failures(),
            waited: self.final_waited(),
            ..self.snapshot()
        };

        self.save(state.clone());
        self.landing().await?;

        Ok(state)
    }
}

/// How a select ended.
enum Departure {
    Departed,
    Stopped,
}

/// Takes in one source's step: an update, holding the source until it's saved, a report of
/// the source down or failed, or how its last read went. Returns the sources to wait on from
/// here: this one, if it goes on at once, and those its update starts, whose own first
/// updates wait for a save in turn, so none polls before its state is saved.
fn take(
    ledger: &mut Ledger,
    key: String,
    source: BoxSource,
    step: StepResult,
) -> Vec<(String, BoxSource)> {
    match step {
        Ok(Ok(Step::Update(update))) => ledger.take_update(key, source, update),
        Ok(Ok(Step::Down(fault))) => {
            ledger.take_fault(&key, fault, true);

            vec![(key, source)]
        }
        Ok(Ok(Step::Failing(fault))) => {
            ledger.take_fault(&key, fault, false);

            vec![(key, source)]
        }
        Ok(Ok(Step::Up)) => {
            ledger.take_up(&key);

            vec![(key, source)]
        }
        Ok(Ok(Step::Reached)) => {
            ledger.take_reached(&key);

            vec![(key, source)]
        }
        Ok(Ok(Step::Done)) => Vec::new(),
        Ok(Err(error)) => {
            let message = source::chain(&error);

            tracing::error!("source {key} failed: {message}");
            ledger.take_failure(&key, message, error.reach());

            Vec::new()
        }
        Err(payload) => {
            let message = panic_message(payload.as_ref());

            tracing::error!("source {key} {message}");
            ledger.take_failure(&key, message, Reach::Unknown);

            Vec::new()
        }
    }
}

/// The next of what the services report, or never once they've reported all they will.
pub(crate) async fn next_report(reports: &mut SelectAll<Reports>) -> (String, Notice) {
    match reports.next().await {
        Some(report) => report,
        None => futures::future::pending().await,
    }
}

/// Waits until `due`, or with none, forever.
async fn wait_until(due: Option<Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due).await,
        None => futures::future::pending().await,
    }
}

/// Selects over `sources` until the run departs: up to the quiet timeout for something that
/// wakes the caller, an update with events or a failure that's news, then exactly the linger
/// more, counted from that, or from the start if the caller is woken already. If every source
/// ends first, with nothing that wakes the caller, it still lasts the quiet timeout. `cut`
/// brings that timeout forward.
/// Beside them, it takes in each of `reports` as it comes, and lands the ledger's saves,
/// handing out what each saved. It departs once everything taken in is saved and written,
/// and stops once the save in flight has landed.
async fn select(
    ledger: &mut Ledger<'_>,
    sources: Vec<(String, BoxSource)>,
    mut reports: SelectAll<Reports>,
    policy: Policy,
    cut: &CancellationToken,
    stop: &CancellationToken,
) -> Result<Departure, RunError> {
    let mut pending: FuturesUnordered<Pending> = sources
        .into_iter()
        .map(|(key, source)| ledger.resume(key, source))
        .collect();

    let mut is_open = ledger.is_woken;
    let mut deadline = Instant::now()
        + if is_open {
            policy.linger
        } else {
            policy.quiet_timeout
        };

    loop {
        ledger.review();

        if ledger.is_woken && !is_open {
            is_open = true;
            deadline = Instant::now() + policy.linger;
        }

        ledger.start();

        if pending.is_empty() && ledger.is_settled() && is_open {
            ledger.depart().await?;

            break Ok(Departure::Departed);
        }

        let next_review = ledger.next_review();

        tokio::select! {
            biased;

            () = stop.cancelled() => {
                ledger.settle().await?;

                break Ok(Departure::Stopped);
            }
            () = tokio::time::sleep_until(deadline) => {
                ledger.depart().await?;

                break Ok(Departure::Departed);
            }
            () = cut.cancelled(), if !is_open => {
                ledger.depart().await?;

                break Ok(Departure::Departed);
            }
            landed = ledger.landing(), if ledger.is_saving() => {
                landed?;

                for (key, source) in ledger.hand_out() {
                    pending.push(ledger.resume(key, source));
                }
            }
            (key, notice) = next_report(&mut reports) => ledger.take_notice(&key, notice),
            Some((key, source, step)) = pending.next(), if !pending.is_empty() => {
                for (key, source) in take(ledger, key, source, step) {
                    pending.push(ledger.resume(key, source));
                }
            }
            () = wait_until(next_review) => {}
        }
    }
}

/// Why a run couldn't be planned.
#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    /// The config's sources don't read as their types read them.
    #[error(transparent)]
    Config(#[from] ConfigError),

    /// Its services or sources couldn't be started.
    #[error("starting the sources")]
    Start(#[source] StartError),
}

/// What a run of `config` runs: its policy, and every source `registry` builds for it,
/// started from `state` with the services they need, running commands in `directory`, the
/// config file's, for a run that saves to a state file if `has_state_file`, unless `stop`
/// ends a service's start first.
pub async fn plan(
    registry: &Registry,
    config: &Config,
    directory: &Path,
    state: &StateFile,
    has_state_file: bool,
    stop: &CancellationToken,
) -> Result<Run, PlanError> {
    let watched = registry.watched(config)?;
    let policy = registry::Policy::Run { has_state_file };

    let (services, built) = registry
        .start(config, directory, &state.sources, policy, stop)
        .await
        .map_err(PlanError::Start)?;

    let policy = Policy {
        quiet_timeout: config.quiet_timeout(),
        linger: config.linger(),
        ack: config.ack(),
    };

    Ok(Run {
        policy,
        watched,
        sources: built.sources,
        keep: built.keep,
        services,
    })
}

/// Runs `run` from `state`, as [`run`] does, or as [`run_round`] does, if it's a round of
/// `wait`, saving with `saver`, if given, by `clock`.
pub(crate) async fn drive(
    run: Run,
    state: StateFile,
    saver: Option<Saver>,
    writer: Writer,
    clock: Clock,
    stop: CancellationToken,
    wait: Option<&mut Wait>,
) -> Result<Outcome, RunError> {
    let cut = wait
        .as_ref()
        .map(|wait| wait.cut.clone())
        .unwrap_or_default();

    let mut ledger = Ledger::new(&run, state, saver, writer, clock, wait);
    let Run {
        policy,
        sources,
        mut services,
        ..
    } = run;

    // What the caller is owed is saved before it can acknowledge anything this run writes.
    ledger.flush().await?;
    ledger.replay();
    services.open(&stop).await;

    let reports = services.reports();
    let departure = select(&mut ledger, sources, reports, policy, &cut, &stop).await;

    // Every source goes before the services close, including one whose update is unsaved.
    ledger.discard();
    services.close().await;

    let outcome = match departure? {
        Departure::Stopped => Outcome::Stopped,
        Departure::Departed => {
            ledger.report_quiet().await?;

            let drained = tokio::select! {
                () = stop.cancelled() => None,
                drained = ledger.writer.drain() => Some(drained),
            };

            match drained {
                None => Outcome::Stopped,
                Some(drained) => {
                    drained?;

                    Outcome::Finished(ledger.finish().await?)
                }
            }
        }
    };

    Ok(outcome)
}

/// Runs `run` from `state`: writes the buffer, then selects over the sources until the run
/// departs or `stop` is cancelled, saving each update through `store`, if given, before
/// writing its records to `writer`, one save at a time while the select goes on. Ending
/// normally, once everything is written, it reports the sources gone quiet, if it has woken
/// the caller, and returns its final save.
pub async fn run(
    run: Run,
    state: StateFile,
    store: Option<StateStore>,
    writer: Writer,
    stop: CancellationToken,
) -> Result<Outcome, RunError> {
    let saver = store.map(|mut store| save_on_thread(move |state| store.save(state)));
    let clock = Box::new(Time::now);

    drive(run, state, saver, writer, clock, stop, None).await
}

/// Runs `run` as [`run`] does, as a round of `wait`: without what `wait` has printed already
/// that isn't worth saying again, ending once `wait` cuts it, and noting in `wait` whether it
/// left the caller something to read, and in the final save, if it did, for whom.
pub async fn run_round(
    run: Run,
    state: StateFile,
    mut store: StateStore,
    writer: Writer,
    stop: CancellationToken,
    wait: &mut Wait,
) -> Result<Outcome, RunError> {
    let saver = save_on_thread(move |state| store.save(state));
    let clock = Box::new(Time::now);

    drive(run, state, Some(saver), writer, clock, stop, Some(wait)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::VecDeque;
    use std::io;
    use std::io::Write;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;

    use tokio::sync::watch;

    use crate::health::Told;
    use crate::http;
    use crate::http::HttpError;
    use crate::pubsub;
    use crate::pubsub::engine::Outage;
    use crate::source::ErasedSource;

    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);

            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Shared {
        /// Waits for the writer's thread to end, having written what was queued, since a
        /// stopped run doesn't.
        async fn settle(&self) {
            let deadline = tokio::time::Instant::now() + HOLD;

            while Arc::strong_count(&self.0) > 1 && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }

        fn records(&self) -> Vec<Record> {
            let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();

            text.lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
    }

    /// A source that takes scripted steps, then waits forever, counting its saves, and
    /// failing if it's asked for a step while an update it delivered is unsaved.
    struct Script {
        steps: VecDeque<ErasedStep>,
        panics: bool,
        saves: Arc<Mutex<u32>>,
        updates: u32,
    }

    impl ErasedSource for Script {
        fn next(&mut self) -> BoxFuture<'_, Result<ErasedStep, SourceError>> {
            Box::pin(async move {
                assert!(!self.panics, "a scripted panic");
                assert_eq!(
                    *self.saves.lock().unwrap(),
                    self.updates,
                    "asked before saved"
                );

                match self.steps.pop_front() {
                    Some(step) => {
                        self.updates += u32::from(matches!(step, Step::Update(_)));

                        Ok(step)
                    }
                    None => futures::future::pending().await,
                }
            })
        }

        fn saved(&mut self) {
            *self.saves.lock().unwrap() += 1;
        }

        fn follow(&mut self, _from: Instant) {}
    }

    fn update(offset: u64, events: Vec<Value>) -> ErasedStep {
        Step::Update(Update {
            events,
            state: serde_json::json!({"type": "file", "offset": offset}),
        })
    }

    fn appended(offset: u64) -> Value {
        serde_json::json!({
            "type": "file.record_appended",
            "id": format!("0:{offset}"),
            "time": "2026-08-01T16:00:00.000Z",
            "offset": offset,
            "record": {"type": "assistant"},
        })
    }

    const KEY: &str = "file:/home/me/session.jsonl";

    fn plan(steps: Vec<ErasedStep>, panics: bool, ack: Ack) -> (Run, Arc<Mutex<u32>>) {
        let saves = Arc::new(Mutex::new(0));

        let source = Script {
            steps: steps.into(),
            panics,
            saves: Arc::clone(&saves),
            updates: 0,
        };

        let run = Run {
            policy: Policy {
                quiet_timeout: Duration::from_millis(300),
                linger: Duration::from_millis(20),
                ack,
            },
            watched: vec![Watched {
                key: KEY.to_owned(),
                quiet_after: None,
                start_after: None,
                uses_network: false,
            }],
            sources: vec![(KEY.to_owned(), Box::new(source))],
            keep: Keep::new(),
            services: Services::default(),
        };

        (run, saves)
    }

    async fn run_with(
        steps: Vec<ErasedStep>,
        state: StateFile,
        ack: Ack,
    ) -> (Outcome, Vec<Record>, u32) {
        let (plan, saves) = plan(steps, false, ack);
        let out = Shared::default();

        let outcome = run(
            plan,
            state,
            None,
            Writer::spawn(out.clone()),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let saves = *saves.lock().unwrap();

        (outcome, out.records(), saves)
    }

    #[tokio::test]
    async fn run_saves_each_update_and_writes_its_records() {
        let steps = vec![
            update(0, vec![]),
            update(20, vec![appended(0), appended(10)]),
        ];

        let (outcome, records, saves) = run_with(steps, StateFile::default(), Ack::Explicit).await;

        let Outcome::Finished(state) = outcome else {
            panic!("stopped");
        };
        let seqs: Vec<u64> = records.iter().map(|record| record.seq).collect();
        assert_eq!(saves, 2);
        assert_eq!(seqs.len(), 2);
        assert_eq!(seqs[1], seqs[0] + 1);
        assert!(records.iter().all(|record| record.wake && !record.replay));
        assert_eq!(state.sources[KEY]["offset"], 20);
        assert_eq!(state.buffer.len(), 2);
        assert_eq!(state.next_seq, Some(seqs[1] + 1));
    }

    const STARTED: &str = "file:/home/me/started.jsonl";

    /// A source that delivers `changes`, each with an update of its own, and then waits
    /// forever.
    struct Starting(VecDeque<Changes<Value>>);

    impl ErasedSource for Starting {
        fn next(&mut self) -> BoxFuture<'_, Result<ErasedStep, SourceError>> {
            let is_waiting = self.0.is_empty();

            Box::pin(async move {
                if is_waiting {
                    futures::future::pending().await
                } else {
                    // Long enough for the source started before it to have delivered.
                    tokio::time::sleep(Duration::from_millis(20)).await;

                    Ok(update(1, vec![]))
                }
            })
        }

        fn changes(&mut self) -> Changes<Value> {
            self.0.pop_front().unwrap_or_default()
        }

        fn saved(&mut self) {}

        fn follow(&mut self, _from: Instant) {}
    }

    /// Runs a source that starts one beside it, which delivers a record, and then makes
    /// `later` changes. Returns every state saved, and the records written.
    async fn run_starting(later: Vec<Changes<Value>>) -> (Vec<StateFile>, Vec<Record>) {
        let (mut plan, _) = plan(vec![], false, Ack::Explicit);
        plan.policy.linger = Duration::from_millis(200);
        let started = Script {
            steps: vec![update(0, vec![]), update(10, vec![appended(0)])].into(),
            panics: false,
            saves: Arc::default(),
            updates: 0,
        };
        let first = Changes {
            started: vec![Started {
                key: STARTED.to_owned(),
                state: serde_json::json!({"type": "file", "offset": 0}),
                source: Box::new(started),
            }],
            ended: Vec::new(),
        };
        let changes = std::iter::once(first).chain(later).collect();
        plan.sources = vec![(KEY.to_owned(), Box::new(Starting(changes)))];
        let (saver, saved) = holding(|| {});
        let out = Shared::default();

        drive(
            plan,
            StateFile::default(),
            Some(saver),
            Writer::spawn(out.clone()),
            Box::new(Time::now),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

        let saved = saved.lock().unwrap().clone();

        (saved, out.records())
    }

    #[tokio::test]
    async fn run_saves_a_started_source_with_the_update_that_starts_it_and_runs_it() {
        let (saved, records) = run_starting(Vec::new()).await;

        let start = saved
            .iter()
            .find(|state| state.sources.contains_key(KEY))
            .unwrap();
        let last = saved.last().unwrap();
        assert_eq!(start.sources[STARTED]["offset"], 0);
        assert_eq!(last.sources[STARTED]["offset"], 10);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].source, STARTED);
    }

    #[tokio::test]
    async fn run_forgets_an_ended_source_but_not_its_events() {
        let ended = Changes {
            started: Vec::new(),
            ended: vec![STARTED.to_owned()],
        };

        let (saved, _records) = run_starting(vec![Changes::default(), ended]).await;

        let last = saved.last().unwrap();
        assert!(!last.sources.contains_key(STARTED));
        assert!(!last.active.contains_key(STARTED));
        assert_eq!(last.buffer.len(), 1);
        assert_eq!(last.buffer[0].source, STARTED);
    }

    #[tokio::test]
    async fn run_replays_the_buffer_first_and_marks_it_replayed() {
        let (Outcome::Finished(after_first), first, _) = run_with(
            vec![update(10, vec![appended(0)])],
            StateFile::default(),
            Ack::Explicit,
        )
        .await
        else {
            panic!("stopped");
        };

        let (Outcome::Finished(after_replay), replayed, _) =
            run_with(vec![], after_first.clone(), Ack::Explicit).await
        else {
            panic!("stopped");
        };
        let (_, ridden, _) = run_with(vec![], after_replay, Ack::Explicit).await;

        assert!(first[0].wake);
        assert!(replayed[0].replay && replayed[0].wake);
        assert!(ridden[0].replay && !ridden[0].wake);
    }

    #[tokio::test]
    async fn run_empties_the_buffer_under_ack_exit() {
        let (outcome, records, _) = run_with(
            vec![update(10, vec![appended(0)])],
            StateFile::default(),
            Ack::Exit,
        )
        .await;

        let Outcome::Finished(state) = outcome else {
            panic!("stopped");
        };
        assert_eq!(records.len(), 1);
        assert!(state.buffer.is_empty());
    }

    #[tokio::test]
    async fn run_reports_a_down_source_without_buffering_it() {
        let steps = vec![
            Step::Down(Fault::new("exit status 1".to_owned(), Reach::Unknown)),
            update(10, vec![appended(0)]),
        ];

        let (outcome, records, _) = run_with(steps, StateFile::default(), Ack::Explicit).await;

        let Outcome::Finished(state) = outcome else {
            panic!("stopped");
        };
        assert_eq!(records[0].event["type"], record::SOURCE_DOWN);
        assert!(!records[0].wake);
        assert_eq!(state.buffer.len(), 1);
    }

    #[tokio::test]
    async fn run_reports_a_panicking_source_as_failed() {
        let (plan, _) = plan(vec![], true, Ack::Explicit);
        let out = Shared::default();

        let outcome = run(
            plan,
            StateFile::default(),
            None,
            Writer::spawn(out.clone()),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let records = out.records();
        assert!(matches!(outcome, Outcome::Finished(_)));
        assert_eq!(records[0].event["type"], record::SOURCE_FAILED);
        assert!(
            records[0].event["error"]
                .as_str()
                .unwrap()
                .contains("a scripted panic")
        );
    }

    /// A source that fails as soon as it's called, as `error` says.
    struct Failing(Option<HttpError>);

    impl ErasedSource for Failing {
        fn next(&mut self) -> BoxFuture<'_, Result<ErasedStep, SourceError>> {
            let error = self.0.take().expect("a failed source isn't called again");

            Box::pin(async move { Err(SourceError::Failed(Box::new(error))) })
        }

        fn saved(&mut self) {}

        fn follow(&mut self, _from: Instant) {}
    }

    #[tokio::test]
    async fn run_reports_a_failure_with_its_causes() {
        let client = http::client(Duration::from_secs(5)).unwrap();
        let unsendable = http::attempt(client.get("api.github.com/rate_limit"))
            .await
            .unwrap_err();
        let (mut plan, _) = plan(vec![], false, Ack::Explicit);
        plan.sources = vec![(KEY.to_owned(), Box::new(Failing(Some(unsendable))))];
        let out = Shared::default();

        run(
            plan,
            StateFile::default(),
            None,
            Writer::spawn(out.clone()),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let records = out.records();
        assert_eq!(records[0].event["type"], record::SOURCE_FAILED);
        assert_eq!(
            records[0].event["error"],
            "sending a request: builder error: relative URL without a base"
        );
    }

    #[tokio::test]
    async fn run_reports_a_quiet_source_only_with_a_wake() {
        let quiet_since = Time::parse("2026-08-01T16:00:00Z").unwrap();
        let idle_state = StateFile {
            active: BTreeMap::from([(KEY.to_owned(), Activity::at(quiet_since))]),
            ..StateFile::default()
        };
        let buffered = Buffered {
            seq: 5,
            source: KEY.to_owned(),
            replayed: false,
            event: appended(0),
        };
        let woken_state = StateFile {
            buffer: vec![buffered],
            next_seq: Some(6),
            ..idle_state.clone()
        };
        let quiet_plan = || {
            let (mut plan, _) = plan(vec![], false, Ack::Explicit);
            plan.watched[0].quiet_after = Some(Duration::from_secs(86_400));

            plan
        };
        let out = Shared::default();

        let idle = run(
            quiet_plan(),
            idle_state,
            None,
            Writer::spawn(Shared::default()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let woken = run(
            quiet_plan(),
            woken_state,
            None,
            Writer::spawn(out.clone()),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let (Outcome::Finished(idle), Outcome::Finished(woken)) = (idle, woken) else {
            panic!("stopped");
        };
        let records = out.records();
        assert!(idle.buffer.is_empty());
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].seq, 6);
        assert_eq!(records[1].event["type"], record::SOURCE_QUIET);
        assert_eq!(records[1].event["due"], "2026-08-02T16:00:00.000Z");
        assert!(!records[1].wake);
        assert!(woken.active[KEY].reported.is_some());
        assert_eq!(woken.buffer.len(), 2);
    }

    /// Where a source panics.
    #[derive(Clone, Copy, PartialEq)]
    enum Panic {
        OnCall,
        InSaved,
    }

    /// A source that delivers one update, then waits forever, panicking where it's told to.
    struct Panicky {
        panic: Panic,
        is_delivered: bool,
    }

    impl ErasedSource for Panicky {
        fn next(&mut self) -> BoxFuture<'_, Result<ErasedStep, SourceError>> {
            assert!(self.panic != Panic::OnCall, "a panic calling next");

            let step = (!self.is_delivered).then(|| update(10, vec![appended(0)]));
            self.is_delivered = true;

            Box::pin(async move {
                match step {
                    Some(step) => Ok(step),
                    None => futures::future::pending().await,
                }
            })
        }

        fn saved(&mut self) {
            assert!(self.panic != Panic::InSaved, "a panic in saved");
        }

        fn follow(&mut self, _from: Instant) {}
    }

    /// A run of a panicking source beside a well-behaved one, and the records it wrote.
    async fn run_beside(panic: Panic) -> Vec<Record> {
        let (mut plan, _) = plan(
            vec![update(0, vec![]), update(10, vec![appended(0)])],
            false,
            Ack::Explicit,
        );
        let panicky = Panicky {
            panic,
            is_delivered: false,
        };
        let other = "file:/home/me/other.jsonl".to_owned();
        plan.watched.push(Watched {
            key: other.clone(),
            quiet_after: None,
            start_after: None,
            uses_network: false,
        });
        plan.sources.insert(0, (other, Box::new(panicky)));
        let out = Shared::default();

        run(
            plan,
            StateFile::default(),
            None,
            Writer::spawn(out.clone()),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        out.records()
    }

    #[tokio::test]
    async fn run_fails_only_a_source_whose_next_panics_as_it_is_called() {
        let records = run_beside(Panic::OnCall).await;

        let kinds: Vec<(&str, &str)> = records
            .iter()
            .map(|record| {
                (
                    record.source.as_str(),
                    record.event["type"].as_str().unwrap(),
                )
            })
            .collect();
        assert!(kinds.contains(&("file:/home/me/other.jsonl", record::SOURCE_FAILED)));
        assert!(kinds.contains(&(KEY, "file.record_appended")));
    }

    #[tokio::test]
    async fn run_fails_only_a_source_whose_saved_panics_writing_what_it_saved() {
        let records = run_beside(Panic::InSaved).await;

        let kinds: Vec<(&str, &str)> = records
            .iter()
            .map(|record| {
                (
                    record.source.as_str(),
                    record.event["type"].as_str().unwrap(),
                )
            })
            .collect();
        assert!(kinds.contains(&("file:/home/me/other.jsonl", "file.record_appended")));
        assert!(kinds.contains(&("file:/home/me/other.jsonl", record::SOURCE_FAILED)));
        assert!(kinds.contains(&(KEY, "file.record_appended")));
    }

    /// A source that, when told it's saved, notes how many events the saved state file buffers
    /// and how many records the output holds.
    struct Witness {
        is_delivered: bool,
        path: std::path::PathBuf,
        out: Shared,
        seen: Arc<Mutex<Option<(usize, usize)>>>,
    }

    impl ErasedSource for Witness {
        fn next(&mut self) -> BoxFuture<'_, Result<ErasedStep, SourceError>> {
            let step = (!self.is_delivered).then(|| update(10, vec![appended(0)]));
            self.is_delivered = true;

            Box::pin(async move {
                match step {
                    Some(step) => Ok(step),
                    None => futures::future::pending().await,
                }
            })
        }

        fn saved(&mut self) {
            let buffered = StateFile::load(&self.path).unwrap().buffer.len();

            *self.seen.lock().unwrap() = Some((buffered, self.out.records().len()));
        }

        fn follow(&mut self, _from: Instant) {}
    }

    #[tokio::test]
    async fn run_saves_then_tells_the_source_then_writes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.yaml");
        let (store, state) = StateStore::open(&path).unwrap();
        let out = Shared::default();
        let seen = Arc::new(Mutex::new(None));
        let witness = Witness {
            is_delivered: false,
            path,
            out: out.clone(),
            seen: Arc::clone(&seen),
        };
        let (mut plan, _) = plan(vec![], false, Ack::Explicit);
        plan.sources = vec![(KEY.to_owned(), Box::new(witness))];

        run(
            plan,
            state,
            Some(store),
            Writer::spawn(out.clone()),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(*seen.lock().unwrap(), Some((1, 0)));
        assert_eq!(out.records().len(), 1);
    }

    #[tokio::test]
    async fn run_stops_on_its_token_without_a_final_save() {
        let (plan, _) = plan(vec![], false, Ack::Explicit);
        let stop = CancellationToken::new();
        stop.cancel();

        let outcome = run(
            plan,
            StateFile::default(),
            None,
            Writer::spawn(Shared::default()),
            stop,
        )
        .await
        .unwrap();

        assert_eq!(outcome, Outcome::Stopped);
    }

    #[tokio::test]
    async fn run_saves_through_its_store() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.yaml");
        let (store, state) = StateStore::open(&path).unwrap();
        let (plan, _) = plan(vec![update(10, vec![appended(0)])], false, Ack::Explicit);

        let outcome = run(
            plan,
            state,
            Some(store),
            Writer::spawn(Shared::default()),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let saved = StateFile::load(&path).unwrap();
        let Outcome::Finished(finished) = outcome else {
            panic!("stopped");
        };
        assert_eq!(saved.sources, finished.sources);
        assert_eq!(saved.buffer.len(), 1);
        assert!(saved.generation.is_some());
    }

    /// An output that says so on the channel for each write.
    struct Heard(mpsc::Sender<()>);

    impl Write for Heard {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let _ = self.0.send(());

            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// An `--ack` of a replay the caller saw could otherwise take in the failure it didn't.
    #[tokio::test]
    async fn run_writes_nothing_until_it_has_saved_that_the_caller_missed_a_failure() {
        let missed = Failure {
            told: Some(Told::Failed),
            unacknowledged: Some(5),
            ..Failure::default()
        };
        let buffered = Buffered {
            seq: 6,
            source: KEY.to_owned(),
            replayed: false,
            event: appended(0),
        };
        let state = StateFile {
            failures: BTreeMap::from([(KEY.to_owned(), missed)]),
            buffer: vec![buffered],
            next_seq: Some(7),
            ..StateFile::default()
        };
        let (plan, _) = plan(vec![], false, Ack::Explicit);
        let refusing = save_on_thread(|_state| {
            Err(StateError::Conflict {
                path: "state.yaml".into(),
            })
        });
        let (sender, writes) = mpsc::channel();

        let outcome = drive(
            plan,
            state,
            Some(refusing),
            Writer::spawn(Heard(sender)),
            Box::new(Time::now),
            CancellationToken::new(),
            None,
        )
        .await;

        assert!(outcome.is_err());
        assert_eq!(writes.iter().count(), 0);
    }

    /// The final save of a run whose one source takes `steps`, from a state holding a removed
    /// source's state and activity, kept until the source saves an update.
    async fn run_keeping(steps: Vec<ErasedStep>) -> StateFile {
        const REMOVED: &str = "file:/home/me/old-session.jsonl";

        let (mut plan, _) = plan(steps, false, Ack::Explicit);
        plan.keep = Keep::from([(REMOVED.to_owned(), KEY.to_owned())]);

        let state = StateFile {
            sources: BTreeMap::from([(
                REMOVED.to_owned(),
                serde_json::json!({"type": "file", "offset": 5}),
            )]),
            active: BTreeMap::from([(REMOVED.to_owned(), Activity::at(Time::now()))]),
            ..StateFile::default()
        };

        let outcome = run(
            plan,
            state,
            None,
            Writer::spawn(Shared::default()),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let Outcome::Finished(finished) = outcome else {
            panic!("stopped");
        };

        finished
    }

    #[tokio::test]
    async fn run_keeps_a_needed_state_until_the_source_needing_it_saves() {
        let unstarted = run_keeping(Vec::new()).await;
        let started = run_keeping(vec![update(0, vec![])]).await;

        assert_eq!(unstarted.sources.len(), 1);
        assert_eq!(unstarted.active.len(), 2);
        assert_eq!(started.sources.keys().collect::<Vec<_>>(), [KEY]);
        assert_eq!(started.active.keys().collect::<Vec<_>>(), [KEY]);
    }

    #[tokio::test]
    async fn run_writes_each_report_of_its_services_as_it_comes_and_never_buffers_it() {
        let (sender, outages) = tokio::sync::mpsc::unbounded_channel();
        let (mut plan, _) = plan(vec![], false, Ack::Explicit);
        plan.policy.quiet_timeout = Duration::from_millis(50);
        plan.services = Services::reporting(pubsub::engine::reports(outages));
        let out = Shared::default();

        sender
            .send(Outage::Failing {
                key: KEY.to_owned(),
                fault: Fault::new("HTTP 503: down".to_owned(), Reach::Reached),
            })
            .unwrap();
        sender
            .send(Outage::Source {
                key: KEY.to_owned(),
                fault: Fault::new("HTTP 503: down".to_owned(), Reach::Reached),
            })
            .unwrap();
        sender
            .send(Outage::Doorbell {
                error: "not open within 10s".to_owned(),
            })
            .unwrap();

        let outcome = run(
            plan,
            StateFile::default(),
            None,
            Writer::spawn(out.clone()),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let records = out.records();
        let Outcome::Finished(saved) = outcome else {
            panic!("stopped");
        };
        assert_eq!(records[0].event["type"], record::SOURCE_DOWN);
        assert_eq!(records[1].source, record::DOORBELL_KEY);
        assert_eq!(records[1].event["type"], record::DOORBELL_FAILED);
        assert!(!records[1].wake);
        assert_eq!(saved.buffer, []);
    }

    /// How long a held-up save waits for the sources it's waiting on, so that a run that
    /// never polls them fails its test rather than hanging it.
    const HOLD: Duration = Duration::from_secs(5);

    /// A source that waits until `go` lets it go, then delivers one update with one event,
    /// saying so on `delivered`, then waits forever, counting its saves.
    struct Late {
        offset: u64,
        go: watch::Receiver<bool>,
        delivered: mpsc::Sender<()>,
        is_delivered: bool,
        saves: Arc<Mutex<u32>>,
    }

    impl ErasedSource for Late {
        fn next(&mut self) -> BoxFuture<'_, Result<ErasedStep, SourceError>> {
            Box::pin(async move {
                if self.is_delivered {
                    futures::future::pending().await
                } else {
                    let _ = self.go.wait_for(|is_let_go| *is_let_go).await;
                    self.is_delivered = true;
                    let _ = self.delivered.send(());

                    Ok(update(self.offset, vec![appended(self.offset)]))
                }
            })
        }

        fn saved(&mut self) {
            *self.saves.lock().unwrap() += 1;
        }

        fn follow(&mut self, _from: Instant) {}
    }

    /// Whether `count` deliveries are heard within [`HOLD`].
    fn hear(deliveries: &mpsc::Receiver<()>, count: u64) -> bool {
        let deadline = std::time::Instant::now() + HOLD;

        (0..count).all(|_| {
            let left = deadline.saturating_duration_since(std::time::Instant::now());

            deliveries.recv_timeout(left).is_ok()
        })
    }

    /// What a run whose first save was held up left.
    struct HeldUp {
        outcome: Outcome,
        records: Vec<Record>,

        /// Each state it saved, in order.
        saved: Vec<StateFile>,

        /// Whether the run took in every late source's update while its first save was held
        /// up.
        is_taken_in: bool,

        /// How often each source was told its update is saved, the first source's first.
        saves: Vec<u32>,
    }

    /// Adds `late` sources to `run`, each a [`Late`] that `going` lets go and `delivered`
    /// hears, returning how often each is told its update is saved.
    fn add_late(
        run: &mut Run,
        late: u64,
        going: &watch::Receiver<bool>,
        delivered: &mpsc::Sender<()>,
    ) -> Vec<Arc<Mutex<u32>>> {
        let mut saves = Vec::new();

        for offset in 1..=late {
            let key = format!("file:/home/me/session-{offset}.jsonl");
            let counted = Arc::new(Mutex::new(0));

            let source = Late {
                offset: offset * 10,
                go: going.clone(),
                delivered: delivered.clone(),
                is_delivered: false,
                saves: Arc::clone(&counted),
            };

            run.watched.push(Watched {
                key: key.clone(),
                quiet_after: None,
                start_after: None,
                uses_network: false,
            });
            run.sources.push((key, Box::new(source)));
            saves.push(counted);
        }

        saves
    }

    /// A saver that keeps each state it saves, running `hold` first, in its first save, as a
    /// slow disk holds one up.
    fn holding(hold: impl FnOnce() + Send + 'static) -> (Saver, Arc<Mutex<Vec<StateFile>>>) {
        let saved = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&saved);
        let mut hold = Some(hold);

        let saver = save_on_thread(move |state| {
            if let Some(hold) = hold.take() {
                hold();
            }

            kept.lock().unwrap().push(state.clone());

            Ok(())
        });

        (saver, saved)
    }

    /// A run of `run`, whose one source steps at once, beside `late` sources that its first
    /// save lets go as it starts, and which is held up until each has delivered its update,
    /// or [`HOLD`] has passed, and then `then` has run.
    async fn hold_up(
        mut run: Run,
        first_saves: Arc<Mutex<u32>>,
        late: u64,
        then: impl FnOnce() + Send + 'static,
        stop: CancellationToken,
    ) -> HeldUp {
        let (go, going) = watch::channel(false);
        let (delivered, deliveries) = mpsc::channel();
        let is_taken_in = Arc::new(AtomicBool::new(false));

        let mut saves = vec![first_saves];
        saves.extend(add_late(&mut run, late, &going, &delivered));

        let noted = Arc::clone(&is_taken_in);
        let (saver, saved) = holding(move || {
            go.send_replace(true);
            noted.store(hear(&deliveries, late), Ordering::SeqCst);
            then();
        });

        let out = Shared::default();

        let outcome = drive(
            run,
            StateFile::default(),
            Some(saver),
            Writer::spawn(out.clone()),
            Box::new(Time::now),
            stop,
            None,
        )
        .await
        .unwrap();

        out.settle().await;

        HeldUp {
            outcome,
            records: out.records(),
            saved: saved.lock().unwrap().clone(),
            is_taken_in: is_taken_in.load(Ordering::SeqCst),
            saves: saves.iter().map(|saves| *saves.lock().unwrap()).collect(),
        }
    }

    /// The keys of `records`' sources, in order.
    fn sources(records: &[Record]) -> Vec<&str> {
        records
            .iter()
            .map(|record| record.source.as_str())
            .collect()
    }

    #[tokio::test]
    async fn run_takes_in_another_sources_event_while_a_save_is_slow() {
        let (mut plan, first_saves) = plan(vec![update(0, vec![])], false, Ack::Explicit);
        plan.policy.quiet_timeout = HOLD;

        let held = hold_up(plan, first_saves, 1, || {}, CancellationToken::new()).await;

        assert!(held.is_taken_in);
        assert_eq!(sources(&held.records), ["file:/home/me/session-1.jsonl"]);
        assert_eq!(held.saved.len(), 3);
        assert_eq!(held.saved[0].buffer, []);
        assert_eq!(held.saved[1].buffer.len(), 1);
        assert_eq!(held.saves, [1, 1]);
    }

    #[tokio::test]
    async fn run_saves_the_updates_taken_in_during_a_save_together() {
        let (mut plan, first_saves) = plan(vec![update(0, vec![])], false, Ack::Explicit);
        plan.policy.quiet_timeout = HOLD;

        let held = hold_up(plan, first_saves, 3, || {}, CancellationToken::new()).await;

        let seqs: Vec<u64> = held.records.iter().map(|record| record.seq).collect();
        assert!(held.is_taken_in);
        assert_eq!(held.saved.len(), 3);
        assert_eq!(held.saved[1].buffer.len(), 3);
        assert_eq!(seqs, [seqs[0], seqs[0] + 1, seqs[0] + 2]);
        assert_eq!(held.saves, [1, 1, 1, 1]);
    }

    #[tokio::test]
    async fn run_saves_and_writes_what_it_has_taken_in_before_it_departs() {
        let (mut plan, first_saves) = plan(vec![update(0, vec![])], false, Ack::Explicit);
        plan.policy.quiet_timeout = HOLD;
        plan.policy.linger = Duration::ZERO;

        let held = hold_up(plan, first_saves, 1, || {}, CancellationToken::new()).await;

        let Outcome::Finished(finished) = held.outcome else {
            panic!("stopped");
        };
        assert_eq!(sources(&held.records), ["file:/home/me/session-1.jsonl"]);
        assert_eq!(held.saved.len(), 3);
        assert_eq!(finished.buffer.len(), 1);
        assert_eq!(held.saves, [1, 1]);
    }

    #[tokio::test]
    async fn run_stops_once_the_save_in_flight_lands_dropping_what_came_after() {
        let (mut plan, first_saves) =
            plan(vec![update(10, vec![appended(0)])], false, Ack::Explicit);
        plan.policy.quiet_timeout = HOLD;
        plan.policy.linger = HOLD;
        let stop = CancellationToken::new();
        let stopping = stop.clone();

        let held = hold_up(plan, first_saves, 1, move || stopping.cancel(), stop).await;

        assert!(held.is_taken_in);
        assert_eq!(held.outcome, Outcome::Stopped);
        assert_eq!(sources(&held.records), [KEY]);
        assert_eq!(held.saved.len(), 1);
        assert_eq!(held.saved[0].buffer.len(), 1);
        assert_eq!(held.saves, [1, 0]);
    }
}
