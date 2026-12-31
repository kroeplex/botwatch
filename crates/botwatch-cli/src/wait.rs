//! `botwatch wait`: run botwatch again and again, in one process, until a round leaves the
//! caller something to read, holding the state file's lock throughout. As a round goes on, it
//! looks out for a changed config, for its owner's end, and for a signal, and between two, for a
//! new version of itself.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use anyhow::Context;
use anyhow::anyhow;
use botwatch::config;
use botwatch::config::Config;
use botwatch::duration::Span;
use botwatch::engine;
use botwatch::process;
use botwatch::process::Process;
use botwatch::pubsub::rings;
use botwatch::registry::Registry;
use botwatch::state;
use botwatch::state::Lock;
use botwatch::state::LockError;
use botwatch::state::StateFile;
use botwatch::state::StateStore;
use botwatch::wait::CUTS_APART;
use botwatch::wait::Wait;
use botwatch::writer::Writer;
use tokio::signal::unix::Signal;
use tokio::signal::unix::SignalKind;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio::time::Interval;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use crate::program;
use crate::program::Found;
use crate::program::Program;
use crate::run;
use crate::types;
use crate::types::Typed;

/// The exit status for another wait having the watch set, before this one or since.
const BUSY: i32 = 3;

/// The exit status for the end of the process that the wait was for. It has one of its own,
/// since the agent may have been given another process, which is then to wait again.
const ORPHANED: i32 = 4;

/// The exit status for a heartbeat: that of `timeout`, for which this stands in.
const HEARTBEAT: i32 = 124;

/// How often a wait looks at its config, its owner and the clock.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// How long the config may be unreadable before that ends the wait.
const BROKEN_FOR: Duration = Duration::from_secs(5);

/// How long the config must have stood as it is before it counts, if it takes away something
/// that the round watches. The next round drops its place there, so that it's lost if the file
/// was only half written, or if the source is about to be added again.
const GONE_FOR: Duration = Duration::from_secs(30);

/// How long a round may take to end, once it has to, before the wait ends without it, since the
/// disk that its state file is on can hang. That's more than it takes to stop its commands and
/// hand back its messages, and less than the next wait waits for the lock.
const ENDS_WITHIN: Duration = Duration::from_secs(9);

/// Up to where a wait acknowledges.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Ack {
    /// What the last wait for the same owner printed.
    Last,

    /// This `seq`.
    Seq(u64),
}

impl FromStr for Ack {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text {
            "last" => Ok(Self::Last),
            _ => text
                .parse()
                .map(Self::Seq)
                .map_err(|_error| "expected a seq, or last".to_owned()),
        }
    }
}

/// Wait until there is something to read, however long that takes, write it to stdout as JSON
/// lines, and exit. A change to the config takes effect within seconds. Exit with status 3 if
/// the same agent is waiting already, or another has taken over, with 4 once the agent has
/// ended, and with 124 for a heartbeat.
#[derive(clap::Args, Debug)]
pub struct WaitArgs {
    /// A YAML (or JSON) file naming the sources to watch.
    #[arg(long)]
    config: PathBuf,

    /// Where to keep how far each source got.
    #[arg(long)]
    state: PathBuf,

    /// Acknowledge the output up to and including the record with this seq, the last the
    /// caller handled, so it is not printed again; last means everything the same owner's
    /// last wait printed; 0 acknowledges nothing.
    #[arg(long, value_name = "SEQ")]
    ack: Option<Ack>,

    /// The process the wait is for, which it ends with; without it, the nearest ancestor that
    /// is not a shell.
    #[arg(long, value_name = "PID", value_parser = clap::value_parser!(i32).range(1..))]
    owner: Option<i32>,

    /// Take over from another wait even if it has the same owner.
    #[arg(long)]
    replace: bool,

    /// Exit with status 124 once this long has passed with nothing to read, such as 55m. It
    /// goes by the clock, so time that the machine sleeps counts.
    #[arg(long, value_name = "DURATION", value_parser = parse_heartbeat)]
    heartbeat: Option<Span>,

    /// Leave the heartbeat out if this long has passed by the time it could come, since the
    /// machine slept, and go on waiting without one. For one that keeps a prompt cache warm,
    /// that's how long the cache lasts.
    #[arg(long, value_name = "DURATION", requires = "heartbeat")]
    heartbeat_by: Option<Span>,

    /// Only check that a wait with these arguments could start, and print the version if so.
    #[arg(long)]
    check: bool,
}

/// `value` for the option `name`, such as `--config`, as one argument.
fn option(name: &str, value: impl AsRef<OsStr>) -> OsString {
    let mut argument = OsString::from(name);
    argument.push("=");
    argument.push(value);

    argument
}

/// A `--heartbeat`. One of no time at all would have the caller wake again and again.
fn parse_heartbeat(text: &str) -> anyhow::Result<Span> {
    let heartbeat: Span = text.parse()?;

    anyhow::ensure!(heartbeat.0 > Duration::ZERO, "must be more than 0");

    Ok(heartbeat)
}

/// When a wait with nothing to read ends all the same, by the wall clock.
#[derive(Clone, Copy, Debug)]
struct Heartbeat {
    due: SystemTime,

    /// From when on it's too late to be of use.
    late: Option<SystemTime>,
}

impl Heartbeat {
    /// The heartbeat that `args` ask for, of a wait that started at `start`, if they do.
    fn plan(args: &WaitArgs, start: SystemTime) -> anyhow::Result<Option<Self>> {
        let after = |span: Span| start.checked_add(span.0);

        if let (Some(heartbeat), Some(by)) = (args.heartbeat, args.heartbeat_by) {
            anyhow::ensure!(
                heartbeat < by,
                "--heartbeat-by {by}: must be more than --heartbeat, which is {heartbeat}"
            );
        }

        // One too far off to be a time never comes.
        Ok(args.heartbeat.and_then(after).map(|due| Self {
            due,
            late: args.heartbeat_by.and_then(after),
        }))
    }

    fn is_due(&self, now: SystemTime) -> bool {
        now >= self.due && self.late.is_none_or(|late| now < late)
    }

    /// The options for the rest of it, `now`, of a wait that goes on as another program: none
    /// once it's too late. `None` if it's due, or about to be.
    fn options(&self, now: SystemTime) -> Option<Vec<OsString>> {
        let left = |time: SystemTime| time.duration_since(now).unwrap_or_default();
        let option = |name, time| option(name, Span(left(time)).to_string());

        if self.late.is_some_and(|late| now >= late) {
            Some(Vec::new())
        } else if left(self.due) < LOOK_EVERY {
            None
        } else {
            let late = self.late.map(|late| option("--heartbeat-by", late));

            Some(
                [option("--heartbeat", self.due)]
                    .into_iter()
                    .chain(late)
                    .collect(),
            )
        }
    }
}

/// What ended a wait with nothing to read.
#[derive(Clone, Debug)]
enum End {
    /// A signal, as its exit status.
    Signal(i32),

    TakenOver,

    /// Its owner has gone.
    Orphaned(Process),

    Heartbeat,
}

/// The signals that end a wait, handled from when this is made.
struct Signals {
    interrupt: Signal,
    terminate: Signal,
    take_over: Signal,
}

impl Signals {
    fn handle() -> io::Result<Self> {
        let handle = tokio::signal::unix::signal;

        Ok(Self {
            interrupt: handle(SignalKind::interrupt())?,
            terminate: handle(SignalKind::terminate())?,
            take_over: handle(SignalKind::from_raw(state::TAKE_OVER))?,
        })
    }

    async fn next(&mut self) -> End {
        tokio::select! {
            _ = self.interrupt.recv() => End::Signal(run::INTERRUPTED),
            _ = self.terminate.recv() => End::Signal(run::TERMINATED),
            _ = self.take_over.recv() => End::TakenOver,
        }
    }
}

impl End {
    /// The exit status of the wait at `state` that ended so, having said why, unless that's
    /// a signal.
    fn conclude(self, state: &Path) -> i32 {
        match self {
            Self::Signal(status) => status,
            Self::Heartbeat => HEARTBEAT,
            Self::TakenOver => {
                eprintln!("botwatch: another wait has taken over {}", state.display());

                BUSY
            }
            Self::Orphaned(owner) => {
                eprintln!(
                    "botwatch: stopped waiting, as {owner}, which this wait was for, has ended; \
                     if that wasn't the agent, name it with --owner"
                );

                ORPHANED
            }
        }
    }
}

/// The process the wait is for: `pid`, if it's given, or else the agent among this one's
/// ancestors, if one is found.
fn find_owner(pid: Option<i32>) -> anyhow::Result<Option<Process>> {
    let owner = match pid {
        Some(pid) => {
            let found = Process::find(pid)?;

            Some(found.with_context(|| format!("--owner {pid}: no such process"))?)
        }
        None => process::find_agent(),
    };

    match &owner {
        Some(owner) => tracing::info!("waiting for {owner}"),
        None => tracing::info!("found no agent that this wait is for"),
    }

    Ok(owner)
}

/// Why `--ack last` finds nothing in `state` to acknowledge for `owner`.
fn explain_nothing_last(state: &StateFile, owner: Option<&Process>) -> String {
    match (owner, &state.waited) {
        (None, _) => {
            "no agent was found that this wait is for; name its process with --owner".to_owned()
        }
        (Some(_), None) => "no wait has had anything to read yet".to_owned(),
        (Some(owner), Some(waited)) => format!(
            "the last wait with something to read was for {}, and this one is for {owner}",
            waited.owner
        ),
    }
}

/// `state` with what the last wait printed acknowledged, if that was for `owner`. If not, it
/// acknowledges nothing, and says why.
fn acknowledge_last(state: StateFile, owner: Option<&Process>) -> StateFile {
    match owner.and_then(|owner| state.last_for(owner)) {
        Some(seq) => state.acknowledge(seq),
        None => {
            let why = explain_nothing_last(&state, owner);
            eprintln!("botwatch: --ack last acknowledges nothing: {why}");

            state
        }
    }
}

fn read(path: &Path) -> anyhow::Result<String> {
    let text = std::fs::read_to_string(path).with_context(|| path.display().to_string());

    text.with_context(|| format!("bad config {}", path.display()))
}

/// The config in `text`, which the file at `path` holds, and what runs it: afresh, so that a
/// round takes nothing over from the one before it, such as a token. It fails if a token that
/// a source reads isn't set. A round gives its `state_path`.
fn load(path: &Path, text: &str, state_path: Option<&Path>) -> anyhow::Result<(Registry, Config)> {
    let mut registry = types::registry_beside(state_path)?;

    let config = registry
        .parse(text, config::is_json(path))
        .with_context(|| format!("bad config {}", path.display()))?;

    rings::register_doorbell(&mut registry, &config)?;
    types::check_tokens(&config)?;

    Ok((registry, config))
}

/// Reads the config file off the event loop, one read at a time, since its disk can hang.
struct Reader {
    path: PathBuf,

    /// The read under way, if one is, and since when.
    reading: Option<(Instant, JoinHandle<anyhow::Result<String>>)>,
}

impl Reader {
    fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            reading: None,
        }
    }

    /// Starts a read, `now`, unless one is under way.
    fn start(&mut self, now: Instant) {
        let path = &self.path;

        self.reading.get_or_insert_with(|| {
            let path = path.clone();

            (now, tokio::task::spawn_blocking(move || read(&path)))
        });
    }

    /// Since when a read has been under way, if one is.
    fn since(&self) -> Option<Instant> {
        self.reading.as_ref().map(|(since, _reading)| *since)
    }

    /// What the read under way finds once it's done. Without one, this waits forever.
    async fn finish(&mut self) -> anyhow::Result<String> {
        match &mut self.reading {
            Some((_since, reading)) => {
                let text = reading.await;
                self.reading = None;

                text?
            }
            None => std::future::pending().await,
        }
    }
}

/// What the config file at `path` holds now, unless its disk hangs.
async fn read_now(path: &Path) -> anyhow::Result<String> {
    let mut reader = Reader::new(path);
    reader.start(Instant::now());

    tokio::time::timeout(BROKEN_FOR, reader.finish())
        .await
        .unwrap_or_else(|_elapsed| Err(hangs(path)))
}

/// Why the config at `path` counts as one that can't be read, while a read of it hangs.
fn hangs(path: &Path) -> anyhow::Error {
    let error = anyhow!("no answer from its disk after {}s", BROKEN_FOR.as_secs());

    error.context(format!("bad config {}", path.display()))
}

/// What a config that loads holds.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Contents {
    text: String,

    /// Where it has a run keep its place: in each source, by its key, and with `true`, in the
    /// threads that the source finds too.
    places: BTreeSet<(String, bool)>,
}

impl Contents {
    /// What `text` holds, which is the config at `path`, unless it doesn't load.
    fn of(path: &Path, text: String) -> anyhow::Result<Self> {
        let (_registry, config) = load(path, &text, None)?;
        let mut places = BTreeSet::new();

        for source in config.sources() {
            let source = Typed::running(source, &config)?;

            places.insert((source.key(), false));
            places.extend(source.finds_threads().then(|| (source.key(), true)));
        }

        Ok(Self { text, places })
    }

    /// The places that `changed`, a later state of the file, takes away.
    fn places_gone_from(&self, changed: &Self) -> BTreeSet<(String, bool)> {
        self.places.difference(&changed.places).cloned().collect()
    }
}

/// What the config file has become since the round began.
#[derive(Clone, Debug)]
struct Change {
    contents: Contents,

    /// Since when looks have found the same places gone, whatever else has changed.
    since: Instant,
}

/// The config file, as the looks at it have found it.
struct ConfigFile {
    path: PathBuf,

    /// What the round goes by.
    contents: Contents,

    /// What the last look found, if that's something else, and loads.
    changed: Option<Change>,

    /// Since when it hasn't been a config that loads.
    broken_since: Option<Instant>,

    /// When a change may count again without coming early, once one has.
    due_at: Option<Instant>,

    /// What the next round is to go by, or why there can't be one, once it's certain that the
    /// file has changed.
    next: Option<anyhow::Result<Contents>>,
}

impl ConfigFile {
    /// The file at `path`, which holds `text`, and must load.
    fn new(path: &Path, text: String) -> anyhow::Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            contents: Contents::of(path, text)?,
            changed: None,
            broken_since: None,
            due_at: None,
            next: None,
        })
    }

    /// What a round on the state file at `state_path` runs.
    fn load(&self, state_path: &Path) -> anyhow::Result<(Registry, Config)> {
        load(&self.path, &self.contents.text, Some(state_path))
    }

    /// Whether the file still holds what the round goes by. What else it may hold for a moment,
    /// another program would go by at once.
    async fn is_settled(&self) -> bool {
        let text = read_now(&self.path).await;

        text.is_ok_and(|text| text == self.contents.text)
    }

    /// What has become of it, if a look finds `text`, `now`: nothing, if that's what the round
    /// goes by. It fails if that doesn't load.
    fn find_change(&self, text: String, now: Instant) -> anyhow::Result<Option<Change>> {
        let known = self
            .changed
            .as_ref()
            .filter(|change| change.contents.text == text);

        let change = match known {
            Some(change) => Some(change.clone()),
            None if text == self.contents.text => None,
            None => {
                let contents = Contents::of(&self.path, text)?;
                let gone = self.contents.places_gone_from(&contents);

                let since = self
                    .changed
                    .as_ref()
                    .filter(|last| self.contents.places_gone_from(&last.contents) == gone)
                    .map_or(now, |last| last.since);

                Some(Change { contents, since })
            }
        };

        Ok(change)
    }

    /// Whether `change`, found `now`, is to end the round. It counts once two looks have found
    /// it, since one could find a file half written that loads all the same. If it takes
    /// places away, those have to have been gone for [`GONE_FOR`]. And changes count
    /// [`CUTS_APART`], but for one that may come early.
    fn has_settled(&self, change: &Change, now: Instant) -> bool {
        let is_found_again = self
            .changed
            .as_ref()
            .is_some_and(|last| last.contents == change.contents);

        let is_complete = self.contents.places.is_subset(&change.contents.places)
            || now - change.since >= GONE_FOR;

        let is_time = self.due_at.is_none_or(|due| due - now <= CUTS_APART);

        is_found_again && is_complete && is_time
    }

    /// Notes that it can't be read or doesn't load, `now`, because of `error`, and hasn't since
    /// `since`, or since before that. That ends the round after [`BROKEN_FOR`].
    fn fail(&mut self, error: anyhow::Error, since: Instant, now: Instant) {
        let since = *self.broken_since.get_or_insert(since);

        self.next = (now - since >= BROKEN_FOR).then_some(Err(error));
    }

    /// Takes in what a look has found, `now`.
    fn take(&mut self, text: anyhow::Result<String>, now: Instant) {
        match text.and_then(|text| self.find_change(text, now)) {
            Ok(change) => {
                self.next = change
                    .as_ref()
                    .filter(|change| self.has_settled(change, now))
                    .map(|change| Ok(change.contents.clone()));

                self.changed = change;
                self.broken_since = None;
            }
            Err(error) => {
                self.changed = None;
                self.fail(error, now, now);
            }
        }
    }

    /// Whether the round is to end for what it has become.
    fn has_next(&self) -> bool {
        self.next.is_some()
    }

    /// Whether the round is to end since it can't be read or doesn't load.
    fn has_failed(&self) -> bool {
        matches!(self.next, Some(Err(_)))
    }

    /// Goes on, `now`, to what the next round is to go by, unless there can't be one.
    fn turn(&mut self, now: Instant) -> anyhow::Result<()> {
        if let Some(next) = self.next.take() {
            self.contents = next?;
            self.changed = None;
            self.due_at = Some(self.due_at.map_or(now, |due| due.max(now)) + CUTS_APART);
        }

        Ok(())
    }
}

/// Clears the sidecar of `lock`, off the event loop, as its wait is told to end.
fn disown(lock: &Arc<Lock>) -> JoinHandle<()> {
    let lock = Arc::clone(lock);

    tokio::task::spawn_blocking(move || lock.disown())
}

/// Waits until `due`, or with none, forever.
async fn sleep_until(due: Option<Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due).await,
        None => std::future::pending().await,
    }
}

/// A wait that holds its state file's lock.
struct Waiting {
    state: PathBuf,
    lock: Arc<Lock>,
    signals: Signals,
    reader: Reader,
    config_file: ConfigFile,
    ticker: Interval,

    /// What joins its rounds.
    wait: Wait,

    heartbeat: Option<Heartbeat>,

    /// What it runs, if that can be told from its name.
    program: Option<Program>,

    /// The wall clock, or a test's stand-in.
    clock: Box<dyn Fn() -> SystemTime>,
}

impl Waiting {
    /// Runs botwatch once, first acknowledging `ack`, if given. Returns what ended the wait,
    /// if that kept the round from ending normally with something to read.
    async fn run_round(&mut self, ack: Option<Ack>) -> anyhow::Result<Option<End>> {
        let (registry, config) = self.config_file.load(&self.state)?;
        let owner = self.wait.owner.clone();

        let stop = CancellationToken::new();
        let cut = CancellationToken::new();
        self.wait.cut = cut.clone();

        // The round's own timer stands still while the machine sleeps, and this one doesn't.
        let due = (self.clock)().checked_add(config.quiet_timeout());

        let config_path = self.config_file.path.clone();
        let state_path = self.state.clone();
        let wait = &mut self.wait;

        let round = async {
            let path = state_path.clone();

            let (store, state) = tokio::task::spawn_blocking(move || StateStore::open(&path))
                .await?
                .with_context(|| format!("bad state file {}", state_path.display()))?;

            let state = match ack {
                None => state,
                Some(Ack::Seq(seq)) => run::acknowledge(state, seq),
                Some(Ack::Last) => acknowledge_last(state, owner.as_ref()),
            };

            let run = run::plan(
                &registry,
                &config,
                &config_path,
                &state,
                Some(&state_path),
                &stop,
            )
            .await?;
            let writer = Writer::spawn(run::open_output()?);
            let outcome = engine::run_round(run, state, store, writer, stop.clone(), wait).await;

            // One that was stopped has left nothing: what it wrote is still to be acknowledged.
            anyhow::Ok(run::has_finished(outcome)? && wait.is_over())
        };

        tokio::pin!(round);

        let mut end = None;
        let mut is_beat = false;
        let mut disowning: Option<JoinHandle<()>> = None;
        let mut leave_at: Option<Instant> = None;

        let is_over = loop {
            tokio::select! {
                biased;

                ended = self.signals.next(), if end.is_none() => {
                    end = Some(ended);
                    disowning = Some(disown(&self.lock));
                    stop.cancel();
                }
                is_over = &mut round => break is_over,
                () = sleep_until(leave_at) => {
                    // Its disk may hang for this too, and the lock is let go of all the same.
                    std::mem::forget(Arc::clone(&self.lock));

                    if end.is_none() {
                        self.config_file.turn(Instant::now())?;
                    }

                    break Ok(false);
                }
                text = self.reader.finish() => {
                    self.config_file.take(text, Instant::now());
                }
                _ = self.ticker.tick() => {
                    let now = Instant::now();
                    let gone = owner.as_ref().filter(|owner| end.is_none() && owner.is_gone());

                    if let Some(gone) = gone {
                        end = Some(End::Orphaned(gone.clone()));
                        disowning = Some(disown(&self.lock));
                        stop.cancel();
                    }

                    if let Some(since) = self.reader.since() {
                        self.config_file.fail(hangs(&config_path), since, now);
                    }

                    self.reader.start(now);

                    let time = (self.clock)();
                    is_beat |= self.heartbeat.is_some_and(|heartbeat| heartbeat.is_due(time));

                    if is_beat || due.is_some_and(|due| time >= due) {
                        cut.cancel();
                    }
                }
            }

            if self.config_file.has_next() {
                cut.cancel();
            }

            // A round that has events lingers before it ends for its config or a heartbeat, but
            // not for a signal.
            let ends_within = match (&end, is_beat || self.config_file.has_failed()) {
                (Some(_end), _) => Some(ENDS_WITHIN),
                (None, true) => Some(config.linger() + ENDS_WITHIN),
                (None, false) => None,
            };

            leave_at = ends_within.map(|within| {
                let latest = Instant::now() + within;

                leave_at.map_or(latest, |earlier| earlier.min(latest))
            });
        };

        // The process exits without waiting for its threads, and the wait's name would
        // stay in the sidecar.
        if let (Some(disowning), Some(leave_at)) = (disowning, leave_at) {
            let _ = tokio::time::timeout_at(leave_at, disowning).await;
        }

        let is_over = is_over?;

        // What's wrong with the config is said first.
        let beat = (is_beat && !self.config_file.has_failed()).then_some(End::Heartbeat);

        Ok(end.or(beat).filter(|_end| !is_over))
    }

    /// The arguments for another program to go on with this wait, unless its heartbeat is about
    /// to end it. What it was to acknowledge or replace, it has.
    fn arguments(&self) -> Option<Vec<OsString>> {
        let owner = self.wait.owner.as_ref();

        let mut arguments = vec![
            "wait".into(),
            option("--config", &self.config_file.path),
            option("--state", &self.state),
        ];

        arguments.extend(owner.map(|owner| option("--owner", owner.pid.to_string())));

        if let Some(heartbeat) = &self.heartbeat {
            arguments.extend(heartbeat.options((self.clock)())?);
        }

        Some(arguments)
    }

    /// Goes on as `successor`. So it returns only if that fails and this one is to go on, or with
    /// the signal that has ended the wait before.
    async fn become_successor(&mut self, successor: &Found) -> anyhow::Result<Option<End>> {
        // A heartbeat may be too close by now.
        let mut end = None;

        if let Some(arguments) = self.arguments()
            && let Some(program) = &mut self.program
        {
            // The lock itself goes with this program, so that it's still held if that fails.
            end = tokio::select! {
                biased;

                end = self.signals.next() => Some(end),
                _ = disown(&self.lock) => None,
            };

            if end.is_none() {
                program.become_successor(successor, &arguments);

                self.lock.own().with_context(|| {
                    format!("cannot lock the state file {}", self.state.display())
                })?;
            }
        }

        Ok(end)
    }

    /// Goes on as the program that has taken this one's place, if there's one that can, once the
    /// config has settled, unless it `has_failed` for this one. So it returns only if this one
    /// is to go on, or with the signal that has ended the wait meanwhile.
    async fn move_on(&mut self, has_failed: bool) -> anyhow::Result<Option<End>> {
        let arguments = self.arguments();
        let config_file = &self.config_file;
        let program = &mut self.program;

        let finding = async {
            let successor = program
                .as_mut()?
                .find_successor(arguments.as_ref()?)
                .await?;
            let can_move = has_failed || config_file.is_settled().await;

            can_move.then_some(successor)
        };

        let found = tokio::select! {
            biased;

            end = self.signals.next() => Err(end),
            successor = finding => Ok(successor),
        };

        match found {
            Ok(Some(successor)) => self.become_successor(&successor).await,
            Ok(None) => Ok(None),
            Err(end) => Ok(Some(end)),
        }
    }

    /// Runs rounds until one leaves something to read, or something else ends the wait, and
    /// returns the exit status.
    async fn run(mut self, ack: Option<Ack>) -> anyhow::Result<i32> {
        let mut ack = ack;

        loop {
            let end = self.run_round(ack.take()).await?;

            if end.is_none() && self.wait.is_over() {
                break Ok(0);
            }

            // A new version may read a config that this one can't.
            let turned = self.config_file.turn(Instant::now());

            let end = match end {
                Some(end) => Some(end),
                None => self.move_on(turned.is_err()).await?,
            };

            if let Some(end) = end {
                break Ok(end.conclude(&self.state));
            }

            turned?;
        }
    }
}

/// What a wait has once it's ready for its first round.
struct Prepared {
    config_file: ConfigFile,
    program: Option<Program>,
    owner: Option<Process>,
    lock: Lock,
}

/// Reads the config and takes the lock on the state file, each off the event loop, for a wait
/// with `args`. Returns the exit status to end with instead, if another wait has the lock.
async fn prepare(args: &WaitArgs) -> anyhow::Result<Result<Prepared, i32>> {
    let config_file = ConfigFile::new(&args.config, read_now(&args.config).await?)?;
    let state = args.state.clone();
    let pid = args.owner;
    let replaces = args.replace;

    let taking = tokio::task::spawn_blocking(move || {
        run::check_writable(&state)?;

        let owner = find_owner(pid)?;
        let program = Program::current();
        let taken = Lock::take_for_wait(&state, owner.as_ref(), replaces);

        anyhow::Ok((owner, program, taken))
    });

    let (owner, program, taken) = taking.await??;

    match taken {
        Ok(lock) => Ok(Ok(Prepared {
            config_file,
            program,
            owner,
            lock,
        })),
        Err(waiting @ LockError::Waiting { .. }) => {
            eprintln!("botwatch: {}: {waiting}", args.state.display());

            Ok(Err(BUSY))
        }
        Err(error) => Err(error)
            .with_context(|| format!("cannot lock the state file {}", args.state.display())),
    }
}

/// Checks what a wait with `args` goes by up to taking the lock, and that the state file can be
/// read, with each source's place, and then says on stdout that it's ready. It writes to no file,
/// runs no command and calls no service.
async fn check(args: &WaitArgs) -> anyhow::Result<()> {
    let state = args.state.clone();
    let config_file = ConfigFile::new(&args.config, read_now(&args.config).await?)?;
    let (registry, config) = config_file.load(&state)?;
    let pid = args.owner;

    let checking = tokio::task::spawn_blocking(move || {
        run::check_writable(&state)?;
        find_owner(pid)?;

        let bad_state = || format!("bad state file {}", state.display());
        let loaded = StateFile::load(&state).with_context(bad_state)?;

        registry
            .check_stored(&config, &loaded.sources)
            .with_context(bad_state)
    });

    checking.await??;
    writeln!(io::stdout(), "{}", program::READY)?;

    Ok(())
}

/// Runs `botwatch wait`, returning its exit status: 0 with something to read, 3 if another
/// wait has the watch set, 4 if its owner has ended, 124 for a heartbeat, or the status of the
/// signal that ended it. With `--check`, that's 0 if it could start.
pub async fn wait(args: WaitArgs) -> anyhow::Result<i32> {
    let heartbeat = Heartbeat::plan(&args, SystemTime::now())?;

    if args.check {
        return check(&args).await.map(|()| 0);
    }

    // The lock says that it's a wait's, so it's asked to hand over from then on.
    let mut signals = Signals::handle()?;

    let prepared = tokio::select! {
        biased;

        end = signals.next() => Err(end.conclude(&args.state)),
        prepared = prepare(&args) => prepared?,
    };

    let mut ticker = tokio::time::interval(LOOK_EVERY);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    match prepared {
        Err(status) => Ok(status),
        Ok(prepared) => {
            let waiting = Waiting {
                state: args.state,
                lock: Arc::new(prepared.lock),
                signals,
                reader: Reader::new(&args.config),
                config_file: prepared.config_file,
                ticker,
                wait: Wait::new(prepared.owner),
                heartbeat,
                program: prepared.program,
                clock: Box::new(SystemTime::now),
            };

            waiting.run(args.ack).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use botwatch::state::Buffered;
    use botwatch::state::Waited;

    const CONFIG: &str = "sources:\n- type: file\n  path: /home/me/inbox.jsonl\n";

    const LONGER: &str = "sources:\n- type: file\n  path: /home/me/inbox.jsonl\n\
                          - type: file\n  path: /home/me/alerts.jsonl\n";

    /// A config that holds `text`, as a wait goes by it, and when it began to.
    fn open_config(text: &str) -> (ConfigFile, Instant) {
        let file = ConfigFile::new(Path::new("watch.yaml"), text.to_owned()).unwrap();

        (file, Instant::now())
    }

    /// Has `file` hold each text by the second given with it, after `now`, and returns the
    /// second at which a look each second first finds that the round is to end, if one does
    /// within two minutes.
    fn find_turn(file: &mut ConfigFile, now: Instant, texts: &[(u64, &str)]) -> Option<u64> {
        (0..120).find(|second| {
            let written = texts.iter().rev().find(|(since, _text)| since <= second);

            if let Some((_since, text)) = written {
                file.take(Ok((*text).to_owned()), now + Duration::from_secs(*second));
            }

            file.has_next()
        })
    }

    #[test]
    fn take_goes_by_a_change_once_two_looks_find_the_same() {
        let (mut file, now) = open_config(CONFIG);
        let half = &LONGER[..LONGER.len() - 10];

        let turned = find_turn(&mut file, now, &[(0, CONFIG), (3, half), (4, LONGER)]);
        file.turn(now).unwrap();
        let after = find_turn(&mut file, now, &[(0, LONGER)]);

        assert_eq!(turned, Some(5));
        assert_eq!(file.contents.text, LONGER);
        assert_eq!(after, None);
    }

    /// How many seconds after it's found each change to a config of a channel counts.
    #[test]
    fn take_goes_by_a_change_that_takes_something_away_only_after_half_a_minute() {
        let channel = "tokens:\n  slack: [print-token]\n\
                       sources:\n- type: slack\n  conversation: C0123456789\n";
        let following = format!("{channel}  follow_threads: {{}}\n");
        let discovering = format!("{channel}  discover_threads: true\n");
        let by_default = format!("defaults:\n  slack:\n    discover_threads: true\n{channel}");
        let slower = format!("{channel}  poll_interval: 1m\n");
        let other = channel.replace("C0123456789", "C0246813579");
        let both = format!("{channel}- type: slack\n  conversation: C0246813579\n");

        let changes = [
            (channel, both.as_str(), 1),
            (channel, &slower, 1),
            (channel, &following, 1),
            (&following, &discovering, 1),
            (&following, &by_default, 1),
            (channel, &other, 30),
            (&both, channel, 30),
            (&following, channel, 30),
            (&by_default, channel, 30),
        ];

        for (old, new, expected) in changes {
            let (mut file, now) = open_config(old);

            let turned = find_turn(&mut file, now, &[(0, new)]);

            assert_eq!(turned, Some(expected), "from {old} to {new}");
        }
    }

    #[test]
    fn take_leaves_a_source_alone_that_is_back_within_half_a_minute() {
        let (mut file, now) = open_config(LONGER);
        let back = format!("{LONGER}  poll_interval: 1m\n");

        let undone = find_turn(&mut file, now, &[(0, CONFIG), (29, LONGER)]);
        let changed = find_turn(&mut file, now, &[(0, CONFIG), (29, &back)]);

        assert_eq!(undone, None);
        assert_eq!(changed, Some(30));
    }

    #[test]
    fn take_counts_the_half_minute_from_when_the_same_places_were_first_gone() {
        let edited = format!("{CONFIG}  poll_interval: 1m\n");
        let added = format!("{edited}- type: file\n  path: /home/me/more.jsonl\n");
        let third = "- type: file\n  path: /home/me/third.jsonl\n";
        let all = format!("{LONGER}{third}");
        let one_back = format!("{CONFIG}{third}");

        // Other edits don't start it again, but a place that goes or comes back does.
        let (mut file, now) = open_config(LONGER);
        let among_edits = find_turn(&mut file, now, &[(0, CONFIG), (15, &edited), (29, &added)]);
        let (mut file, now) = open_config(&all);
        let written_slowly = find_turn(&mut file, now, &[(0, CONFIG), (20, &one_back)]);

        assert_eq!(among_edits, Some(30));
        assert_eq!(written_slowly, Some(50));
    }

    #[test]
    fn take_goes_by_two_changes_at_once_and_then_by_one_each_half_minute() {
        let (mut file, now) = open_config(CONFIG);
        let mut at = now;

        let turned: Vec<u64> = (1..=7)
            .map(|minutes| {
                // Being left alone before the fifth doesn't let more of them count after it.
                at += Duration::from_secs(if minutes == 5 { 200 } else { 0 });

                let changed = format!("{CONFIG}  poll_interval: {minutes}m\n");
                let seconds = find_turn(&mut file, at, &[(0, &changed)]).unwrap();

                at += Duration::from_secs(seconds);
                file.turn(at).unwrap();

                (at - now).as_secs()
            })
            .collect();

        assert_eq!(turned, [1, 2, 31, 61, 262, 263, 292]);
    }

    #[test]
    fn take_gives_a_broken_config_a_few_seconds() {
        for broken in ["sources: [", "sources:\n- type: fil\n"] {
            let (mut file, now) = open_config(CONFIG);

            let mended = find_turn(&mut file, now, &[(0, broken), (4, CONFIG)]);
            let failed = find_turn(&mut file, now, &[(0, broken)]);
            let turned = file.turn(now);

            assert_eq!(mended, None, "{broken}");
            assert_eq!(failed, Some(BROKEN_FOR.as_secs()), "{broken}");
            assert!(turned.is_err(), "{broken}");
        }
    }

    /// A wait on files in `directory`, whose machine goes to sleep half a second in, and wakes
    /// `slept` later.
    fn waiting_on_a_machine_that_sleeps(directory: &Path, slept: Duration) -> Waiting {
        let config = directory.join("watch.yaml");
        std::fs::write(&config, CONFIG).unwrap();

        let state = directory.join("state.yaml");
        let began = std::time::Instant::now();

        let clock = move || {
            let has_slept = began.elapsed() > Duration::from_millis(500);

            SystemTime::now() + if has_slept { slept } else { Duration::ZERO }
        };

        Waiting {
            lock: Arc::new(Lock::take_for_wait(&state, None, false).unwrap()),
            state,
            signals: Signals::handle().unwrap(),
            reader: Reader::new(&config),
            config_file: ConfigFile::new(&config, CONFIG.to_owned()).unwrap(),
            ticker: tokio::time::interval(Duration::from_millis(50)),
            wait: Wait::new(None),
            heartbeat: None,
            program: None,
            clock: Box::new(clock),
        }
    }

    #[tokio::test]
    async fn run_round_ends_once_the_machine_has_slept_through_its_quiet_timeout() {
        let directory = tempfile::tempdir().unwrap();
        let began = std::time::Instant::now();
        let day = Duration::from_secs(24 * 3600);
        let mut waiting = waiting_on_a_machine_that_sleeps(directory.path(), day);

        // Its quiet timeout is 20 minutes, the default.
        let ended = tokio::time::timeout(Duration::from_secs(30), waiting.run_round(None)).await;

        assert!(ended.unwrap().unwrap().is_none());
        assert!(began.elapsed() > Duration::from_millis(500));
        assert!(!waiting.wait.is_over());
    }

    /// A heartbeat after `minutes`, unless it's `by` minutes by then, of a wait that starts now.
    fn heartbeat(minutes: u64, by: Option<u64>) -> anyhow::Result<Option<Heartbeat>> {
        let span = |minutes| Span(Duration::from_secs(minutes * 60));

        let args = WaitArgs {
            config: "watch.yaml".into(),
            state: "state.yaml".into(),
            ack: None,
            owner: None,
            replace: false,
            heartbeat: Some(span(minutes)),
            heartbeat_by: by.map(span),
            check: false,
        };

        Heartbeat::plan(&args, SystemTime::now())
    }

    #[tokio::test]
    async fn run_ends_with_a_heartbeat_unless_the_machine_has_slept_until_too_late() {
        let minutes = |minutes: u64| Duration::from_secs(minutes * 60);

        for (slept, by, expected) in [
            (minutes(57), Some(60), Some(HEARTBEAT)),
            (minutes(61), Some(60), None),
            (minutes(61), None, Some(HEARTBEAT)),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let mut waiting = waiting_on_a_machine_that_sleeps(directory.path(), slept);
            waiting.heartbeat = heartbeat(55, by).unwrap();

            let ended = tokio::time::timeout(Duration::from_secs(3), waiting.run(None)).await;

            let status = ended.ok().map(Result::unwrap);
            assert_eq!(status, expected, "slept for {slept:?}, by {by:?}");
        }
    }

    #[test]
    fn plan_refuses_a_heartbeat_that_would_always_be_too_late() {
        assert!(heartbeat(55, Some(55)).is_err());
        assert!(heartbeat(55, Some(54)).is_err());
        assert!(heartbeat(55, Some(56)).is_ok());
    }

    #[test]
    fn options_leave_a_wait_that_goes_on_elsewhere_the_rest_of_its_heartbeat() {
        let now = SystemTime::now();

        let options = |due: u64, late: Option<u64>, passed: f64| {
            let after = |seconds: u64| now + Duration::from_secs(seconds);
            let heartbeat = Heartbeat {
                due: after(due),
                late: late.map(after),
            };

            heartbeat.options(now + Duration::from_secs_f64(passed))
        };
        let texts = |texts: &[&str]| Some(texts.iter().map(OsString::from).collect());

        assert_eq!(options(3300, None, 1.0), texts(&["--heartbeat=3299s"]));
        assert_eq!(
            options(3300, Some(3600), 600.5),
            texts(&["--heartbeat=2699500ms", "--heartbeat-by=2999500ms"])
        );
        assert_eq!(options(3300, Some(3600), 3299.5), None);
        assert_eq!(options(3300, Some(3600), 3301.0), None);
        assert_eq!(options(3300, None, 9000.0), None);
        assert_eq!(options(3300, Some(3600), 3600.0), texts(&[]));
    }

    fn process(pid: i32, started: &str) -> Process {
        Process {
            pid,
            started: started.to_owned(),
            name: "claude".to_owned(),
        }
    }

    #[test]
    fn acknowledge_last_acknowledges_only_what_the_same_owner_was_given() {
        let agent = process(812, "1785600000.000200");
        let resumed = process(977, "1785603600.000200");
        let reused = process(812, "1785607200.000200");

        let state = StateFile {
            buffer: vec![Buffered {
                seq: 41,
                source: "file:/home/me/inbox.jsonl".to_owned(),
                replayed: false,
                event: serde_json::json!({"type": "file.record_appended"}),
            }],
            next_seq: Some(42),
            waited: Some(Waited {
                seq: 41,
                owner: agent.clone(),
            }),
            ..StateFile::default()
        };
        let unwaited = StateFile {
            waited: None,
            ..state.clone()
        };

        let count = |state: &StateFile, owner: Option<&Process>| {
            acknowledge_last(state.clone(), owner).buffer.len()
        };

        assert_eq!(count(&state, Some(&agent)), 0);
        assert_eq!(count(&state, Some(&resumed)), 1);
        assert_eq!(count(&state, Some(&reused)), 1);
        assert_eq!(count(&state, None), 1);
        assert_eq!(count(&unwaited, Some(&agent)), 1);
    }

    #[test]
    fn ack_reads_a_seq_or_last() {
        assert_eq!("last".parse(), Ok(Ack::Last));
        assert_eq!("1785600200041".parse(), Ok(Ack::Seq(1_785_600_200_041)));
        assert!("latest".parse::<Ack>().is_err());
        assert!("-1".parse::<Ack>().is_err());
    }
}
