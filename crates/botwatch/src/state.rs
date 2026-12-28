//! The state file: how far each source has got, when each was last active, which are broken,
//! and the events written but not yet acknowledged, kept between runs, under the `version` of its format; the
//! store that saves it once the file is unchanged since the run last read or wrote it, and
//! migrates a file 0.x wrote; and the lock on it that one run holds.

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
use crate::quiet::Activity;
use crate::yaml;
use crate::yaml::YamlError;

/// How long a run waits for the run it has signalled to release the lock, which covers a
/// closing run's acknowledgements.
pub const LOCK_WAIT: Duration = Duration::from_secs(10);

/// How often a waiting run tries the lock again.
const LOCK_POLL: Duration = Duration::from_millis(20);

/// How much of the sidecar a run reads for its holder.
const SIDECAR_READ: usize = 512;

/// How many random bytes a generation has.
const GENERATION_BYTES: usize = 8;

/// How long a peek that finds the lock held with an empty sidecar reads it again, since the
/// holder may not have written it yet.
pub const HOLDER_WAIT: Duration = Duration::from_secs(1);

/// The sidecar's second line while a peek holds the lock.
const PEEK_MARK: &str = "peek";

/// What the lock sidecar's name is: the state file's, then this.
const LOCK_SUFFIX: &str = ".lock";

/// The `version` of the format a state file 1.0 writes is in, written first. A file 0.x wrote
/// has none.
const VERSION: u64 = 1;

fn is_false(value: &bool) -> bool {
    !value
}

/// An event written and not yet acknowledged.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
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

/// What a run hands the next: each configured source's latest state, when each was last
/// active, which are broken, and every event written and not yet acknowledged.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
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

    /// Random, and fresh with each save, so that a run can tell whether another has saved the
    /// file since it last read or wrote it.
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
    /// 1.0, or none yet, for a missing or empty file.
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

    /// Its `version` is one this botwatch doesn't read, such as a later one's.
    #[error("a state file of version {0}, which this botwatch doesn't read")]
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

/// The text of the state file at `path`; empty for a missing one.
fn read_text(path: &Path) -> Result<String, StateError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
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

        Ok(serde_json::from_value(Value::Object(document)).map_err(YamlError::from)?)
    }

    /// The state a state file's YAML holds, and which botwatch wrote it: 1.0, under its
    /// `version`, or 0.x, without one, read for migration. An empty document is an empty
    /// state.
    fn read(text: &str) -> Result<(Self, Origin), ParseError> {
        let document: Option<Map<String, Value>> = yaml::from_str(text)?;

        let read = match document {
            None => (Self::default(), Origin::Current),
            Some(mut document) => match document.remove("version") {
                Some(version) => (Self::of_document(version, document)?, Origin::Current),
                None => (migration::read(text)?, Origin::Legacy),
            },
        };

        Ok(read)
    }

    /// Parses a state file's YAML, as 1.0 wrote it or, without a `version`, as 0.x did. An
    /// empty document is an empty state.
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
        Self::parse(&read_text(path)?).map_err(|source| StateError::Parse {
            path: path.to_path_buf(),
            source,
        })
    }

    /// Whether `seq` has been given to an event written from this file.
    pub fn is_issued(&self, seq: u64) -> bool {
        self.next_seq.is_some_and(|next_seq| seq < next_seq)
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

        let (state, origin) = StateFile::read(&text).map_err(|source| StateError::Parse {
            path: path.to_path_buf(),
            source,
        })?;

        let mut store = Self {
            path: path.to_path_buf(),
            text,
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

fn read_sidecar(file: &File) -> String {
    let mut buffer = [0u8; SIDECAR_READ];
    let read = file.read_at(&mut buffer, 0).unwrap_or(0);

    String::from_utf8_lossy(&buffer[..read]).into_owned()
}

/// Asks the lock's holder, by the PID it wrote, to end: the first one the sidecar names, and
/// after that only a new one that's a peek, so a newer run that took the lock keeps it.
/// Returns the PID last asked, starting from `signalled`.
fn stop_holder(file: &File, signalled: Option<i32>) -> Option<i32> {
    let sidecar = read_sidecar(file);
    let pid = parse_holder(&sidecar);

    let asked = match signalled {
        None => pid,
        Some(previous) => pid.filter(|pid| *pid != previous && is_peek(&sidecar)),
    };

    if let Some(asked) = asked {
        // SAFETY: `kill` takes any PID and signal number; a PID that has gone fails harmlessly.
        unsafe { libc::kill(asked, libc::SIGTERM) };
    }

    asked.or(signalled)
}

/// Whether it took the lock without waiting.
fn try_lock(file: &File) -> Result<bool, io::Error> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

/// Whether it took the lock within `wait`, having asked its holder to end.
fn wait_for_lock(file: &File, wait: Duration) -> Result<bool, io::Error> {
    let deadline = Instant::now() + wait;
    let mut signalled = stop_holder(file, None);
    let mut is_locked = try_lock(file)?;

    while !is_locked && Instant::now() < deadline {
        std::thread::sleep(LOCK_POLL);
        signalled = stop_holder(file, signalled);
        is_locked = try_lock(file)?;
    }

    Ok(is_locked)
}

/// The lock on a state file, an `flock` on its sidecar, which is never removed, held until
/// dropped. Its descriptor isn't inherited, so a child process can't keep it.
#[derive(Debug)]
pub struct Lock {
    file: File,
}

impl Lock {
    /// Takes the lock on the state file at `path`. The newest run wins: if another holds it,
    /// this one sends the PID that run wrote in the sidecar SIGTERM, and waits up to
    /// [`LOCK_WAIT`] for it. Once it holds the lock, it writes its host and PID there.
    pub fn take(path: &Path) -> Result<Self, LockError> {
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

        let is_locked = try_lock(&file).map_err(io_error)?
            || wait_for_lock(&file, LOCK_WAIT).map_err(io_error)?;

        if !is_locked {
            return Err(LockError::Held { path: sidecar });
        }

        file.set_len(0).map_err(io_error)?;
        file.write_at(holder_line().as_bytes(), 0)
            .map_err(io_error)?;

        Ok(Self { file })
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Cleared as it's released, so a PID left there names a run that holds it.
        let _ = self.file.set_len(0);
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

        let line = format!("{}{PEEK_MARK}\n", holder_line());
        file.set_len(0).map_err(io_error)?;
        file.write_at(line.as_bytes(), 0).map_err(io_error)?;

        Ok(Self { file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn to_yaml_writes_the_version_first_and_reads_back_the_same() {
        let state = StateFile::parse(ZERO_X_STATE).unwrap();

        let text = state.to_yaml().unwrap();
        let reparsed = StateFile::parse(&text).unwrap();

        assert!(text.starts_with("version: 1\n"), "{text}");
        assert_eq!(reparsed, state);
    }

    #[test]
    fn parse_takes_an_empty_document_as_an_empty_state() {
        assert_eq!(StateFile::parse("").unwrap(), StateFile::default());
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
