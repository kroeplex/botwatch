//! `botwatch show`: the config and the state file, checked and listed, as a table or as JSON.
//! It reads both files and changes neither.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use botwatch::command;
use botwatch::config::Ack;
use botwatch::config::Config;
use botwatch::duration::Span;
use botwatch::gcp_iam;
use botwatch::github;
use botwatch::pubsub;
use botwatch::pubsub::rings;
use botwatch::pubsub::rings::DoorbellConfig;
use botwatch::quiet::Activity;
use botwatch::slack;
use botwatch::slack::SlackConfig;
use botwatch::slack::follow;
use botwatch::slack::state::SlackState;
use botwatch::source;
use botwatch::state::StateFile;
use botwatch::time::Time;
use serde_json::Map;
use serde_json::Value;

use crate::types;
use crate::types::Typed;

/// Check and list the sources, and where each is up to: the config, and the state file if
/// given.
#[derive(clap::Args, Debug)]
pub struct ShowArgs {
    /// A YAML (or JSON) file naming the sources to watch.
    #[arg(long)]
    pub config: PathBuf,

    /// The state file to read.
    #[arg(long)]
    pub state: Option<PathBuf>,

    /// Print JSON instead.
    #[arg(long)]
    pub json: bool,
}

/// Each type's defaults, with every setting it takes, as `show --json` writes them.
const DEFAULT_SETTINGS: [(&str, &[&str]); 7] = [
    (
        "slack",
        &[
            "poll_interval",
            "exclude",
            "active_poll_interval",
            "active_window",
            "edit_window",
            "discover_threads",
            "quiet_after",
        ],
    ),
    ("github", &["poll_interval", "exclude", "quiet_after"]),
    ("file", &["poll_interval", "delay", "quiet_after"]),
    ("git", &["poll_interval", "delay", "quiet_after"]),
    ("pubsub", &["delay", "max_message", "quiet_after"]),
    ("gcp_iam", &["poll_interval", "quiet_after"]),
    (
        "command",
        &["poll_interval", "timeout", "delay", "quiet_after"],
    ),
];

/// The built-in settings of a Slack source, as `show --json` writes them.
fn slack_builtins() -> Value {
    serde_json::json!({
        "thread_ts": null,
        "poll_interval": Span(slack::DEFAULT_POLL_INTERVAL).to_string(),
        "active_poll_interval": Span(slack::DEFAULT_ACTIVE_POLL_INTERVAL).to_string(),
        "active_window": Span(slack::DEFAULT_ACTIVE_WINDOW).to_string(),
        "edit_window": Span(slack::DEFAULT_EDIT_WINDOW).to_string(),
        "exclude": [],
        "start_after": null,
        "discover_threads": false,
        "follow_threads": null,
        "quiet_after": null,
    })
}

/// The built-in settings of a Slack source's `follow_threads`, as `show --json` writes them.
fn follow_builtins() -> Value {
    serde_json::json!({
        "quiet_after": Span(follow::DEFAULT_QUIET_AFTER).to_string(),
        "limit": follow::DEFAULT_LIMIT,
        "exclude": [],
    })
}

/// The built-in settings of a file source, as `show --json` writes them.
fn file_builtins() -> Value {
    serde_json::json!({
        "include": [],
        "fields": null,
        "max_line": botwatch::file::DEFAULT_MAX_LINE,
        "poll_interval": Span(botwatch::file::DEFAULT_POLL_INTERVAL).to_string(),
        "delay": "0s",
        "quiet_after": null,
        "start_after": null,
    })
}

/// The built-in settings of a git source, as `show --json` writes them.
fn git_builtins() -> Value {
    serde_json::json!({
        "poll_interval": Span(botwatch::git::DEFAULT_POLL_INTERVAL).to_string(),
        "delay": "0s",
        "quiet_after": null,
        "start_after": null,
    })
}

/// The built-in settings of a command source, as `show --json` writes them.
fn command_builtins() -> Value {
    serde_json::json!({
        "mode": "poll",
        "format": "text",
        "id_field": command::DEFAULT_ID_FIELD,
        "include": [],
        "fields": null,
        "cwd": null,
        "env": {},
        "poll_interval": Span(command::DEFAULT_POLL_INTERVAL).to_string(),
        "timeout": Span(command::DEFAULT_TIMEOUT).to_string(),
        "delay": "0s",
        "max_output": command::DEFAULT_MAX_OUTPUT,
        "max_line": botwatch::file::DEFAULT_MAX_LINE,
        "quiet_after": null,
        "start_after": null,
    })
}

/// The built-in settings of a GitHub source, as `show --json` writes them.
fn github_builtins() -> Value {
    serde_json::json!({
        "poll_interval": Span(github::DEFAULT_POLL_INTERVAL).to_string(),
        "exclude": [],
        "quiet_after": null,
        "start_after": null,
    })
}

/// The built-in settings of a Pub/Sub source, as `show --json` writes them.
fn pubsub_builtins() -> Value {
    serde_json::json!({
        "topic": null,
        "include": [],
        "fields": null,
        "max_message": pubsub::DEFAULT_MAX_MESSAGE,
        "delay": "0s",
        "quiet_after": null,
        "start_after": null,
    })
}

/// The built-in settings of a `gcp_iam` source, as `show --json` writes them.
fn gcp_iam_builtins() -> Value {
    serde_json::json!({
        "member": null,
        "poll_interval": Span(gcp_iam::DEFAULT_POLL_INTERVAL).to_string(),
        "quiet_after": null,
        "start_after": null,
    })
}

/// The `doorbell` key, as `show --json` writes it, with its built-in poll interval.
fn full_doorbell(doorbell: &DoorbellConfig) -> Value {
    serde_json::json!({
        "poll_interval": Span(doorbell.safety_net()).to_string(),
        "pubsub": doorbell.pubsub,
    })
}

/// `object` with `defaults` filled in for the keys it lacks.
fn fill(mut object: Map<String, Value>, defaults: Value) -> Map<String, Value> {
    if let Value::Object(defaults) = defaults {
        for (name, value) in defaults {
            object.entry(name).or_insert(value);
        }
    }

    object
}

/// A configured source, as `show` lists it: its key, and its config as it runs, with its
/// type's defaults applied.
struct Listed {
    key: String,
    running: Typed,
}

/// Each source `config` watches, as `show` lists it, in the config's order.
fn list(config: &Config) -> anyhow::Result<Vec<Listed>> {
    config
        .sources()
        .iter()
        .map(|source| {
            let running = Typed::running(source, config)?;

            Ok(Listed {
                key: running.key(),
                running,
            })
        })
        .collect()
}

/// A source as it runs, with its `type`, its type's defaults and the built-in settings
/// applied.
fn full_settings(source: &Typed) -> Map<String, Value> {
    let written = source
        .to_config()
        .ok()
        .and_then(|config| serde_json::to_value(config).ok());

    let mut resolved = match written {
        Some(Value::Object(resolved)) => resolved,
        _ => Map::new(),
    };

    if let Some(Value::Object(follow)) = resolved.get_mut("follow_threads") {
        *follow = fill(std::mem::take(follow), follow_builtins());
    }

    let builtins = match source {
        Typed::Slack(_) => slack_builtins(),
        Typed::File(_) => file_builtins(),
        Typed::Git(_) => git_builtins(),
        Typed::Pubsub(_) => pubsub_builtins(),
        Typed::GcpIam(_) => gcp_iam_builtins(),
        Typed::Command(_) => command_builtins(),
        Typed::GitHub(_) => github_builtins(),
    };

    fill(resolved, builtins)
}

/// The config's defaults, with every setting of every type, as `show --json` writes them.
fn full_defaults(config: &Config) -> Value {
    let written = config
        .defaults
        .as_ref()
        .and_then(|defaults| serde_json::to_value(defaults).ok())
        .unwrap_or(Value::Null);

    let types: Map<String, Value> = DEFAULT_SETTINGS
        .iter()
        .map(|(kind, settings)| {
            let given = match written.get(kind) {
                Some(Value::Object(given)) => given.clone(),
                _ => Map::new(),
            };

            let unset: Map<String, Value> = settings
                .iter()
                .map(|setting| {
                    let empty = if *setting == "exclude" {
                        Value::Array(Vec::new())
                    } else {
                        Value::Null
                    };

                    ((*setting).to_owned(), empty)
                })
                .collect();

            (
                (*kind).to_owned(),
                Value::Object(fill(given, Value::Object(unset))),
            )
        })
        .collect();

    Value::Object(types)
}

/// The command that prints the token of the type `kind`, as the config writes it, if it
/// gives one.
fn token_command<'config>(config: &'config Config, kind: &str) -> Option<&'config Value> {
    config.tokens.as_ref()?.get(kind)
}

/// The config's token commands, by each type that reads a token, as `show --json` writes
/// them.
fn full_tokens(config: &Config) -> Value {
    let commands: Map<String, Value> = types::TOKENS
        .iter()
        .map(|(kind, _variable)| {
            let command = token_command(config, kind).cloned().unwrap_or_default();

            ((*kind).to_owned(), command)
        })
        .collect();

    Value::Object(commands)
}

/// `source`'s Slack config, if it's a Slack source.
fn as_slack(source: &Listed) -> Option<&SlackConfig> {
    match &source.running {
        Typed::Slack(slack) => Some(slack),
        _ => None,
    }
}

/// The keys in `state` that aren't configured, sorted.
fn unlisted<'state>(
    listed: &[Listed],
    state: &'state StateFile,
) -> impl Iterator<Item = &'state String> {
    state
        .sources
        .keys()
        .filter(|key| !listed.iter().any(|source| source.key == **key))
}

/// The keys in `state` of the threads that `source`, one of `listed`, follows, sorted.
fn followed<'state>(
    source: &Listed,
    listed: &[Listed],
    state: &'state StateFile,
) -> Vec<&'state String> {
    let slack = as_slack(source);

    unlisted(listed, state)
        .filter(|key| slack.is_some_and(|slack| slack.follows(key)))
        .collect()
}

/// The keys in `state` that are neither configured nor followed, sorted.
fn unconfigured<'state>(listed: &[Listed], state: &'state StateFile) -> Vec<&'state String> {
    unlisted(listed, state)
        .filter(|key| {
            !listed
                .iter()
                .filter_map(as_slack)
                .any(|slack| slack.follows(key))
        })
        .collect()
}

/// What `show --json` prints.
fn shown(config: &Config, listed: &[Listed], state: &StateFile) -> Value {
    let sources: Vec<Value> = listed
        .iter()
        .map(|source| {
            serde_json::json!({
                "key": source.key,
                "config": full_settings(&source.running),
                "state": state.sources.get(&source.key),
                "active": state.active.get(&source.key),
            })
        })
        .collect();

    let followed: Vec<Value> = listed
        .iter()
        .flat_map(|source| {
            followed(source, listed, state).into_iter().map(|key| {
                serde_json::json!({
                    "key": key,
                    "followed_by": source.key,
                    "state": state.sources.get(key),
                })
            })
        })
        .collect();

    serde_json::json!({
        "quiet_timeout": Span(config.quiet_timeout()).to_string(),
        "linger": Span(config.linger()).to_string(),
        "ack": config.ack(),
        "tokens": full_tokens(config),
        "defaults": full_defaults(config),
        "doorbell": rings::doorbell(config).ok().flatten().as_ref().map(full_doorbell),
        "sources": sources,
        "followed": followed,
        "unconfigured_state": unconfigured(listed, state),
        "buffered": state.buffer.len(),
        "oldest_buffered": state.buffer.first(),
    })
}

/// A duration setting's text as a duration, or zero if it isn't one.
fn duration_of(value: Option<&Value>) -> Duration {
    value
        .and_then(Value::as_str)
        .and_then(|text| text.parse::<Span>().ok())
        .map_or(Duration::ZERO, |Span(duration)| duration)
}

/// How often a source polls, such as `every 30s, 10s while active`, and for how long it
/// reports edits, such as `, edits within 15m`.
fn describe_pace(settings: &Map<String, Value>) -> String {
    let poll_interval = duration_of(settings.get("poll_interval"));
    let active_window = duration_of(settings.get("active_window"));

    let active = if settings.contains_key("active_poll_interval") && !active_window.is_zero() {
        duration_of(settings.get("active_poll_interval"))
    } else {
        poll_interval
    };

    let pace = if active < poll_interval {
        format!(
            "every {}, {} while active",
            Span(poll_interval),
            Span(active)
        )
    } else {
        format!("every {}", Span(poll_interval))
    };

    let edit_window = duration_of(settings.get("edit_window"));
    let edits = if edit_window.is_zero() {
        String::new()
    } else {
        format!(", edits within {}", Span(edit_window))
    };

    format!("{pace}{edits}")
}

/// How a source reads, whether it discovers or follows threads, how long it holds what it
/// finds, and after how long it's reported quiet, such as `every 1s, delay 30s, reported
/// quiet after 72h`.
fn describe_settings(settings: &Map<String, Value>) -> String {
    let topic = settings
        .get("topic")
        .and_then(Value::as_str)
        .map_or_else(String::new, |topic| format!(", on {topic}"));

    let reads = if settings.get("type").and_then(Value::as_str) == Some(pubsub::TYPE) {
        format!("pulled{topic}")
    } else if settings.get("mode").and_then(Value::as_str) == Some("stream") {
        "streamed".to_owned()
    } else {
        describe_pace(settings)
    };

    let discovers = if settings.get("discover_threads") == Some(&Value::Bool(true)) {
        ", discovers threads"
    } else if settings.get("follow_threads").is_some_and(Value::is_object) {
        ", follows threads"
    } else {
        ""
    };

    let delay = duration_of(settings.get("delay"));
    let delayed = if delay.is_zero() {
        String::new()
    } else {
        format!(", delay {}", Span(delay))
    };

    let quiet_after = duration_of(settings.get("quiet_after"));
    let quiet = if quiet_after.is_zero() {
        String::new()
    } else {
        format!(", reported quiet after {}", Span(quiet_after))
    };

    format!("{reads}{discovers}{delayed}{quiet}")
}

/// The state a source starts from on its next run, from its `start_after`, if it has one.
fn start_state(source: &Typed) -> Option<Value> {
    match source {
        Typed::Slack(slack) => slack
            .start_after
            .map(|after| serde_json::json!({"type": "slack", "after": after})),
        Typed::File(file) => file
            .start_after
            .map(|offset| serde_json::json!({"type": "file", "offset": offset})),
        Typed::Git(git) => git
            .start_after
            .as_ref()
            .map(|cursor| serde_json::json!({"type": "git", "cursor": cursor})),
        Typed::Pubsub(source) => source
            .start_after
            .map(|started| serde_json::json!({"type": pubsub::TYPE, "started": started})),
        Typed::GcpIam(source) => source.start_after.as_ref().map(|bindings| {
            let selected = gcp_iam::select_bindings(bindings, source.member.as_deref());

            serde_json::json!({"type": gcp_iam::TYPE, "bindings": selected, "changes": 0})
        }),
        Typed::GitHub(github) => github
            .start_state()
            .map(|state| serde_json::json!({"type": github::TYPE, "after": state.after})),
        Typed::Command(command) => {
            let start_after = serde_json::to_value(&command.start_after).ok()?;
            let is_stream = command.mode == Some(command::Mode::Stream);

            match start_after {
                Value::Array(ids) => {
                    let mut ids: Vec<String> = ids
                        .iter()
                        .filter_map(|id| id.as_str().map(str::to_owned))
                        .collect();
                    ids.sort();

                    Some(serde_json::json!({"type": "command", "ids": ids}))
                }
                Value::String(cursor) if is_stream => {
                    Some(serde_json::json!({"type": "command", "cursor": cursor}))
                }
                Value::String(output) => Some(serde_json::json!({
                    "type": "command",
                    "output": command::output_digest(&output),
                })),
                _ => None,
            }
        }
    }
}

/// How many threads a Slack top level that discovers them has recorded, as `, 1 thread
/// recorded`, or nothing for any other source.
fn describe_threads(source: &Typed, stored: &Value) -> String {
    let state: Option<SlackState> = match source {
        Typed::Slack(slack) if slack.discovers_threads() => {
            source::untag_state(slack::TYPE, Some(stored))
                .ok()
                .flatten()
        }
        _ => None,
    };

    state.map_or_else(String::new, |state| {
        let count = state.threads.len();
        let noun = if count == 1 { "thread" } else { "threads" };

        format!(", {count} {noun} recorded")
    })
}

/// Where a source is up to, with how many threads it has recorded if it discovers them, or
/// else where its next run starts it.
fn describe_position(source: &Typed, stored: Option<&Value>) -> String {
    let described = stored.and_then(|stored| {
        let position = source.describe(stored)?;

        Some(format!("{position}{}", describe_threads(source, stored)))
    });

    described.unwrap_or_else(|| {
        let start = start_state(source)
            .and_then(|start| source.describe(&start))
            .unwrap_or_else(|| "from now".to_owned());

        format!("starts {start} on its next run")
    })
}

/// Since when a source has been quiet, and when it was last reported, such as
/// `, quiet since 2026-08-01 16:00:00 UTC`.
fn describe_activity(active: Option<&Activity>) -> String {
    let quiet = active.map_or_else(String::new, |active| {
        format!(", quiet since {} UTC", active.at.to_seconds_text())
    });

    let reported = active
        .and_then(|active| active.reported)
        .map_or_else(String::new, |reported| {
            format!(", last reported {} UTC", reported.to_seconds_text())
        });

    format!("{quiet}{reported}")
}

/// How many events await acknowledgement, and which is the oldest.
fn describe_buffer(state: &StateFile) -> String {
    let count = state.buffer.len();
    let noun = if count == 1 { "event" } else { "events" };

    match state.buffer.first() {
        Some(oldest) => {
            let kind = oldest
                .event
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("?");

            let time = oldest
                .event
                .get("time")
                .and_then(Value::as_str)
                .and_then(|time| Time::parse(time).ok())
                .map_or_else(|| "?".to_owned(), Time::to_seconds_text);

            format!(
                "{count} {noun} awaiting acknowledgement, the oldest seq {}: {kind} from {} at {time} UTC",
                oldest.seq, oldest.source
            )
        }
        None => "no events awaiting acknowledgement".to_owned(),
    }
}

/// A JSON value as Python's `json.dumps` writes it, with a space after each `,` and `:`.
fn python_json(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(python_json).collect();

            format!("[{}]", items.join(", "))
        }
        Value::Object(fields) => {
            let fields: Vec<String> = fields
                .iter()
                .map(|(name, value)| {
                    format!("{}: {}", Value::String(name.clone()), python_json(value))
                })
                .collect();

            format!("{{{}}}", fields.join(", "))
        }
        scalar => scalar.to_string(),
    }
}

/// The doorbell, for people, such as `doorbell projects/my-project/subscriptions/botwatch-me
/// on projects/app-project/topics/slack-doorbells, safety net 5m`.
fn describe_doorbell(doorbell: &DoorbellConfig) -> String {
    format!(
        "doorbell {} on {}, safety net {}",
        doorbell.pubsub.subscription,
        doorbell.pubsub.topic,
        Span(doorbell.safety_net())
    )
}

/// Where a followed thread is up to, by its stored state, such as `after 2026-08-01
/// 16:00:00 UTC`.
fn describe_followed(stored: Option<&Value>) -> String {
    stored.and_then(SlackConfig::describe).unwrap_or_default()
}

/// The table `show` prints, line by line. A followed thread, which runs with the settings of
/// the source that follows it, comes right after that source.
fn table(
    config: &Config,
    listed: &[Listed],
    state: &StateFile,
    state_path: Option<&Path>,
) -> Vec<String> {
    let ack = match config.ack() {
        Ack::Explicit => "explicit",
        Ack::Exit => "exit",
    };

    let mut lines = vec![format!(
        "quiet_timeout {}, linger {}, ack {ack}",
        Span(config.quiet_timeout()),
        Span(config.linger())
    )];

    for (kind, _variable) in types::TOKENS {
        if let Some(command) = token_command(config, kind) {
            lines.push(format!("token for {kind} from {}", python_json(command)));
        }
    }

    let written = config
        .defaults
        .as_ref()
        .and_then(|defaults| serde_json::to_value(defaults).ok());

    if let Some(Value::Object(defaults)) = written {
        let by_kind: BTreeMap<&str, &Value> = defaults
            .iter()
            .map(|(kind, settings)| (kind.as_str(), settings))
            .collect();

        for (kind, _settings) in DEFAULT_SETTINGS {
            if let Some(settings) = by_kind.get(kind).filter(|settings| {
                settings
                    .as_object()
                    .is_some_and(|settings| !settings.is_empty())
            }) {
                lines.push(format!("defaults for {kind}: {}", python_json(settings)));
            }
        }
    }

    if let Some(doorbell) = rings::doorbell(config).ok().flatten() {
        lines.push(describe_doorbell(&doorbell));
    }

    let width = listed
        .iter()
        .flat_map(|source| {
            followed(source, listed, state)
                .into_iter()
                .chain([&source.key])
        })
        .map(|key| key.chars().count())
        .max()
        .unwrap_or(0);

    for source in listed {
        let key = &source.key;
        let settings = describe_settings(&full_settings(&source.running));

        let position = if state_path.is_some() {
            format!(
                "  {}{}",
                describe_position(&source.running, state.sources.get(key)),
                describe_activity(state.active.get(key))
            )
        } else {
            String::new()
        };

        lines.push(format!("  {key:<width$}  {settings}{position}"));

        lines.extend(followed(source, listed, state).into_iter().map(|key| {
            let position = describe_followed(state.sources.get(key));

            format!("  {key:<width$}  followed  {position}")
        }));
    }

    if listed.is_empty() {
        lines.push("  no sources".to_owned());
    }

    if let Some(state_path) = state_path {
        lines.push(describe_buffer(state));

        let unconfigured = unconfigured(listed, state);

        if !unconfigured.is_empty() {
            lines.push(format!(
                "In {} but no longer configured, dropped on the next run:",
                state_path.display()
            ));
            lines.extend(unconfigured.into_iter().map(|key| format!("  {key}")));
        }
    }

    lines
}

/// `botwatch show`.
pub fn show(args: ShowArgs) -> anyhow::Result<()> {
    let config = types::registry()?
        .load(&args.config)
        .with_context(|| format!("bad config {}", args.config.display()))?;

    let listed = list(&config)?;

    if let Some(path) = &args.state
        && !path.exists()
    {
        eprintln!("botwatch: no state file at {} yet", path.display());
    }

    let state = match &args.state {
        Some(path) => {
            StateFile::load(path).with_context(|| format!("bad state file {}", path.display()))?
        }
        None => StateFile::default(),
    };

    if args.json {
        let document = shown(&config, &listed, &state);
        println!("{}", serde_json::to_string_pretty(&document)?);
    } else {
        for line in table(&config, &listed, &state, args.state.as_deref()) {
            println!("{line}");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = r#"{
        "defaults": {"file": {"delay": "30s"}},
        "sources": [
            {"type": "file", "path": "/var/log/app.jsonl", "quiet_after": "3d"},
            {"type": "command", "name": "ci-status", "argv": ["gh", "run", "list"], "start_after": ""}
        ]
    }"#;

    const STATE: &str = r#"
version: 1
sources:
  file:/var/log/app.jsonl:
    type: file
    offset: 1834
    rewinds: 0
  file:/var/log/old.jsonl:
    type: file
    offset: 10
    rewinds: 0
active:
  file:/var/log/app.jsonl:
    at: '2026-08-01T16:00:00.000Z'
buffer:
- seq: 1785600200041
  source: file:/var/log/app.jsonl
  event:
    type: file.record_appended
    id: '0:1702'
    time: '2026-08-01T16:00:00.120Z'
    offset: 1702
    record: {}
next_seq: 1785600200042
generation: 1f2e3d4c5b6a7988
"#;

    fn config() -> Config {
        types::registry().unwrap().parse(CONFIG, true).unwrap()
    }

    #[test]
    fn shown_fills_in_defaults_and_lists_what_the_state_holds() {
        let state = StateFile::parse(STATE).unwrap();

        let config = config();

        let shown = shown(&config, &list(&config).unwrap(), &state);

        assert_eq!(shown["quiet_timeout"], "20m");
        assert_eq!(shown["ack"], "explicit");
        assert_eq!(shown["defaults"]["file"]["delay"], "30s");
        assert_eq!(shown["defaults"]["slack"]["exclude"], serde_json::json!([]));
        assert_eq!(shown["sources"][0]["config"]["delay"], "30s");
        assert_eq!(shown["sources"][0]["config"]["max_line"], 1_048_576);
        assert_eq!(shown["sources"][0]["state"]["offset"], 1834);
        assert_eq!(shown["sources"][1]["config"]["timeout"], "30s");
        assert_eq!(shown["sources"][1]["state"], Value::Null);
        assert_eq!(
            shown["unconfigured_state"],
            serde_json::json!(["file:/var/log/old.jsonl"])
        );
        assert_eq!(shown["buffered"], 1);
        assert_eq!(shown["oldest_buffered"]["seq"], 1_785_600_200_041u64);
    }

    #[test]
    fn table_describes_each_source_and_the_buffer() {
        let state = StateFile::parse(STATE).unwrap();

        let config = config();

        let lines = table(
            &config,
            &list(&config).unwrap(),
            &state,
            Some(Path::new("/home/me/state.yaml")),
        );

        assert_eq!(lines[0], "quiet_timeout 20m, linger 5s, ack explicit");
        assert_eq!(lines[1], r#"defaults for file: {"delay": "30s"}"#);
        assert!(lines[2].starts_with(
            "  file:/var/log/app.jsonl  every 1s, delay 30s, reported quiet after 72h  at byte 1834"
        ));
        assert!(lines[2].ends_with(", quiet since 2026-08-01 16:00:00 UTC"));
        assert!(
            lines[3].contains("every 1m  starts knowing its output e3b0c44298fc on its next run")
        );
        assert_eq!(
            lines[4],
            "1 event awaiting acknowledgement, the oldest seq 1785600200041: file.record_appended from file:/var/log/app.jsonl at 2026-08-01 16:00:00 UTC"
        );
        assert_eq!(lines[6], "  file:/var/log/old.jsonl");
    }

    #[test]
    fn table_starts_a_git_source_after_its_start_after() {
        let config = types::registry()
            .unwrap()
            .parse(
                r#"{"sources": [{
                    "type": "git",
                    "repo": "/home/me/src/botwatch",
                    "ref": "refs/heads/main",
                    "start_after": "0123456789abcdef0123456789abcdef01234567"
                }]}"#,
                true,
            )
            .unwrap();
        let listed = list(&config).unwrap();

        let lines = table(
            &config,
            &listed,
            &StateFile::default(),
            Some(Path::new("/home/me/state.yaml")),
        );
        let shown = shown(&config, &listed, &StateFile::default());

        assert_eq!(
            lines[1],
            "  git:/home/me/src/botwatch#refs/heads/main  every 5s  starts at 0123456789ab on its next run"
        );
        assert_eq!(shown["sources"][0]["config"]["delay"], "0s");
    }

    #[test]
    fn table_describes_a_slack_top_level_that_discovers_threads() {
        let config = types::registry()
            .unwrap()
            .parse(
                r#"{"sources": [{"type": "slack", "conversation": "C0123456789", "discover_threads": true}]}"#,
                true,
            )
            .unwrap();
        let state = StateFile::parse(
            r#"
version: 1
sources:
  slack:C0123456789:
    type: slack
    after: '1785600000.000200'
    threads:
      '1785590000.000000': '1785590100.000000'
generation: 1f2e3d4c5b6a7988
"#,
        )
        .unwrap();
        let listed = list(&config).unwrap();

        let lines = table(
            &config,
            &listed,
            &state,
            Some(Path::new("/home/me/state.yaml")),
        );
        let shown = shown(&config, &listed, &state);

        assert_eq!(
            lines[1],
            "  slack:C0123456789  every 30s, 10s while active, edits within 15m, discovers threads  after 2026-08-01 16:00:00 UTC, 1 thread recorded"
        );
        assert_eq!(shown["sources"][0]["config"]["edit_window"], "15m");
        assert_eq!(shown["sources"][0]["config"]["discover_threads"], true);
    }

    #[test]
    fn table_lists_a_followed_thread_after_the_source_that_follows_it() {
        let config = types::registry()
            .unwrap()
            .parse(
                r#"{"sources": [
                    {"type": "slack", "conversation": "C0123456789", "follow_threads": {"limit": 5}},
                    {"type": "slack", "conversation": "C0123456789", "thread_ts": "1785580000.000000"},
                    {"type": "slack", "conversation": "C9876543210"}
                ]}"#,
                true,
            )
            .unwrap();
        let state = StateFile::parse(
            r#"
version: 1
sources:
  slack:C0123456789:
    type: slack
    after: '1785600000.000200'
  slack:C0123456789/1785580000.000000:
    type: slack
    after: '1785580000.000000'
  slack:C0123456789/1785590000.000000:
    type: slack
    after: '1785600000.000100'
  slack:C9876543210/1785590000.000000:
    type: slack
    after: '1785600000.000100'
generation: 1f2e3d4c5b6a7988
"#,
        )
        .unwrap();
        let listed = list(&config).unwrap();

        let lines = table(
            &config,
            &listed,
            &state,
            Some(Path::new("/home/me/state.yaml")),
        );
        let shown = shown(&config, &listed, &state);

        assert!(lines[1].contains(", follows threads  after"), "{lines:?}");
        assert_eq!(
            lines[2],
            "  slack:C0123456789/1785590000.000000  followed  after 2026-08-01 16:00:00 UTC"
        );
        assert_eq!(
            shown["followed"],
            serde_json::json!([{
                "key": "slack:C0123456789/1785590000.000000",
                "followed_by": "slack:C0123456789",
                "state": {"type": "slack", "after": "1785600000.000100"},
            }])
        );
        assert_eq!(shown["sources"].as_array().unwrap().len(), 3);
        assert_eq!(
            shown["unconfigured_state"],
            serde_json::json!(["slack:C9876543210/1785590000.000000"])
        );
        assert_eq!(
            shown["sources"][0]["config"]["follow_threads"],
            serde_json::json!({"quiet_after": "168h", "limit": 5, "exclude": []})
        );
        assert_eq!(shown["sources"][2]["config"]["follow_threads"], Value::Null);
    }

    #[test]
    fn table_describes_google_cloud_sources_and_the_doorbell() {
        let config = types::registry()
            .unwrap()
            .parse(
                r#"
doorbell:
  pubsub:
    topic: projects/app-project/topics/slack-doorbells
    subscription: projects/my-project/subscriptions/botwatch-me
sources:
  - type: pubsub
    subscription: projects/my-project/subscriptions/alerts
    topic: projects/app-project/topics/alerts
    delay: 1m
  - type: gcp_iam
    resource: projects/my-project
    start_after: []
"#,
                false,
            )
            .unwrap();
        let state = StateFile::default();
        let listed = list(&config).unwrap();

        let lines = table(
            &config,
            &listed,
            &state,
            Some(Path::new("/home/me/state.yaml")),
        );
        let shown = shown(&config, &listed, &state);

        assert_eq!(
            lines[1],
            "doorbell projects/my-project/subscriptions/botwatch-me on projects/app-project/topics/slack-doorbells, safety net 5m"
        );
        assert!(lines[2].contains(
            "pulled, on projects/app-project/topics/alerts, delay 1m  starts from now on its next run"
        ));
        assert!(lines[3].contains("every 1m  starts knowing 0 bindings on its next run"));
        assert_eq!(shown["doorbell"]["poll_interval"], "5m");
        assert_eq!(shown["sources"][0]["config"]["type"], "pubsub");
        assert_eq!(shown["sources"][0]["config"]["max_message"], 1_048_576);
        assert_eq!(shown["sources"][1]["config"]["member"], Value::Null);
    }

    #[test]
    fn table_without_a_state_file_leaves_out_positions() {
        let lines = table(&Config::default(), &[], &StateFile::default(), None);

        assert_eq!(
            lines,
            ["quiet_timeout 20m, linger 5s, ack explicit", "  no sources"]
        );
    }
}
