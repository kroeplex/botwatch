//! Running botwatch as its caller does, in-process: run after run, each in a runtime of its
//! own, as a process of its own would be, carrying the state file from run to run,
//! acknowledging what it read, and killing some runs once they've written something.

use std::io;
use std::io::Write;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::Value;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::command::CommandType;
use crate::command::supervisor::SupervisorType;
use crate::config::Config;
use crate::engine;
use crate::engine::Outcome;
use crate::file::FileType;
use crate::files;
use crate::gcp_iam::GcpIamType;
use crate::gcp_iam::api::IamApi;
use crate::git::GitType;
use crate::github::GitHubType;
use crate::http::Budget;
use crate::pubsub::PubsubType;
use crate::pubsub::api::PubSubApi;
use crate::pubsub::engine::EngineType;
use crate::pubsub::rings;
use crate::pubsub::testing::FakePubSub;
use crate::record::Record;
use crate::registry::Registry;
use crate::slack::SlackType;
use crate::slack::api::SlackApi;
use crate::slack::testing::FakeSlack;
use crate::source::BoxSource;
use crate::source::Changes;
use crate::source::ErasedSource;
use crate::source::ErasedStep;
use crate::source::SourceError;
use crate::source::Started;
use crate::source::Step;
use crate::spec::iam::FakeIam;
use crate::state::Buffered;
use crate::state::StateFile;
use crate::state::StateStore;
use crate::writer::Writer;

/// How long after it starts each run that's killed is killed, in turn, once it has written
/// something: early, as it starts its sources, and later, among their updates, wherever those
/// fall on a machine fast or slow.
pub const KILL_TIMES: [Duration; 3] = [
    Duration::from_millis(50),
    Duration::from_millis(150),
    Duration::from_millis(250),
];

/// The token GitHub sources read with, which the fake ignores.
const GITHUB_TOKEN: &str = "ghp-0123456789abcdef";

/// The type of the sources whose updates the first kills wait for: Pub/Sub's, whose messages
/// are acknowledged to Pub/Sub once saved, and which the activity publishes to at every step.
const HANDOVER_TYPE: &str = "pubsub";

/// How a run is killed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kill {
    /// As by SIGKILL, dropped wherever it is, a save in flight landing, its rename made.
    Hard,

    /// As by SIGKILL, just after the run writes something, a save in flight lost, its rename
    /// never made: where a run that wrote an update's records before saving it would lose the
    /// save of what it wrote.
    HardLosingSave,

    /// As by SIGTERM, through its stop token.
    Soft,

    /// As by SIGKILL, the first time from its start that a source of the type
    /// [`HANDOVER_TYPE`] hands over an update with events, the save of it lost: where a source
    /// that acknowledged what it reported before the save would lose it.
    AtHandover,

    /// As by SIGKILL, the first time from its start that the save of such an update lands,
    /// before the source is told: where a source that reported a redelivery of what it had
    /// reported would report it twice.
    AtSave,
}

/// The `number`th kill, and how long after its run starts it comes, or later. A case's first
/// two are at a Pub/Sub source's update, as it's handed over and as its save lands, both while
/// the activity still publishes; then hard, hard losing a save, and soft, in turn, each after
/// each of [`KILL_TIMES`] in turn.
fn nth_kill(number: usize) -> (Duration, Kill) {
    let kinds = [Kill::Hard, Kill::HardLosingSave, Kill::Soft];

    match number {
        0 => (Duration::ZERO, Kill::AtHandover),
        1 => (Duration::ZERO, Kill::AtSave),
        _ => {
            let later = number - 2;

            (
                KILL_TIMES[later / kinds.len() % KILL_TIMES.len()],
                kinds[later % kinds.len()],
            )
        }
    }
}

/// Waits on `signal` until `is_done` holds, checking it again after each signal.
async fn wait_until(signal: &Notify, is_done: impl Fn() -> bool) {
    let mut is_met = false;

    while !is_met {
        let signalled = signal.notified();
        tokio::pin!(signalled);
        signalled.as_mut().enable();

        is_met = is_done();

        if !is_met {
            signalled.await;
        }
    }
}

/// An output that keeps what's written, which the caller reads as it stands, with a signal
/// for each write.
#[derive(Clone, Default)]
struct Output {
    bytes: Arc<Mutex<Vec<u8>>>,
    written: Arc<Notify>,
}

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes().extend_from_slice(bytes);
        self.written.notify_waiters();

        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Output {
    fn bytes(&self) -> MutexGuard<'_, Vec<u8>> {
        self.bytes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn len(&self) -> usize {
        self.bytes().len()
    }

    /// Waits until it holds more than `length` bytes.
    async fn wait_past(&self, length: usize) {
        wait_until(&self.written, || self.len() > length).await;
    }

    /// Each record written so far.
    fn records(&self) -> Vec<Record> {
        let text = String::from_utf8(self.bytes().clone()).expect("the output is UTF-8");

        text.lines()
            .map(|line| serde_json::from_str(line).expect("each line is a record"))
            .collect()
    }
}

/// What a run's sources did, as the caller observes them: the states the run saved for them,
/// as it tells each its update is saved; how many updates with events sources of the type
/// [`HANDOVER_TYPE`] handed over; whether the run was kept from telling one such update is
/// saved, with a signal for each of those; and how many sources the run still holds.
struct Observations {
    saves: Mutex<Vec<Value>>,
    handovers: AtomicUsize,

    /// Whether the run is kept from telling a source of the type [`HANDOVER_TYPE`] that an
    /// update with events is saved, and anything after, as a run killed as that save lands
    /// would be.
    is_withholding: bool,

    is_withheld: AtomicBool,
    signal: Notify,
    held: AtomicUsize,
}

impl Observations {
    fn new(is_withholding: bool) -> Self {
        Self {
            saves: Mutex::default(),
            handovers: AtomicUsize::new(0),
            is_withholding,
            is_withheld: AtomicBool::new(false),
            signal: Notify::new(),
            held: AtomicUsize::new(0),
        }
    }

    /// Whether the run has let go of every source, as it does once it departs or stops. One
    /// that has written something has taken them all up.
    fn is_departed(&self) -> bool {
        self.held.load(Ordering::SeqCst) == 0
    }

    /// Notes that a source of the type [`HANDOVER_TYPE`] handed over an update with events.
    fn hand_over(&self) {
        self.handovers.fetch_add(1, Ordering::SeqCst);
        self.signal.notify_waiters();
    }

    /// Waits until a source of the type [`HANDOVER_TYPE`] hands over an update with events,
    /// from now on.
    async fn wait_for_handover(&self) {
        let since = self.handovers.load(Ordering::SeqCst);

        wait_until(&self.signal, || {
            self.handovers.load(Ordering::SeqCst) > since
        })
        .await;
    }

    /// Notes that the run was kept from telling a source its update is saved.
    fn withhold(&self) {
        self.is_withheld.store(true, Ordering::SeqCst);
        self.signal.notify_waiters();
    }

    /// Waits until the run is kept from telling a source its update is saved.
    async fn wait_for_withheld(&self) {
        wait_until(&self.signal, || self.is_withheld.load(Ordering::SeqCst)).await;
    }
}

/// A source whose saved states and updates the caller observes, with those of each source it
/// starts.
struct Observed {
    source: BoxSource,

    /// The state of the update it delivered last, until it's saved, and whether that update
    /// is one with events from a source of the type [`HANDOVER_TYPE`].
    delivered: Option<(Value, bool)>,

    /// Whether the run's saves are no longer passed on to it.
    is_withheld: bool,

    observations: Arc<Observations>,
}

impl ErasedSource for Observed {
    fn next(&mut self) -> BoxFuture<'_, Result<ErasedStep, SourceError>> {
        Box::pin(async move {
            let step = self.source.next().await;

            if let Ok(Step::Update(update)) = &step {
                let is_handover =
                    !update.events.is_empty() && update.state["type"] == HANDOVER_TYPE;

                self.delivered = Some((update.state.clone(), is_handover));

                if is_handover {
                    self.observations.hand_over();
                }
            }

            step
        })
    }

    fn changes(&mut self) -> Changes<Value> {
        let changes = self.source.changes();

        let started = changes
            .started
            .into_iter()
            .map(|started| Started {
                source: observe(started.source, &self.observations),
                ..started
            })
            .collect();

        Changes { started, ..changes }
    }

    fn saved(&mut self) {
        if let Some((state, is_handover)) = self.delivered.take() {
            self.is_withheld |= is_handover && self.observations.is_withholding;

            self.observations
                .saves
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(state);
        }

        if self.is_withheld {
            self.observations.withhold();
        } else {
            self.source.saved();
        }
    }

    fn follow(&mut self, from: Instant) {
        self.source.follow(from);
    }
}

impl Drop for Observed {
    fn drop(&mut self) {
        self.observations.held.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `source`, observed, as `observations` notes.
fn observe(source: BoxSource, observations: &Arc<Observations>) -> BoxSource {
    observations.held.fetch_add(1, Ordering::SeqCst);

    Box::new(Observed {
        source,
        delivered: None,
        is_withheld: false,
        observations: Arc::clone(observations),
    })
}

/// Waits `after`, and then until `output` holds something, so that a killed run has always
/// written something, however long a loaded machine takes to start one.
async fn wait_for_output(after: Duration, output: &Output) {
    tokio::time::sleep(after).await;

    output.wait_past(0).await;
}

/// Waits `after`, and then until the run writes something more, so that a kill lands just
/// after a write.
async fn wait_for_a_write(after: Duration, output: &Output) {
    tokio::time::sleep(after).await;

    let length = output.len();
    output.wait_past(length).await;
}

/// The state file's text as a kill found it, put back once the run is gone, so that a save
/// still in flight is lost.
struct Snapshot(String);

impl Snapshot {
    fn take(path: &Path) -> Self {
        Self(std::fs::read_to_string(path).expect("the state file reads"))
    }

    fn restore(&self, path: &Path) {
        files::write_atomically(path, &self.0, files::NEW_FILE_MODE)
            .expect("the state file is put back");
    }
}

/// How a run ended: whether it was killed, and the state file as the kill found it, if the
/// kill loses a save in flight.
struct Ended {
    is_killed: bool,
    lost: Option<Snapshot>,
}

/// Runs `running`, and kills it as `kill` says once `killing` resolves, unless it ends
/// first, its state file at `state_path`.
async fn run_until_killed(
    running: impl Future<Output = Outcome>,
    killing: impl Future<Output = ()>,
    kill: Kill,
    stop: &CancellationToken,
    state_path: &Path,
) -> Ended {
    tokio::pin!(running);

    let outcome = tokio::select! {
        biased;

        outcome = &mut running => Some(outcome),
        () = killing => None,
    };

    // Once the kill is chosen, the run isn't polled again, so a save it has in flight is the
    // only change it still makes to the state file.
    match (outcome, kill) {
        (Some(_outcome), _kill) => Ended {
            is_killed: false,
            lost: None,
        },
        (None, Kill::Hard | Kill::AtSave) => Ended {
            is_killed: true,
            lost: None,
        },
        (None, Kill::HardLosingSave | Kill::AtHandover) => Ended {
            is_killed: true,
            lost: Some(Snapshot::take(state_path)),
        },
        (None, Kill::Soft) => {
            stop.cancel();

            Ended {
                is_killed: running.await == Outcome::Stopped,
                lost: None,
            }
        }
    }
}

/// A run as it's about to start: its sources' types, its config, its state file, and the
/// state it starts from, with the caller's `--ack` applied.
struct Opened {
    registry: Registry,
    config: Config,
    store: StateStore,
    state: StateFile,
}

/// What a run left: the buffer it started with, its output, whether it was killed, its last
/// save, and the states it saved for its sources.
struct Left {
    replays: Vec<Buffered>,
    lines: Vec<Record>,
    is_killed: bool,
    saved: StateFile,
    saves: Vec<Value>,
}

/// The fakes of the APIs the sources read, which every run shares.
#[derive(Clone)]
pub struct Apis {
    pub slack: Arc<FakeSlack>,

    /// The fake GitHub's base URL.
    pub github_url: String,

    pub pubsub: Arc<FakePubSub>,
    pub iam: Arc<FakeIam>,
}

impl Apis {
    /// The source types a run of the spec's config needs, each on its fake, and the services
    /// they need: the Pub/Sub engine, on its own fake, and the process supervisor. GitHub's
    /// cache is beside the state file at `state_path`.
    fn registry(&self, state_path: &Path) -> Registry {
        let github = GitHubType::new(
            GITHUB_TOKEN.to_owned(),
            Some(self.github_url.clone()),
            Budget::default(),
        )
        .caching_beside(state_path);
        let slack: Arc<dyn SlackApi> = self.slack.clone();
        let iam: Arc<dyn IamApi> = self.iam.clone();
        let pubsub: Arc<dyn PubSubApi> = self.pubsub.clone();

        let mut registry = Registry::default();
        registry.register(Box::new(SlackType::new(slack)));
        registry.register(Box::new(github));
        registry.register(Box::new(FileType));
        registry.register(Box::new(GitType));
        registry.register(Box::new(PubsubType));
        registry.register(Box::new(GcpIamType(iam)));
        registry.register(Box::new(CommandType));
        registry.register_service(Box::new(EngineType::new(pubsub)));
        registry.register_service(Box::new(SupervisorType));

        registry
    }
}

/// One run, as its own thread takes it.
struct Job {
    apis: Apis,

    /// The config, as JSON.
    config: String,

    /// The config's directory, which the commands run in.
    directory: PathBuf,

    state_path: PathBuf,

    /// The `--ack` the caller passes.
    acked: u64,

    /// When and how the run is killed, if it is.
    kill: Option<(Duration, Kill)>,
}

impl Job {
    /// Reads the config and the state file, as `botwatch run` does, with the doorbell the
    /// config sets, if any.
    fn open(&self) -> Opened {
        let mut registry = self.apis.registry(&self.state_path);
        let config = registry
            .parse(&self.config, true)
            .expect("the spec's config checks");

        rings::register_doorbell(&mut registry, &config).expect("the spec's doorbell reads");

        let (store, state) = StateStore::open(&self.state_path).expect("the state file reads");

        Opened {
            registry,
            config,
            store,
            state: state.acknowledge(self.acked),
        }
    }

    /// Plans the run as `botwatch run` does, each source observed as `observations` notes, and
    /// runs the engine until it departs, or `stop` ends it, writing to `output`.
    async fn start(
        &self,
        opened: Opened,
        output: Output,
        observations: Arc<Observations>,
        stop: CancellationToken,
    ) -> Outcome {
        let Opened {
            registry,
            config,
            store,
            state,
        } = opened;

        let planned = engine::plan(&registry, &config, &self.directory, &state, true, &stop)
            .await
            .expect("the spec's sources start");

        let run = engine::Run {
            sources: planned
                .sources
                .into_iter()
                .map(|(key, source)| (key, observe(source, &observations)))
                .collect(),
            ..planned
        };

        engine::run(run, state, Some(store), Writer::spawn(output), stop)
            .await
            .expect("a run saves its state and writes its output")
    }

    /// Runs, killing the run as the job says, if it does: `after` it starts, or later, once it
    /// has written something; for a kill that loses a save, once it next writes something; and
    /// for a kill at a Pub/Sub source's update, as it first comes; but never once it has
    /// departed, so that a killed run never made its final
    /// save; returning the buffer it started with and how it ended.
    async fn watch(
        &self,
        output: &Output,
        observations: &Arc<Observations>,
    ) -> (Vec<Buffered>, Ended) {
        let opened = self.open();
        let replays = opened.state.buffer.clone();
        let stop = CancellationToken::new();

        let running = self.start(
            opened,
            output.clone(),
            Arc::clone(observations),
            stop.clone(),
        );

        let ended = match self.kill {
            Some((after, kill)) => {
                let killing = async {
                    match kill {
                        Kill::AtHandover => observations.wait_for_handover().await,
                        Kill::AtSave => observations.wait_for_withheld().await,
                        Kill::HardLosingSave => wait_for_a_write(after, output).await,
                        Kill::Hard | Kill::Soft => wait_for_output(after, output).await,
                    }

                    // The run is polled only between polls of this, so it can't depart between
                    // this check and the kill.
                    if observations.is_departed() {
                        std::future::pending::<()>().await;
                    }
                };

                run_until_killed(running, killing, kill, &stop, &self.state_path).await
            }
            None => {
                let outcome = running.await;

                assert!(matches!(outcome, Outcome::Finished(_)), "{outcome:?}");

                Ended {
                    is_killed: false,
                    lost: None,
                }
            }
        };

        (replays, ended)
    }

    /// Runs in a runtime of its own, as a process does, and returns what it left once the
    /// runtime is gone.
    fn run(self) -> Left {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a run's runtime starts");

        let output = Output::default();
        let is_withholding = self.kill.is_some_and(|(_after, kill)| kill == Kill::AtSave);
        let observations = Arc::new(Observations::new(is_withholding));

        let (replays, ended) = runtime.block_on(self.watch(&output, &observations));

        // Dropping the runtime waits for a save a killed run left in flight, so the next run
        // reads the file as the killed one left it.
        drop(runtime);

        if let Some(snapshot) = &ended.lost {
            snapshot.restore(&self.state_path);
        }

        let saved = StateFile::load(&self.state_path).expect("the state file reads");
        let saves = std::mem::take(
            &mut *observations
                .saves
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );

        Left {
            replays,
            lines: output.records(),
            is_killed: ended.is_killed,
            saved,
            saves,
        }
    }
}

/// Runs `job` on a thread of its own, and returns what it left once it's done, passing on a
/// panic from it.
async fn spawn(job: Job) -> Left {
    let (sender, receiver) = tokio::sync::oneshot::channel();

    std::thread::Builder::new()
        .name("botwatch-spec-run".to_owned())
        .spawn(move || {
            let left = std::panic::catch_unwind(AssertUnwindSafe(|| job.run()));
            let _ = sender.send(left);
        })
        .expect("a run's thread starts");

    match receiver.await.expect("a run's thread says how it went") {
        Ok(left) => left,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// How a simulated caller acknowledges: by the run's normal end, under `ack: exit`; or with
/// `--ack`, nothing, everything it read, or the first half of it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Acking {
    Exit,
    Nothing,
    All,
    Prefix,
}

/// The `--ack` a caller passes after reading `lines`, as `acking` says: the last `seq` it
/// handled, or `previous` again if it handled none.
fn choose_ack(acking: Acking, lines: &[Record], previous: u64) -> u64 {
    let handled = match acking {
        Acking::All => lines,
        Acking::Prefix => &lines[..lines.len().div_ceil(2)],
        Acking::Exit | Acking::Nothing => &[],
    };

    handled.last().map_or(previous, |line| line.seq)
}

/// One run's output, as the caller read it.
#[derive(Debug)]
pub struct Run {
    /// The buffer the run started with, which it replays first, as botwatch read it.
    pub replays: Vec<Buffered>,

    /// Each record written, as the caller read it.
    pub lines: Vec<Record>,

    /// Whether it was killed, which it never is once it has departed, so that a run ended
    /// normally, with its final save, unless it was.
    pub is_killed: bool,

    /// The `--ack` the caller passed it.
    pub acked: u64,
}

/// Runs botwatch as a caller does, carrying the state file from run to run, and acknowledging
/// as `acking` says. When it kills runs, every other run is killed, each as [`nth_kill`] has it.
pub struct Caller {
    apis: Apis,
    directory: PathBuf,
    state_path: PathBuf,
    acking: Acking,

    /// Whether it kills runs.
    is_killer: bool,

    /// Every run so far.
    pub runs: Vec<Run>,

    /// Whether the next run is killed.
    pub is_killing: bool,

    /// How many kills have had their chance: each that killed its run, or whose run wrote
    /// something, which one that never wrote anything never gave it.
    kills: usize,

    /// The `--ack` it passes next.
    acked: u64,

    /// Every state a run has saved for a source, in order.
    pub saves: Vec<Value>,

    /// The state file as the last run left it, once a kill that loses a save has put it back.
    settled: watch::Sender<StateFile>,
}

impl Caller {
    /// A caller of botwatch on `apis`, with its config and state file in `directory`.
    pub fn new(apis: Apis, directory: &Path, acking: Acking, is_killer: bool) -> Self {
        Self {
            apis,
            directory: directory.to_path_buf(),
            state_path: directory.join("state.yaml"),
            acking,
            is_killer,
            runs: Vec::new(),
            is_killing: is_killer,
            kills: 0,
            acked: 0,
            saves: Vec::new(),
            settled: watch::Sender::new(StateFile::default()),
        }
    }

    /// The state file as each run leaves it, from the one the first starts from on: what no
    /// later kill can undo.
    pub fn settled(&self) -> watch::Receiver<StateFile> {
        self.settled.subscribe()
    }

    /// Saves `state` as the state file the first run starts from.
    pub fn save(&self, state: &StateFile) {
        let (mut store, _state) = StateStore::open(&self.state_path).expect("the state file reads");

        store.save(state).expect("the state file saves");
        self.settled.send_replace(state.clone());
    }

    /// How the next run is killed, if it is.
    fn next_kill(&self) -> Option<(Duration, Kill)> {
        self.is_killing.then(|| nth_kill(self.kills))
    }

    /// One run of `config`, from the state file with the last `--ack` applied, returning its
    /// last save.
    pub async fn run(&mut self, config: &Value) -> StateFile {
        let kill = self.next_kill();

        let job = Job {
            apis: self.apis.clone(),
            config: config.to_string(),
            directory: self.directory.clone(),
            state_path: self.state_path.clone(),
            acked: self.acked,
            kill,
        };

        let left = spawn(job).await;

        // A run killed hard never hands back what it leased, which Pub/Sub delivers again
        // only once its deadline passes. Rather than wait that out, the caller lets the
        // leases lapse at once.
        if left.is_killed && kill.is_some_and(|(_after, kill)| kill != Kill::Soft) {
            self.apis.pubsub.expire_leases();
        }

        let is_tried = left.is_killed || !left.lines.is_empty();
        self.kills += usize::from(kill.is_some() && is_tried);

        let acked = choose_ack(self.acking, &left.lines, self.acked);
        self.is_killing = self.is_killer && !self.is_killing;
        self.settled.send_replace(left.saved.clone());

        self.runs.push(Run {
            replays: left.replays,
            lines: left.lines,
            is_killed: left.is_killed,
            acked: self.acked,
        });

        self.acked = acked;
        self.saves.extend(left.saves);

        left.saved
    }
}
