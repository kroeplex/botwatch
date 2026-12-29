//! `botwatch wait`: run botwatch again and again, in one process, until a round leaves the
//! caller something to read, holding the state file's lock throughout. As a round goes on, it
//! looks out for a changed config, for its owner's end, and for a signal.

use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;
use std::time::SystemTime;

use anyhow::Context;
use anyhow::bail;
use botwatch::config;
use botwatch::config::Config;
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
use tokio::time::Instant;
use tokio::time::Interval;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use crate::run;
use crate::types;

/// The exit status for another wait having the watch set, before this one or since.
const BUSY: i32 = 3;

/// How often a wait looks at its config, its owner and the clock.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// How long the config may be unreadable before that ends the wait.
const BROKEN_FOR: Duration = Duration::from_secs(5);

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
/// lines, and exit. A change to the config takes effect at once. If the same agent is waiting
/// already, exit with status 3.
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
}

/// What ended a wait with nothing to read.
#[derive(Clone, Debug)]
enum End {
    /// A signal, as its exit status.
    Signal(i32),

    TakenOver,

    /// Its owner has gone.
    Orphaned(Process),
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
    fn conclude(self, state: &Path) -> anyhow::Result<i32> {
        match self {
            Self::Signal(status) => Ok(status),
            Self::TakenOver => {
                eprintln!("botwatch: another wait has taken over {}", state.display());

                Ok(BUSY)
            }
            Self::Orphaned(owner) => bail!(
                "stopped waiting, as {owner}, which this wait was for, has ended; if that \
                 wasn't the agent, name it with --owner"
            ),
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
/// a source reads isn't set.
fn load(path: &Path, text: &str) -> anyhow::Result<(Registry, Config)> {
    let mut registry = types::registry()?;

    let config = registry
        .parse(text, config::is_json(path))
        .with_context(|| format!("bad config {}", path.display()))?;

    rings::register_doorbell(&mut registry, &config)?;
    types::check_tokens(&config)?;

    Ok((registry, config))
}

/// The config file, and what has become of it since the round began.
struct ConfigFile {
    path: PathBuf,

    /// What it held when the round began.
    text: String,

    /// What it held at the last look, if that's something else, and loads.
    changed: Option<String>,

    /// Since when it hasn't been a config that loads.
    broken_since: Option<Instant>,

    /// When a round last ended for a change to it.
    turned_at: Option<Instant>,

    /// What the next round is to go by, or why there can't be one, once it's certain that the
    /// file has changed.
    next: Option<anyhow::Result<String>>,
}

impl ConfigFile {
    /// The file at `path`, which must load.
    fn open(path: &Path) -> anyhow::Result<Self> {
        let text = read(path)?;
        load(path, &text)?;

        Ok(Self {
            path: path.to_path_buf(),
            text,
            changed: None,
            broken_since: None,
            turned_at: None,
            next: None,
        })
    }

    fn load(&self) -> anyhow::Result<(Registry, Config)> {
        load(&self.path, &self.text)
    }

    /// What it holds now, if that's changed, once it loads.
    fn read_change(&self) -> anyhow::Result<Option<String>> {
        let text = read(&self.path)?;
        let is_changed = text != self.text;

        if is_changed {
            load(&self.path, &text)?;
        }

        Ok(is_changed.then_some(text))
    }

    /// Looks at it, `now`, and returns whether the round is to end for what it has become. A
    /// change counts once two looks have found the same, since one could find a file half
    /// written that loads all the same, with sources missing, which would then lose their
    /// place. And it counts only once [`CUTS_APART`] has passed since the last that did. A file
    /// that doesn't load counts once it hasn't for [`BROKEN_FOR`].
    fn look(&mut self, now: Instant) -> bool {
        match self.read_change() {
            Ok(changed) => {
                let is_time = self
                    .turned_at
                    .is_none_or(|turned_at| now - turned_at >= CUTS_APART);

                self.next = changed
                    .clone()
                    .filter(|_text| changed == self.changed && is_time)
                    .map(Ok);
                self.changed = changed;
                self.broken_since = None;
            }
            Err(error) => {
                let since = *self.broken_since.get_or_insert(now);

                self.next = (now - since >= BROKEN_FOR).then_some(Err(error));
                self.changed = None;
            }
        }

        self.next.is_some()
    }

    /// Goes on, `now`, to what the next round is to go by, unless there can't be one.
    fn turn(&mut self, now: Instant) -> anyhow::Result<()> {
        if let Some(next) = self.next.take() {
            self.text = next?;
            self.changed = None;
            self.turned_at = Some(now);
        }

        Ok(())
    }
}

/// A wait that holds its state file's lock.
struct Waiting {
    state: PathBuf,
    lock: Lock,
    signals: Signals,
    config_file: ConfigFile,
    ticker: Interval,

    /// What joins its rounds.
    wait: Wait,

    /// The wall clock, or a test's stand-in.
    clock: Box<dyn Fn() -> SystemTime>,
}

impl Waiting {
    /// Runs botwatch once, first acknowledging `ack`, if given. Returns what ended the wait,
    /// if that kept the round from ending normally with something to read.
    async fn run_round(&mut self, ack: Option<Ack>) -> anyhow::Result<Option<End>> {
        let (registry, config) = self.config_file.load()?;

        let (store, state) = StateStore::open(&self.state)
            .with_context(|| format!("bad state file {}", self.state.display()))?;

        let owner = self.wait.owner.clone();

        let state = match ack {
            None => state,
            Some(Ack::Seq(seq)) => run::acknowledge(state, seq),
            Some(Ack::Last) => acknowledge_last(state, owner.as_ref()),
        };

        let stop = CancellationToken::new();
        let cut = CancellationToken::new();
        self.wait.cut = cut.clone();

        // The round's own timer stands still while the machine sleeps, and this one doesn't.
        let due = (self.clock)().checked_add(config.quiet_timeout());

        let config_path = self.config_file.path.clone();
        let wait = &mut self.wait;

        let round = async {
            let run = run::plan(&registry, &config, &config_path, &state, true, &stop).await?;
            let writer = Writer::spawn(run::open_output()?);
            let outcome = engine::run_round(run, state, store, writer, stop.clone(), wait).await;

            // One that was stopped has left nothing: what it wrote is still to be acknowledged.
            anyhow::Ok(run::has_finished(outcome)? && wait.is_over())
        };

        tokio::pin!(round);

        let mut end = None;

        let is_over = loop {
            tokio::select! {
                biased;

                ended = self.signals.next(), if end.is_none() => {
                    end = Some(ended);
                    self.lock.disown();
                    stop.cancel();
                }
                is_over = &mut round => break is_over?,
                _ = self.ticker.tick() => {
                    let gone = owner.as_ref().filter(|owner| end.is_none() && owner.is_gone());

                    if let Some(gone) = gone {
                        end = Some(End::Orphaned(gone.clone()));
                        self.lock.disown();
                        stop.cancel();
                    }

                    let is_due = due.is_some_and(|due| (self.clock)() >= due);

                    if self.config_file.look(Instant::now()) || is_due {
                        cut.cancel();
                    }
                }
            }
        };

        Ok(end.filter(|_end| !is_over))
    }

    /// Runs rounds until one leaves something to read, or something else ends the wait, and
    /// returns the exit status.
    async fn run(mut self, ack: Option<Ack>) -> anyhow::Result<i32> {
        let mut ack = ack;

        loop {
            let end = self.run_round(ack.take()).await?;

            match end {
                Some(end) => break end.conclude(&self.state),
                None if self.wait.is_over() => break Ok(0),
                None => self.config_file.turn(Instant::now())?,
            }
        }
    }
}

/// Takes the lock on the state file at `path`, off the event loop, for a wait for `owner`,
/// unless a signal ends this one first. Returns the lock, or the exit status to end with.
async fn take_lock(
    path: &Path,
    owner: Option<&Process>,
    replaces: bool,
    signals: &mut Signals,
) -> anyhow::Result<Result<Lock, i32>> {
    let owned = path.to_path_buf();
    let owner = owner.cloned();

    let taking =
        tokio::task::spawn_blocking(move || Lock::take_for_wait(&owned, owner.as_ref(), replaces));

    let taken = tokio::select! {
        end = signals.next() => Err(end),
        taken = taking => Ok(taken?),
    };

    let lock = match taken {
        Err(end) => Err(end.conclude(path)?),
        Ok(Ok(lock)) => Ok(lock),
        Ok(Err(waiting @ LockError::Waiting { .. })) => {
            eprintln!("botwatch: {}: {waiting}", path.display());

            Err(BUSY)
        }
        Ok(Err(error)) => {
            return Err(error)
                .with_context(|| format!("cannot lock the state file {}", path.display()));
        }
    };

    Ok(lock)
}

/// Runs `botwatch wait`, returning its exit status: 0 with something to read, 3 if another
/// wait has the watch set, or the status of the signal that ended it.
pub async fn wait(args: WaitArgs) -> anyhow::Result<i32> {
    let config_file = ConfigFile::open(&args.config)?;
    run::check_writable(&args.state)?;

    let owner = find_owner(args.owner)?;

    // The lock says that it's a wait's, so it's asked to hand over from then on.
    let mut signals = Signals::handle()?;

    let lock = take_lock(&args.state, owner.as_ref(), args.replace, &mut signals).await?;

    let mut ticker = tokio::time::interval(LOOK_EVERY);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    match lock {
        Err(status) => Ok(status),
        Ok(lock) => {
            let waiting = Waiting {
                state: args.state,
                lock,
                signals,
                config_file,
                ticker,
                wait: Wait::new(owner),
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

    /// A config file in a directory of its own, open, and when it was.
    fn open_config() -> (tempfile::TempDir, ConfigFile, Instant) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("watch.yaml");
        std::fs::write(&path, CONFIG).unwrap();

        let file = ConfigFile::open(&path).unwrap();

        (directory, file, Instant::now())
    }

    #[tokio::test]
    async fn look_takes_a_change_once_two_looks_find_the_same() {
        let (_directory, mut file, now) = open_config();

        let unchanged = file.look(now);
        std::fs::write(&file.path, CONFIG.replace("inbox", "half")).unwrap();
        let half = file.look(now);
        std::fs::write(&file.path, LONGER).unwrap();
        let first = file.look(now);
        let second = file.look(now);
        file.turn(now).unwrap();
        let after = file.look(now);

        assert_eq!(
            [unchanged, half, first, second, after],
            [false, false, false, true, false]
        );
        assert_eq!(file.text, LONGER);
    }

    #[tokio::test]
    async fn look_holds_a_change_back_until_a_while_after_the_last() {
        let (_directory, mut file, now) = open_config();
        let soon = now + CUTS_APART / 2;

        std::fs::write(&file.path, LONGER).unwrap();
        file.look(now);
        file.look(now);
        file.turn(now).unwrap();
        std::fs::write(&file.path, CONFIG).unwrap();
        let too_soon = [soon, soon, soon].map(|at| file.look(at));
        let in_time = file.look(now + CUTS_APART);
        file.turn(now + CUTS_APART).unwrap();

        assert_eq!(too_soon, [false; 3]);
        assert!(in_time);
        assert_eq!(file.text, CONFIG);
    }

    #[tokio::test]
    async fn look_forgets_a_change_that_is_undone() {
        let (_directory, mut file, now) = open_config();

        std::fs::write(&file.path, LONGER).unwrap();
        file.look(now);
        std::fs::write(&file.path, CONFIG).unwrap();
        let undone = file.look(now);
        file.turn(now).unwrap();

        assert!(!undone);
        assert_eq!(file.text, CONFIG);
    }

    #[tokio::test]
    async fn look_gives_a_broken_config_a_few_seconds() {
        let (_directory, mut file, now) = open_config();
        let broken = ["sources: [", "sources:\n- type: fil\n"];

        for text in broken {
            std::fs::write(&file.path, text).unwrap();
            let first = file.look(now);
            let in_time = file.look(now + BROKEN_FOR / 2);
            std::fs::write(&file.path, CONFIG).unwrap();
            let mended = file.look(now + BROKEN_FOR);
            std::fs::remove_file(&file.path).unwrap();
            let missing = file.look(now + BROKEN_FOR);
            let at_last = file.look(now + 2 * BROKEN_FOR);
            let turned = file.turn(now);

            assert_eq!(
                [first, in_time, mended, missing, at_last],
                [false, false, false, false, true],
                "{text}"
            );
            assert!(turned.is_err(), "{text}");

            std::fs::write(&file.path, CONFIG).unwrap();
            file.look(now);
        }
    }

    #[tokio::test]
    async fn run_round_ends_once_the_machine_has_slept_through_its_quiet_timeout() {
        let (directory, config_file, _now) = open_config();
        let state = directory.path().join("state.yaml");
        let began = std::time::Instant::now();

        // The machine goes to sleep half a second in, and wakes a day later.
        let clock = move || {
            let slept = if began.elapsed() > Duration::from_millis(500) {
                Duration::from_secs(24 * 3600)
            } else {
                Duration::ZERO
            };

            SystemTime::now() + slept
        };

        let mut waiting = Waiting {
            lock: Lock::take_for_wait(&state, None, false).unwrap(),
            state,
            signals: Signals::handle().unwrap(),
            config_file,
            ticker: tokio::time::interval(Duration::from_millis(50)),
            wait: Wait::new(None),
            clock: Box::new(clock),
        };

        // Its quiet timeout is 20 minutes, the default.
        let ended = tokio::time::timeout(Duration::from_secs(30), waiting.run_round(None)).await;

        assert!(ended.unwrap().unwrap().is_none());
        assert!(began.elapsed() > Duration::from_millis(500));
        assert!(!waiting.wait.is_over());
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
