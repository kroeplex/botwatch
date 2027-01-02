//! The state file: how far each source has got, when each was last active, which are broken,
//! and the events written but not yet acknowledged, kept between runs, under the `version` of
//! its format; the store that saves it once the file is unchanged since the run last read or
//! wrote it, and migrates a file 0.x wrote; and the lock on it that one run, or one wait for
//! all its rounds, holds.

pub mod migration;

use std::collections::BTreeMap;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;

use crate::files;
use crate::health::Failure;
use crate::process::Process;
use crate::quiet::Activity;
use crate::yaml;
use crate::yaml::YamlError;

/// How long a run waits for the run it has signalled to release the lock, which covers a
/// closing run's acknowledgements.
pub const LOCK_WAIT: Duration = Duration::from_secs(10);

/// How often a waiting run tries the lock again.
const LOCK_POLL: Duration = Duration::from_millis(20);

/// How much of the sidecar a run reads for its holder.
const SIDECAR_READ: usize = 2048;

/// How many random bytes a generation has, each two characters in the file. Every 1.x has to
/// write this many, last in the file, since the others refuse a file without them.
const GENERATION_BYTES: usize = 8;

/// How long a peek that finds the lock held with an empty sidecar reads it again, since the
/// holder may not have written it yet.
pub const HOLDER_WAIT: Duration = Duration::from_secs(1);

/// What a wait sends another to take over from it, which then says so by its exit status.
pub const TAKE_OVER: libc::c_int = libc::SIGUSR1;

/// The sidecar's second line while a peek holds the lock.
const PEEK_MARK: &str = "peek";

/// The sidecar's second line while a wait holds the lock. Its third is a [`WaitMark`].
const WAIT_MARK: &str = "wait";

/// What the lock sidecar's name is: the state file's, then this.
const LOCK_SUFFIX: &str = ".lock";

/// The `version` of the format a state file 1.0 writes is in, written first. A file 0.x wrote
/// has none.
const VERSION: u64 = 1;

/// Whether `generation` is all there, so that the file it ends hasn't been cut short.
fn is_whole(generation: &str) -> bool {
    generation.len() == 2 * GENERATION_BYTES
}

fn is_false(value: &bool) -> bool {
    !value
}

/// An event written and not yet acknowledged.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Buffered {
    /// Its place in print order, unique within its state file.
    pub seq: u64,

    pub source: String,

    /// Whether a run that replayed it has ended normally, after which its replays no longer
    /// wake the caller.
    #[serde(default, skip_serializing_if = "is_false")]
    pub replayed: bool,

    pub event: Value,
}

/// What a wait that ended with something to read printed, for the owner's next to acknowledge.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Waited {
    /// The last `seq` it printed.
    pub seq: u64,

    /// Whom it was for.
    pub owner: Process,
}

/// What a run hands the next: each configured source's latest state, when each was last
/// active, which are broken, and every event written and not yet acknowledged.
///
/// A field it doesn't know, here or in anything it holds, is a later version's, and is
/// ignored. A version that adds one whose loss could cost an event raises [`VERSION`].
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct StateFile {
    /// Each source's state, by key, tagged with its `type`.
    #[serde(default)]
    pub sources: BTreeMap<String, Value>,

    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub active: BTreeMap<String, Activity>,

    /// The failures of each source that's broken, or was within the hour, by key. Absent
    /// while there are none, so that a botwatch from before it still reads the file.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub failures: BTreeMap<String, Failure>,

    /// Every event written and not yet acknowledged, in print order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buffer: Vec<Buffered>,

    /// The `seq` the next event written takes; `None` until a run saves the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_seq: Option<u64>,

    /// What the last wait printed that had something to read and a known owner, acknowledged
    /// or not. Absent until there's one, so that a botwatch from before it still reads the
    /// file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waited: Option<Waited>,

    /// Random, and fresh with each save, so that a run can tell whether another has saved the
    /// file since it last read or wrote it. It's written last, and always, so that a file
    /// without a whole one has been cut short.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
}

/// A state file as 1.0 writes it: the `version` of its format, then the state.
#[derive(Serialize)]
struct Written<'state> {
    version: u64,

    #[serde(flatten)]
    state: &'state StateFile,
}

/// Which botwatch wrote a state file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Origin {
    /// 1.0, or none yet, for a missing file.
    Current,

    /// 0.x, so that a run migrates it.
    Legacy,
}

/// Text that isn't a state file.
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    /// It isn't YAML for a state file.
    #[error(transparent)]
    Yaml(#[from] YamlError),

    /// It's empty, or ends before what botwatch writes last, so some of what it held is lost.
    #[error(
        "it isn't a whole state file, as if it had been emptied or cut short: check the path, and if it's the right one, restore the file from a copy, or delete it to start afresh"
    )]
    Incomplete,

    /// Its `version` is one this botwatch doesn't read, such as a later one's.
    #[error(
        "its version is {0}, which this botwatch doesn't read, and going on from it could lose events: check the path, and if it's the right one, use the later botwatch that wrote the file, or delete it to start afresh"
    )]
    Version(Value),

    /// It's a state file 0.x wrote, which couldn't be read to migrate it.
    #[error("reading a state file 0.x wrote")]
    Migration(#[from] migration::MigrationError),
}

/// Why the state file couldn't be read or saved.
#[derive(Debug, thiserror::Error)]
pub enum StateError {
    /// The file couldn't be read or written.
    #[error("{}", path.display())]
    Io { path: PathBuf, source: io::Error },

    /// It isn't a state file.
    #[error("{}", path.display())]
    Parse { path: PathBuf, source: ParseError },

    /// It has changed since this run last read or wrote it, as when another run has saved it
    /// or it has been edited.
    #[error(
        "{} has changed since this run last read or wrote it: another run has saved it, or it has been edited, while this run was using it",
        path.display()
    )]
    Conflict { path: PathBuf },
}

/// The first `seq` of a new state file: the clock, in milliseconds, so that no `seq` of a
/// deleted one comes round again.
pub fn clock_seq() -> u64 {
    let since_epoch = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();

    u64::try_from(since_epoch.as_millis()).unwrap_or(u64::MAX)
}

/// The text of the state file at `path`, or `None` if it's missing.
fn read_text(path: &Path) -> Result<Option<String>, StateError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(StateError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

impl StateFile {
    /// The state a file 1.0 wrote holds, from its `document` less its `version`, which must be
    /// [`VERSION`].
    fn of_document(version: Value, document: Map<String, Value>) -> Result<Self, ParseError> {
        if version.as_u64() != Some(VERSION) {
            return Err(ParseError::Version(version));
        }

        let state: Self =
            serde_json::from_value(Value::Object(document)).map_err(YamlError::from)?;

        state
            .generation
            .as_deref()
            .is_some_and(is_whole)
            .then_some(state)
            .ok_or(ParseError::Incomplete)
    }

    /// The state a 0.x file holds. Only from 0.9 on has it a generation, so one without can be
    /// whole.
    fn of_legacy(text: &str) -> Result<Self, ParseError> {
        let state = migration::read(text)?;

        state
            .generation
            .as_deref()
            .is_none_or(is_whole)
            .then_some(state)
            .ok_or(ParseError::Incomplete)
    }

    /// The state a state file's YAML holds, and which botwatch wrote it: 1.0, under its
    /// `version`, or 0.x, without one, read for migration.
    fn read(text: &str) -> Result<(Self, Origin), ParseError> {
        let document: Option<Map<String, Value>> = yaml::from_str(text)?;
        let mut document = document.ok_or(ParseError::Incomplete)?;

        let read = match document.remove("version") {
            Some(version) => (Self::of_document(version, document)?, Origin::Current),
            None => (Self::of_legacy(text)?, Origin::Legacy),
        };

        Ok(read)
    }

    /// Parses a state file's YAML, as 1.0 wrote it or, without a `version`, as 0.x did.
    pub fn parse(text: &str) -> Result<Self, ParseError> {
        Ok(Self::read(text)?.0)
    }

    /// The state as YAML, under its format's `version`.
    pub fn to_yaml(&self) -> Result<String, YamlError> {
        yaml::to_string(&Written {
            version: VERSION,
            state: self,
        })
    }

    /// Reads a state file, as 1.0 wrote it or as 0.x did. A missing one is an empty state.
    pub fn load(path: &Path) -> Result<Self, StateError> {
        read_text(path)?.map_or_else(
            || Ok(Self::default()),
            |text| {
                Self::parse(&text).map_err(|source| StateError::Parse {
                    path: path.to_path_buf(),
                    source,
                })
            },
        )
    }

    /// Whether `seq` has been given to an event written from this file.
    pub fn is_issued(&self, seq: u64) -> bool {
        self.next_seq.is_some_and(|next_seq| seq < next_seq)
    }

    /// The last `seq` that the last wait with something to read printed, if it was for `owner`.
    pub fn last_for(&self, owner: &Process) -> Option<u64> {
        self.waited
            .as_ref()
            .filter(|waited| waited.owner.is(owner))
            .map(|waited| waited.seq)
    }

    /// This state without the buffered events up to and including `seq`, and with every
    /// failure up to it acknowledged.
    pub fn acknowledge(&self, seq: u64) -> Self {
        let buffer = self
            .buffer
            .iter()
            .filter(|entry| entry.seq > seq)
            .cloned()
            .collect();

        let failures = self
            .failures
            .iter()
            .map(|(key, failure)| (key.clone(), failure.acknowledge(seq)))
            .collect();

        Self {
            buffer,
            failures,
            ..self.clone()
        }
    }
}

/// The bytes of the state file at `path`; none for a missing one.
fn read_bytes(path: &Path) -> Result<Vec<u8>, StateError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(source) => Err(StateError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// A state file that one run saves as it goes, refusing to save over a change it didn't
/// make, such as another run's save or an edit.
#[derive(Clone, Debug)]
pub struct StateStore {
    path: PathBuf,

    /// The file's text as this run last read or wrote it, which holds its generation.
    text: String,
}

impl StateStore {
    /// Saves `state` atomically, with a fresh generation, once the file still holds, byte for
    /// byte, what this run last read or wrote.
    pub fn save(&mut self, state: &StateFile) -> Result<(), StateError> {
        let io_error = |source| StateError::Io {
            path: self.path.clone(),
            source,
        };

        if read_bytes(&self.path)? != self.text.as_bytes() {
            return Err(StateError::Conflict {
                path: self.path.clone(),
            });
        }

        let generation = files::random_hex(GENERATION_BYTES).map_err(io_error)?;

        let saved = StateFile {
            generation: Some(generation),
            ..state.clone()
        };

        let text = saved.to_yaml().map_err(|source| StateError::Parse {
            path: self.path.clone(),
            source: source.into(),
        })?;

        files::write_atomically(&self.path, &text, files::NEW_FILE_MODE).map_err(io_error)?;
        self.text = text;

        Ok(())
    }

    /// Saves `state`, read from the text 0.x wrote, in 1.0's form, having kept that text
    /// beside it, with the state file's own mode, as the umask narrows it.
    fn migrate(&mut self, state: &StateFile) -> Result<(), StateError> {
        use std::os::unix::fs::PermissionsExt;

        let kept = migration::kept_path(&self.path);

        let mode = std::fs::metadata(&self.path)
            .map(|metadata| metadata.permissions().mode())
            .map_err(|source| StateError::Io {
                path: self.path.clone(),
                source,
            })?;

        files::write_atomically(&kept, &self.text, mode).map_err(|source| StateError::Io {
            path: kept.clone(),
            source,
        })?;

        self.save(state)?;

        tracing::warn!(
            "migrated {} from botwatch 0.x, keeping 0.x's file as {}",
            self.path.display(),
            kept.display()
        );

        Ok(())
    }

    /// The store for `path`, and the state it holds. A state file 0.x wrote is migrated: saved
    /// in 1.0's form, with 0.x's file kept beside it.
    pub fn open(path: &Path) -> Result<(Self, StateFile), StateError> {
        let text = read_text(path)?;

        let (state, origin) = match &text {
            None => (StateFile::default(), Origin::Current),
            Some(text) => StateFile::read(text).map_err(|source| StateError::Parse {
                path: path.to_path_buf(),
                source,
            })?,
        };

        let mut store = Self {
            path: path.to_path_buf(),
            text: text.unwrap_or_default(),
        };

        if origin == Origin::Legacy {
            store.migrate(&state)?;
        }

        Ok((store, state))
    }
}

/// Why a run couldn't take the state file's lock.
#[derive(Debug, thiserror::Error)]
pub enum LockError {
    /// The sidecar couldn't be opened or written.
    #[error("{}", path.display())]
    Io { path: PathBuf, source: io::Error },

    /// Another run still held it after [`LOCK_WAIT`].
    #[error("another run still holds {} after {}s", path.display(), LOCK_WAIT.as_secs())]
    Held { path: PathBuf },

    /// A wait with the same owner holds it, and is to keep it.
    #[error("process {} is already waiting, for {owner}", holder.pid)]
    Waiting { holder: Process, owner: Process },
}

/// The lock sidecar beside the state file at `path`.
pub fn lock_path(path: &Path) -> PathBuf {
    files::suffixed(path, LOCK_SUFFIX)
}

/// This host's name.
fn hostname() -> String {
    let mut buffer = [0u8; 256];

    // SAFETY: the buffer is valid for its whole length, which is passed with it.
    let status = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };

    let end = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(buffer.len());

    if status == 0 {
        String::from_utf8_lossy(&buffer[..end]).into_owned()
    } else {
        String::new()
    }
}

/// What a run writes in the sidecar once it holds the lock: its host and its PID, such as
/// `laptop 4242`.
fn holder_line() -> String {
    format!("{} {}\n", hostname(), std::process::id())
}

/// What a wait writes on the sidecar's third line, as JSON.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct WaitMark {
    /// The wait itself, told apart by when it started, so that it's known for what it is
    /// wherever a laptop takes its host name from.
    holder: Process,

    /// Whom it's for, if that's known.
    owner: Option<Process>,
}

/// Who holds the lock, as its sidecar says.
#[derive(Clone, Debug, PartialEq)]
enum Holder {
    Run(i32),
    Peek(i32),
    Wait(WaitMark),
}

/// Who a run or a wait that finds the lock held is, which decides what becomes of its holder.
#[derive(Clone, Copy, Debug)]
enum Taker<'process> {
    /// A run, which ends any holder.
    Run,

    /// A wait, for `owner` if that's known, which leaves another that's for the same one
    /// alone, unless `replaces`, and has any other hand over.
    Wait {
        owner: Option<&'process Process>,
        replaces: bool,
    },
}

/// The PID on the sidecar's first line, unless it's empty, unparsable, from another host, or
/// this process's own.
fn parse_holder(sidecar: &str) -> Option<i32> {
    let first = sidecar.lines().next().unwrap_or_default().trim();
    let (host, pid) = first.rsplit_once(' ')?;
    let pid: i32 = pid.parse().ok()?;

    let is_other = pid > 0 && u32::try_from(pid).ok() != Some(std::process::id());

    (is_other && host == hostname()).then_some(pid)
}

/// Whether the sidecar's second line marks its holder as a peek.
fn is_peek(sidecar: &str) -> bool {
    sidecar.lines().nth(1) == Some(PEEK_MARK)
}

/// What a wait wrote in the sidecar, if one did.
fn parse_wait(sidecar: &str) -> Option<WaitMark> {
    let mut lines = sidecar.lines().skip(1);
    let mark = lines.next().filter(|line| *line == WAIT_MARK);

    mark.and(lines.next())
        .and_then(|line| serde_json::from_str(line).ok())
}

fn read_sidecar(file: &File) -> String {
    let mut buffer = [0u8; SIDECAR_READ];
    let read = file.read_at(&mut buffer, 0).unwrap_or(0);

    String::from_utf8_lossy(&buffer[..read]).into_owned()
}

impl Holder {
    fn pid(&self) -> i32 {
        match self {
            Self::Run(pid) | Self::Peek(pid) => *pid,
            Self::Wait(mark) => mark.holder.pid,
        }
    }

    /// The process that `sidecar` says holds the lock, if it names one. What a killed holder
    /// left there may name one that's gone, whose PID another process may have by now, which
    /// a wait's tells.
    fn parse(sidecar: &str) -> Option<Self> {
        match parse_wait(sidecar) {
            Some(mark) => Some(mark)
                .filter(|mark| !mark.holder.is_gone())
                .map(Self::Wait),
            None if is_peek(sidecar) => parse_holder(sidecar).map(Self::Peek),
            None => parse_holder(sidecar).map(Self::Run),
        }
    }
}

impl Taker<'_> {
    /// The signal that has `holder` end: for a wait taking over from another, one that says
    /// so.
    fn signal(self, holder: &Holder) -> libc::c_int {
        match (self, holder) {
            (Self::Wait { .. }, Holder::Wait(_)) => TAKE_OVER,
            _ => libc::SIGTERM,
        }
    }

    /// Fails if it's to leave `holder` alone.
    fn check(self, holder: &Holder) -> Result<(), LockError> {
        match (self, holder) {
            (
                Self::Wait {
                    owner: Some(owner),
                    replaces: false,
                },
                Holder::Wait(mark),
            ) if mark.owner.as_ref().is_some_and(|other| other.is(owner)) => {
                Err(LockError::Waiting {
                    holder: mark.holder.clone(),
                    owner: owner.clone(),
                })
            }
            _ => Ok(()),
        }
    }
}

/// Asks the lock's holder, by the PID it wrote, to end, unless `taker` is to leave it alone:
/// the first one the sidecar names, and after that only a new one that's a peek or a wait, so
/// a newer run that took the lock keeps it. Returns the PID last asked, starting from
/// `signalled`.
fn stop_holder(
    file: &File,
    signalled: Option<i32>,
    taker: Taker<'_>,
) -> Result<Option<i32>, LockError> {
    let holder = Holder::parse(&read_sidecar(file));

    if let Some(holder) = &holder {
        taker.check(holder)?;
    }

    let asked = holder.filter(|holder| match signalled {
        None => true,
        Some(previous) => holder.pid() != previous && !matches!(holder, Holder::Run(_)),
    });

    if let Some(asked) = &asked {
        // SAFETY: `kill` takes any PID and signal number; a PID that has gone fails harmlessly.
        unsafe { libc::kill(asked.pid(), taker.signal(asked)) };
    }

    Ok(asked.map(|asked| asked.pid()).or(signalled))
}

/// Whether it took the lock without waiting.
fn try_lock(file: &File) -> Result<bool, io::Error> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

/// Takes the lock at `sidecar` for `taker`, having asked its holder to end, unless it's still
/// held after `wait`.
fn wait_for_lock(
    file: &File,
    sidecar: &Path,
    wait: Duration,
    taker: Taker<'_>,
) -> Result<(), LockError> {
    let io_error = |source| LockError::Io {
        path: sidecar.to_path_buf(),
        source,
    };

    let deadline = Instant::now() + wait;
    let mut signalled = None;
    let mut is_locked = try_lock(file).map_err(io_error)?;

    while !is_locked && Instant::now() < deadline {
        signalled = stop_holder(file, signalled, taker)?;
        std::thread::sleep(LOCK_POLL);
        is_locked = try_lock(file).map_err(io_error)?;
    }

    if is_locked {
        Ok(())
    } else {
        Err(LockError::Held {
            path: sidecar.to_path_buf(),
        })
    }
}

/// The lock on a state file, an `flock` on its sidecar, which is never removed, held until
/// dropped. Its descriptor isn't inherited, so a child process can't keep it.
#[derive(Debug)]
pub struct Lock {
    file: File,

    /// What it says of its holder in the sidecar.
    text: String,
}

impl Lock {
    /// Takes the lock on the state file at `path` for `taker`, and once it has it, writes its
    /// host and PID in the sidecar, and then `mark`.
    fn take_as(path: &Path, taker: Taker<'_>, mark: &str) -> Result<Self, LockError> {
        let sidecar = lock_path(path);
        let io_error = |source| LockError::Io {
            path: sidecar.clone(),
            source,
        };

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&sidecar)
            .map_err(io_error)?;

        wait_for_lock(&file, &sidecar, LOCK_WAIT, taker)?;

        let lock = Self {
            file,
            text: format!("{}{mark}", holder_line()),
        };

        lock.own().map_err(io_error)?;

        Ok(lock)
    }

    /// Says in the sidecar who holds the lock, as it does once it's taken, and again after a
    /// [`Lock::disown`] that nothing came of.
    pub fn own(&self) -> io::Result<()> {
        self.file.set_len(0)?;
        self.file.write_all_at(self.text.as_bytes(), 0)
    }

    /// Takes the lock on the state file at `path`. The newest run wins: if another holds it,
    /// or a wait, this one sends the PID that wrote the sidecar SIGTERM, and waits up to
    /// [`LOCK_WAIT`] for it. Once it holds the lock, it writes its host and PID there.
    pub fn take(path: &Path) -> Result<Self, LockError> {
        Self::take_as(path, Taker::Run, "")
    }

    /// Takes the lock on the state file at `path` for a wait, which is for `owner`, if that's
    /// known, and says so in the sidecar, after the host and PID that a run writes. If another
    /// wait for the same owner holds it, this fails with [`LockError::Waiting`], unless it
    /// `replaces` that one. Any other is sent [`TAKE_OVER`], which this process must already be
    /// handling itself, and a run SIGTERM, as a newer run would send it.
    pub fn take_for_wait(
        path: &Path,
        owner: Option<&Process>,
        replaces: bool,
    ) -> Result<Self, LockError> {
        let holder = Process::current().map_err(|source| LockError::Io {
            path: lock_path(path),
            source,
        })?;

        let mark = WaitMark {
            holder,
            owner: owner.cloned(),
        };

        // Two processes, each of numbers and strings, always serialize.
        let mark = serde_json::to_string(&mark).unwrap_or_default();

        Self::take_as(
            path,
            Taker::Wait { owner, replaces },
            &format!("{WAIT_MARK}\n{mark}\n"),
        )
    }

    /// Clears the sidecar, before a holder that was asked to end has released the lock, so that
    /// whoever comes next waits for it, rather than leaving it to a wait that's ending. A wait
    /// that goes on as another program does so too, so that nobody signals that one before it
    /// listens.
    pub fn disown(&self) {
        let _ = self.file.set_len(0);
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Cleared as it's released, so a PID left there names a run that holds it.
        self.disown();
    }
}

/// Why a peek couldn't take the state file's lock.
#[derive(Debug, thiserror::Error)]
pub enum PeekLockError {
    /// The sidecar couldn't be opened or written.
    #[error("{}", path.display())]
    Io { path: PathBuf, source: io::Error },

    /// A run holds it.
    #[error("a run holds {}", path.display())]
    Run { path: PathBuf },

    /// Another peek holds it.
    #[error("a peek holds {}", path.display())]
    Peek { path: PathBuf },
}

/// What the lock's holder wrote in the sidecar, or `None` once this process has taken the
/// lock instead. A sidecar still empty after `wait` reads as empty.
fn wait_for_holder(file: &File, wait: Duration) -> Result<Option<String>, io::Error> {
    let deadline = Instant::now() + wait;
    let mut is_locked = try_lock(file)?;
    let mut text = if is_locked {
        String::new()
    } else {
        read_sidecar(file)
    };

    while !is_locked && text.trim().is_empty() && Instant::now() < deadline {
        std::thread::sleep(LOCK_POLL);
        is_locked = try_lock(file)?;
        text = if is_locked {
            String::new()
        } else {
            read_sidecar(file)
        };
    }

    Ok((!is_locked).then_some(text))
}

impl Lock {
    /// Takes the lock on the state file at `path` for a peek, which never signals a holder:
    /// it writes its host and PID on the sidecar's first line, as a run does, so that a newer
    /// run signals it, and `peek` on the second. A sidecar that stays empty for
    /// [`HOLDER_WAIT`] counts as a run's.
    pub fn take_for_peek(path: &Path) -> Result<Self, PeekLockError> {
        let sidecar = lock_path(path);
        let io_error = |source| PeekLockError::Io {
            path: sidecar.clone(),
            source,
        };

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&sidecar)
            .map_err(io_error)?;

        match wait_for_holder(&file, HOLDER_WAIT).map_err(io_error)? {
            Some(holder) if is_peek(&holder) => return Err(PeekLockError::Peek { path: sidecar }),
            Some(_holder) => return Err(PeekLockError::Run { path: sidecar }),
            None => {}
        }

        let lock = Self {
            file,
            text: format!("{}{PEEK_MARK}\n", holder_line()),
        };

        lock.own().map_err(io_error)?;

        Ok(lock)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde::de::DeserializeOwned;

    use crate::command;
    use crate::command::CommandState;
    use crate::file;
    use crate::file::FileState;
    use crate::gcp_iam;
    use crate::gcp_iam::IamState;
    use crate::git;
    use crate::git::GitState;
    use crate::github;
    use crate::github::GitHubState;
    use crate::pubsub;
    use crate::pubsub::PubsubState;
    use crate::slack;
    use crate::slack::state::SlackState;
    use crate::source;

    /// A state file with every field that 1.0.0 writes, in every type of source, and each
    /// value of those with a fixed set.
    const EVERY_FIELD: &str = include_str!("state/every_field.yaml");

    /// A state file as botwatch 1.0 writes it.
    const STATE: &str = r#"version: 1
sources:
  file:/home/me/session.jsonl:
    type: file
    offset: 1834
    device: 16777232
    inode: 48213307
    start_hash: 3b5d3c7d207e37dc
    end_hash: 9e1b4c6f0e2a7d55
    rewinds: 0
  command:ci-status:
    type: command
    command: 5d1f1c1a9b2e3f40
    output: e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
    changes: 2
active:
  file:/home/me/session.jsonl:
    at: 2026-08-01T16:00:00.123Z
  command:ci-status:
    at: 2026-08-01T15:00:00.000Z
    reported: 2026-08-02T15:00:00.000Z
buffer:
- seq: 1785600200041
  source: file:/home/me/session.jsonl
  replayed: true
  event:
    type: file.record_appended
    id: 0:1702
    time: 2026-08-01T16:00:00.120Z
    offset: 1702
    record:
      type: assistant
next_seq: 1785600200042
generation: 0a1b2c3d4e5f6071
"#;

    /// A state file as botwatch 0.x writes it, with plain scalars that YAML 1.2 reads as
    /// floats: a command id and a generation.
    const ZERO_X_STATE: &str = r#"sources:
  command:ids:
    type: command
    command: 91aceb2e2ced1343
    ids:
    - 2e5
    - a1
    changes: 1
buffer:
- seq: 1785600200041
  source: command:ids
  event:
    type: command.record
    id: 1:2e5
    time: '2026-08-01T16:00:00.120Z'
    record:
      id: 2e5
next_seq: 1785600200042
generation: 1234567812345e67
"#;

    #[test]
    fn parse_reads_a_state_file_1_0_wrote() {
        let state = StateFile::parse(STATE).unwrap();

        assert_eq!(state.sources["command:ci-status"]["changes"], 2);
        assert_eq!(state.buffer[0].event["id"], "0:1702");
        assert!(state.buffer[0].replayed);
        assert_eq!(state.next_seq, Some(1_785_600_200_042));
        assert_eq!(state.generation.as_deref(), Some("0a1b2c3d4e5f6071"));
    }

    #[test]
    fn parse_reads_a_state_file_0x_wrote_by_yaml_1_1() {
        let state = StateFile::parse(ZERO_X_STATE).unwrap();

        assert_eq!(state.sources["command:ids"]["ids"][0], "2e5");
        assert_eq!(state.buffer[0].event["record"]["id"], "2e5");
        assert_eq!(state.generation.as_deref(), Some("1234567812345e67"));
    }

    #[test]
    fn parse_refuses_a_version_it_doesnt_read() {
        let later = StateFile::parse("version: 2\nsources: {}\n");

        assert!(matches!(later, Err(ParseError::Version(version)) if version == 2));
    }

    /// So that going back to this version works, whatever a later one has added.
    #[test]
    fn parse_ignores_what_a_later_version_has_added() {
        let known = serde_json::json!({
            "version": 1,
            "sources": {},
            "active": {"file:/home/me/a.jsonl": {"at": "2026-08-01T16:00:00.123Z"}},
            "failures": {"file:/home/me/a.jsonl": {"unconnected": true}},
            "buffer": [{"seq": 41, "source": "file:/home/me/a.jsonl", "event": {"type": "a"}}],
            "next_seq": 42,
            "waited": {"seq": 41, "owner": {"pid": 7, "started": "then", "name": "agent"}},
            "generation": "0a1b2c3d4e5f6071",
        });

        let mut later = known.clone();
        for place in [
            "",
            "/active/file:~1home~1me~1a.jsonl",
            "/failures/file:~1home~1me~1a.jsonl",
            "/buffer/0",
            "/waited",
            "/waited/owner",
        ] {
            later.pointer_mut(place).unwrap()["added_later"] = serde_json::json!({"n": 1});
        }

        assert_eq!(
            StateFile::parse(&later.to_string()).unwrap(),
            StateFile::parse(&known.to_string()).unwrap()
        );
    }

    /// Without a `version`, it could be anything, and a run would replace it.
    #[test]
    fn parse_refuses_a_file_that_isnt_a_state_file() {
        for text in ["name: my-project\n", "sources: {}\nname: my-project\n"] {
            let read = StateFile::parse(text);

            assert!(
                matches!(read, Err(ParseError::Migration(_))),
                "{text:?}: {read:?}"
            );
        }
    }

    /// `stored`, a source's state, as a source of its type reads it and then saves it.
    fn save_again(stored: &Value) -> Value {
        fn save<S: DeserializeOwned + Serialize>(kind: &str, stored: &Value) -> Value {
            let state: Option<S> = source::untag_state(kind, Some(stored)).unwrap();

            serde_json::to_value(state.unwrap()).unwrap()
        }

        match stored["type"].as_str().unwrap() {
            kind @ command::TYPE => save::<CommandState>(kind, stored),
            kind @ file::TYPE => save::<FileState>(kind, stored),
            kind @ gcp_iam::TYPE => save::<IamState>(kind, stored),
            kind @ git::TYPE => save::<GitState>(kind, stored),
            kind @ github::TYPE => save::<GitHubState>(kind, stored),
            kind @ pubsub::TYPE => save::<PubsubState>(kind, stored),
            kind @ slack::TYPE => save::<SlackState>(kind, stored),
            kind => panic!("no such type: {kind}"),
        }
    }

    /// The path of each field in `before`, which is at `path`, that `after` lacks or has with
    /// another value.
    fn find_lost(path: &str, before: &Value, after: &Value) -> Vec<String> {
        match (before, after) {
            (Value::Object(before), Value::Object(after)) => before
                .iter()
                .flat_map(|(name, before)| {
                    let path = format!("{path}/{name}");

                    match after.get(name) {
                        Some(after) => find_lost(&path, before, after),
                        None => vec![path],
                    }
                })
                .collect(),
            (Value::Array(before), Value::Array(after)) if before.len() == after.len() => before
                .iter()
                .zip(after)
                .enumerate()
                .flat_map(|(index, (before, after))| {
                    find_lost(&format!("{path}/{index}"), before, after)
                })
                .collect(),
            (before, after) if before == after => Vec::new(),
            (_before, _after) => vec![path.to_owned()],
        }
    }

    /// So that going back to 1.0.0 works. A later version that has to write one of these in
    /// another way, or leave it out, raises [`VERSION`].
    #[test]
    fn every_field_of_1_0_0_is_still_written_as_it_was() {
        let before: Value = yaml::parse(EVERY_FIELD).unwrap();
        let file = StateFile::parse(EVERY_FIELD).unwrap();
        let after: Value = yaml::parse(&file.to_yaml().unwrap()).unwrap();

        let mut lost = find_lost("", &before, &after);

        for (key, stored) in &file.sources {
            let mut saved = save_again(stored);
            saved["type"] = stored["type"].clone();

            lost.extend(find_lost(key, stored, &saved));
        }

        assert_eq!(lost, Vec::<String>::new());
    }

    #[test]
    fn to_yaml_writes_the_version_first_and_reads_back_the_same() {
        let state = StateFile::parse(ZERO_X_STATE).unwrap();

        let text = state.to_yaml().unwrap();
        let reparsed = StateFile::parse(&text).unwrap();

        assert!(text.starts_with("version: 1\n"), "{text}");
        assert_eq!(reparsed, state);
    }

    #[test]
    fn a_missing_file_is_an_empty_state() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.yaml");

        let loaded = StateFile::load(&path).unwrap();
        let (_store, opened) = StateStore::open(&path).unwrap();

        assert_eq!(loaded, StateFile::default());
        assert_eq!(opened, StateFile::default());
    }

    #[test]
    fn a_file_that_holds_nothing_is_refused_and_left_alone() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.yaml");

        for text in ["", "\n", "# Nothing but a comment.\n", "---\n"] {
            std::fs::write(&path, text).unwrap();

            let loaded = StateFile::load(&path).unwrap_err();
            let opened = StateStore::open(&path).unwrap_err();

            for error in [loaded, opened] {
                let is_incomplete = matches!(
                    error,
                    StateError::Parse {
                        source: ParseError::Incomplete,
                        ..
                    }
                );
                assert!(is_incomplete, "{text:?}: {error:?}");
            }

            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn a_file_cut_short_anywhere_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.yaml");
        let (mut store, _new) = StateStore::open(&path).unwrap();
        store.save(&StateFile::parse(STATE).unwrap()).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        let whole = written.trim_end();

        let read: Vec<&str> = (0..whole.len())
            .filter_map(|length| whole.get(..length))
            .filter(|cut| StateFile::parse(cut).is_ok())
            .collect();

        assert!(StateFile::parse(whole).is_ok());
        assert_eq!(read, Vec::<&str>::new());
    }

    #[test]
    fn parse_reads_a_0x_file_without_a_generation_but_none_cut_short_within_it() {
        let (without_generation, _generation) = ZERO_X_STATE.split_once("generation:").unwrap();
        let cut = ZERO_X_STATE.trim_end().strip_suffix("67").unwrap();

        assert!(StateFile::parse(without_generation).is_ok());
        assert!(matches!(StateFile::parse(cut), Err(ParseError::Incomplete)));
    }

    #[test]
    fn open_migrates_a_state_file_0x_wrote_keeping_it_beside() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.yaml");
        std::fs::write(&path, ZERO_X_STATE).unwrap();

        let kept_path = directory.path().join("state.yaml.0x");

        let (mut store, state) = StateStore::open(&path).unwrap();
        let migrated = std::fs::read_to_string(&path).unwrap();
        let kept = std::fs::read_to_string(&kept_path).unwrap();
        let saved = store.save(&state);
        let (_reopened, reread) = StateStore::open(&path).unwrap();
        let kept_after = std::fs::read_to_string(&kept_path).unwrap();

        assert!(migrated.starts_with("version: 1\n"), "{migrated}");
        assert_eq!(kept, ZERO_X_STATE);
        assert_eq!(kept_after, ZERO_X_STATE);
        assert!(saved.is_ok());
        assert_eq!(reread.sources, state.sources);
        assert_eq!(reread.buffer, state.buffer);
        assert_eq!(reread.next_seq, state.next_seq);
    }

    #[test]
    fn open_keeps_a_state_file_0x_wrote_with_its_own_mode() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.yaml");
        std::fs::write(&path, ZERO_X_STATE).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        StateStore::open(&path).unwrap();
        let kept = std::fs::metadata(directory.path().join("state.yaml.0x")).unwrap();

        assert_eq!(kept.permissions().mode() & 0o777 & !0o600, 0);
    }

    #[test]
    fn load_leaves_a_state_file_0x_wrote_as_it_is() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.yaml");
        std::fs::write(&path, ZERO_X_STATE).unwrap();

        let state = StateFile::load(&path).unwrap();

        assert_eq!(state.next_seq, Some(1_785_600_200_042));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), ZERO_X_STATE);
        assert!(!directory.path().join("state.yaml.0x").exists());
    }

    #[test]
    fn acknowledge_drops_up_to_and_including_seq() {
        let state = StateFile::parse(STATE).unwrap();

        let acknowledged = state.acknowledge(1_785_600_200_041);

        assert!(acknowledged.buffer.is_empty());
        assert!(state.is_issued(1_785_600_200_041));
        assert!(!state.is_issued(1_785_600_200_042));
    }

    #[test]
    fn save_refuses_after_another_run_saved() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.yaml");
        let (mut first, _) = StateStore::open(&path).unwrap();
        let (mut second, _) = StateStore::open(&path).unwrap();

        first.save(&StateFile::default()).unwrap();
        let refused = second.save(&StateFile::default());

        assert!(matches!(refused, Err(StateError::Conflict { .. })));
        assert!(first.save(&StateFile::default()).is_ok());
    }

    #[test]
    fn save_reports_an_unreadable_file_as_itself_not_as_another_runs_save() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.yaml");
        let (mut store, _) = StateStore::open(&path).unwrap();
        std::fs::create_dir(&path).unwrap();

        let refused = store.save(&StateFile::default());

        assert!(matches!(refused, Err(StateError::Io { .. })));
    }

    #[test]
    fn take_writes_the_holder_and_clears_it_on_drop() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.yaml");

        let lock = Lock::take(&path).unwrap();
        let held = std::fs::read_to_string(lock_path(&path)).unwrap();
        drop(lock);
        let released = std::fs::read_to_string(lock_path(&path)).unwrap();

        assert_eq!(held, holder_line());
        assert_eq!(released, "");
    }

    #[test]
    fn take_for_peek_marks_the_sidecar_and_refuses_a_held_lock() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.yaml");

        let peek = Lock::take_for_peek(&path).unwrap();
        let marked = std::fs::read_to_string(lock_path(&path)).unwrap();
        let second = Lock::take_for_peek(&path);
        drop(peek);
        let run = Lock::take(&path).unwrap();
        let during_run = Lock::take_for_peek(&path);
        drop(run);

        assert_eq!(marked, format!("{}peek\n", holder_line()));
        assert!(matches!(second, Err(PeekLockError::Peek { .. })));
        assert!(matches!(during_run, Err(PeekLockError::Run { .. })));
    }

    /// A process that has gone, or that another may have the PID of.
    fn gone() -> Process {
        Process {
            pid: i32::try_from(std::process::id()).unwrap(),
            started: "1785600000.000200".to_owned(),
            name: "claude".to_owned(),
        }
    }

    #[test]
    fn take_for_wait_names_itself_and_its_owner_after_what_a_run_writes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.yaml");

        let lock = Lock::take_for_wait(&path, Some(&gone()), false).unwrap();
        let held = std::fs::read_to_string(lock_path(&path)).unwrap();
        lock.disown();
        let disowned = std::fs::read_to_string(lock_path(&path)).unwrap();

        let mark = WaitMark {
            holder: Process::current().unwrap(),
            owner: Some(gone()),
        };

        assert!(
            held.starts_with(&format!("{}wait\n", holder_line())),
            "{held}"
        );
        assert_eq!(Holder::parse(&held), Some(Holder::Wait(mark)));
        assert_eq!(disowned, "");
    }

    #[test]
    fn take_for_wait_leaves_a_wait_for_the_same_owner_alone() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.yaml");
        let agent = Process::current().unwrap();

        let first = Lock::take_for_wait(&path, Some(&agent), false).unwrap();
        let before = std::fs::read_to_string(lock_path(&path)).unwrap();
        let second = Lock::take_for_wait(&path, Some(&agent), false);
        let after = std::fs::read_to_string(lock_path(&path)).unwrap();
        drop(first);

        assert!(
            matches!(second, Err(LockError::Waiting { owner, .. }) if owner == agent),
            "{after}"
        );
        assert_eq!(after, before);
    }

    #[test]
    fn check_leaves_only_a_wait_for_the_same_owner_alone() {
        let agent = Process::current().unwrap();
        let other = gone();
        let held_for = |owner: Option<Process>| {
            Holder::Wait(WaitMark {
                holder: agent.clone(),
                owner,
            })
        };
        let wait = |owner, replaces| Taker::Wait { owner, replaces };

        let is_left = |taker: Taker<'_>, holder: &Holder| taker.check(holder).is_err();
        let its_own = held_for(Some(agent.clone()));

        assert!(is_left(wait(Some(&agent), false), &its_own));
        assert!(!is_left(wait(Some(&agent), true), &its_own));
        assert!(!is_left(wait(Some(&other), false), &its_own));
        assert!(!is_left(wait(None, false), &its_own));
        assert!(!is_left(wait(None, false), &held_for(None)));
        assert!(!is_left(wait(Some(&agent), false), &held_for(None)));
        assert!(!is_left(wait(Some(&agent), false), &Holder::Run(4242)));
        assert!(!is_left(Taker::Run, &its_own));
    }

    #[test]
    fn parse_finds_a_wait_wherever_it_says_it_runs_unless_its_gone() {
        let write = |holder: &Process| {
            let mark = WaitMark {
                holder: holder.clone(),
                owner: None,
            };
            let mark = serde_json::to_string(&mark).unwrap();

            format!("elsewhere.example.com {}\nwait\n{mark}\n", holder.pid)
        };
        let running = Process::current().unwrap();

        let moved = Holder::parse(&write(&running));
        let stale = Holder::parse(&write(&gone()).replace("elsewhere.example.com", &hostname()));

        assert!(
            matches!(moved, Some(Holder::Wait(mark)) if mark.holder == running),
            "a laptop's host name changes with its network"
        );
        assert_eq!(stale, None);
    }

    #[test]
    fn state_files_without_a_wait_say_nothing_of_one() {
        let state = StateFile::parse(STATE).unwrap();

        let waited = StateFile {
            waited: Some(Waited {
                seq: 1_785_600_200_041,
                owner: gone(),
            }),
            ..state.clone()
        };
        let reread = StateFile::parse(&waited.to_yaml().unwrap()).unwrap();

        assert!(!state.to_yaml().unwrap().contains("waited"));
        assert_eq!(reread, waited);
        assert_eq!(waited.acknowledge(1_785_600_200_041).waited, waited.waited);
    }

    #[test]
    fn parse_holder_ignores_its_own_pid_and_other_hosts() {
        let own = format!("{} {}\n", hostname(), std::process::id());
        let other_host = "elsewhere.example.com 4242\n";
        let other = format!("{} 4242\npeek\n", hostname());

        assert_eq!(parse_holder(&own), None);
        assert_eq!(parse_holder(other_host), None);
        assert_eq!(parse_holder(&other), Some(4242));
        assert!(is_peek(&other));
    }
}
