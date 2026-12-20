//! The engine, under its run policy: replay the buffer, select over the sources until the run
//! departs, saving each update with its events in the buffer before writing them, then report
//! the sources gone quiet and make the final save. It has no process assumptions: exit codes,
//! stdout, signals and the lock belong to its caller.
//!
//! Held to the design spec "where a run ends never changes what is emitted".

use std::any::Any;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;
use std::path::Path;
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
use crate::files;
use crate::quiet::Activity;
use crate::record;
use crate::record::Record;
use crate::record::RunEvent;
use crate::registry;
use crate::registry::Keep;
use crate::registry::Registry;
use crate::registry::StartError;
use crate::registry::Watched;
use crate::service::Reports;
use crate::service::Services;
use crate::source;
use crate::source::BoxSource;
use crate::source::ErasedStep;
use crate::source::SourceError;
use crate::source::Step;
use crate::source::Update;
use crate::state;
use crate::state::Buffered;
use crate::state::StateError;
use crate::state::StateFile;
use crate::state::StateStore;
use crate::time::Time;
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

/// A fresh id for a failure, or one from the clock if the system has no randomness to give.
pub(crate) fn failure_id() -> String {
    files::fresh_id().unwrap_or_else(|_| format!("{:032x}", Time::now().millis()))
}

/// The run's state file as it goes, and its output. It's the run's only saver, and saves one
/// thing at a time: each update, with its events in the buffer, before writing them, so
/// whatever has been written is in the saved buffer until acknowledged.
struct Ledger {
    watched: Vec<Watched>,
    keep: Keep,
    ack: Ack,
    loaded: StateFile,
    store: Option<StateStore>,
    writer: Writer,

    /// The state as last saved, or as loaded.
    state: StateFile,

    /// Each configured source's latest state.
    latest: BTreeMap<String, Value>,

    /// Each configured source's activity: as loaded, or else from the run's start.
    active: BTreeMap<String, Activity>,

    /// The sources that have saved an update.
    started: BTreeSet<String>,

    /// The `seq` of each buffered event this run replays.
    replayed: BTreeSet<u64>,

    /// Whether it has written a record that wakes the caller.
    is_woken: bool,
}

impl Ledger {
    fn new(run: &Run, loaded: StateFile, store: Option<StateStore>, writer: Writer) -> Self {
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

        Self {
            watched: run.watched.clone(),
            keep: run.keep.clone(),
            ack: run.policy.ack,
            state: loaded.clone(),
            loaded,
            store,
            writer,
            latest,
            active,
            started: BTreeSet::new(),
            replayed: BTreeSet::new(),
            is_woken: false,
        }
    }

    fn write(&mut self, record: &Record) {
        self.writer.write(record.to_line());
        self.is_woken = self.is_woken || record.wake;
    }

    /// Writes the buffer, in order, noting what it replayed.
    fn replay(&mut self) {
        let buffer = self.state.buffer.clone();

        for entry in buffer {
            self.replayed.insert(entry.seq);

            self.write(&Record {
                seq: entry.seq,
                replay: true,
                wake: !entry.replayed && record::wakes(&entry.event),
                source: entry.source,
                event: entry.event,
            });
        }
    }

    /// The `seq` the next event takes: from the clock in a state file that has issued none.
    fn next_seq(&self) -> u64 {
        self.state.next_seq.unwrap_or_else(state::clock_seq)
    }

    /// Whether the stored state of `key`, a source no longer configured, is still kept: until
    /// the source that needs it has saved an update.
    fn is_kept(&self, key: &str) -> bool {
        self.keep
            .get(key)
            .is_some_and(|needed_by| !self.started.contains(needed_by))
    }

    /// The source states to save: each configured source's latest, and the stored states its
    /// type still needs kept.
    fn kept_sources(&self, latest: &BTreeMap<String, Value>) -> BTreeMap<String, Value> {
        let mut sources: BTreeMap<String, Value> = self
            .loaded
            .sources
            .iter()
            .filter(|(key, _state)| self.is_kept(key))
            .map(|(key, state)| (key.clone(), state.clone()))
            .collect();

        sources.extend(latest.clone());

        sources
    }

    /// The activity to save: each configured source's, and each kept state's, so that a source
    /// removed and added again starts afresh.
    fn kept_active(&self, active: &BTreeMap<String, Activity>) -> BTreeMap<String, Activity> {
        let mut kept: BTreeMap<String, Activity> = self
            .loaded
            .active
            .iter()
            .filter(|(key, _activity)| self.is_kept(key))
            .map(|(key, activity)| (key.clone(), *activity))
            .collect();

        kept.extend(active.clone());

        kept
    }

    /// Saves `state`, off the event loop.
    async fn save(&mut self, state: StateFile) -> Result<(), RunError> {
        if let Some(mut store) = self.store.take() {
            let (store, saved) = tokio::task::spawn_blocking(move || {
                let saved = store.save(&state);

                (store, saved)
            })
            .await?;

            self.store = Some(store);
            saved?;
        }

        Ok(())
    }

    /// Issues a `seq` to each of `events`, by source key, and saves them, all but failures in
    /// the buffer, with `latest` and `active`, returning their records to write.
    async fn commit(
        &mut self,
        events: Vec<(String, Value)>,
        latest: BTreeMap<String, Value>,
        active: BTreeMap<String, Activity>,
    ) -> Result<Vec<Record>, RunError> {
        let first = self.next_seq();

        let records: Vec<Record> = (first..)
            .zip(events)
            .map(|(seq, (source, event))| Record {
                seq,
                replay: false,
                wake: record::wakes(&event),
                source,
                event,
            })
            .collect();

        let mut buffer = self.state.buffer.clone();

        buffer.extend(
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

        let state = StateFile {
            sources: self.kept_sources(&latest),
            active: self.kept_active(&active),
            buffer,
            next_seq: Some(first + records.len() as u64),
            generation: None,
        };

        self.save(state.clone()).await?;
        self.state = state;
        self.latest = latest;
        self.active = active;

        Ok(records)
    }

    /// Saves `key`'s update, with its events in the buffer, returning their records to write
    /// once the source has been told it's saved. Nothing else moves a source's state. An
    /// update with events is activity, which restarts the source's quiet time.
    async fn save_update(
        &mut self,
        key: &str,
        update: Update<Value, Value>,
    ) -> Result<Vec<Record>, RunError> {
        self.started.insert(key.to_owned());

        let mut latest = self.latest.clone();
        latest.insert(key.to_owned(), update.state);

        let mut active = self.active.clone();

        if !update.events.is_empty()
            && let Some(activity) = active.get_mut(key)
        {
            activity.at = Time::now();
        }

        let events = update
            .events
            .into_iter()
            .map(|event| (key.to_owned(), event))
            .collect();

        self.commit(events, latest, active).await
    }

    /// Saves the `seq` a run event about `key` takes, and then writes it.
    async fn report(&mut self, key: &str, event: &RunEvent) -> Result<(), RunError> {
        let records = self
            .commit(
                vec![(key.to_owned(), event.to_value())],
                self.latest.clone(),
                self.active.clone(),
            )
            .await?;

        for record in &records {
            self.write(record);
        }

        Ok(())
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
            let mut active = self.active.clone();

            for (key, _report) in &reports {
                if let Some(activity) = active.get_mut(key) {
                    activity.reported = Some(now);
                }
            }

            let records = self.commit(reports, self.latest.clone(), active).await?;

            for record in &records {
                self.write(record);
            }
        }

        Ok(())
    }

    /// The buffer as the final save keeps it: empty under `ack: exit`, and otherwise with
    /// each event this run replayed marked replayed.
    fn final_buffer(&self) -> Vec<Buffered> {
        match self.ack {
            Ack::Exit => Vec::new(),
            Ack::Explicit => self
                .state
                .buffer
                .iter()
                .map(|entry| Buffered {
                    replayed: entry.replayed || self.replayed.contains(&entry.seq),
                    ..entry.clone()
                })
                .collect(),
        }
    }

    /// Ends the run normally, once every record is written, with its final save.
    async fn finish(&mut self) -> Result<StateFile, RunError> {
        let state = StateFile {
            sources: self.kept_sources(&self.latest),
            active: self.kept_active(&self.active),
            buffer: self.final_buffer(),
            next_seq: Some(self.next_seq()),
            generation: None,
        };

        self.save(state.clone()).await?;
        self.state = state.clone();

        Ok(state)
    }
}

/// How a select ended.
enum Departure {
    Departed,
    Stopped,
}

/// Handles one source's step: saves an update, telling the source once it's saved, and then
/// writes its records; reports a source down or failed. Returns the source to resume, if it
/// goes on.
async fn handle(
    ledger: &mut Ledger,
    key: &str,
    mut source: BoxSource,
    step: StepResult,
) -> Result<Option<BoxSource>, RunError> {
    let failure = |error: String| RunEvent::SourceFailed {
        id: failure_id(),
        time: Time::now(),
        error,
    };

    let resumed = match step {
        Ok(Ok(Step::Update(update))) => {
            let records = ledger.save_update(key, update).await?;
            let told = std::panic::catch_unwind(AssertUnwindSafe(|| source.saved()));

            for record in &records {
                ledger.write(record);
            }

            match told {
                Ok(()) => Some(source),
                Err(payload) => {
                    let message = panic_message(payload.as_ref());
                    tracing::error!("source {key} {message}");
                    ledger.report(key, &failure(message)).await?;

                    None
                }
            }
        }
        Ok(Ok(Step::Down(error))) => {
            let down = RunEvent::SourceDown {
                id: failure_id(),
                time: Time::now(),
                error,
            };

            ledger.report(key, &down).await?;

            Some(source)
        }
        Ok(Ok(Step::Done)) => None,
        Ok(Err(error)) => {
            let message = source::chain(&error);

            tracing::error!("source {key} failed: {message}");
            ledger.report(key, &failure(message)).await?;

            None
        }
        Err(payload) => {
            let message = panic_message(payload.as_ref());
            tracing::error!("source {key} {message}");
            ledger.report(key, &failure(message)).await?;

            None
        }
    };

    Ok(resumed)
}

/// The next of what the services report, or never once they've reported all they will.
pub(crate) async fn next_report(reports: &mut SelectAll<Reports>) -> (String, RunEvent) {
    match reports.next().await {
        Some(report) => report,
        None => futures::future::pending().await,
    }
}

/// Selects over `sources` until the run departs: up to the quiet timeout for an update with
/// events, then exactly the linger more, counted from that update, or from the start if the
/// caller is woken already. If every source ends first, it still lasts the quiet timeout.
/// Beside them, it writes each of `reports` as it comes.
async fn select(
    ledger: &mut Ledger,
    sources: Vec<(String, BoxSource)>,
    mut reports: SelectAll<Reports>,
    policy: Policy,
    stop: &CancellationToken,
) -> Result<Departure, RunError> {
    let mut pending: FuturesUnordered<Pending> = sources
        .into_iter()
        .map(|(key, source)| pend(key, source))
        .collect();

    let mut is_open = ledger.is_woken;
    let mut deadline = Instant::now()
        + if is_open {
            policy.linger
        } else {
            policy.quiet_timeout
        };

    loop {
        if pending.is_empty() && is_open {
            break Ok(Departure::Departed);
        }

        tokio::select! {
            biased;

            () = stop.cancelled() => break Ok(Departure::Stopped),
            () = tokio::time::sleep_until(deadline) => break Ok(Departure::Departed),
            (key, event) = next_report(&mut reports) => ledger.report(&key, &event).await?,
            Some((key, source, step)) = pending.next(), if !pending.is_empty() => {
                let has_events = matches!(&step, Ok(Ok(Step::Update(update))) if !update.events.is_empty());

                if has_events && !is_open {
                    is_open = true;
                    deadline = Instant::now() + policy.linger;
                }

                if let Some(source) = handle(ledger, &key, source, step).await? {
                    pending.push(pend(key, source));
                }
            }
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

/// Runs `run` from `state`: writes the buffer, then selects over the sources until the run
/// departs or `stop` is cancelled, saving each update through `store`, if given, before
/// writing its records to `writer`. Ending normally, once everything is written, it reports
/// the sources gone quiet, if it has woken the caller, and returns its final save.
pub async fn run(
    run: Run,
    state: StateFile,
    store: Option<StateStore>,
    writer: Writer,
    stop: CancellationToken,
) -> Result<Outcome, RunError> {
    let mut ledger = Ledger::new(&run, state, store, writer);
    let Run {
        policy,
        sources,
        mut services,
        ..
    } = run;

    ledger.replay();
    services.open(&stop).await;

    let reports = services.reports();
    let departure = select(&mut ledger, sources, reports, policy, &stop).await;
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

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::VecDeque;
    use std::io;
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::Mutex;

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
        fn records(&self) -> Vec<Record> {
            let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();

            text.lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
    }

    /// A source that takes scripted steps, then waits forever, counting its saves.
    struct Script {
        steps: VecDeque<ErasedStep>,
        panics: bool,
        saves: Arc<Mutex<u32>>,
    }

    impl ErasedSource for Script {
        fn next(&mut self) -> BoxFuture<'_, Result<ErasedStep, SourceError>> {
            Box::pin(async move {
                assert!(!self.panics, "a scripted panic");

                match self.steps.pop_front() {
                    Some(step) => Ok(step),
                    None => futures::future::pending().await,
                }
            })
        }

        fn saved(&mut self) {
            *self.saves.lock().unwrap() += 1;
        }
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
            Step::Down("exit status 1".to_owned()),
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
    }

    #[tokio::test]
    async fn run_reports_a_failure_with_its_causes() {
        let client = http::client(Duration::from_secs(5), Duration::from_secs(5)).unwrap();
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
            .send(Outage::Source {
                key: KEY.to_owned(),
                error: "HTTP 503: down".to_owned(),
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
}
