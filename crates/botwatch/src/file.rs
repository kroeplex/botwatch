//! The file source: the records appended to a JSON-lines file, read by a poller that follows
//! the file across replacements and truncations.

use std::fs::File;
use std::fs::Metadata;
use std::fs::OpenOptions;
use std::io;
use std::num::NonZeroU64;
use std::os::unix::fs::FileExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Arc;
use std::time::Duration;

use blake2::Blake2bVar;
use blake2::digest::Update as _;
use blake2::digest::VariableOutput;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::config::ConfigError;
use crate::config::SourceConfig;
use crate::delay::Delay;
use crate::delay::Held;
use crate::driver::Driver;
use crate::driver::Pacing;
use crate::driver::PollError;
use crate::driver::Polled;
use crate::driver::Poller;
use crate::duration::Span;
use crate::filter::FieldPath;
use crate::filter::Filter;
use crate::filter::IncludeRule;
use crate::filter::Object;
use crate::registry::Built;
use crate::registry::Configs;
use crate::registry::Policy;
use crate::registry::SourceType;
use crate::registry::Stored;
use crate::registry::Watched;
use crate::service::Needs;
use crate::service::Services;
use crate::settings;
use crate::settings::InvalidSetting;
use crate::settings::LocalPath;
use crate::source;
use crate::source::BoxSource;
use crate::source::Next;
use crate::source::Source;
use crate::source::SourceError;
use crate::source::Step;
use crate::time::Time;

/// The source type, as a config's `type` and a state's.
pub const TYPE: &str = "file";

/// How often a source polls unless it sets its own `poll_interval`.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// The longest line read, in bytes, without its newline: 1 MiB.
pub const DEFAULT_MAX_LINE: u64 = 1 << 20;

/// The most one poll reads, in bytes, so a large backlog takes several.
const MAX_READ: u64 = 8 << 20;

/// How many bytes each of a state's two hashes covers, at most.
const HASHED: u64 = 64;

/// The size of a hash, in bytes.
const HASH_SIZE: usize = 8;

/// How often, at most, the source saves progress past records that don't match.
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(60);

/// Why a file source failed.
#[derive(Debug, thiserror::Error)]
pub enum FileError {
    /// The path names something other than a regular file, such as a directory or a FIFO.
    #[error("not a regular file: {0}")]
    NotRegularFile(String),

    /// Reading the file failed.
    #[error("reading {path}: {error}")]
    Io {
        /// The file's path.
        path: String,

        /// What failed.
        error: io::Error,
    },

    /// The thread reading the file ended without an answer.
    #[error("reading {path}: {error}")]
    Join {
        /// The file's path.
        path: String,

        /// How the thread ended.
        error: tokio::task::JoinError,
    },
}

/// Settings for every file source.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileDefaults {
    /// The poll interval of each source that doesn't set its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval: Option<Span>,

    /// The delay of each source that doesn't set its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<Span>,

    /// The `quiet_after` of each source that doesn't set its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_after: Option<Span>,
}

impl FileDefaults {
    /// The defaults a config gives every file source, read from `written`, as the config
    /// writes them, or none without it.
    pub fn read(written: Option<&Value>) -> Result<Self, ConfigError> {
        let defaults: Option<Self> = written
            .map(|written| serde_json::from_value(written.clone()))
            .transpose()?;

        Ok(defaults.unwrap_or_default())
    }
}

/// Why a file was read again from its beginning.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RewindReason {
    /// Another file, or one that reappeared.
    Replaced,

    /// The same file, shrunk or rewritten before the source's offset.
    Truncated,
}

/// A rewind found and not yet reported.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PendingRewind {
    pub reason: RewindReason,

    /// When the source found it.
    pub time: Time,
}

/// How far a file source has got: an offset in one file, and enough of that file to tell
/// whether it has since been replaced or truncated.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileState {
    /// The byte after the last line reported or skipped. One inside a line, such as a
    /// `start_after`, moves to the next line.
    #[serde(default)]
    pub offset: u64,

    /// The file's device, until the source has seen it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<u64>,

    /// The file's inode, until the source has seen it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inode: Option<u64>,

    /// A hash of up to 64 bytes at the file's start, up to `offset`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_hash: Option<String>,

    /// A hash of up to 64 bytes just before `offset`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_hash: Option<String>,

    /// How many rewinds the source has found, which numbers each record's `id`, so that no
    /// `id` repeats across them.
    #[serde(default)]
    pub rewinds: u64,

    /// The last rewind found, until it's reported, just before the next record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_rewind: Option<PendingRewind>,

    /// When the source first found the records it's holding back, under its `delay`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_since: Option<Time>,
}

impl FileState {
    /// Where the source is up to, for people.
    pub fn describe(&self) -> String {
        let noun = if self.rewinds == 1 {
            "rewind"
        } else {
            "rewinds"
        };

        let rewinds = if self.rewinds == 0 {
            String::new()
        } else {
            format!(", {} {noun}", self.rewinds)
        };

        let held = self.held_since.map_or(String::new(), |since| {
            format!(", holding since {} UTC", since.to_seconds_text())
        });

        format!("at byte {}{rewinds}{held}", self.offset)
    }

    /// The state after finding a rewind at `now`: from the file's beginning, counting it.
    fn rewound(&self, reason: RewindReason, now: Time) -> Self {
        Self {
            rewinds: self.rewinds + 1,
            pending_rewind: Some(PendingRewind { reason, time: now }),
            ..Self::default()
        }
    }
}

impl Held for FileState {
    fn held_since(&self) -> Option<Time> {
        self.held_since
    }

    fn with_held_since(self, held_since: Option<Time>) -> Self {
        Self { held_since, ..self }
    }
}

/// A file source's events.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum FileEvent {
    /// A record was appended to the file. Its `id` is `<rewinds>:<offset>`, and its `time` is
    /// when the source read it.
    #[serde(rename = "file.record_appended")]
    RecordAppended {
        id: String,
        time: Time,

        /// The byte where its line starts.
        offset: u64,

        /// The parsed object, cut to the source's `fields`, if it has any.
        record: Object,
    },

    /// The file was replaced or truncated, and the source read it again from its beginning.
    /// It goes out just before the next record reported. Its `id` is `rewound:<rewinds>`, and
    /// its `time` is when the source found it.
    #[serde(rename = "file.rewound")]
    Rewound {
        id: String,
        time: Time,
        reason: RewindReason,
    },
}

/// Watches the records appended to a JSON-lines file.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    pub path: LocalPath,

    /// The records to report: those matching any of these rules, or every record without
    /// any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include: Option<Vec<IncludeRule>>,

    /// The field paths to keep in each record reported, each nested as it was; `None` keeps
    /// the whole record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<Vec<FieldPath>>,

    /// The longest line read, in bytes; longer ones are skipped with a warning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_line: Option<NonZeroU64>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval: Option<Span>,

    /// How long after it finds a record it reports, with those found meanwhile; `0s` reports
    /// each poll's at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<Span>,

    /// How long it can go without events before it's reported as `botwatch.source_quiet`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_after: Option<Span>,

    /// Where the source starts while it has no saved state: at this byte offset, or at the
    /// next line if it's inside one. Without it, the source starts at the end of the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_after: Option<u64>,
}

/// What a poll reads by.
#[derive(Debug)]
struct Settings {
    path: String,
    filter: Filter,
    max_line: u64,
}

/// A line read in part, which has no newline yet, kept in memory so that the next poll reads
/// on from where this one stopped.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Scan {
    /// Where the line starts.
    offset: u64,

    /// How much of it has been read.
    length: u64,

    /// What has been read of it, or `None` once it's longer than the longest line read.
    data: Option<Vec<u8>>,

    /// Whether it's skipped without a warning, since it started before the source's offset.
    is_skipped: bool,
}

impl Scan {
    /// A scan of the line starting at `offset`.
    fn at(offset: u64) -> Self {
        Self {
            offset,
            length: 0,
            data: Some(Vec::new()),
            is_skipped: false,
        }
    }
}

/// What one poll of the file read.
#[derive(Debug)]
struct Read {
    /// How far the source has read, without `held_since`.
    state: FileState,

    scan: Option<Scan>,

    /// The records found, after any rewind found.
    records: Vec<FileEvent>,

    /// Whether it found a rewind, which loses the records held from before it.
    is_rewound: bool,
}

fn io_error(path: &str, error: io::Error) -> FileError {
    FileError::Io {
        path: path.to_owned(),
        error,
    }
}

/// Up to `length` bytes of `file` from `position`, fewer at its end.
fn read_at(file: &File, length: u64, position: u64) -> io::Result<Vec<u8>> {
    let mut data = vec![0; usize::try_from(length).unwrap_or(usize::MAX)];
    let mut filled = 0;

    while filled < data.len() {
        let read = file.read_at(&mut data[filled..], position + filled as u64)?;

        if read == 0 {
            break;
        }

        filled += read;
    }

    data.truncate(filled);

    Ok(data)
}

/// The blake2b hash of `data`, 8 bytes, as hex.
fn hash(data: &[u8]) -> String {
    // Blake2b's output is 1 to 64 bytes, so 8 is always a valid size, and finishing into a
    // buffer of exactly that size can't fail.
    let mut hasher = Blake2bVar::new(HASH_SIZE).expect("8 bytes is a blake2b output size");
    hasher.update(data);

    let mut digest = [0; HASH_SIZE];
    hasher
        .finalize_variable(&mut digest)
        .expect("the buffer is the hasher's output size");

    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The hashes of up to 64 bytes at the file's start, and before `offset`, both up to
/// `offset`.
fn hash_ends(file: &File, offset: u64) -> io::Result<(String, String)> {
    let start = read_at(file, offset.min(HASHED), 0)?;
    let end_start = offset.saturating_sub(HASHED);
    let end = read_at(file, offset - end_start, end_start)?;

    Ok((hash(&start), hash(&end)))
}

/// Whether the hashed bytes before `state`'s offset differ from those it saved, if it saved
/// any.
fn are_hashes_changed(file: &File, state: &FileState) -> io::Result<bool> {
    let saved = state.start_hash.clone().zip(state.end_hash.clone());

    let is_changed = match saved {
        Some(saved) => hash_ends(file, state.offset)? != saved,
        None => false,
    };

    Ok(is_changed)
}

/// Whether the file was replaced or truncated since `state` was read from it. One not yet
/// seen counts as truncated only if it's shorter than the offset.
fn find_rewind(
    file: &File,
    metadata: &Metadata,
    state: &FileState,
) -> io::Result<Option<RewindReason>> {
    let is_replaced = state.device.is_some()
        && (Some(metadata.dev()), Some(metadata.ino())) != (state.device, state.inode);

    let reason = if is_replaced {
        Some(RewindReason::Replaced)
    } else if metadata.len() < state.offset || are_hashes_changed(file, state)? {
        Some(RewindReason::Truncated)
    } else {
        None
    };

    Ok(reason)
}

/// A scan from `offset`, which skips the rest of a line that `offset` is inside.
fn start_scan(file: &File, offset: u64) -> io::Result<Scan> {
    let before = if offset == 0 {
        vec![b'\n']
    } else {
        read_at(file, 1, offset - 1)?
    };

    Ok(Scan {
        is_skipped: before != b"\n",
        ..Scan::at(offset)
    })
}

/// The event for a complete line, if it holds a record that's included, or `None`, with a
/// warning, for a line that isn't a JSON object or can't be parsed.
fn to_event(
    settings: &Settings,
    state: &FileState,
    offset: u64,
    line: &[u8],
    now: Time,
) -> Option<FileEvent> {
    let parsed = match serde_json::from_slice::<Value>(line) {
        Ok(Value::Object(record)) => Ok(record),
        Ok(_) => Err("not a JSON object".to_owned()),
        Err(error) => Err(error.to_string()),
    };

    match parsed {
        Ok(record) => settings
            .filter
            .select(&record)
            .map(|record| FileEvent::RecordAppended {
                id: format!("{}:{offset}", state.rewinds),
                time: now,
                offset,
                record,
            }),
        Err(error) => {
            tracing::warn!(
                "{}: skipped the line at byte {offset}: {error}",
                settings.path
            );

            None
        }
    }
}

/// Reads on from `scan`, up to [`MAX_READ`], returning where the line after the last
/// complete one starts, and the records found.
fn read_lines(
    settings: &Settings,
    file: &File,
    state: &FileState,
    mut scan: Scan,
    size: u64,
    now: Time,
) -> io::Result<(Scan, Vec<FileEvent>)> {
    let position = scan.offset + scan.length;
    let data = read_at(file, MAX_READ.min(size.saturating_sub(position)), position)?;
    let mut records = Vec::new();
    let mut start = 0;

    while let Some(found) = data[start..].iter().position(|byte| *byte == b'\n') {
        let end = start + found;
        let length = scan.length + found as u64;

        if scan.is_skipped {
            // The rest of a line the offset was inside: not a record.
        } else if let Some(prefix) = scan.data.as_ref().filter(|_| length <= settings.max_line) {
            let line = [prefix.as_slice(), &data[start..end]].concat();

            records.extend(to_event(settings, state, scan.offset, &line, now));
        } else {
            tracing::warn!(
                "{}: skipped the line at byte {}: {length} bytes, more than {}",
                settings.path,
                scan.offset,
                settings.max_line,
            );
        }

        scan = Scan::at(position + end as u64 + 1);
        start = end + 1;
    }

    let rest = &data[start..];
    let length = scan.length + rest.len() as u64;
    let is_kept = !scan.is_skipped && length <= settings.max_line;

    let data = scan
        .data
        .filter(|_| is_kept)
        .map(|prefix| [prefix.as_slice(), rest].concat());

    let scan = Scan {
        offset: scan.offset,
        length,
        data,
        is_skipped: scan.is_skipped,
    };

    Ok((scan, records))
}

/// One poll of an open file: finds any rewind, and reads on.
fn poll_open(
    settings: &Settings,
    file: &File,
    state: FileState,
    scan: Option<Scan>,
    now: Time,
) -> io::Result<Read> {
    let metadata = file.metadata()?;
    let reason = find_rewind(file, &metadata, &state)?;

    let mut state = match reason {
        Some(reason) => state.rewound(reason, now),
        None => state,
    };

    state.device = Some(metadata.dev());
    state.inode = Some(metadata.ino());

    let scan = match scan {
        Some(scan)
            if scan.offset == state.offset
                && scan.offset + scan.length <= metadata.len()
                && reason.is_none() =>
        {
            scan
        }
        _ => start_scan(file, state.offset)?,
    };

    let (scan, records) = read_lines(settings, file, &state, scan, metadata.len(), now)?;

    if scan.offset != state.offset || state.start_hash.is_none() {
        let (start_hash, end_hash) = hash_ends(file, scan.offset)?;

        state.offset = scan.offset;
        state.start_hash = Some(start_hash);
        state.end_hash = Some(end_hash);
    }

    Ok(Read {
        state,
        scan: Some(scan),
        records,
        is_rewound: reason.is_some(),
    })
}

/// The file at `path`, following a symlink, opened without blocking, so that a FIFO can't
/// hang the source, or `None` if it's missing.
fn open(path: &str) -> Result<Option<File>, FileError> {
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path);

    let file = match opened {
        Ok(file) => Some(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(io_error(path, error)),
    };

    if let Some(file) = &file {
        let metadata = file.metadata().map_err(|error| io_error(path, error))?;

        if !metadata.file_type().is_file() {
            return Err(FileError::NotRegularFile(path.to_owned()));
        }
    }

    Ok(file)
}

/// One poll: checks the file, finds any rewind, and reads on. A file that has gone, having
/// been seen, counts as replaced.
fn poll_file(
    settings: &Settings,
    state: FileState,
    scan: Option<Scan>,
    now: Time,
) -> Result<Read, FileError> {
    let read = match open(&settings.path)? {
        Some(file) => poll_open(settings, &file, state, scan, now)
            .map_err(|error| io_error(&settings.path, error))?,
        None if state.device.is_some() => Read {
            state: state.rewound(RewindReason::Replaced, now),
            scan: None,
            records: Vec::new(),
            is_rewound: true,
        },
        None => Read {
            state,
            scan: None,
            records: Vec::new(),
            is_rewound: false,
        },
    };

    Ok(read)
}

/// A fresh source's state: at the end of the file, or at its beginning once it appears.
fn start_at_end(path: &str) -> Result<FileState, FileError> {
    let state = match open(path)? {
        Some(file) => {
            let metadata = file.metadata().map_err(|error| io_error(path, error))?;
            let (start_hash, end_hash) =
                hash_ends(&file, metadata.len()).map_err(|error| io_error(path, error))?;

            FileState {
                offset: metadata.len(),
                device: Some(metadata.dev()),
                inode: Some(metadata.ino()),
                start_hash: Some(start_hash),
                end_hash: Some(end_hash),
                ..FileState::default()
            }
        }
        None => FileState::default(),
    };

    Ok(state)
}

/// The file poller: it chains its own read state from poll to poll, and keeps the records
/// read since the last delivery.
struct FilePoller {
    settings: Arc<Settings>,
    read: FileState,
    scan: Option<Scan>,
    held: Vec<FileEvent>,
}

impl FilePoller {
    /// What it would report now: the records held, just after any pending rewind, with the
    /// read state that reports them.
    fn report(&self) -> Polled<FileState, FileEvent> {
        let is_reporting = !self.held.is_empty();

        let rewound = self
            .read
            .pending_rewind
            .as_ref()
            .filter(|_| is_reporting)
            .map(|pending| FileEvent::Rewound {
                id: format!("rewound:{}", self.read.rewinds),
                time: pending.time,
                reason: pending.reason,
            });

        let state = FileState {
            pending_rewind: if is_reporting {
                None
            } else {
                self.read.pending_rewind.clone()
            },
            ..self.read.clone()
        };

        Polled {
            state,
            events: rewound
                .into_iter()
                .chain(self.held.iter().cloned())
                .collect(),
        }
    }
}

impl Poller for FilePoller {
    type State = FileState;

    type Event = FileEvent;

    fn checkpoint_interval(&self) -> Duration {
        CHECKPOINT_INTERVAL
    }

    async fn poll(
        &mut self,
        _saved: &FileState,
    ) -> Result<Polled<FileState, FileEvent>, PollError> {
        let settings = Arc::clone(&self.settings);
        let state = self.read.clone();
        let scan = self.scan.take();
        let now = Time::now();

        let read = tokio::task::spawn_blocking(move || poll_file(&settings, state, scan, now))
            .await
            .map_err(|error| FileError::Join {
                path: self.settings.path.clone(),
                error,
            })
            .and_then(|read| read)
            .map_err(|error| PollError::Fatal(Box::new(error)))?;

        if read.is_rewound {
            self.held.clear();
        }

        self.read = read.state;
        self.scan = read.scan;
        self.held.extend(read.records);

        Ok(self.report())
    }

    fn saved(&mut self) {
        if !self.held.is_empty() {
            self.read.pending_rewind = None;
        }

        self.held.clear();
    }
}

/// A file source: it finds its starting state, off the event loop, as it first starts, and
/// then drives its poller.
struct FileSource {
    settings: Arc<Settings>,
    pacing: Pacing,
    start: Option<FileState>,
    driver: Option<Driver<FilePoller>>,
}

impl FileSource {
    /// The driver, from the state given, or else from the end of the file.
    async fn start_driver(&mut self) -> Result<Driver<FilePoller>, SourceError> {
        let start = match self.start.take() {
            Some(start) => start,
            None => {
                let path = self.settings.path.clone();

                tokio::task::spawn_blocking(move || start_at_end(&path))
                    .await
                    .map_err(|error| FileError::Join {
                        path: self.settings.path.clone(),
                        error,
                    })
                    .and_then(|start| start)
                    .map_err(|error| SourceError::Failed(Box::new(error)))?
            }
        };

        let poller = FilePoller {
            settings: Arc::clone(&self.settings),
            read: start.clone().with_held_since(None),
            scan: None,
            held: Vec::new(),
        };

        Ok(Driver::new(poller, self.pacing, start))
    }
}

impl Source for FileSource {
    type State = FileState;

    type Event = FileEvent;

    async fn next(&mut self) -> Next<FileState, FileEvent> {
        if self.driver.is_none() {
            self.driver = Some(self.start_driver().await?);
        }

        match self.driver.as_mut() {
            Some(driver) => driver.next().await,
            None => Ok(Step::Done),
        }
    }

    fn saved(&mut self) {
        if let Some(driver) = self.driver.as_mut() {
            driver.saved();
        }
    }
}

impl FileConfig {
    /// A file source's config, as its type reads it, checked.
    pub fn parse(source: &SourceConfig) -> Result<Self, ConfigError> {
        let config: Self = source.read()?;
        config.check()?;

        Ok(config)
    }

    /// A file source as it runs: its config, with `defaults`, its type's as written, applied
    /// to the settings it leaves unset, each checked.
    pub fn running(source: &SourceConfig, defaults: Option<&Value>) -> Result<Self, ConfigError> {
        let running = Self::parse(source)?.resolve(&FileDefaults::read(defaults)?);
        running.check()?;

        Ok(running)
    }

    /// The source's key, `file:<path>`.
    pub fn key(&self) -> String {
        format!("{TYPE}:{}", self.path)
    }

    /// How long it can go quiet before it's reported, if ever.
    pub fn quiet_after(&self) -> Option<Duration> {
        self.quiet_after.map(|Span(duration)| duration)
    }

    /// Checks the settings serde can't: a poll interval more than zero, and a `quiet_after`
    /// in range.
    pub fn check(&self) -> Result<(), InvalidSetting> {
        settings::check_positive("poll_interval", self.poll_interval)?;
        settings::check_quiet_after(self.quiet_after)
    }

    /// This source as it runs: with each setting it leaves unset that `defaults` gives.
    pub fn resolve(&self, defaults: &FileDefaults) -> Self {
        Self {
            poll_interval: self.poll_interval.or(defaults.poll_interval),
            delay: self.delay.or(defaults.delay),
            quiet_after: self.quiet_after.or(defaults.quiet_after),
            ..self.clone()
        }
    }

    /// Its source, from `stored`, its saved state, or else its `start_after`, or else from
    /// the end of the file as it first polls. For a peek, it makes one poll, and holds
    /// nothing back, since a peek saves nothing for a delay to protect.
    pub fn watch(&self, stored: Option<&Value>, policy: Policy) -> Result<BoxSource, SourceError> {
        let stored: Option<FileState> = source::untag_state(TYPE, stored)?;

        let start = stored.or_else(|| {
            self.start_after.map(|offset| FileState {
                offset,
                ..FileState::default()
            })
        });

        let settings = Settings {
            path: self.path.as_str().to_owned(),
            filter: Filter {
                include: self.include.clone().unwrap_or_default(),
                fields: self.fields.clone(),
            },
            max_line: self.max_line.map_or(DEFAULT_MAX_LINE, NonZeroU64::get),
        };

        let is_peek = policy == Policy::Peek;

        let delay = self
            .delay
            .filter(|_delay| !is_peek)
            .map_or(Duration::ZERO, |span| span.0);

        let pacing = Pacing {
            poll_interval: self
                .poll_interval
                .map_or(DEFAULT_POLL_INTERVAL, |span| span.0),
            delay: Delay(delay),
            once: is_peek,
        };

        let source = FileSource {
            settings: Arc::new(settings),
            pacing,
            start,
            driver: None,
        };

        Ok(source::erase(TYPE, source))
    }

    /// Where a source is up to, for people, from its stored state, if it's a file state.
    pub fn describe(stored: &Value) -> Option<String> {
        let state: Option<FileState> = source::untag_state(TYPE, Some(stored)).ok().flatten();

        state.map(|state| state.describe())
    }
}

/// A file source as it runs, from its config, with `defaults` applied, and its stored state
/// in `stored`, by its key.
fn build_source(
    source: &SourceConfig,
    defaults: Option<&Value>,
    stored: &Stored,
    policy: Policy,
) -> Result<(String, BoxSource), ConfigError> {
    let config = FileConfig::running(source, defaults)?;
    let key = config.key();
    let state = stored.get(&key);

    let watching = config
        .watch(state, policy)
        .map_err(|error| ConfigError::Source {
            key: key.clone(),
            error,
        })?;

    Ok((key, watching))
}

/// The file source type, whose sources are each built on their own.
pub struct FileType;

impl SourceType for FileType {
    fn kind(&self) -> &'static str {
        TYPE
    }

    fn check_defaults(&self, defaults: &Value) -> Result<(), ConfigError> {
        FileDefaults::read(Some(defaults))?;

        Ok(())
    }

    fn watched(
        &self,
        source: &SourceConfig,
        defaults: Option<&Value>,
    ) -> Result<Watched, ConfigError> {
        let running = FileConfig::running(source, defaults)?;

        Ok(Watched {
            key: running.key(),
            quiet_after: running.quiet_after(),
        })
    }

    fn needs(&self, _configs: &Configs) -> Needs {
        Needs::new()
    }

    fn build(
        &self,
        configs: Configs,
        stored: Stored,
        policy: Policy,
        _services: &Services,
    ) -> Result<Built, ConfigError> {
        let sources: Result<Vec<(String, BoxSource)>, ConfigError> = configs
            .sources
            .iter()
            .map(|source| build_source(source, configs.defaults.as_ref(), &stored, policy))
            .collect();

        Ok(Built {
            sources: sources?,
            ..Built::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::Write;
    use std::path::Path;

    use crate::source::ErasedStep;

    const TIMEOUT: Duration = Duration::from_secs(5);

    fn now() -> Time {
        Time::parse("2026-08-01T16:00:00Z").unwrap()
    }

    fn settings(path: &Path, filter: Filter, max_line: u64) -> Settings {
        Settings {
            path: path.to_string_lossy().into_owned(),
            filter,
            max_line,
        }
    }

    fn append(path: &Path, text: &str) {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();

        file.write_all(text.as_bytes()).unwrap();
    }

    fn ids(read: &Read) -> Vec<String> {
        read.records
            .iter()
            .map(|event| match event {
                FileEvent::RecordAppended { id, .. } | FileEvent::Rewound { id, .. } => id.clone(),
            })
            .collect()
    }

    fn config(json: serde_json::Value) -> FileConfig {
        serde_json::from_value(json).unwrap()
    }

    /// The source's next step, saved as the run saves it.
    async fn next(source: &mut BoxSource) -> ErasedStep {
        let step = tokio::time::timeout(TIMEOUT, source.next())
            .await
            .unwrap()
            .unwrap();

        if matches!(step, Step::Update(_)) {
            source.saved();
        }

        step
    }

    fn events(step: &ErasedStep) -> Vec<serde_json::Value> {
        match step {
            Step::Update(update) => update.events.clone(),
            other => panic!("not an update: {other:?}"),
        }
    }

    #[test]
    fn poll_file_reads_appended_records_from_the_end() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        append(&path, "{\"uuid\": \"a1\"}\n");
        let settings = settings(&path, Filter::default(), DEFAULT_MAX_LINE);
        let start = start_at_end(&settings.path).unwrap();
        append(&path, "{\"uuid\": \"b2\"}\n{\"uuid\": \"c3\"}\n");

        let read = poll_file(&settings, start, None, now()).unwrap();

        assert_eq!(ids(&read), vec!["0:15", "0:30"]);
        assert_eq!(read.state.offset, 45);
        assert!(!read.is_rewound);
    }

    #[test]
    fn poll_file_keeps_a_partial_line_until_its_newline() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        append(&path, "{\"uuid\": ");
        let settings = settings(&path, Filter::default(), DEFAULT_MAX_LINE);

        let first = poll_file(&settings, FileState::default(), None, now()).unwrap();
        append(&path, "\"a1\"}\n");
        let second = poll_file(&settings, first.state.clone(), first.scan.clone(), now()).unwrap();

        assert!(first.records.is_empty());
        assert_eq!(first.state.offset, 0);
        assert_eq!(first.scan.unwrap().length, 9);
        assert_eq!(ids(&second), vec!["0:0"]);
        assert_eq!(second.state.offset, 15);
    }

    #[test]
    fn poll_file_applies_include_and_fields() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        append(
            &path,
            concat!(
                "{\"type\": \"user\", \"message\": {\"role\": \"user\", \"content\": \"hi\"}}\n",
                "{\"type\": \"assistant\", \"message\": {\"role\": \"assistant\", \"content\": \"hello\"}}\n",
            ),
        );
        let filter = Filter {
            include: serde_json::from_str(r#"[{"type": "assistant"}]"#).unwrap(),
            fields: Some(vec![FieldPath::parse("message.role").unwrap()]),
        };
        let settings = settings(&path, filter, DEFAULT_MAX_LINE);

        let read = poll_file(&settings, FileState::default(), None, now()).unwrap();

        let expected: Object =
            serde_json::from_str(r#"{"message": {"role": "assistant"}}"#).unwrap();
        assert_eq!(read.records.len(), 1);
        assert!(
            matches!(&read.records[0], FileEvent::RecordAppended { record, .. } if *record == expected)
        );
    }

    #[test]
    fn poll_file_finds_a_truncation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        append(&path, "{\"uuid\": \"a1\"}\n{\"uuid\": \"b2\"}\n");
        let settings = settings(&path, Filter::default(), DEFAULT_MAX_LINE);
        let start = start_at_end(&settings.path).unwrap();
        std::fs::write(&path, "{\"uuid\": \"c3\"}\n").unwrap();

        let read = poll_file(&settings, start, None, now()).unwrap();

        let pending = read.state.pending_rewind.clone().unwrap();
        assert!(read.is_rewound);
        assert_eq!(pending.reason, RewindReason::Truncated);
        assert_eq!(read.state.rewinds, 1);
        assert_eq!(ids(&read), vec!["1:0"]);
    }

    #[test]
    fn poll_file_finds_a_truncation_regrown_past_the_offset() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        append(&path, "{\"uuid\": \"a1\"}\n");
        let settings = settings(&path, Filter::default(), DEFAULT_MAX_LINE);
        let start = start_at_end(&settings.path).unwrap();
        std::fs::write(&path, "{\"uuid\": \"zz\"}\n{\"uuid\": \"c3\"}\n").unwrap();

        let read = poll_file(&settings, start, None, now()).unwrap();

        assert_eq!(
            read.state
                .pending_rewind
                .as_ref()
                .map(|pending| pending.reason),
            Some(RewindReason::Truncated)
        );
        assert_eq!(ids(&read), vec!["1:0", "1:15"]);
    }

    #[test]
    fn poll_file_finds_a_replacement_and_a_removal() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let other = directory.path().join("next.jsonl");
        append(&path, "{\"uuid\": \"a1\"}\n");
        let settings = settings(&path, Filter::default(), DEFAULT_MAX_LINE);
        let start = start_at_end(&settings.path).unwrap();
        append(&other, "{\"uuid\": \"a1\"}\n{\"uuid\": \"b2\"}\n");
        std::fs::rename(&other, &path).unwrap();

        let replaced = poll_file(&settings, start, None, now()).unwrap();
        std::fs::remove_file(&path).unwrap();
        let removed = poll_file(
            &settings,
            replaced.state.clone(),
            replaced.scan.clone(),
            now(),
        )
        .unwrap();

        assert_eq!(
            replaced
                .state
                .pending_rewind
                .clone()
                .map(|pending| pending.reason),
            Some(RewindReason::Replaced)
        );
        assert_eq!(ids(&replaced), vec!["1:0", "1:15"]);
        assert!(removed.is_rewound);
        assert_eq!(removed.state.rewinds, 2);
        assert_eq!(removed.state.offset, 0);
    }

    #[test]
    fn poll_file_skips_the_rest_of_a_line_start_after_is_inside() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        append(&path, "{\"uuid\": \"a1\"}\n{\"uuid\": \"b2\"}\n");
        let settings = settings(&path, Filter::default(), DEFAULT_MAX_LINE);
        let start = FileState {
            offset: 4,
            ..FileState::default()
        };

        let read = poll_file(&settings, start, None, now()).unwrap();

        assert_eq!(ids(&read), vec!["0:15"]);
        assert!(!read.is_rewound);
    }

    #[test]
    fn poll_file_skips_a_line_longer_than_max_line_and_junk() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        append(
            &path,
            "{\"uuid\": \"a-long-one\"}\n[1, 2]\nnot json\n{\"uuid\": \"b2\"}\n",
        );
        let settings = settings(&path, Filter::default(), 16);

        let read = poll_file(&settings, FileState::default(), None, now()).unwrap();

        assert_eq!(ids(&read), vec!["0:39"]);
        assert_eq!(read.state.offset, 54);
    }

    #[test]
    fn open_refuses_a_directory() {
        let directory = tempfile::tempdir().unwrap();

        let opened = open(&directory.path().to_string_lossy());

        assert!(matches!(opened, Err(FileError::NotRegularFile(_))));
    }

    #[test]
    fn file_state_writes_python_s_fields() {
        let state = FileState {
            offset: 15,
            device: Some(16_777_233),
            inode: Some(4242),
            ..FileState::default()
        };

        let written = serde_json::to_value(&state).unwrap();

        assert_eq!(
            written,
            serde_json::json!({"offset": 15, "device": 16_777_233, "inode": 4242, "rewinds": 0})
        );
        assert_eq!(state.describe(), "at byte 15");
    }

    #[tokio::test]
    async fn watch_reports_appended_records_after_a_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        append(&path, "{\"uuid\": \"a1\"}\n");
        let config = config(serde_json::json!({"path": path, "poll_interval": "10ms"}));
        let mut source = config
            .watch(
                None,
                Policy::Run {
                    has_state_file: true,
                },
            )
            .unwrap();

        let checkpoint = next(&mut source).await;
        append(&path, "{\"uuid\": \"b2\"}\n");
        let update = next(&mut source).await;

        assert!(events(&checkpoint).is_empty());
        assert!(matches!(&checkpoint, Step::Update(update) if update.state["offset"] == 15));
        assert_eq!(events(&update)[0]["type"], "file.record_appended");
        assert_eq!(events(&update)[0]["id"], "0:15");
        assert_eq!(
            events(&update)[0]["record"],
            serde_json::json!({"uuid": "b2"})
        );
    }

    #[tokio::test]
    async fn watch_reports_a_rewind_once_just_before_the_next_record() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        append(&path, "{\"uuid\": \"a1\"}\n{\"uuid\": \"b2\"}\n");
        let config = config(serde_json::json!({"path": path, "poll_interval": "10ms"}));
        let mut source = config
            .watch(
                None,
                Policy::Run {
                    has_state_file: true,
                },
            )
            .unwrap();
        next(&mut source).await;

        std::fs::write(&path, "{\"uuid\": \"c3\"}\n").unwrap();
        let rewound = next(&mut source).await;
        append(&path, "{\"uuid\": \"d4\"}\n");
        let after = next(&mut source).await;

        let types: Vec<serde_json::Value> = events(&rewound)
            .iter()
            .map(|event| event["type"].clone())
            .collect();
        assert_eq!(types, vec!["file.rewound", "file.record_appended"]);
        assert_eq!(events(&rewound)[0]["id"], "rewound:1");
        assert_eq!(events(&after).len(), 1);
        assert_eq!(events(&after)[0]["id"], "1:15");
    }

    #[tokio::test]
    async fn watch_holds_under_a_delay_then_reports() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        append(&path, "");
        let config =
            config(serde_json::json!({"path": path, "poll_interval": "10ms", "delay": "100ms"}));
        let mut source = config
            .watch(
                None,
                Policy::Run {
                    has_state_file: true,
                },
            )
            .unwrap();
        next(&mut source).await;

        append(&path, "{\"uuid\": \"a1\"}\n");
        let hold = next(&mut source).await;
        append(&path, "{\"uuid\": \"b2\"}\n");
        let report = next(&mut source).await;

        assert!(events(&hold).is_empty());
        assert!(matches!(&hold, Step::Update(update) if update.state.get("held_since").is_some()));
        assert_eq!(events(&report).len(), 2);
        assert!(
            matches!(&report, Step::Update(update) if update.state.get("held_since").is_none())
        );
    }

    #[tokio::test]
    async fn watch_starts_from_its_stored_state_and_fails_on_a_directory() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        append(&path, "{\"uuid\": \"a1\"}\n");
        let stored = serde_json::json!({"type": "file", "offset": 0, "rewinds": 0});
        let watched = config(serde_json::json!({"path": path, "poll_interval": "10ms"}));
        let mut source = watched.watch(Some(&stored), Policy::Peek).unwrap();
        let broken = config(serde_json::json!({"path": directory.path()}));
        let mut failing = broken
            .watch(
                None,
                Policy::Run {
                    has_state_file: true,
                },
            )
            .unwrap();

        next(&mut source).await;
        let update = next(&mut source).await;
        let ended = source.next().await.unwrap();
        let failed = failing.next().await;

        assert_eq!(events(&update)[0]["id"], "0:0");
        assert_eq!(ended, Step::Done);
        assert!(matches!(failed, Err(SourceError::Failed(_))));
    }

    fn source_config(json: serde_json::Value) -> SourceConfig {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn watched_applies_the_types_defaults_to_the_settings_a_source_leaves_unset() {
        let defaults = serde_json::json!({"delay": "30s", "quiet_after": "3d"});
        let plain =
            source_config(serde_json::json!({"type": "file", "path": "/var/log/app.jsonl"}));
        let own = source_config(serde_json::json!({
            "type": "file",
            "path": "/var/log/web.jsonl",
            "quiet_after": "1h",
        }));

        let plain = FileType.watched(&plain, Some(&defaults)).unwrap();
        let own = FileType.watched(&own, Some(&defaults)).unwrap();
        let refused = FileType.check_defaults(&serde_json::json!({"timeout": "5s"}));

        assert_eq!(
            plain,
            Watched {
                key: "file:/var/log/app.jsonl".to_owned(),
                quiet_after: Some(Duration::from_secs(3 * 86_400)),
            }
        );
        assert_eq!(own.quiet_after, Some(Duration::from_secs(3600)));
        assert!(refused.is_err());
    }

    #[tokio::test]
    async fn build_holds_nothing_back_for_a_peek() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        append(&path, "");
        let configs = Configs {
            sources: vec![source_config(serde_json::json!({
                "type": "file",
                "path": path,
                "poll_interval": "10ms",
                "delay": "1m",
            }))],
            defaults: None,
            directory: directory.path().to_path_buf(),
        };
        let mut built = FileType
            .build(configs, Stored::new(), Policy::Peek, &Services::default())
            .unwrap();
        let (_key, source) = &mut built.sources[0];

        source.next().await.unwrap();
        append(&path, "{\"uuid\": \"a1\"}\n");
        let found = tokio::time::timeout(TIMEOUT, source.next())
            .await
            .unwrap()
            .unwrap();
        let ended = source.next().await.unwrap();

        assert_eq!(events(&found).len(), 1);
        assert_eq!(ended, Step::Done);
    }
}
