//! A caller that runs botwatch again and again over hours of virtual time, carrying the state
//! file from run to run, and scripted sources that break and are mended for it to run on. A
//! test that uses them runs with the clock paused, so nothing sleeps for real, and starts no
//! thread, so that it goes the same way each time, however busy the machine is.

use std::collections::BTreeMap;
use std::io;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::config::Ack;
use crate::delay::Delay;
use crate::delay::Held;
use crate::driver;
use crate::driver::Driver;
use crate::driver::Pacing;
use crate::driver::PollError;
use crate::driver::Polled;
use crate::driver::Poller;
use crate::engine;
use crate::engine::Clock;
use crate::engine::Policy;
use crate::engine::Run;
use crate::engine::RunError;
use crate::engine::Saver;
use crate::network::Reach;
use crate::record::Record;
use crate::registry::Keep;
use crate::registry::Watched;
use crate::service::Services;
use crate::source;
use crate::source::BoxSource;
use crate::source::Fault;
use crate::state::StateError;
use crate::state::StateFile;
use crate::time::Time;
use crate::wait::Wait;
use crate::writer::Writer;

/// How long after a poll of a scripted source ends the next starts, unless a test says.
pub const POLL_INTERVAL: Duration = Duration::from_secs(60);

/// How long a poll of a scripted source takes, unless a test says.
pub const READ_TIME: Duration = Duration::from_secs(5);

/// How much longer a poll takes that finds a service down, as its call is tried again.
pub const RETRY_TIME: Duration = Duration::from_secs(31);

/// The type of the events a scripted source reports.
const HAPPENED: &str = "test.happened";

/// How long a killed run lives past the save it's killed after, so that it has written what
/// the save carried.
const MOMENT: Duration = Duration::from_millis(1);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What reading a source comes to.
#[derive(Clone, Debug, PartialEq)]
pub enum Condition {
    Works,

    /// Each poll fails, as this says, in a way that may pass: a service answers with a server
    /// error, or a command exits non-zero.
    Down(String),

    /// Each poll fails, as this says, since its service can't be connected to, or the command
    /// can't connect.
    Unreachable(String),

    /// Each poll fails, as this says, since the command that prints the service's token does,
    /// so the service is never called.
    Tokenless(String),

    /// The poll fails the source, as this says.
    Failed(String),

    /// Each poll succeeds, and leaves part of the source unread.
    PartUnread,

    /// Each poll succeeds, but for part of the source, whose own service can't be connected
    /// to, as this says.
    PartUnreachable(String),
}

/// How a source is read.
#[derive(Clone, Copy, Debug)]
pub struct Reading {
    /// Whether it's a service on the network that's read, rather than a command's output.
    pub uses_network: bool,

    /// How long after a poll ends the next starts.
    pub poll_interval: Duration,

    /// How long a poll takes.
    pub read_time: Duration,
}

impl Reading {
    /// How long a poll takes that finds the source down.
    pub fn failing_time(&self) -> Duration {
        if self.uses_network {
            self.read_time + RETRY_TIME
        } else {
            self.read_time
        }
    }
}

impl Default for Reading {
    fn default() -> Self {
        Self {
            uses_network: false,
            poll_interval: POLL_INTERVAL,
            read_time: READ_TIME,
        }
    }
}

/// What there is to read at a source, and how it's read.
#[derive(Clone, Debug)]
struct Content {
    reading: Reading,
    condition: Condition,

    /// How many events there have been.
    happened: u64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
struct Seen {
    seen: u64,
    held_since: Option<Time>,
}

impl Held for Seen {
    fn held_since(&self) -> Option<Time> {
        self.held_since
    }

    fn with_held_since(self, held_since: Option<Time>) -> Self {
        Self { held_since, ..self }
    }
}

/// How a poll that couldn't read a source fails, as `error` says, having got as far as `reach`
/// if the source uses the network.
fn fail(reading: Reading, error: String, reach: Reach) -> PollError {
    if reading.uses_network {
        PollError::Down {
            error: error.into(),
            reach,
        }
    } else {
        PollError::Transient(error.into())
    }
}

/// Polls one source's content.
struct Script(Arc<Mutex<Content>>);

impl Poller for Script {
    type State = Seen;

    type Event = Value;

    async fn poll(&mut self, saved: &Seen) -> Result<Polled<Seen, Value>, PollError> {
        let reading = lock(&self.0).reading;
        tokio::time::sleep(reading.read_time).await;

        let content = lock(&self.0).clone();

        if matches!(
            content.condition,
            Condition::Down(_) | Condition::Unreachable(_) | Condition::Tokenless(_)
        ) {
            tokio::time::sleep(reading.failing_time() - reading.read_time).await;
        }

        match content.condition {
            Condition::Works | Condition::PartUnread | Condition::PartUnreachable(_) => Ok(Polled {
                state: Seen {
                    seen: content.happened,
                    held_since: None,
                },
                events: (saved.seen..content.happened)
                    .map(|number| serde_json::json!({"type": HAPPENED, "id": number.to_string()}))
                    .collect(),
                active_at: None,
            }),
            Condition::Down(error) => Err(fail(reading, error, Reach::Reached)),
            Condition::Unreachable(error) => Err(fail(reading, error, Reach::Unconnected)),
            Condition::Tokenless(error) => Err(fail(reading, error, Reach::Unknown)),
            Condition::Failed(error) if reading.uses_network => {
                Err(PollError::Refused(error.into()))
            }
            Condition::Failed(error) => Err(PollError::Fatal(error.into())),
        }
    }

    fn condition(&self) -> driver::Condition {
        match &lock(&self.0).condition {
            Condition::PartUnread => driver::Condition::Unknown,
            Condition::PartUnreachable(error) => {
                driver::Condition::Down(Fault::new(error.clone(), Reach::Unconnected))
            }
            _ => driver::Condition::Working,
        }
    }
}

/// An output that keeps what's written.
#[derive(Clone, Default)]
struct Output(Arc<Mutex<Vec<u8>>>);

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        lock(&self.0).extend_from_slice(bytes);

        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// When a run is killed, as by SIGKILL.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kill {
    /// This long after it starts.
    At(Duration),

    /// As it makes its save of this number, which is lost.
    BeforeSaved(usize),

    /// As its save of this number lands, before it writes what the save carried.
    AsSaved(usize),

    /// Just after it writes what its save of this number carried.
    AfterSaved(usize),
}

/// How the caller runs botwatch once.
#[derive(Clone, Copy, Debug)]
pub struct Call {
    pub quiet_timeout: Duration,
    pub linger: Duration,
    pub ack: Ack,

    /// Whether it acknowledges everything it has read, with `--ack`.
    pub is_acking: bool,

    /// Whether it gives a state file.
    pub has_state_file: bool,

    pub kill: Option<Kill>,
}

impl Default for Call {
    fn default() -> Self {
        Self {
            quiet_timeout: Duration::from_secs(6 * 3600),
            linger: Duration::from_secs(30),
            ack: Ack::Explicit,
            is_acking: true,
            has_state_file: true,
            kill: None,
        }
    }
}

/// What a run left.
#[derive(Debug)]
pub struct Left {
    pub records: Vec<Record>,

    /// How long it lasted.
    pub lasted: Duration,

    pub is_killed: bool,
}

impl Left {
    /// Each failure it wrote: its source, its type, whether it woke the caller, and its error.
    pub fn failures(&self) -> Vec<(&str, &str, bool, &str)> {
        self.records
            .iter()
            .filter(|record| record.event["error"].is_string())
            .map(|record| {
                (
                    record.source.as_str(),
                    record.event["type"].as_str().unwrap_or_default(),
                    record.wake,
                    record.event["error"].as_str().unwrap_or_default(),
                )
            })
            .collect()
    }
}

/// The local clock, which here goes by the paused one, from the time `started`.
fn clock(started: Instant) -> Clock {
    let base = Time::parse("2026-08-01T09:00:00Z").expect("a time");

    Box::new(move || {
        base.checked_add(started.elapsed())
            .expect("within the range of times")
    })
}

/// What a caller keeps between its runs of botwatch.
pub struct Runner {
    started: Instant,

    /// The state file as last saved.
    state: Arc<Mutex<StateFile>>,

    /// When each `seq` was issued, after `started`.
    issued: Arc<Mutex<BTreeMap<u64, Duration>>>,

    /// The last `seq` the caller has read.
    pub read: u64,
}

impl Runner {
    /// A caller about to make its first run, with no state file yet.
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            state: Arc::default(),
            issued: Arc::default(),
            read: 0,
        }
    }

    /// The state file as last saved.
    pub fn state(&self) -> StateFile {
        lock(&self.state).clone()
    }

    /// The state file, for what goes on beside a run to read as it's saved.
    pub fn share_state(&self) -> Arc<Mutex<StateFile>> {
        Arc::clone(&self.state)
    }

    /// What saves the state file, noting when each `seq` is issued, counting each save in
    /// `saves` as it lands. The run hears of that on its next turn, at the same time. A save
    /// past the first `kept` is lost, and never lands: it fails, so that the run writes
    /// nothing it carried.
    fn saver(&self, saves: watch::Sender<usize>, kept: usize) -> Saver {
        let state = Arc::clone(&self.state);
        let issued = Arc::clone(&self.issued);
        let started = self.started;

        Box::new(move |saving| {
            let is_lost = *saves.borrow() >= kept;

            if !is_lost {
                let first = lock(&state).next_seq;
                let next = saving.next_seq.unwrap_or_default();

                for seq in first.unwrap_or(next.saturating_sub(100))..next {
                    lock(&issued).entry(seq).or_insert(started.elapsed());
                }

                *lock(&state) = saving;
                saves.send_modify(|count| *count += 1);
            }

            Box::pin(async move {
                tokio::task::yield_now().await;

                if is_lost {
                    Err(RunError::from(StateError::Conflict {
                        path: PathBuf::new(),
                    }))
                } else {
                    Ok(())
                }
            })
        })
    }

    /// How long after its start the caller was issued the record of `seq`.
    pub fn issued_at(&self, seq: u64) -> Duration {
        lock(&self.issued)[&seq]
    }

    /// How long ago it started.
    pub fn now(&self) -> Duration {
        self.started.elapsed()
    }

    /// The state a run starts from, as `call` gives it.
    pub fn open(&self, call: Call) -> StateFile {
        if !call.has_state_file {
            StateFile::default()
        } else if call.is_acking {
            self.state().acknowledge(self.read)
        } else {
            self.state()
        }
    }

    /// Makes the run `plan`, from `state`, as `call` says, as a round of `wait`, if given, and
    /// reads what it wrote.
    pub async fn run(
        &mut self,
        call: Call,
        plan: Run,
        state: StateFile,
        wait: Option<&mut Wait>,
    ) -> Left {
        let output = Output::default();
        let (saves, mut landed) = watch::channel(0);
        let begun = Instant::now();

        let kept = match call.kill {
            Some(Kill::BeforeSaved(number)) => number.saturating_sub(1),
            _ => usize::MAX,
        };

        let saver = call.has_state_file.then(|| self.saver(saves, kept));

        let running = engine::drive(
            plan,
            state,
            saver,
            Writer::inline(output.clone()),
            clock(self.started),
            CancellationToken::new(),
            wait,
        );

        let killing = async {
            match call.kill {
                // A lost save ends its run.
                None | Some(Kill::BeforeSaved(_)) => std::future::pending().await,
                Some(Kill::At(after)) => tokio::time::sleep(after).await,
                Some(Kill::AsSaved(number)) => {
                    let _ = landed.wait_for(|count| *count >= number).await;
                }
                Some(Kill::AfterSaved(number)) => {
                    let _ = landed.wait_for(|count| *count >= number).await;

                    tokio::time::sleep(MOMENT).await;
                }
            }
        };

        // The run is dropped as this ends, whether it's over or killed.
        let is_killed = tokio::select! {
            biased;

            () = killing => true,
            outcome = running => {
                let is_lost = outcome.is_err() && kept < usize::MAX;

                if !is_lost {
                    outcome.expect("the run ends normally");
                }

                is_lost
            }
        };

        let lasted = begun.elapsed();

        let text = String::from_utf8(lock(&output.0).clone()).expect("the output is UTF-8");

        let records: Vec<Record> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("each line is a record"))
            .collect();

        if let Some(last) = records.last()
            && call.has_state_file
        {
            self.read = last.seq;
        }

        Left {
            records,
            lasted,
            is_killed,
        }
    }
}

/// The scripted sources, by key, and the caller that runs botwatch on them.
pub struct World {
    contents: BTreeMap<String, Arc<Mutex<Content>>>,

    /// The changes to come to them.
    changes: JoinSet<()>,

    /// The `start_after` the config gives each source.
    pub start_after: Option<Value>,

    pub runner: Runner,
}

impl World {
    /// Sources under `keys`, each read as by default, all of them working, and no state file
    /// yet.
    pub fn new(keys: &[&str]) -> Self {
        let sources: Vec<(&str, Reading)> =
            keys.iter().map(|key| (*key, Reading::default())).collect();

        Self::reading(&sources)
    }

    /// `sources`, each read as it says, all of them working, and no state file yet.
    pub fn reading(sources: &[(&str, Reading)]) -> Self {
        let contents = sources
            .iter()
            .map(|(key, reading)| {
                let content = Content {
                    reading: *reading,
                    condition: Condition::Works,
                    happened: 0,
                };

                ((*key).to_owned(), Arc::new(Mutex::new(content)))
            })
            .collect();

        Self {
            contents,
            changes: JoinSet::new(),
            start_after: None,
            runner: Runner::new(),
        }
    }

    /// How long ago the world started.
    pub fn now(&self) -> Duration {
        self.runner.now()
    }

    /// The state file as last saved.
    pub fn state(&self) -> StateFile {
        self.runner.state()
    }

    /// When `record` was issued, after the world started.
    pub fn issued_at(&self, record: &Record) -> Duration {
        self.runner.issued_at(record.seq)
    }

    fn content(&self, key: &str) -> MutexGuard<'_, Content> {
        lock(&self.contents[key])
    }

    /// From now on, reading the source `key` comes to `condition`.
    pub fn set(&self, key: &str, condition: Condition) {
        self.content(key).condition = condition;
    }

    /// Reading the source `key` comes to `condition` once `after` has passed.
    pub fn set_after(&mut self, key: &str, after: Duration, condition: Condition) {
        let content = Arc::clone(&self.contents[key]);

        self.changes.spawn(async move {
            tokio::time::sleep(after).await;

            lock(&content).condition = condition;
        });
    }

    /// Something happens at the source `key` once `after` has passed.
    pub fn happen_after(&mut self, key: &str, after: Duration) {
        let content = Arc::clone(&self.contents[key]);

        self.changes.spawn(async move {
            tokio::time::sleep(after).await;

            lock(&content).happened += 1;
        });
    }

    /// Waits for every change to come.
    pub async fn settle(&mut self) {
        while self.changes.join_next().await.is_some() {}
    }

    /// Something happens at the source `key`, which its next poll reports.
    pub fn happen(&self, key: &str) {
        self.content(key).happened += 1;
    }

    /// How many times something has happened at each source, by key.
    pub fn happened(&self) -> BTreeMap<String, u64> {
        self.contents
            .iter()
            .map(|(key, content)| (key.clone(), lock(content).happened))
            .collect()
    }

    fn run_plan(&self, call: Call, state: &StateFile) -> Run {
        let sources = self
            .contents
            .iter()
            .map(|(key, content)| {
                let pacing = Pacing {
                    poll_interval: lock(content).reading.poll_interval,
                    active: None,
                    delay: Delay(Duration::ZERO),
                    once: false,
                };

                let stored = state.sources.get(key).cloned();
                let start: Seen = stored
                    .and_then(|stored| serde_json::from_value(stored).ok())
                    .unwrap_or_default();

                let driver = Driver::new(Script(Arc::clone(content)), pacing, start);
                let source: BoxSource = source::erase("test", driver);

                (key.clone(), source)
            })
            .collect();

        Run {
            policy: Policy {
                quiet_timeout: call.quiet_timeout,
                linger: call.linger,
                ack: call.ack,
            },
            watched: self
                .contents
                .iter()
                .map(|(key, content)| Watched {
                    key: key.clone(),
                    quiet_after: None,
                    start_after: self.start_after.clone(),
                    uses_network: lock(content).reading.uses_network,
                })
                .collect(),
            sources,
            keep: Keep::new(),
            services: Services::default(),
        }
    }

    /// Runs botwatch once, as `call` says, as a round of `wait`, if given, and reads what it
    /// wrote.
    async fn run_as(&mut self, call: Call, wait: Option<&mut Wait>) -> Left {
        let state = self.runner.open(call);
        let plan = self.run_plan(call, &state);

        self.runner.run(call, plan, state, wait).await
    }

    /// Runs botwatch once, as `call` says, and reads what it wrote.
    pub async fn run(&mut self, call: Call) -> Left {
        self.run_as(call, None).await
    }

    /// Runs one round of `wait`, as `call` says, and reads what it wrote.
    pub async fn run_round(&mut self, call: Call, wait: &mut Wait) -> Left {
        self.run_as(call, Some(wait)).await
    }
}
