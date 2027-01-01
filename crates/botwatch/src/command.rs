//! The command source: a caller's own command, run without a shell. A poll runs it every
//! `poll_interval` and reports when its output changes, as a whole (`text`) or as JSON-lines
//! records whose ids are new (`json`). A stream runs it as one long-running process printing
//! JSON-lines records, resumed from its cursor, and starts it again when it exits.

pub mod supervisor;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::num::NonZeroU64;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::Duration;

use regex::Regex;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::process::Child;
use tokio::process::Command;

use crate::command::supervisor::GRACE;
use crate::command::supervisor::Process;
use crate::command::supervisor::Supervised;
use crate::command::supervisor::Supervisor;
use crate::config::ConfigError;
use crate::delay::Delay;
use crate::delay::Held;
use crate::driver::DOWN_AFTER;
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
use crate::network::Reach;
use crate::registry::Built;
use crate::registry::Configs;
use crate::registry::Policy;
use crate::registry::SourceSettings;
use crate::registry::Stored;
use crate::registry::TypedSourceType;
use crate::service::Needs;
use crate::service::Services;
use crate::settings;
use crate::settings::InvalidSetting;
use crate::settings::LocalPath;
use crate::source;
use crate::source::BoxSource;
use crate::source::Fault;
use crate::source::Source;
use crate::source::SourceError;
use crate::source::Step;
use crate::source::Update;
use crate::time::Time;

/// The config's and the state's `type`.
pub const TYPE: &str = "command";

/// How long after a poll ends the next starts, unless a source sets its own.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// How long a poll's command may run before it's stopped, failing the poll.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// The most a poll's command may print to stdout, in bytes: 64 KiB.
pub const DEFAULT_MAX_OUTPUT: u64 = 64 << 10;

/// The field path of a record's id, unless a source sets its own.
pub const DEFAULT_ID_FIELD: &str = "id";

/// The longest line of a stream read, in bytes, without its newline: 1 MiB.
pub const DEFAULT_MAX_LINE: u64 = 1 << 20;

/// The variables only botwatch sets in a command's environment.
const OWN_VARIABLES: [&str; 2] = ["BOTWATCH_CURSOR", "BOTWATCH_ONCE"];

/// The hex digits of a command's digest.
const DIGEST_LENGTH: usize = 16;

/// The longest line of stderr forwarded, in bytes.
const MAX_ERROR_LINE: usize = 64 << 10;

/// How much of a cursor `botwatch show` prints.
const CURSOR_SHOWN: usize = 40;

/// How much of an output digest `botwatch show` prints.
const OUTPUT_SHOWN: usize = 12;

/// A command source's name, such as `app-log`.
static NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9][A-Za-z0-9._-]*\z").unwrap());

/// An environment variable's name, such as `SYSTEMD_COLORS`.
static VARIABLE_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z_][A-Za-z0-9_]*\z").unwrap());

/// Why a command source couldn't run, or a run of its command failed.
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    /// The command couldn't be started, such as a missing `argv[0]`.
    #[error("cannot start {program}: {error}")]
    Spawn {
        program: String,
        error: std::io::Error,
    },

    /// The command couldn't be started in its directory, such as one that's been deleted.
    #[error("cannot start {program}: cannot enter its directory {}: {error}", cwd.display())]
    Directory {
        program: String,
        cwd: PathBuf,
        error: std::io::Error,
    },

    /// A run that exited non-zero, outlasted its timeout or printed too much, with the last
    /// line it printed to stderr.
    #[error("{0}")]
    Failed(String),

    /// Waiting on the command failed.
    #[error("waiting on {program}: {error}")]
    Wait {
        program: String,
        error: std::io::Error,
    },
}

/// How a command source runs its command.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// To completion every `poll_interval`.
    #[default]
    Poll,

    /// As one long-running process printing JSON records.
    Stream,
}

/// How a poll reads its command's output.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// As a whole, reported when it changes.
    #[default]
    Text,

    /// As JSON lines, each record whose id is new reported.
    Json,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Poll => "poll",
            Self::Stream => "stream",
        }
    }
}

impl Format {
    fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
        }
    }
}

/// `text` refused if it holds a NUL, which no argument or variable can.
fn check_no_nul(text: &str) -> Result<(), InvalidSetting> {
    if text.contains('\0') {
        Err(InvalidSetting(format!(
            "contains a NUL character: {text:?}"
        )))
    } else {
        Ok(())
    }
}

/// An integer, but not a boolean, as its JSON text, and a string as it is.
fn integer_or_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) if number.is_i64() || number.is_u64() => Some(number.to_string()),
        _ => None,
    }
}

/// Where a source starts while it has no saved state: for a text poll, the output the caller
/// knows of; for a `json` poll, the ids it knows of; and for a stream, the first cursor.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum StartAfter {
    /// Text, which may be written as an integer.
    Text(String),

    /// Ids, each non-empty, any written as an integer.
    Ids(Vec<String>),
}

/// An id from `start_after`: non-empty text without NUL, or an integer.
fn to_start_id(value: &Value) -> Result<String, InvalidSetting> {
    let id = integer_or_text(value)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| InvalidSetting(format!("not an id: {value}")))?;

    check_no_nul(&id)?;

    Ok(id)
}

impl<'de> Deserialize<'de> for StartAfter {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;

        let start_after = match &value {
            Value::Array(ids) => {
                let ids: Result<Vec<String>, InvalidSetting> =
                    ids.iter().map(to_start_id).collect();

                Self::Ids(ids.map_err(serde::de::Error::custom)?)
            }
            _ => {
                let text = integer_or_text(&value).ok_or_else(|| {
                    serde::de::Error::custom(format!("not text or a list of ids: {value}"))
                })?;

                check_no_nul(&text).map_err(serde::de::Error::custom)?;

                Self::Text(text)
            }
        };

        Ok(start_after)
    }
}

fn deserialize_name<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let name = String::deserialize(deserializer)?;

    if NAME.is_match(&name) {
        Ok(name)
    } else {
        Err(serde::de::Error::custom(format!(
            "not a name such as app-log: {name:?}"
        )))
    }
}

fn deserialize_argv<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let argv: Vec<String> = Vec::deserialize(deserializer)?;

    if argv.is_empty() {
        return Err(serde::de::Error::custom("argv needs the command to run"));
    }

    for argument in &argv {
        check_no_nul(argument).map_err(serde::de::Error::custom)?;
    }

    Ok(argv)
}

fn deserialize_env<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<BTreeMap<String, String>>, D::Error> {
    let env: BTreeMap<String, String> = BTreeMap::deserialize(deserializer)?;

    for (name, value) in &env {
        if !VARIABLE_NAME.is_match(name) {
            return Err(serde::de::Error::custom(format!(
                "not a variable name such as SYSTEMD_COLORS: {name:?}"
            )));
        }

        check_no_nul(value).map_err(serde::de::Error::custom)?;
    }

    Ok(Some(env))
}

/// Settings for every command source. Like a file source's, they have no defaults for which
/// records to report.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CommandDefaults {
    /// The poll interval of each poll source that doesn't set its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval: Option<Span>,

    /// The timeout of each poll source that doesn't set its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<Span>,

    /// The delay of each source that doesn't set its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<Span>,

    /// The `quiet_after` of each source that doesn't set its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_after: Option<Span>,
}

/// A command source's settings, as a config holds them, each `None` unless given, so that a
/// config writes back just what was given.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CommandConfig {
    /// What its key, `command:<name>`, is made from, so that editing the command keeps it.
    #[serde(deserialize_with = "deserialize_name")]
    pub name: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,

    /// A poll's; a stream always reads JSON lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<Format>,

    /// The command and its arguments, run without a shell; `[sh, -c, '…']` opts into one.
    #[serde(deserialize_with = "deserialize_argv")]
    pub argv: Vec<String>,

    /// The field path of a record's id, for `json` or a stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_field: Option<FieldPath>,

    /// The records to report, for `json` or a stream, as for a file source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include: Option<Vec<IncludeRule>>,

    /// The field paths kept in each record reported, for `json` or a stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<Vec<FieldPath>>,

    /// Where the command runs; `None` runs it in the config file's directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<LocalPath>,

    /// Variables merged over botwatch's own environment.
    #[serde(
        default,
        deserialize_with = "deserialize_env",
        skip_serializing_if = "Option::is_none"
    )]
    pub env: Option<BTreeMap<String, String>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval: Option<Span>,

    /// How long a poll's command may run before it's stopped, failing the poll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<Span>,

    /// How long after it finds something it reports, with whatever it finds meanwhile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<Span>,

    /// The most a poll's command may print, in bytes; more fails the poll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output: Option<NonZeroU64>,

    /// The longest line of a stream read, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_line: Option<NonZeroU64>,

    /// How long it can go without events before it's reported as `botwatch.source_quiet`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_after: Option<Span>,

    /// Where it starts while it has no saved state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_after: Option<StartAfter>,
}

/// The names of the settings given in `given`, a list of each setting's name and whether
/// it's set.
fn given_names(given: &[(&'static str, bool)]) -> Vec<&'static str> {
    given
        .iter()
        .filter(|(_name, is_given)| *is_given)
        .map(|(name, _is_given)| *name)
        .collect()
}

impl SourceSettings for CommandConfig {
    type Defaults = CommandDefaults;

    /// The source's key, `command:<name>`, which also prefixes what its command prints to
    /// stderr.
    fn key(&self) -> String {
        format!("{TYPE}:{}", self.name)
    }

    /// How long it can go quiet before it's reported, if ever.
    fn quiet_after(&self) -> Option<Duration> {
        self.quiet_after.map(|Span(duration)| duration)
    }

    /// Checks what serde can't: each setting given is one its mode and format take,
    /// `start_after` is a list for a `json` poll and text otherwise, and the durations are in
    /// range.
    fn check(&self) -> Result<(), InvalidSetting> {
        let misplaced = self.misplaced();

        if !misplaced.is_empty() {
            let kind = match self.mode() {
                Mode::Stream => "stream".to_owned(),
                Mode::Poll => format!("{} poll", self.format().as_str()),
            };

            return Err(InvalidSetting(format!(
                "not for a {kind}: {}",
                misplaced.join(", ")
            )));
        }

        let is_listed = self.mode() == Mode::Poll && self.format() == Format::Json;

        match &self.start_after {
            Some(StartAfter::Ids(_)) if !is_listed => Err(InvalidSetting(
                "start_after is a list of ids for a json poll, and text otherwise".to_owned(),
            )),
            Some(StartAfter::Text(_)) if is_listed => Err(InvalidSetting(
                "start_after is a list of ids for a json poll, and text otherwise".to_owned(),
            )),
            Some(StartAfter::Text(text)) if text.is_empty() && self.mode() == Mode::Stream => Err(
                InvalidSetting("a stream's start_after is a cursor, not empty".to_owned()),
            ),
            _ => Ok(()),
        }?;

        settings::check_positive("poll_interval", self.poll_interval)?;
        settings::check_positive("timeout", self.timeout)?;
        settings::check_quiet_after(self.quiet_after)
    }

    /// This source as it runs: each setting it leaves unset from `defaults`, if given there,
    /// and `poll_interval` and `timeout` only for a poll.
    fn resolve(&self, defaults: &CommandDefaults) -> CommandConfig {
        let is_poll = self.mode() == Mode::Poll;

        CommandConfig {
            poll_interval: self
                .poll_interval
                .or(defaults.poll_interval.filter(|_| is_poll)),
            timeout: self.timeout.or(defaults.timeout.filter(|_| is_poll)),
            delay: self.delay.or(defaults.delay),
            quiet_after: self.quiet_after.or(defaults.quiet_after),
            ..self.clone()
        }
    }
}

impl CommandConfig {
    fn mode(&self) -> Mode {
        self.mode.unwrap_or_default()
    }

    fn format(&self) -> Format {
        self.format.unwrap_or_default()
    }

    /// Whether it reads records: a `json` poll's, or a stream's.
    fn is_json(&self) -> bool {
        self.mode() == Mode::Stream || self.format() == Format::Json
    }

    /// The settings given that its mode and format don't take.
    fn misplaced(&self) -> Vec<&'static str> {
        if self.mode() == Mode::Stream {
            given_names(&[
                ("format", self.format.is_some()),
                ("poll_interval", self.poll_interval.is_some()),
                ("timeout", self.timeout.is_some()),
                ("max_output", self.max_output.is_some()),
            ])
        } else {
            let is_text = self.format() == Format::Text;

            given_names(&[
                ("max_line", self.max_line.is_some()),
                ("id_field", is_text && self.id_field.is_some()),
                ("include", is_text && self.include.is_some()),
                ("fields", is_text && self.fields.is_some()),
            ])
        }
    }

    /// The state it starts from while it has no saved state, if not now.
    fn start_state(&self) -> Option<CommandState> {
        let start_after = self.start_after.as_ref()?;

        let state = match start_after {
            StartAfter::Ids(ids) => {
                let mut sorted = ids.clone();
                sorted.sort();

                CommandState {
                    ids: Some(sorted),
                    ..CommandState::default()
                }
            }
            StartAfter::Text(cursor) if self.mode() == Mode::Stream => CommandState {
                cursor: Some(cursor.clone()),
                ..CommandState::default()
            },
            StartAfter::Text(output) => CommandState {
                output: Some(output_digest(output)),
                ..CommandState::default()
            },
        };

        Some(state)
    }

    /// The digest of what decides how its records are read, run in `cwd`.
    fn digest(&self, cwd: &str) -> String {
        let id_field = self
            .id_field
            .as_ref()
            .map_or(DEFAULT_ID_FIELD, FieldPath::as_str);
        let format = (self.mode() == Mode::Poll).then(|| self.format().as_str());

        command_digest(
            self.mode().as_str(),
            format,
            &self.argv,
            cwd,
            self.is_json().then_some(id_field),
        )
    }

    /// What its poller runs, in `cwd`.
    fn spec(&self, cwd: PathBuf) -> Spec {
        // `DEFAULT_ID_FIELD` is one non-empty key, which always parses.
        let default_id_field = || FieldPath::parse(DEFAULT_ID_FIELD).expect("`id` is a field path");
        let id_field = self.id_field.clone().unwrap_or_else(default_id_field);

        let invocation = Invocation {
            key: self.key(),
            program: self.argv[0].clone(),
            argv: self.argv.clone(),
            cwd,
            env: self.env.clone().unwrap_or_default(),
            timeout: self.timeout.map_or(DEFAULT_TIMEOUT, |timeout| timeout.0),
            max_output: self.max_output.map_or(DEFAULT_MAX_OUTPUT, NonZeroU64::get),
        };

        Spec {
            invocation,
            format: self.format(),
            id_field,
            filter: Filter {
                include: self.include.clone().unwrap_or_default(),
                fields: self.fields.clone(),
            },
            max_line: self.max_line.map_or(DEFAULT_MAX_LINE, NonZeroU64::get),
        }
    }

    /// Its source, from `stored`, its saved state, or else its start state, running its
    /// command in `cwd` or else `config_directory`, under `supervisor`. A state saved by a
    /// command whose digest differs starts afresh, keeping `changes`. For a peek, it makes one
    /// poll, or reads its stream once, and holds nothing back, since a peek saves nothing for a
    /// delay to protect.
    pub fn watch(
        &self,
        stored: Option<&Value>,
        policy: Policy,
        config_directory: &Path,
        supervisor: &Supervisor,
    ) -> Result<BoxSource, SourceError> {
        let cwd = self.cwd.as_ref().map_or_else(
            || config_directory.to_path_buf(),
            |cwd| cwd.as_path().to_path_buf(),
        );

        let saved: Option<CommandState> = source::untag_state(TYPE, stored)?;
        let digest = self.digest(&cwd.to_string_lossy());
        let start = stamp(saved.or_else(|| self.start_state()), &digest);

        let pacing = Pacing {
            poll_interval: self
                .poll_interval
                .map_or(DEFAULT_POLL_INTERVAL, |interval| interval.0),
            active: None,
            delay: policy.delay(self.delay),
            once: policy.is_peek(),
        };

        let source = if self.mode() == Mode::Stream {
            let stream = StreamSource::new(self.spec(cwd), pacing, start, supervisor);

            source::erase(TYPE, stream)
        } else {
            let poller = CommandPoller {
                spec: self.spec(cwd),
                supervisor: supervisor.clone(),
            };

            source::erase(TYPE, Driver::new(poller, pacing, start))
        };

        Ok(source)
    }

    /// Where the source whose state is `stored` is up to, for people, if it's a command
    /// source's.
    pub fn describe(stored: &Value) -> Option<String> {
        let state: Option<CommandState> = source::untag_state(TYPE, Some(stored)).ok()?;

        state.map(|state| state.describe())
    }
}

/// The state `start` becomes for a command whose digest is `digest`: itself, if saved by that
/// command, or a start state, which takes it; or else afresh, keeping `changes`, so that its
/// ids never repeat.
fn stamp(start: Option<CommandState>, digest: &str) -> CommandState {
    let command = Some(digest.to_owned());

    match start {
        None => CommandState {
            command,
            ..CommandState::default()
        },
        Some(state) if state.command.is_none() => CommandState { command, ..state },
        Some(state) if state.command != command => CommandState {
            command,
            changes: state.changes,
            ..CommandState::default()
        },
        Some(state) => state,
    }
}

/// `text` as a JSON string as Python's `json.dumps` writes it, escaping everything outside
/// printable ASCII.
pub(crate) fn python_json_string(text: &str) -> String {
    let mut written = String::from("\"");

    for character in text.chars() {
        match character {
            '"' => written.push_str("\\\""),
            '\\' => written.push_str("\\\\"),
            '\n' => written.push_str("\\n"),
            '\r' => written.push_str("\\r"),
            '\t' => written.push_str("\\t"),
            '\u{8}' => written.push_str("\\b"),
            '\u{c}' => written.push_str("\\f"),
            ' '..='~' => written.push(character),
            _ => {
                let mut units = [0u16; 2];

                for unit in character.encode_utf16(&mut units) {
                    written.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }

    written.push('"');

    written
}

/// The digest of what decides how a command's records read: the first [`DIGEST_LENGTH`] hex
/// digits of the SHA-256 of `[mode, format, argv, cwd, id_field]` as compact JSON, as Python's
/// `json.dumps` writes it, so that a state saved by 0.x matches.
fn command_digest(
    mode: &str,
    format: Option<&str>,
    argv: &[String],
    cwd: &str,
    id_field: Option<&str>,
) -> String {
    let optional = |text: Option<&str>| text.map_or_else(|| "null".to_owned(), python_json_string);
    let arguments: Vec<String> = argv
        .iter()
        .map(|argument| python_json_string(argument))
        .collect();

    let text = format!(
        "[{},{},[{}],{},{}]",
        python_json_string(mode),
        optional(format),
        arguments.join(","),
        python_json_string(cwd),
        optional(id_field),
    );

    let digest = format!("{:x}", Sha256::digest(text.as_bytes()));

    digest[..DIGEST_LENGTH].to_owned()
}

/// The digest a text poll keeps of `output`: the SHA-256 of it with trailing newlines
/// removed, as hex.
pub fn output_digest(output: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(output.trim_end_matches('\n').as_bytes())
    )
}

/// How far a command source has got: for a text poll, a digest of the last output; for a
/// `json` poll, its ids; for a stream, its cursor.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct CommandState {
    /// A digest of the command, as it ran when this state was saved; `None` in a start
    /// state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,

    /// A text poll's digest of the output last reported or baselined.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,

    /// A `json` poll's ids of the records `include` matched at the poll last reported or
    /// baselined, sorted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ids: Option<Vec<String>>,

    /// A stream's id of the last record read and saved past.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,

    /// How many polls have reported a change, which numbers each one's events.
    #[serde(default)]
    pub changes: u64,

    /// When the source first found what it's holding back, under its `delay`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_since: Option<Time>,
}

impl Held for CommandState {
    fn held_since(&self) -> Option<Time> {
        self.held_since
    }

    fn with_held_since(self, held_since: Option<Time>) -> Self {
        Self { held_since, ..self }
    }
}

/// `count` of a noun, such as `1 id` or `3 ids`.
fn counted(count: usize, singular: &str, plural: &str) -> String {
    format!("{count} {}", if count == 1 { singular } else { plural })
}

impl CommandState {
    /// Where the source is up to, for people.
    pub fn describe(&self) -> String {
        let position = if let Some(cursor) = &self.cursor {
            let shown: String = cursor.chars().take(CURSOR_SHOWN).collect();
            let ellipsis = if cursor.chars().count() > CURSOR_SHOWN {
                "…"
            } else {
                ""
            };

            format!("after {shown}{ellipsis}")
        } else if let Some(ids) = &self.ids {
            format!("knowing {}", counted(ids.len(), "id", "ids"))
        } else if let Some(output) = &self.output {
            let shown: String = output.chars().take(OUTPUT_SHOWN).collect();

            format!("knowing its output {shown}")
        } else {
            "not yet started".to_owned()
        };

        let changes = if self.changes == 0 {
            String::new()
        } else {
            let count = usize::try_from(self.changes).unwrap_or(usize::MAX);

            format!(", {}", counted(count, "change", "changes"))
        };

        let held = self.held_since.map_or_else(String::new, |since| {
            format!(", holding since {} UTC", since.to_seconds_text())
        });

        format!("{position}{changes}{held}")
    }
}

/// A command source's events.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum CommandEvent {
    /// A text poll's output differed from the last poll's. Its `id` is `changed:<n>`, `n`
    /// numbering the polls that have reported a change, and its `time` is when the poll
    /// finished.
    #[serde(rename = "command.changed")]
    Changed {
        id: String,
        time: Time,

        /// The whole output, decoded as UTF-8 with replacement, with trailing newlines
        /// removed.
        output: String,
    },

    /// A `json` poll found a record with a new id. Its `id` is `<n>:<id>`.
    #[serde(rename = "command.record")]
    Record {
        id: String,
        time: Time,

        /// The parsed object, cut to the source's `fields`, if it has any.
        record: Object,
    },
}

/// What to run, without a shell, and how far to let it go.
#[derive(Clone, Debug)]
pub(crate) struct Invocation {
    /// What each line it prints to stderr is logged under, such as its source's key.
    pub(crate) key: String,

    /// What an error calls the program, such as its name.
    pub(crate) program: String,

    pub(crate) argv: Vec<String>,
    pub(crate) cwd: PathBuf,

    /// Variables merged over botwatch's own environment.
    pub(crate) env: BTreeMap<String, String>,

    /// How long a run to completion may take before it's stopped.
    pub(crate) timeout: Duration,

    /// The most a run to completion may print to stdout, in bytes, before it's stopped.
    pub(crate) max_output: u64,
}

/// What a source runs, and how it reads it.
#[derive(Clone, Debug)]
struct Spec {
    invocation: Invocation,
    format: Format,
    id_field: FieldPath,
    filter: Filter,
    max_line: u64,
}

/// A line a command printed, as a record: its id, and the record cut to the source's
/// `fields`, or `None` if `include` doesn't match it.
type Parsed = (String, Option<Object>);

/// A line of JSON as a record. Fails for a line that isn't a JSON object, or has no id at
/// `id_field`: a non-empty string without NUL, or an integer, kept as its JSON text.
fn parse_record(spec: &Spec, line: &str) -> Result<Parsed, String> {
    let value: Value = serde_json::from_str(line).map_err(|error| error.to_string())?;
    let record = value.as_object().ok_or("not a JSON object")?;

    let id = spec
        .id_field
        .look_up(record)
        .and_then(integer_or_text)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| format!("no id at {}", spec.id_field))?;

    check_no_nul(&id).map_err(|error| error.to_string())?;

    Ok((id, spec.filter.select(record)))
}

/// The records in a `json` poll's output that `include` matches, the first of each id, in the
/// order printed. A line that can't be read is skipped with a warning, and a blank one
/// silently.
fn list_included(spec: &Spec, output: &str) -> Vec<(String, Object)> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut included = Vec::new();

    for line in output.split('\n').filter(|line| !line.trim().is_empty()) {
        match parse_record(spec, line) {
            Ok((id, Some(record))) if seen.insert(id.clone()) => included.push((id, record)),
            Ok(_) => {}
            Err(error) => tracing::warn!("{}: skipped a line: {error}", spec.invocation.key),
        }
    }

    included
}

/// What a text poll found against `saved`: a change, unless it's the first poll, which only
/// sets the baseline.
fn find_text(saved: &CommandState, output: &str, time: Time) -> Polled<CommandState, CommandEvent> {
    let digest = output_digest(output);
    let is_new = saved.output.as_ref().is_some_and(|known| *known != digest);
    let number = saved.changes + 1;

    let events = if is_new {
        vec![CommandEvent::Changed {
            id: format!("changed:{number}"),
            time,
            output: output.trim_end_matches('\n').to_owned(),
        }]
    } else {
        Vec::new()
    };

    let state = CommandState {
        output: Some(digest),
        changes: if is_new { number } else { saved.changes },
        held_since: None,
        ..saved.clone()
    };

    Polled {
        state,
        events,
        active_at: None,
    }
}

/// What a `json` poll found against `saved`: each matching record whose id wasn't the saved
/// poll's, unless it's the first poll, which only sets the baseline.
fn find_json(
    spec: &Spec,
    saved: &CommandState,
    output: &str,
    time: Time,
) -> Polled<CommandState, CommandEvent> {
    let included = list_included(spec, output);
    let known: Option<BTreeSet<&str>> = saved
        .ids
        .as_ref()
        .map(|ids| ids.iter().map(String::as_str).collect());
    let number = saved.changes + 1;

    let events: Vec<CommandEvent> = included
        .iter()
        .filter(|(id, _record)| {
            known
                .as_ref()
                .is_some_and(|known| !known.contains(id.as_str()))
        })
        .map(|(id, record)| CommandEvent::Record {
            id: format!("{number}:{id}"),
            time,
            record: record.clone(),
        })
        .collect();

    let mut ids: Vec<String> = included.into_iter().map(|(id, _record)| id).collect();
    ids.sort();

    let state = CommandState {
        ids: Some(ids),
        changes: if events.is_empty() {
            saved.changes
        } else {
            number
        },
        held_since: None,
        ..saved.clone()
    };

    Polled {
        state,
        events,
        active_at: None,
    }
}

/// Splits stderr into lines, keeping at most [`MAX_ERROR_LINE`] bytes of one.
#[derive(Default)]
struct LineSplitter {
    data: Vec<u8>,
    length: usize,
}

impl LineSplitter {
    fn add(&mut self, data: &[u8]) {
        self.length += data.len();

        if self.length <= MAX_ERROR_LINE {
            self.data.extend_from_slice(data);
        } else {
            self.data.clear();
        }
    }

    /// The current line, which has ended, as text, and starts the next.
    fn take(&mut self) -> String {
        let line = if self.length <= MAX_ERROR_LINE {
            String::from_utf8_lossy(&self.data)
                .trim_end_matches('\r')
                .to_owned()
        } else {
            format!("(a line of {} bytes, too long to forward)", self.length)
        };

        self.data.clear();
        self.length = 0;

        line
    }

    /// The lines `data` completes.
    fn feed(&mut self, data: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        let mut rest = data;

        while let Some(end) = rest.iter().position(|byte| *byte == b'\n') {
            self.add(&rest[..end]);
            lines.push(self.take());
            rest = &rest[end + 1..];
        }

        self.add(rest);

        lines
    }

    /// The last line, which has no newline, if anything arrived of it.
    fn finish(&mut self) -> Option<String> {
        (self.length > 0).then(|| self.take())
    }
}

/// Forwards each line of `stderr` to the log, prefixed with `key`, until it closes, keeping
/// in `last` the last one that isn't blank.
async fn forward_stderr(
    stderr: Option<impl AsyncRead + Unpin>,
    key: &str,
    last: &Mutex<Option<String>>,
) {
    let forward = |line: String| {
        tracing::warn!("{key}: {line}");

        if !line.trim().is_empty()
            && let Ok(mut last) = last.lock()
        {
            *last = Some(line);
        }
    };

    if let Some(mut stderr) = stderr {
        let mut splitter = LineSplitter::default();
        let mut buffer = vec![0u8; 1 << 16];

        while let Ok(read) = stderr.read(&mut buffer).await
            && read > 0
        {
            splitter
                .feed(&buffer[..read])
                .into_iter()
                .for_each(&forward);
        }

        splitter.finish().into_iter().for_each(&forward);
    }
}

/// Why one run of a command didn't succeed.
enum Outcome {
    Exited(ExitStatus),
    TimedOut,
    TooMuchOutput,
}

/// Everything on `stdout`, until it closes, or `None` past `max_output` bytes.
async fn read_output(
    stdout: impl AsyncRead + Unpin,
    max_output: u64,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut output = Vec::new();
    stdout.take(max_output + 1).read_to_end(&mut output).await?;

    let fits = u64::try_from(output.len()).is_ok_and(|length| length <= max_output);

    Ok(fits.then_some(output))
}

/// Runs `process` to completion within the invocation's `timeout`, reading at most its
/// `max_output` bytes of stdout, and stops it if it outlasts the timeout or prints too
/// much.
async fn complete(
    process: &mut Process,
    invocation: &Invocation,
) -> std::io::Result<(Outcome, Vec<u8>)> {
    let running = async {
        let output = read_output(&mut process.stdout, invocation.max_output).await?;

        let completed = match output {
            Some(output) => Some((process.child.wait().await?, output)),
            None => None,
        };

        Ok::<_, std::io::Error>(completed)
    };

    let finished = tokio::time::timeout(invocation.timeout, running).await;

    let completed = match finished {
        Ok(Ok(Some((status, output)))) => (Outcome::Exited(status), output),
        Ok(Ok(None)) => (Outcome::TooMuchOutput, Vec::new()),
        Ok(Err(error)) => return Err(error),
        Err(_elapsed) => (Outcome::TimedOut, Vec::new()),
    };

    if !matches!(completed.0, Outcome::Exited(_)) {
        supervisor::stop(std::slice::from_mut(process)).await?;
    }

    Ok(completed)
}

/// The name of a signal, such as `SIGKILL`, or its number.
fn signal_name(signal: i32) -> String {
    let name = match signal {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGILL => "SIGILL",
        libc::SIGTRAP => "SIGTRAP",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGUSR1 => "SIGUSR1",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGUSR2 => "SIGUSR2",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGALRM => "SIGALRM",
        libc::SIGTERM => "SIGTERM",
        _ => "",
    };

    if name.is_empty() {
        signal.to_string()
    } else {
        name.to_owned()
    }
}

/// An exit status as `exit status 1`, or for a signal, `signal SIGKILL`.
fn describe_status(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit status {code}"),
        (None, Some(signal)) => format!("signal {}", signal_name(signal)),
        (None, None) => "an unknown status".to_owned(),
    }
}

/// Why a run failed, with the last line it printed to stderr, if any; or `None` for one that
/// succeeded.
fn describe_outcome(
    outcome: &Outcome,
    invocation: &Invocation,
    last_error: Option<String>,
) -> Option<String> {
    let reason = match outcome {
        Outcome::Exited(status) if status.success() => None,
        Outcome::Exited(status) => Some(describe_status(*status)),
        Outcome::TimedOut => Some(format!("still running after {}", Span(invocation.timeout))),
        Outcome::TooMuchOutput => {
            Some(format!("printed more than {} bytes", invocation.max_output))
        }
    };

    reason.map(|reason| match last_error {
        Some(error) => format!("{reason}: {error}"),
        None => reason,
    })
}

/// Sets, in a command's process before it runs, its parent-death signal to SIGTERM where the
/// kernel allows, and fails its start if botwatch, whose PID is `parent`, has already gone,
/// leaving nothing to report to.
#[cfg(target_os = "linux")]
fn set_parent_death_signal(parent: u32) -> std::io::Result<()> {
    // SAFETY: `signal` and `prctl` take plain integers and touch no memory of ours.
    // SIGTERM's handling is reset first, since botwatch's handler, which the process keeps
    // until `exec`, would catch a signal sent before then. A call a sandbox refuses leaves the
    // command to run without the signal, which only backs up the run's own close of its group.
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_DFL);
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong);
    }

    // An orphan is handed to another parent, so a botwatch that died before the signal was
    // set shows here.
    if std::os::unix::process::parent_id() != parent {
        return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
    }

    Ok(())
}

/// Has `command`'s process sent SIGTERM once botwatch dies, so that a killed botwatch doesn't
/// leave it running. The kernel sends it once the thread that started the process ends, and
/// the run and the peek poll their sources in their own select, not as tasks, so that's the
/// thread polling the run: in the CLI, the main thread, inside `block_on`, which lasts until
/// botwatch exits. A run polled from a thread that ends sooner, such as a `spawn_blocking`
/// one, would have its commands sent it then.
#[cfg(target_os = "linux")]
fn tie_to_botwatch(command: &mut Command) {
    let parent = std::process::id();

    // SAFETY: the closure runs in the child between `fork` and `exec`, where only
    // async-signal-safe calls are sound. It makes only `signal`, `prctl` and `getppid`, and
    // allocates nothing, since an `io::Error` of an OS error holds just its number.
    unsafe {
        command.pre_exec(move || set_parent_death_signal(parent));
    }
}

/// Why `invocation`'s command couldn't be started, when the system said only `error`, which
/// is the same for a program and a directory that don't exist.
fn explain(invocation: &Invocation, error: std::io::Error) -> CommandError {
    let program = invocation.program.clone();

    // Unlike the directory's own path, this one can be read only by who can enter it.
    match std::fs::metadata(invocation.cwd.join(".")) {
        Ok(_) => CommandError::Spawn { program, error },
        Err(error) => CommandError::Directory {
            program,
            cwd: invocation.cwd.clone(),
            error,
        },
    }
}

/// Starts the command, without a shell, in a process group of its own, with stdin from
/// `/dev/null`, and botwatch's environment with `env` merged over it and `own` set among
/// botwatch's own variables, such as `BOTWATCH_CURSOR`. On Linux, it's sent SIGTERM if
/// botwatch dies.
fn spawn(invocation: &Invocation, own: &[(&str, String)]) -> Result<Child, CommandError> {
    let mut command = Command::new(&invocation.argv[0]);
    command
        .args(&invocation.argv[1..])
        .current_dir(&invocation.cwd)
        .envs(&invocation.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);

    for variable in OWN_VARIABLES {
        command.env_remove(variable);
    }

    for (name, value) in own {
        command.env(name, value);
    }

    #[cfg(target_os = "linux")]
    tie_to_botwatch(&mut command);

    command.spawn().map_err(|error| explain(invocation, error))
}

/// Starts the command as [`spawn`] does, forwarding its stderr from a task of its own, which
/// keeps in `last_error` the last line that isn't blank.
fn start(
    invocation: &Invocation,
    own: &[(&str, String)],
    last_error: &Arc<Mutex<Option<String>>>,
) -> Result<Process, CommandError> {
    let mut child = spawn(invocation, own)?;

    let stdout = child.stdout.take().ok_or_else(|| CommandError::Spawn {
        program: invocation.program.clone(),
        error: std::io::Error::other("no stdout"),
    })?;

    let stderr = child.stderr.take();
    let key = invocation.key.clone();
    let last_error = Arc::clone(last_error);

    let forwarding = tokio::spawn(async move {
        forward_stderr(stderr, &key, &last_error).await;
    });

    Ok(Process::new(child, stdout, forwarding))
}

/// Runs the command to completion under `supervisor`, returning its output, decoded as UTF-8
/// with replacement. Fails with [`CommandError::Failed`] for a run that exits non-zero,
/// outlasts its timeout or prints more than `max_output`, stopping it if it's still going.
pub(crate) async fn run_command(
    invocation: &Invocation,
    supervisor: &Supervisor,
) -> Result<String, CommandError> {
    let last_error = Arc::new(Mutex::new(None));
    let mut command = Supervised::new(start(invocation, &[], &last_error)?, supervisor);

    let completed = complete(&mut command, invocation).await;

    // Whatever the command left in its group is stopped, so stderr closes, unless something
    // that left the group holds it open, which gets the grace.
    let mut forwarding = command.finish();
    let _timed_out = tokio::time::timeout(GRACE, &mut forwarding).await;

    forwarding.abort();

    let (outcome, output) = completed.map_err(|error| CommandError::Wait {
        program: invocation.program.clone(),
        error,
    })?;

    let last_error = last_error.lock().ok().and_then(|last| last.clone());

    match describe_outcome(&outcome, invocation, last_error) {
        Some(failure) => Err(CommandError::Failed(failure)),
        None => Ok(String::from_utf8_lossy(&output).into_owned()),
    }
}

/// A command source's poller.
struct CommandPoller {
    spec: Spec,
    supervisor: Supervisor,
}

impl Poller for CommandPoller {
    type State = CommandState;

    type Event = CommandEvent;

    async fn poll(
        &mut self,
        saved: &CommandState,
    ) -> Result<Polled<CommandState, CommandEvent>, PollError> {
        let output = run_command(&self.spec.invocation, &self.supervisor)
            .await
            .map_err(|error| match error {
                CommandError::Failed(_) => PollError::Transient(Box::new(error)),
                _ => PollError::Fatal(Box::new(error)),
            })?;

        let now = Time::now();

        let polled = match self.spec.format {
            Format::Text => find_text(saved, &output, now),
            Format::Json => find_json(&self.spec, saved, &output, now),
        };

        Ok(polled)
    }
}

/// How long a stream's start has to stay up to count as a success, which resets its backoff.
const STAYED_UP: Duration = Duration::from_secs(5 * 60);

/// How long a stream waits before its first restart; it doubles with each.
const FIRST_BACKOFF: Duration = Duration::from_secs(1);

/// The longest a stream waits before a restart.
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// How often, at most, a stream saves its cursor past records that don't match.
const CURSOR_CHECKPOINT: Duration = Duration::from_secs(60);

/// How long a stream whose delay is up waits, from the first record it holds, for the rest, or
/// its delay if that's shorter. A command prints what an earlier run held again bit by bit.
const REST_WAIT: Duration = Duration::from_secs(1);

/// How much a stream reads from its command at once.
const READ_SIZE: usize = 1 << 16;

/// A stream's command as it runs.
struct Running {
    command: Supervised,
    started: tokio::time::Instant,

    /// The cursor it was started from, which its first line is dropped at.
    cursor: Option<String>,

    is_first_line: bool,
    line: Vec<u8>,
    is_overlong: bool,
}

/// What reading a stream's command came to.
enum Read {
    /// Lines, each as text, read together.
    Lines(Vec<String>),

    /// The command closed its stdout.
    Ended,
}

/// Starts a stream's command from `cursor`, under `supervisor`, forwarding its stderr from a
/// task of its own.
fn start_stream(
    spec: &Spec,
    cursor: Option<&String>,
    once: bool,
    supervisor: &Supervisor,
) -> Result<Running, CommandError> {
    let mut own: Vec<(&str, String)> = Vec::new();

    if let Some(cursor) = cursor {
        own.push(("BOTWATCH_CURSOR", cursor.clone()));
    }

    if once {
        own.push(("BOTWATCH_ONCE", "1".to_owned()));
    }

    let process = start(&spec.invocation, &own, &Arc::default())?;

    Ok(Running {
        command: Supervised::new(process, supervisor),
        started: tokio::time::Instant::now(),
        cursor: cursor.cloned(),
        is_first_line: true,
        line: Vec::new(),
        is_overlong: false,
    })
}

/// Splits `data` into the lines it completes, keeping the rest of a line in `running`, and
/// skipping, with a warning, a line longer than `max_line`.
fn split_lines(running: &mut Running, data: &[u8], spec: &Spec) -> Vec<String> {
    let mut lines = Vec::new();

    for &byte in data {
        if byte == b'\n' {
            if running.is_overlong {
                tracing::warn!(
                    "{}: skipped a line longer than {} bytes",
                    spec.invocation.key,
                    spec.max_line
                );
            } else {
                lines.push(String::from_utf8_lossy(&running.line).into_owned());
            }

            running.line.clear();
            running.is_overlong = false;
        } else if !running.is_overlong {
            running.line.push(byte);

            if running.line.len() as u64 > spec.max_line {
                running.line.clear();
                running.is_overlong = true;
            }
        }
    }

    lines
}

/// Reads what the command prints next: the lines a read completes, or its end.
async fn read_lines(running: &mut Running, spec: &Spec) -> Read {
    let mut buffer = vec![0u8; READ_SIZE];

    loop {
        match running.command.stdout.read(&mut buffer).await {
            Ok(0) | Err(_) => break Read::Ended,
            Ok(read) => {
                let lines = split_lines(running, &buffer[..read], spec);

                if !lines.is_empty() {
                    break Read::Lines(lines);
                }
            }
        }
    }
}

/// A command source in stream mode: one long-running command printing JSON records, resumed
/// from its cursor, and started again when it exits. It holds under its delay itself, as a
/// push source does.
struct StreamSource {
    spec: Spec,
    pacing: Pacing,
    supervisor: Supervisor,

    /// The state last delivered.
    saved: CommandState,

    is_started: bool,
    is_done: bool,
    running: Option<Running>,

    /// The records read and not yet delivered, held under the delay.
    held: Vec<CommandEvent>,

    /// When the first record in `held` was read, if it has any.
    held_from: Option<tokio::time::Instant>,

    /// The id of the last record read, matched or not.
    read_cursor: Option<String>,

    failures: u32,

    /// From when the run is owed word that the command works, if it is.
    followed_from: Option<tokio::time::Instant>,

    /// The update that the lines that showed it works make, to deliver next.
    ready: Option<Update<CommandState, CommandEvent>>,

    backoff: Duration,
    restart_at: Option<tokio::time::Instant>,
    checkpointed_at: tokio::time::Instant,
}

impl StreamSource {
    /// A stream that delivers `start` as its first checkpoint, and then starts its command,
    /// under `supervisor`.
    fn new(spec: Spec, pacing: Pacing, start: CommandState, supervisor: &Supervisor) -> Self {
        Self {
            spec,
            pacing,
            supervisor: supervisor.clone(),
            read_cursor: start.cursor.clone(),
            saved: start,
            is_started: false,
            is_done: false,
            running: None,
            held: Vec::new(),
            held_from: None,
            failures: 0,
            followed_from: None,
            ready: None,
            backoff: FIRST_BACKOFF,
            restart_at: None,
            checkpointed_at: tokio::time::Instant::now(),
        }
    }

    /// Takes in the records among `lines`, dropping a first line at the cursor it started
    /// from. Returns whether there were any others.
    fn take_lines(&mut self, lines: Vec<String>) -> bool {
        let now = Time::now();
        let mut has_records = false;

        for line in lines {
            let Some(running) = self.running.as_mut() else {
                continue;
            };

            let is_first = std::mem::replace(&mut running.is_first_line, false);

            match parse_record(&self.spec, &line) {
                Ok((id, _record)) if is_first && running.cursor.as_ref() == Some(&id) => {}
                Ok((id, record)) => {
                    if let Some(record) = record {
                        self.held_from.get_or_insert_with(tokio::time::Instant::now);
                        self.held.push(CommandEvent::Record {
                            id: id.clone(),
                            time: now,
                            record,
                        });
                    }

                    self.read_cursor = Some(id);
                    has_records = true;
                }
                Err(error) => {
                    tracing::warn!("{}: skipped a line: {error}", self.spec.invocation.key)
                }
            }
        }

        has_records
    }

    /// The update that reports what's held, with the cursor past it. If nothing is, it only
    /// moves the cursor, and the deadline stays, for what the command has yet to print again.
    fn report(&mut self) -> Update<CommandState, CommandEvent> {
        let events = std::mem::take(&mut self.held);
        let held_since = self.saved.held_since.filter(|_since| events.is_empty());
        self.held_from = None;

        Update {
            events,
            state: CommandState {
                cursor: self.read_cursor.clone(),
                held_since,
                ..self.saved.clone()
            },
        }
    }

    /// Since when the records in `held` have been, by this run or an earlier one, if it has
    /// any. The command may have yet to print again what an earlier start read.
    fn held_since(&self) -> Option<Time> {
        self.saved.held_since.filter(|_since| !self.held.is_empty())
    }

    /// When the rest of what's held should have come, if anything is held.
    fn rest_due(&self) -> Option<tokio::time::Instant> {
        let Delay(delay) = self.pacing.delay;

        self.held_from.map(|from| from + REST_WAIT.min(delay))
    }

    /// What to deliver now, if anything: the report, once due or without a delay; the
    /// checkpoint that starts holding; or a checkpoint of the cursor, at most once a minute.
    fn choose(&mut self, is_final: bool) -> Option<Update<CommandState, CommandEvent>> {
        let delay = self.pacing.delay;
        let now = Time::now();
        let held_since = self.held_since();

        if held_since.is_some() {
            let has_rest = self
                .rest_due()
                .is_none_or(|due| due <= tokio::time::Instant::now());

            (is_final || (has_rest && delay.is_due(held_since, now))).then(|| self.report())
        } else if !self.held.is_empty() && delay.is_on() && !is_final {
            Some(Update::checkpoint(
                self.saved.clone().with_held_since(Some(now)),
            ))
        } else {
            let is_cursor_due = self.read_cursor != self.saved.cursor
                && (is_final || self.checkpointed_at.elapsed() >= CURSOR_CHECKPOINT);

            (!self.held.is_empty() || is_cursor_due).then(|| self.report())
        }
    }

    /// Records `update` as delivered, and wraps it.
    fn deliver(
        &mut self,
        update: Update<CommandState, CommandEvent>,
    ) -> Step<CommandState, CommandEvent> {
        self.saved = update.state.clone();
        self.checkpointed_at = tokio::time::Instant::now();

        Step::Update(update)
    }

    /// When the held records fall due, if any are held.
    fn due(&self) -> Option<tokio::time::Instant> {
        let held_since = self.held_since()?;
        let wait = self
            .pacing
            .delay
            .wait(Some(held_since), MAX_BACKOFF, Time::now());

        self.rest_due()
            .max(Some(tokio::time::Instant::now() + wait))
    }

    /// Whether the run is owed word that the command has just worked, which it's then given.
    fn take_followed(&mut self) -> bool {
        self.followed_from
            .take_if(|from| *from <= tokio::time::Instant::now())
            .is_some()
    }

    /// Handles the command's end: in one-pass mode, the end of the look; otherwise a restart
    /// after the backoff, counting a failed start. Returns the step to take, if any.
    async fn end(&mut self) -> Result<Option<Step<CommandState, CommandEvent>>, SourceError> {
        let Some(mut running) = self.running.take() else {
            return Ok(None);
        };

        let status = running.command.child.wait().await.map_err(|error| {
            SourceError::Failed(Box::new(CommandError::Wait {
                program: self.spec.invocation.program.clone(),
                error,
            }))
        })?;

        let stayed_up = running.started.elapsed() >= STAYED_UP;

        // Its stderr is forwarded on in the background until it closes.
        running.command.finish();

        let is_failure = !status.success() && !stayed_up;

        if self.pacing.once && !status.success() {
            return Err(SourceError::Failed(Box::new(CommandError::Failed(
                describe_status(status),
            ))));
        }

        if stayed_up {
            self.backoff = FIRST_BACKOFF;
        }

        self.restart_at = Some(tokio::time::Instant::now() + self.backoff);
        self.backoff = (self.backoff * 2).min(MAX_BACKOFF);

        self.failures = if is_failure { self.failures + 1 } else { 0 };

        if is_failure {
            tracing::warn!("{}: {}", self.spec.invocation.key, describe_status(status));
        }

        let step = if self.pacing.once {
            self.is_done = true;

            Some(
                self.choose(true)
                    .map_or(Step::Done, |update| self.deliver(update)),
            )
        } else if is_failure {
            let fault = Fault::new(describe_status(status), Reach::Unknown);

            Some(if self.failures == DOWN_AFTER {
                Step::Down(fault)
            } else {
                Step::Failing(fault)
            })
        } else {
            self.take_followed().then_some(Step::Up)
        };

        Ok(step)
    }

    /// Starts the command, after its backoff if it's been started before.
    async fn start(&mut self) -> Result<(), SourceError> {
        if let Some(restart_at) = self.restart_at.take() {
            tokio::time::sleep_until(restart_at).await;
        }

        self.held.clear();
        self.held_from = None;
        self.read_cursor = self.saved.cursor.clone();

        let running = start_stream(
            &self.spec,
            self.saved.cursor.as_ref(),
            self.pacing.once,
            &self.supervisor,
        )
        .map_err(|error| SourceError::Failed(Box::new(error)))?;

        self.running = Some(running);

        Ok(())
    }

    /// When the command will have stayed up long enough to count as working without a record,
    /// if the run follows the source.
    fn proven(&self) -> Option<tokio::time::Instant> {
        let from = self.followed_from?;
        let running = self.running.as_ref()?;

        Some(from.max(running.started + STAYED_UP))
    }

    /// Streams until there's a step to take.
    async fn stream(&mut self) -> Result<Step<CommandState, CommandEvent>, SourceError> {
        loop {
            if self.running.is_none() {
                self.start().await?;
            }

            let proven = self.proven();

            if proven.is_some_and(|proven| proven <= tokio::time::Instant::now()) {
                self.followed_from = None;

                break Ok(Step::Up);
            }

            let due = [self.due(), proven].into_iter().flatten().min();
            let spec = self.spec.clone();

            let read = match (self.running.as_mut(), due) {
                (Some(running), Some(due)) => {
                    tokio::time::timeout_at(due, read_lines(running, &spec))
                        .await
                        .ok()
                }
                (Some(running), None) => Some(read_lines(running, &spec).await),
                (None, _) => Some(Read::Ended),
            };

            let step = match read {
                Some(Read::Lines(lines)) => {
                    let has_records = self.take_lines(lines);
                    let update = self.choose(false);

                    if has_records {
                        self.failures = 0;
                    }

                    if has_records && self.take_followed() {
                        self.ready = update;

                        Some(Step::Up)
                    } else {
                        update.map(|update| self.deliver(update))
                    }
                }
                Some(Read::Ended) => self.end().await?,
                None => self.choose(false).map(|update| self.deliver(update)),
            };

            if let Some(step) = step {
                break Ok(step);
            }
        }
    }
}

impl Source for StreamSource {
    type State = CommandState;

    type Event = CommandEvent;

    async fn next(&mut self) -> Result<Step<CommandState, CommandEvent>, SourceError> {
        if self.is_done {
            Ok(Step::Done)
        } else if !self.is_started {
            self.is_started = true;

            Ok(Step::Update(Update::checkpoint(self.saved.clone())))
        } else if let Some(update) = self.ready.take() {
            Ok(self.deliver(update))
        } else {
            self.stream().await
        }
    }

    fn saved(&mut self) {}

    fn follow(&mut self, from: tokio::time::Instant) {
        self.followed_from = Some(from);
    }
}

/// The command source type, whose sources are each built on their own, under the run's
/// process supervisor.
pub struct CommandType;

impl TypedSourceType for CommandType {
    type Settings = CommandConfig;

    type State = CommandState;

    const KIND: &'static str = TYPE;

    fn needs(&self, _configs: &Configs<CommandConfig>) -> Needs {
        Needs::from([supervisor::SERVICE])
    }

    fn build(
        &self,
        configs: Configs<CommandConfig>,
        stored: Stored,
        policy: Policy,
        services: &Services,
    ) -> Result<Built, ConfigError> {
        let supervisor = Supervisor::among(services, TYPE)?;

        Built::of(&configs.sources, &stored, |config, state| {
            config.watch(state, policy, &configs.directory, supervisor)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use tokio_util::sync::CancellationToken;

    use crate::command::supervisor::SupervisorType;
    use crate::config::SourceConfig;
    use crate::registry::SourceType;
    use crate::service;
    use crate::service::Service;
    use crate::service::ServiceTypes;

    /// How long a test waits for a process to start, or to be gone once stopped: generously,
    /// since a loaded machine can take seconds to do either, and well short of the 30 seconds
    /// a stray `sleep 30` lasts by itself.
    const PROCESS_WAIT: Duration = Duration::from_secs(10);

    fn config(yaml: &str) -> CommandConfig {
        crate::yaml::from_str(yaml).unwrap()
    }

    fn spec(config: &CommandConfig) -> Spec {
        config.spec(std::env::temp_dir())
    }

    fn fixed_time() -> Time {
        Time::parse("2026-08-01T16:00:00Z").unwrap()
    }

    /// Polls once with `config`'s command against `saved`.
    async fn poll(
        config: &CommandConfig,
        saved: &CommandState,
    ) -> Result<Polled<CommandState, CommandEvent>, PollError> {
        let mut poller = CommandPoller {
            spec: spec(config),
            supervisor: Supervisor::default(),
        };

        poller.poll(saved).await
    }

    fn failure(polled: Result<Polled<CommandState, CommandEvent>, PollError>) -> String {
        match polled {
            Err(PollError::Transient(error)) => error.to_string(),
            other => panic!("not a transient failure: {other:?}"),
        }
    }

    fn is_alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    /// Whether `pid` has gone within [`PROCESS_WAIT`], polling.
    async fn goes(pid: i32) -> bool {
        let deadline = tokio::time::Instant::now() + PROCESS_WAIT;

        while is_alive(pid) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        !is_alive(pid)
    }

    /// The pid a command wrote to `path`, once it has.
    async fn started_pid(path: &Path) -> i32 {
        loop {
            let written = std::fs::read_to_string(path).unwrap_or_default();

            if let Ok(pid) = written.trim().parse() {
                break pid;
            }

            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// What a command wrote to `path`, once it has written a whole line.
    async fn written_line(path: &Path) -> String {
        loop {
            let written = std::fs::read_to_string(path).unwrap_or_default();

            if written.ends_with('\n') {
                break written;
            }

            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[test]
    fn command_digest_matches_python() {
        let argv = vec![
            "printf".to_owned(),
            "h\u{e9}llo \u{2603} \u{1d11e}\u{7f}\t\"".to_owned(),
        ];

        let text = command_digest("poll", Some("text"), &argv, "/home/me", None);
        let json = command_digest(
            "poll",
            Some("json"),
            &[
                "sh".to_owned(),
                "-c".to_owned(),
                "cat jobs.jsonl".to_owned(),
            ],
            "/srv/jobs",
            Some("id"),
        );

        assert_eq!(text, "ed6d022807766a67");
        assert_eq!(json, "3b12f282e9cab558");
    }

    #[test]
    fn output_digest_matches_python() {
        assert_eq!(
            output_digest("h\u{e9}llo\n\n"),
            "3c48591d8d098a4538f5e013dfcf406e948eac4d3277b10bf614e295d6068179"
        );
    }

    #[test]
    fn check_refuses_settings_another_mode_takes() {
        let stream = config("{name: app-log, mode: stream, argv: [tail], timeout: 5s}");
        let text = config("{name: app-log, argv: [cat], include: [{state: open}]}");
        let poll = config("{name: app-log, argv: [cat], max_line: 100}");

        assert_eq!(
            stream.check().unwrap_err().to_string(),
            "not for a stream: timeout"
        );
        assert_eq!(
            text.check().unwrap_err().to_string(),
            "not for a text poll: include"
        );
        assert_eq!(
            poll.check().unwrap_err().to_string(),
            "not for a text poll: max_line"
        );
    }

    #[test]
    fn check_matches_start_after_to_the_format() {
        let listed_text = config("{name: app-log, argv: [cat], start_after: []}");
        let json_text = config("{name: jobs, format: json, argv: [cat], start_after: done}");
        let empty_cursor = config("{name: app-log, mode: stream, argv: [tail], start_after: ''}");
        let json = config("{name: jobs, format: json, argv: [cat], start_after: [42, job-7]}");

        assert!(listed_text.check().is_err());
        assert!(json_text.check().is_err());
        assert!(empty_cursor.check().is_err());
        assert_eq!(
            json.start_after,
            Some(StartAfter::Ids(vec!["42".to_owned(), "job-7".to_owned()]))
        );
        assert!(json.check().is_ok());
    }

    #[test]
    fn deserialize_refuses_a_bad_name_variable_or_argv() {
        let parse = |yaml: &str| crate::yaml::from_str::<CommandConfig>(yaml);

        assert!(parse("{name: -app, argv: [cat]}").is_err());
        assert!(parse("{name: app, argv: []}").is_err());
        assert!(parse("{name: app, argv: [cat], env: {1A: x}}").is_err());
        assert!(parse("{name: app, argv: [cat], shell: true}").is_err());
    }

    #[test]
    fn resolve_takes_poll_defaults_only_for_a_poll() {
        let defaults = CommandDefaults {
            poll_interval: Some(Span(Duration::from_secs(5))),
            timeout: Some(Span(Duration::from_secs(2))),
            delay: Some(Span(Duration::from_secs(60))),
            quiet_after: None,
        };

        let poll = config("{name: app, argv: [cat], timeout: 9s}").resolve(&defaults);
        let stream = config("{name: app, mode: stream, argv: [tail]}").resolve(&defaults);

        assert_eq!(poll.poll_interval, Some(Span(Duration::from_secs(5))));
        assert_eq!(poll.timeout, Some(Span(Duration::from_secs(9))));
        assert_eq!(stream.poll_interval, None);
        assert_eq!(stream.timeout, None);
        assert_eq!(stream.delay, Some(Span(Duration::from_secs(60))));
        assert!(stream.check().is_ok());
    }

    #[test]
    fn stamp_starts_afresh_for_another_command_keeping_changes() {
        let saved = CommandState {
            command: Some("0123456789abcdef".to_owned()),
            output: Some("digest".to_owned()),
            changes: 4,
            ..CommandState::default()
        };

        let same = stamp(Some(saved.clone()), "0123456789abcdef");
        let other = stamp(Some(saved.clone()), "fedcba9876543210");

        assert_eq!(same, saved);
        assert_eq!(
            other,
            CommandState {
                command: Some("fedcba9876543210".to_owned()),
                changes: 4,
                ..CommandState::default()
            }
        );
    }

    #[test]
    fn describe_says_where_it_is_up_to() {
        let state = serde_json::json!({"type": "command", "ids": ["a", "b"], "changes": 1});

        assert_eq!(
            CommandConfig::describe(&state).unwrap(),
            "knowing 2 ids, 1 change"
        );
    }

    #[test]
    fn find_text_baselines_silently_then_reports_a_change() {
        let fresh = CommandState::default();

        let baseline = find_text(&fresh, "status: running\n", fixed_time());
        let unchanged = find_text(&baseline.state, "status: running", fixed_time());
        let changed = find_text(&baseline.state, "status: done\n\n", fixed_time());

        assert!(baseline.events.is_empty());
        assert!(unchanged.events.is_empty());
        assert_eq!(unchanged.state, baseline.state);
        assert_eq!(
            changed.events,
            vec![CommandEvent::Changed {
                id: "changed:1".to_owned(),
                time: fixed_time(),
                output: "status: done".to_owned(),
            }]
        );
        assert_eq!(changed.state.changes, 1);
    }

    #[test]
    fn find_json_reports_new_ids_that_include_matches_cut_to_fields() {
        let config = config(
            "{name: jobs, format: json, argv: [cat], include: [{state: open}], fields: [id, title]}",
        );
        let spec = spec(&config);
        let saved = CommandState {
            ids: Some(vec!["1".to_owned()]),
            changes: 2,
            ..CommandState::default()
        };
        let output = concat!(
            "{\"id\": 1, \"state\": \"open\", \"title\": \"Old\"}\n",
            "not json\n",
            "\n",
            "{\"id\": \"job-2\", \"state\": \"open\", \"title\": \"New\"}\n",
            "{\"id\": \"job-2\", \"state\": \"open\", \"title\": \"Repeat\"}\n",
            "{\"id\": \"job-3\", \"state\": \"closed\", \"title\": \"Closed\"}\n",
        );

        let polled = find_json(&spec, &saved, output, fixed_time());

        let record = serde_json::from_str(r#"{"id": "job-2", "title": "New"}"#).unwrap();
        assert_eq!(
            polled.events,
            vec![CommandEvent::Record {
                id: "3:job-2".to_owned(),
                time: fixed_time(),
                record,
            }]
        );
        assert_eq!(
            polled.state.ids,
            Some(vec!["1".to_owned(), "job-2".to_owned()])
        );
        assert_eq!(polled.state.changes, 3);
    }

    #[test]
    fn serialize_writes_events_with_their_type_first() {
        let event = CommandEvent::Changed {
            id: "changed:1".to_owned(),
            time: fixed_time(),
            output: "done".to_owned(),
        };

        let json = serde_json::to_string(&event).unwrap();

        assert_eq!(
            json,
            r#"{"type":"command.changed","id":"changed:1","time":"2026-08-01T16:00:00.000Z","output":"done"}"#
        );
    }

    #[tokio::test]
    async fn poll_reports_a_change_in_a_file_it_reads() {
        let directory = tempfile::tempdir().unwrap();
        let status = directory.path().join("status");
        std::fs::write(&status, "running\n").unwrap();
        let config = config(&format!(
            "{{name: status, argv: [cat, '{}']}}",
            status.display()
        ));

        let baseline = poll(&config, &CommandState::default()).await.unwrap();
        std::fs::write(&status, "done\n").unwrap();
        let changed = poll(&config, &baseline.state).await.unwrap();

        assert!(baseline.events.is_empty());
        assert!(
            matches!(&changed.events[..], [CommandEvent::Changed { output, .. }] if output == "done")
        );
    }

    #[tokio::test]
    async fn poll_counts_a_non_zero_exit_as_transient_with_stderr() {
        let config = config(
            "{name: broken, argv: [sh, -c, 'echo starting >&2; echo no route >&2; exit 3']}",
        );

        let polled = poll(&config, &CommandState::default()).await;

        assert_eq!(failure(polled), "exit status 3: no route");
    }

    #[tokio::test]
    async fn poll_fails_a_command_that_prints_too_much() {
        let config = config("{name: chatty, argv: [printf, 0123456789], max_output: 4}");

        let polled = poll(&config, &CommandState::default()).await;

        assert_eq!(failure(polled), "printed more than 4 bytes");
    }

    /// A poll of `script`, which writes the pid of a background process to `pid_file`, stopped
    /// by its `timeout`: the failure, and the pid, if the shell wrote it in time.
    async fn poll_past_timeout(
        script: &str,
        timeout: &str,
        pid_file: &Path,
    ) -> (String, Option<i32>) {
        let config = config(&format!(
            "{{name: slow, argv: [sh, -c, \"{script}\"], timeout: {timeout}}}"
        ));

        let polled = poll(&config, &CommandState::default()).await;
        let written = std::fs::read_to_string(pid_file).unwrap_or_default();

        (failure(polled), written.trim().parse().ok())
    }

    #[tokio::test]
    async fn poll_stops_the_group_of_a_command_past_its_timeout() {
        let directory = tempfile::tempdir().unwrap();
        let pid_file = directory.path().join("pid");
        let script = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
        let mut stopped = None;

        // A loaded machine can take seconds to start the shell's background process, so each
        // try gives it longer before the timeout stops the command.
        for timeout in ["300ms", "2s", "10s"] {
            if stopped.is_none() {
                let (failure, pid) = poll_past_timeout(&script, timeout, &pid_file).await;

                stopped = pid.map(|pid| (timeout, failure, pid));
            }
        }

        let (timeout, failure, pid) = stopped.expect("the shell starts its background process");

        // The shell can report its stopped job on stderr, which ends the message.
        let reason = format!("still running after {timeout}");
        assert!(failure.starts_with(&reason), "{failure}");
        assert!(goes(pid).await);
    }

    /// Polls, under `supervisor`, a command that runs in `directory` with `trap` as its
    /// SIGTERM trap, and starts a background process, writing its pid to `pid` once the trap
    /// is set. The poll is dropped once it has, however long that takes, so that there's a
    /// trap to run and a group to stop. Returns that process's pid. The command then loops on
    /// `sleep 1` rather than `wait`ing: once the signal ends what its last command waits on,
    /// sh can exit without running a pending trap.
    async fn drop_mid_poll(directory: &Path, trap: &str, supervisor: &Supervisor) -> i32 {
        let script = format!(
            "cd '{}' && trap '{trap}' TERM; sleep 30 & echo $! > pid; \
             i=0; while [ $i -lt 30 ]; do sleep 1; i=$((i + 1)); done",
            directory.display()
        );
        let config = config(&format!("{{name: slow, argv: [sh, -c, \"{script}\"]}}"));
        let mut poller = CommandPoller {
            spec: spec(&config),
            supervisor: supervisor.clone(),
        };
        let saved = CommandState::default();
        let pid_file = directory.join("pid");

        tokio::time::timeout(PROCESS_WAIT, async {
            tokio::select! {
                polled = poller.poll(&saved) => panic!("polled: {polled:?}"),
                pid = started_pid(&pid_file) => pid,
            }
        })
        .await
        .unwrap()
    }

    /// The command traps SIGTERM by writing `stopped`, which appears before the supervisor
    /// closes only if taking the command over sent it.
    #[tokio::test]
    async fn poll_dropped_mid_run_is_sent_sigterm_as_the_supervisor_takes_it_over() {
        let directory = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::default();
        let trap = "echo stopped > stopped; exit 0";

        let pid = drop_mid_poll(directory.path(), trap, &supervisor).await;
        let stopped_file = directory.path().join("stopped");
        let stopped = tokio::time::timeout(PROCESS_WAIT, written_line(&stopped_file)).await;
        Box::new(supervisor).close().await;

        assert_eq!(stopped.ok().as_deref(), Some("stopped\n"));
        assert!(goes(pid).await);
    }

    /// The command ignores SIGTERM, so only SIGKILL stops its `sleep 30` within
    /// [`PROCESS_WAIT`].
    #[tokio::test]
    async fn poll_dropped_mid_run_is_killed_once_its_supervisor_is_dropped_unclosed() {
        let directory = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::default();

        let pid = drop_mid_poll(directory.path(), "", &supervisor).await;
        drop(supervisor);

        assert!(goes(pid).await);
    }

    #[tokio::test]
    async fn poll_fails_the_source_for_a_missing_command() {
        let config = config("{name: missing, argv: [botwatch-no-such-command]}");

        let polled = poll(&config, &CommandState::default()).await;

        assert!(matches!(polled, Err(PollError::Fatal(_))));
    }

    #[tokio::test]
    async fn watch_streams_records_dropping_a_first_line_at_its_cursor() {
        let config = config(
            r#"{name: log, mode: stream, start_after: a, argv: [sh, -c, 'printf "{\"id\": \"$BOTWATCH_CURSOR\"}\n{\"id\": \"b\"}\n"; sleep 5']}"#,
        );
        let mut source = config
            .watch(
                None,
                Policy::Run {
                    has_state_file: true,
                },
                &std::env::temp_dir(),
                &Supervisor::default(),
            )
            .unwrap();

        let start = source.next().await.unwrap();
        source.saved();
        let read = tokio::time::timeout(Duration::from_secs(5), source.next())
            .await
            .unwrap()
            .unwrap();

        let (Step::Update(start), Step::Update(read)) = (start, read) else {
            panic!("not updates");
        };
        assert_eq!(start.state["cursor"], "a");
        assert_eq!(read.events.len(), 1);
        assert_eq!(read.events[0]["id"], "b");
        assert_eq!(read.state["cursor"], "b");
    }

    /// The run before held the records, and their deadline passed before this one started. The
    /// command prints them again one by one, a moment after it starts.
    #[tokio::test]
    async fn watch_reports_all_that_a_stream_held_once_its_deadline_has_passed() {
        let config = config(
            r#"{name: log, mode: stream, delay: 1h, argv: [sh, -c, 'for id in a b c; do sleep 0.1; echo "{\"id\": \"$id\"}"; done; sleep 30']}"#,
        );
        let watch = |stored: Option<&Value>| {
            config
                .watch(
                    stored,
                    Policy::Run {
                        has_state_file: true,
                    },
                    &std::env::temp_dir(),
                    &Supervisor::default(),
                )
                .unwrap()
        };
        let Step::Update(mut earlier) = watch(None).next().await.unwrap() else {
            panic!("not a checkpoint");
        };
        earlier.state["held_since"] = serde_json::to_value(fixed_time()).unwrap();
        let mut source = watch(Some(&earlier.state));
        source.next().await.unwrap();
        source.saved();

        let first = tokio::time::timeout(PROCESS_WAIT, source.next())
            .await
            .unwrap()
            .unwrap();

        let Step::Update(first) = first else {
            panic!("not an update: {first:?}");
        };
        let ids: Vec<&Value> = first.events.iter().map(|event| &event["id"]).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert_eq!(first.state["held_since"], Value::Null);
    }

    /// The command starts again while a record is held, and prints one that `include` doesn't
    /// match before it. That's when it saves its cursor.
    #[tokio::test]
    async fn stream_keeps_its_deadline_as_it_saves_its_cursor_before_what_it_held() {
        let config = config(
            r#"{name: log, mode: stream, include: [{state: open}], argv: [sh, -c, 'echo "{\"id\": \"b\"}"; sleep 0.2; echo "{\"id\": \"c\", \"state\": \"open\"}"; sleep 30']}"#,
        );
        let pacing = Pacing {
            poll_interval: DEFAULT_POLL_INTERVAL,
            active: None,
            delay: Delay(Duration::from_secs(1)),
            once: false,
        };
        let held_since = Some(Time::now());
        let start = CommandState {
            cursor: Some("a".to_owned()),
            held_since,
            ..CommandState::default()
        };
        let mut source = StreamSource::new(spec(&config), pacing, start, &Supervisor::default());
        source.next().await.unwrap();
        source.checkpointed_at -= CURSOR_CHECKPOINT;

        let mut updates = Vec::new();

        for _ in 0..2 {
            let step = tokio::time::timeout(PROCESS_WAIT, source.next())
                .await
                .unwrap()
                .unwrap();

            let Step::Update(update) = step else {
                panic!("not an update: {step:?}");
            };
            updates.push(update);
        }

        assert_eq!(updates[0].events, []);
        assert_eq!(updates[0].state.cursor.as_deref(), Some("b"));
        assert_eq!(updates[0].state.held_since, held_since);
        assert_eq!(updates[1].events.len(), 1);
        assert_eq!(updates[1].state.held_since, None);
    }

    /// The steps, past its start, that a followed stream of `script` takes, up to `count`.
    async fn steps_followed(script: &str, count: usize) -> Vec<source::ErasedStep> {
        let config: CommandConfig = serde_json::from_value(serde_json::json!({
            "name": "log",
            "mode": "stream",
            "argv": ["sh", "-c", script],
        }))
        .unwrap();
        let mut source = config
            .watch(
                None,
                Policy::Run {
                    has_state_file: true,
                },
                &std::env::temp_dir(),
                &Supervisor::default(),
            )
            .unwrap();
        source.follow(tokio::time::Instant::now());
        source.next().await.unwrap();
        source.saved();

        let mut steps = Vec::new();

        for _ in 0..count {
            steps.push(source.next().await.unwrap());
        }

        steps
    }

    /// A second start prints a record, and each after it fails.
    #[tokio::test]
    async fn watch_reports_a_stream_down_again_after_it_has_worked_for_a_record() {
        let directory = tempfile::tempdir().unwrap();
        let tries = directory.path().join("tries");
        let script = format!(
            r#"echo >> {tries}; [ "$(wc -l < {tries})" -ne 2 ] || echo '{{"id": "a"}}'; exit 3"#,
            tries = tries.display()
        );

        let steps = steps_followed(&script, 6).await;

        let kinds: Vec<&str> = steps
            .iter()
            .map(|step| match step {
                Step::Failing(_) => "failing",
                Step::Down(_) => "down",
                Step::Up => "up",
                Step::Reached => "reached",
                Step::Update(_) => "update",
                Step::Done => "done",
            })
            .collect();
        assert_eq!(
            kinds,
            ["failing", "up", "update", "failing", "failing", "down"]
        );
    }

    #[tokio::test]
    async fn watch_says_how_a_followed_streams_starts_go() {
        let failing = steps_followed("exit 3", 2).await;
        let ended = steps_followed("exit 0", 1).await;
        let printing = steps_followed(r#"echo '{"id": "a"}'; exit 3"#, 2).await;

        assert!(matches!(
            failing.as_slice(),
            [Step::Failing(_), Step::Failing(_)]
        ));
        assert_eq!(ended, [Step::Up]);
        assert_eq!(printing[0], Step::Up);
        assert!(
            matches!(&printing[1], Step::Update(update) if update.events[0]["id"] == "a"),
            "{printing:?}"
        );
    }

    /// Paused, time skips to when the command has stayed up for long enough.
    #[tokio::test(start_paused = true)]
    async fn watch_says_a_followed_stream_works_once_it_has_stayed_up() {
        let started = tokio::time::Instant::now();

        let staying = steps_followed("sleep 30", 1).await;

        assert_eq!(staying, [Step::Up]);
        assert_eq!(started.elapsed(), STAYED_UP);
    }

    #[tokio::test]
    async fn watch_reports_the_first_poll_after_an_empty_start_after() {
        let config = config("{name: greeting, argv: [printf, hello], start_after: ''}");
        let mut source = config
            .watch(
                None,
                Policy::Run {
                    has_state_file: true,
                },
                &std::env::temp_dir(),
                &Supervisor::default(),
            )
            .unwrap();

        let start = source.next().await.unwrap();
        source.saved();
        let first = source.next().await.unwrap();

        let Step::Update(start) = start else {
            panic!("not a checkpoint: {start:?}");
        };
        let Step::Update(first) = first else {
            panic!("not an update: {first:?}");
        };
        assert_eq!(start.state["type"], "command");
        assert_eq!(
            start.state["command"].as_str().map(str::len),
            Some(DIGEST_LENGTH)
        );
        assert_eq!(first.events[0]["type"], "command.changed");
        assert_eq!(first.events[0]["output"], "hello");
        assert_eq!(first.state["changes"], 1);
    }

    #[tokio::test]
    async fn build_runs_a_command_in_the_configs_directory_with_the_types_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let source: SourceConfig = serde_json::from_value(serde_json::json!({
            "type": "command",
            "name": "here",
            "argv": ["pwd"],
            "start_after": "",
        }))
        .unwrap();
        let configs = Configs {
            sources: vec![source.clone()],
            defaults: Some(serde_json::json!({"quiet_after": "3d"})),
            token_command: None,
            directory: directory.path().canonicalize().unwrap(),
        };

        let mut types = ServiceTypes::new();
        types.insert(supervisor::SERVICE, Box::new(SupervisorType));
        let needs = SourceType::needs(&CommandType, &configs);
        let services = service::start(&types, &needs, &CancellationToken::new())
            .await
            .unwrap();

        let watched =
            SourceType::watched(&CommandType, &source, configs.defaults.as_ref()).unwrap();
        let mut built = SourceType::build(
            &CommandType,
            configs,
            Stored::new(),
            Policy::Peek,
            &services,
        )
        .unwrap();
        let (key, built) = &mut built.sources[0];
        built.next().await.unwrap();
        let first = built.next().await.unwrap();
        services.close().await;

        let Step::Update(first) = first else {
            panic!("not an update: {first:?}");
        };
        assert_eq!(*key, "command:here");
        assert_eq!(watched.quiet_after, Some(Duration::from_secs(3 * 86_400)));
        assert_eq!(
            first.events[0]["output"],
            directory
                .path()
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .as_ref()
        );
    }

    #[test]
    fn build_refuses_without_the_process_supervisor() {
        let source: SourceConfig = serde_json::from_value(serde_json::json!({
            "type": "command",
            "name": "here",
            "argv": ["pwd"],
        }))
        .unwrap();
        let configs = Configs {
            sources: vec![source],
            defaults: None,
            token_command: None,
            directory: "/home/me".into(),
        };

        let built = SourceType::build(
            &CommandType,
            configs,
            Stored::new(),
            Policy::Peek,
            &Services::default(),
        );

        assert!(matches!(built, Err(ConfigError::Type { kind, .. }) if kind == TYPE));
    }
}
