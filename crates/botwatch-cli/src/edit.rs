//! `botwatch add` and `botwatch remove`: editing the watch set. They load the config, change
//! it, and write it back atomically, keeping just the settings it gives, under a lock on its
//! directory. They never touch the state file.

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::LazyLock;

use anyhow::Context;
use botwatch::command;
use botwatch::config::Config;
use botwatch::config::SourceConfig;
use botwatch::file;
use botwatch::files;
use botwatch::gcp_iam;
use botwatch::git;
use botwatch::github;
use botwatch::pubsub;
use botwatch::registry::Registry;
use botwatch::settings::LocalPath;
use botwatch::slack;
use botwatch::yaml;
use regex::Regex;
use serde_json::Map;
use serde_json::Value;

use crate::types;
use crate::types::Typed;

/// A pull request, as `OWNER/REPO#NUMBER` or its URL, with anything after the number, such as
/// a tab of its page or a comment's anchor.
static PULL_REQUEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A(?:https://github\.com/)?([\w.-]+/[\w.-]+)(?:#|/pull/)(\d+)(?:[/?#].*)?\z")
        .unwrap()
});

/// Watch a source, creating the config if needed. For a source already watched, the options
/// given replace its settings, and the rest are kept; --exclude, --include and --field each
/// replace the whole list.
#[derive(clap::Args, Debug)]
pub struct AddArgs {
    /// A YAML (or JSON) file naming the sources to watch.
    #[arg(long)]
    pub config: PathBuf,

    /// The kind of source: slack, github, file, git, pubsub, gcp_iam or command.
    #[arg(value_name = "TYPE", value_parser = types::SOURCE_TYPES)]
    pub kind: String,

    /// For slack, the conversation ID, e.g. C0123456789; for github, the pull request as
    /// OWNER/REPO#NUMBER or its URL; for file, its path; for git, the repository's path; for
    /// pubsub, the subscription's full name, projects/PROJECT/subscriptions/NAME; for gcp_iam,
    /// the resource, projects/PROJECT or buckets/BUCKET; for command, a name for it, such as
    /// app-log.
    pub target: String,

    /// Command only, and required for a new source: the command to run and its arguments,
    /// after --, run without a shell; for a source already watched, replaces its command and
    /// its directory.
    #[arg(last = true, value_name = "COMMAND")]
    pub argv: Vec<String>,

    /// Slack only: a thread's first message ts, to watch just that thread.
    #[arg(long, value_name = "TS")]
    pub thread: Option<String>,

    /// Git only, and required: the ref to watch, such as main or refs/heads/main; a short name
    /// is resolved to its full name.
    #[arg(long = "ref", value_name = "REF")]
    pub reference: Option<String>,

    /// Pubsub only: the topic's full name, projects/PROJECT/topics/NAME, to create a missing
    /// subscription on, which an existing one must then be attached to.
    #[arg(long, value_name = "TOPIC")]
    pub topic: Option<String>,

    /// Gcp_iam only: watch only this principal's bindings, as the policy writes it, such as
    /// user:alice@example.com.
    #[arg(long, value_name = "PRINCIPAL")]
    pub member: Option<String>,

    /// Where it starts until it has saved state: the newest ts (slack) or time such as
    /// 2026-08-01T16:00:00Z (github) already read there, not that of your own reply; a byte
    /// offset (file); the full SHA of a commit (git); a time (pubsub), reporting the messages
    /// published since that the subscription still holds; the bindings already known of
    /// (gcp_iam), as a YAML list of {role, member, condition}, so '[]' reports every binding
    /// the first poll finds; for command, the output already known of, such as '' to report
    /// the first poll's, the ids as a JSON list for a json poll, such as '[]', or the first
    /// cursor for a stream (default: the run that first watches it).
    #[arg(long, value_name = "POSITION")]
    pub start_after: Option<String>,

    /// File, pubsub and command (json) only: report only records whose FIELD, a dotted path,
    /// matches PATTERN, a regex, in full, e.g. type=assistant, or for pubsub,
    /// attributes.type=alert; repeatable, each narrowing one rule.
    #[arg(long, value_name = "FIELD=PATTERN")]
    pub include: Vec<String>,

    /// File, pubsub and command (json) only: keep just this field of each record reported, a
    /// dotted path, e.g. message.role, or for pubsub, data.incident; repeatable (default: the
    /// whole record).
    #[arg(long = "field", value_name = "PATH")]
    pub fields: Vec<String>,

    /// File and command streams only: the longest line read (built in: 1048576).
    #[arg(long, value_name = "BYTES")]
    pub max_line: Option<u64>,

    /// Command only: run the command every --poll-interval and report when its output
    /// changes, or run it as one long-running process printing JSON lines (default: poll).
    #[arg(long, value_parser = ["poll", "stream"])]
    pub mode: Option<String>,

    /// Command polls only: report the whole output when it changes, or read it as JSON lines
    /// and report each record whose id is new (default: text).
    #[arg(long, value_parser = ["text", "json"])]
    pub format: Option<String>,

    /// Command (json) only: the dotted path of a record's id (default: id).
    #[arg(long, value_name = "PATH")]
    pub id_field: Option<String>,

    /// Command only: where the command runs, made absolute (default: the directory add runs
    /// in, when the command is given).
    #[arg(long, value_name = "DIR")]
    pub cwd: Option<PathBuf>,

    /// Command only: a variable merged over botwatch's environment; repeatable, together
    /// replacing the whole set.
    #[arg(long, value_name = "NAME=VALUE")]
    pub env: Vec<String>,

    /// Command polls only: the most the command may print; more fails the poll (built in:
    /// 65536).
    #[arg(long, value_name = "BYTES")]
    pub max_output: Option<u64>,

    /// Pubsub only: the largest payload decoded; a larger one is reported with an error
    /// (built in: 1048576).
    #[arg(long, value_name = "BYTES")]
    pub max_message: Option<u64>,

    /// How often to poll, e.g. 15s; for slack, while quiet; not for pubsub (built in: 30s for
    /// slack, 1m for github, 1s for file, 5s for git, 1m for gcp_iam and command).
    #[arg(long, value_name = "DURATION")]
    pub poll_interval: Option<String>,

    /// Slack only: how often to poll while active (built in: 10s).
    #[arg(long, value_name = "DURATION")]
    pub active_poll_interval: Option<String>,

    /// Slack only: how long a conversation stays active after a message (built in: 10m).
    #[arg(long, value_name = "DURATION")]
    pub active_window: Option<String>,

    /// Slack only: how long after a message's posting an edit to it is reported; 0s reports
    /// none (built in: 15m).
    #[arg(long, value_name = "DURATION")]
    pub edit_window: Option<String>,

    /// Slack only: on a conversation's top level, also announce a reply in any of its threads
    /// that no source watches, as slack.thread_active (built in: off).
    #[arg(long, overrides_with = "no_discover_threads")]
    pub discover_threads: bool,

    /// Slack only: don't discover threads.
    #[arg(long, overrides_with = "discover_threads")]
    pub no_discover_threads: bool,

    /// Slack only: on a conversation's top level, also watch each thread that someone replies
    /// in, until it goes quiet. A source that does so already keeps its settings for it; to
    /// change those, edit the config.
    #[arg(long, overrides_with = "no_follow_threads")]
    pub follow_threads: bool,

    /// Slack only: don't follow threads. The next run drops those followed.
    #[arg(long, overrides_with = "follow_threads")]
    pub no_follow_threads: bool,

    /// Hold what a source finds, and report it this long after the first, with whatever it
    /// finds meanwhile, e.g. 60s; 0s reports at once (built in: 0s).
    #[arg(long, value_name = "DURATION")]
    pub delay: Option<String>,

    /// Command polls only: how long the command may run before it's stopped, failing the
    /// poll (built in: 30s).
    #[arg(long, value_name = "DURATION")]
    pub timeout: Option<String>,

    /// Report a source that has had no events for this long, such as 3d, as
    /// botwatch.source_quiet, and again after each further DURATION since its last report
    /// (built in: never).
    #[arg(long, value_name = "DURATION")]
    pub quiet_after: Option<String>,

    /// Slack and GitHub only: skip matching events: a YAML mapping of user and text (a regex),
    /// plus bot_id, username and top_level (true for the conversation itself, false for its
    /// threads) for slack, and type (such as github.head_changed) for github, e.g.
    /// "{user: U0123BOT}"; repeatable, together replacing the whole list.
    #[arg(long, value_name = "RULE")]
    pub exclude: Vec<String>,
}

/// Stop watching sources, by key. Their state is dropped on the next run.
#[derive(clap::Args, Debug)]
pub struct RemoveArgs {
    /// A YAML (or JSON) file naming the sources to watch.
    #[arg(long)]
    pub config: PathBuf,

    /// The keys of the sources to remove, e.g. file:/home/me/session.jsonl.
    #[arg(required = true, value_name = "KEY")]
    pub keys: Vec<String>,
}

/// `text` split on its first `=`, as `NAME=VALUE` or `FIELD=PATTERN` options are.
fn split_option<'text>(text: &'text str, form: &str) -> anyhow::Result<(&'text str, &'text str)> {
    text.split_once('=')
        .with_context(|| format!("not {form}: {text}"))
}

/// `path` made absolute against the current directory.
fn absolute(path: &Path) -> anyhow::Result<String> {
    let absolute =
        std::path::absolute(path).with_context(|| format!("making {} absolute", path.display()))?;

    Ok(absolute.to_string_lossy().into_owned())
}

/// The variables `--env NAME=VALUE` options give, each split on its first `=`.
fn parse_env(options: &[String]) -> anyhow::Result<Map<String, Value>> {
    let mut env = Map::new();

    for option in options {
        let (name, value) = split_option(option, "NAME=VALUE")?;
        env.insert(name.to_owned(), Value::String(value.to_owned()));
    }

    Ok(env)
}

/// The include rule `--include FIELD=PATTERN` options give, each split on its first `=`.
fn parse_include(options: &[String]) -> anyhow::Result<Map<String, Value>> {
    let mut rule = Map::new();

    for option in options {
        let (path, pattern) = split_option(option, "FIELD=PATTERN")?;
        rule.insert(path.to_owned(), Value::String(pattern.to_owned()));
    }

    Ok(rule)
}

/// The repository and number of the pull request `target` names, as `OWNER/REPO#NUMBER`,
/// `OWNER/REPO/pull/NUMBER` or its URL on github.com, with anything after the number.
fn parse_pull_request(target: &str) -> anyhow::Result<(String, u64)> {
    let parsed = PULL_REQUEST
        .captures(target)
        .and_then(|captures| Some((captures[1].to_owned(), captures[2].parse().ok()?)));

    parsed.with_context(|| format!("not a pull request such as octo-org/octo-repo#26: {target}"))
}

/// The repository at `path`, made absolute, and the full name of the ref `name` stands for
/// there, as git resolves it.
fn resolve_ref(path: &str, name: &str) -> anyhow::Result<(LocalPath, String)> {
    let repo = LocalPath::parse(&absolute(Path::new(path))?)?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("starting a runtime to run git")?;

    let full_name = runtime.block_on(git::full_name(&repo, name))?;

    Ok((repo, full_name))
}

/// The thing `add`'s arguments name, as the start of a source's settings: a Slack
/// conversation, with its thread if given; a pull request's repository and number; a file's
/// path made absolute; a repository's, with the full name of its ref; a Pub/Sub
/// subscription, with its topic; a resource, with its member; or a command's name, with its
/// `argv`, `cwd` and `env` if given. A command given runs in `--cwd`, or else the directory
/// `add` runs in.
fn describe_target(args: &AddArgs) -> anyhow::Result<Map<String, Value>> {
    anyhow::ensure!(
        args.reference.is_some() == (args.kind == git::TYPE),
        "--ref is for git sources, and they need it"
    );

    anyhow::ensure!(
        args.topic.is_none() || args.kind == pubsub::TYPE,
        "--topic is only for pubsub sources"
    );

    anyhow::ensure!(
        args.member.is_none() || args.kind == gcp_iam::TYPE,
        "--member is only for gcp_iam sources"
    );

    let is_command = args.kind == command::TYPE;
    let is_slack = args.kind == slack::TYPE;

    anyhow::ensure!(
        is_slack || args.thread.is_none(),
        "--thread is only for slack sources"
    );

    anyhow::ensure!(
        is_slack || !(args.follow_threads || args.no_follow_threads),
        "--follow-threads and --no-follow-threads are only for slack sources"
    );

    anyhow::ensure!(
        is_command || (args.argv.is_empty() && args.cwd.is_none() && args.env.is_empty()),
        "a command, --cwd and --env are only for command sources"
    );

    let mut target = Map::new();

    if is_slack {
        target.insert(
            "conversation".to_owned(),
            Value::String(args.target.clone()),
        );

        if let Some(thread) = &args.thread {
            target.insert("thread_ts".to_owned(), Value::String(thread.clone()));
        }
    } else if is_command {
        target.insert("name".to_owned(), Value::String(args.target.clone()));

        if !args.argv.is_empty() {
            target.insert("argv".to_owned(), serde_json::json!(args.argv));
        }

        if args.cwd.is_some() || !args.argv.is_empty() {
            let cwd = args.cwd.clone().unwrap_or_else(|| PathBuf::from("."));
            target.insert("cwd".to_owned(), Value::String(absolute(&cwd)?));
        }

        if !args.env.is_empty() {
            target.insert("env".to_owned(), Value::Object(parse_env(&args.env)?));
        }
    } else if args.kind == github::TYPE {
        let (repo, pull) = parse_pull_request(&args.target)?;

        target.insert("repo".to_owned(), Value::String(repo));
        target.insert("pull".to_owned(), Value::from(pull));
    } else if args.kind == pubsub::TYPE {
        target.insert(
            "subscription".to_owned(),
            Value::String(args.target.clone()),
        );

        if let Some(topic) = &args.topic {
            target.insert("topic".to_owned(), Value::String(topic.clone()));
        }
    } else if args.kind == gcp_iam::TYPE {
        target.insert("resource".to_owned(), Value::String(args.target.clone()));

        if let Some(member) = &args.member {
            target.insert("member".to_owned(), Value::String(member.clone()));
        }
    } else if let Some(reference) = &args.reference {
        let (repo, full_name) = resolve_ref(&args.target, reference)?;

        target.insert("repo".to_owned(), Value::String(repo.to_string()));
        target.insert("ref".to_owned(), Value::String(full_name));
    } else {
        let path = absolute(Path::new(&args.target))?;
        target.insert("path".to_owned(), Value::String(path));
    }

    Ok(target)
}

/// The settings `add`'s options give, as a config writes them.
fn describe_settings(args: &AddArgs) -> anyhow::Result<Map<String, Value>> {
    let mut settings = Map::new();

    let texts = [
        ("poll_interval", &args.poll_interval),
        ("delay", &args.delay),
        ("timeout", &args.timeout),
        ("active_poll_interval", &args.active_poll_interval),
        ("active_window", &args.active_window),
        ("edit_window", &args.edit_window),
        ("quiet_after", &args.quiet_after),
        ("mode", &args.mode),
        ("format", &args.format),
        ("id_field", &args.id_field),
    ];

    for (name, value) in texts {
        if let Some(value) = value {
            settings.insert(name.to_owned(), Value::String(value.clone()));
        }
    }

    let numbers = [
        ("max_output", args.max_output),
        ("max_line", args.max_line),
        ("max_message", args.max_message),
    ];

    for (name, value) in numbers {
        if let Some(value) = value {
            settings.insert(name.to_owned(), Value::from(value));
        }
    }

    if !args.include.is_empty() {
        let rule = Value::Object(parse_include(&args.include)?);
        settings.insert("include".to_owned(), Value::Array(vec![rule]));
    }

    if !args.fields.is_empty() {
        settings.insert("fields".to_owned(), serde_json::json!(args.fields));
    }

    if args.discover_threads || args.no_discover_threads {
        settings.insert(
            "discover_threads".to_owned(),
            Value::Bool(args.discover_threads),
        );
    }

    if !args.exclude.is_empty() {
        let rules: Result<Vec<Value>, yaml::YamlError> = args
            .exclude
            .iter()
            .map(|rule| yaml::parse_merged(rule))
            .collect();

        settings.insert("exclude".to_owned(), Value::Array(rules?));
    }

    Ok(settings)
}

/// The key of the source of the type `kind` that `given` describes, in `config`. A command
/// source's comes from its name alone, since an update can leave out its command.
fn find_key(
    registry: &Registry,
    config: &Config,
    kind: &str,
    given: &Map<String, Value>,
) -> anyhow::Result<String> {
    let key = match given.get("name") {
        Some(Value::String(name)) if kind == command::TYPE => format!("{kind}:{name}"),
        _ => registry.key(config, &SourceConfig::new(kind, given.clone()))?,
    };

    Ok(key)
}

/// Whether `--start-after` is a list: for a command source polling `json`, its ids, by the
/// mode and format given, or else kept.
fn is_listed(args: &AddArgs, kept: &Map<String, Value>) -> bool {
    let setting = |given: &Option<String>, name: &str, default: &str| {
        given
            .clone()
            .or_else(|| kept.get(name).and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| default.to_owned())
    };

    args.kind == command::TYPE
        && setting(&args.mode, "mode", "poll") == "poll"
        && setting(&args.format, "format", "text") == "json"
}

/// `--start-after` as the setting it gives: a YAML list of bindings for a `gcp_iam` source, a
/// JSON list of ids for a `json` command poll, a byte offset for a file, and otherwise text.
fn parse_start_after(text: &str, kind: &str, is_listed: bool) -> anyhow::Result<Value> {
    let value = if kind == gcp_iam::TYPE {
        yaml::parse(text).with_context(|| {
            format!("not a YAML list of bindings such as [{{role: roles/viewer, member: allUsers, condition: null}}]: {text}")
        })?
    } else if is_listed {
        serde_json::from_str(text)
            .with_context(|| format!("not a JSON list of ids such as [\"a1\"]: {text}"))?
    } else if kind == file::TYPE {
        text.parse::<u64>()
            .map(Value::from)
            .with_context(|| format!("not a byte offset: {text}"))?
    } else {
        Value::String(text.to_owned())
    };

    Ok(value)
}

/// The source `add`'s arguments describe, each setting as its type writes it. Settings they
/// don't give keep the values of the source already watched, if there is one.
fn parse_source(
    args: &AddArgs,
    registry: &Registry,
    config: &Config,
) -> anyhow::Result<SourceConfig> {
    let mut given = describe_target(args)?;
    given.extend(describe_settings(args)?);

    let key = find_key(registry, config, &args.kind, &given)?;

    let kept = registry
        .find(config, &key)
        .map(|existing| existing.settings().clone())
        .unwrap_or_default();

    if let Some(start_after) = &args.start_after {
        let value = parse_start_after(start_after, &args.kind, is_listed(args, &kept))?;
        given.insert("start_after".to_owned(), value);
    }

    let mut merged = kept;
    merged.extend(given);

    if args.follow_threads {
        merged
            .entry("follow_threads")
            .or_insert_with(|| Value::Object(Map::new()));
    } else if args.no_follow_threads {
        merged.remove("follow_threads");
    }

    let source = Typed::parse(&SourceConfig::new(&args.kind, merged))?;

    Ok(source.to_config()?)
}

/// The config at `path`, or an empty one if there's none yet.
fn load_or_create(registry: &Registry, path: &Path) -> anyhow::Result<Config> {
    let config = if path.exists() {
        registry
            .load(path)
            .with_context(|| format!("bad config {}", path.display()))?
    } else {
        Config::default()
    };

    Ok(config)
}

/// Whether `existing` is `source`, each setting as its type writes it.
fn is_same(existing: &SourceConfig, source: &SourceConfig) -> anyhow::Result<bool> {
    Ok(Typed::parse(existing)?.to_config()? == *source)
}

/// Adds the source `args` describe to the config, or updates the one with its key, and says
/// which it did as `added`, `updated` or `unchanged`, with the key.
fn add_source(args: &AddArgs, registry: &Registry) -> anyhow::Result<String> {
    let _lock = files::lock_directory(&args.config)
        .with_context(|| format!("locking the config {}", args.config.display()))?;

    let config = load_or_create(registry, &args.config)?;
    let source = parse_source(args, registry, &config).context("bad source")?;
    let key = registry.key(&config, &source).context("bad source")?;
    let existing = registry.find(&config, &key);

    let is_unchanged = match existing {
        Some(existing) => is_same(existing, &source)?,
        None => false,
    };

    let status = if is_unchanged {
        "unchanged"
    } else if existing.is_some() {
        "updated"
    } else {
        "added"
    };

    if !is_unchanged {
        let edited = registry.with_source(&config, source)?;

        registry
            .save(&edited, &args.config)
            .with_context(|| format!("saving the config {}", args.config.display()))?;
    }

    Ok(format!("{status} {key}"))
}

/// `botwatch add`.
pub fn add(args: AddArgs) -> anyhow::Result<()> {
    println!("{}", add_source(&args, &types::registry()?)?);

    Ok(())
}

/// Removes the sources with `keys` from the config at `path`, returning the keys it removed.
fn remove_sources(
    registry: &Registry,
    path: &Path,
    keys: &[String],
) -> anyhow::Result<BTreeSet<String>> {
    let _lock = files::lock_directory(path)
        .with_context(|| format!("locking the config {}", path.display()))?;

    let config = registry
        .load(path)
        .with_context(|| format!("bad config {}", path.display()))?;

    let removed: BTreeSet<String> = keys
        .iter()
        .filter(|key| registry.find(&config, key).is_some())
        .cloned()
        .collect();

    if !removed.is_empty() {
        registry
            .save(&registry.without(&config, &removed)?, path)
            .with_context(|| format!("saving the config {}", path.display()))?;
    }

    Ok(removed)
}

/// `botwatch remove`.
pub fn remove(args: RemoveArgs) -> anyhow::Result<()> {
    let removed = remove_sources(&types::registry()?, &args.config, &args.keys)?;

    for key in &args.keys {
        if removed.contains(key) {
            println!("removed {key}");
        } else {
            eprintln!("botwatch: not watched: {key}");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use clap::Parser;

    #[derive(Parser)]
    struct Command {
        #[command(flatten)]
        add: AddArgs,
    }

    fn args(config: &Path, arguments: &[&str]) -> AddArgs {
        let config = config.to_string_lossy();
        let mut argv = vec!["add", "--config", &config];
        argv.extend(arguments);

        Command::parse_from(argv).add
    }

    /// A repository at `path`, with one commit on `main`, made without the machine's own git
    /// settings.
    fn create_repository(path: &Path) {
        let git = |arguments: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(path)
                .args([
                    "-c",
                    "user.name=Ada Lovelace",
                    "-c",
                    "user.email=ada@example.com",
                ])
                .args(arguments)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .unwrap();

            assert!(status.success(), "git {arguments:?}");
        };

        std::fs::create_dir_all(path).unwrap();
        git(&["init", "--quiet", "--initial-branch=main"]);
        git(&[
            "commit",
            "--quiet",
            "--allow-empty",
            "--message",
            "Start the project",
        ]);
    }

    fn written(config: &Path) -> Value {
        let config = types::registry().unwrap().load(config).unwrap();

        serde_json::to_value(config).unwrap()
    }

    /// What `add` says it did for `args`.
    fn added(args: &AddArgs) -> anyhow::Result<String> {
        add_source(args, &types::registry().unwrap())
    }

    #[test]
    fn add_creates_the_config_with_a_file_source() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("watch.yaml");

        let status = added(&args(
            &config,
            &[
                "file",
                "/home/me/session.jsonl",
                "--include",
                "type=assistant",
                "--delay",
                "30s",
            ],
        ))
        .unwrap();

        assert_eq!(status, "added file:/home/me/session.jsonl");
        assert_eq!(
            written(&config),
            serde_json::json!({"sources": [{
                "type": "file",
                "path": "/home/me/session.jsonl",
                "include": [{"type": "assistant"}],
                "delay": "30s",
            }]})
        );
    }

    #[test]
    fn add_writes_a_command_with_its_directory() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("watch.json");
        let cwd = directory.path().to_string_lossy().into_owned();

        let status = added(&args(
            &config,
            &[
                "command",
                "ci-status",
                "--cwd",
                &cwd,
                "--format",
                "json",
                "--start-after",
                "[]",
                "--",
                "gh",
                "run",
                "list",
            ],
        ))
        .unwrap();

        let source = &written(&config)["sources"][0];
        assert_eq!(status, "added command:ci-status");
        assert_eq!(source["argv"], serde_json::json!(["gh", "run", "list"]));
        assert_eq!(source["cwd"], Value::String(cwd));
        assert_eq!(source["start_after"], serde_json::json!([]));
    }

    #[test]
    fn add_updates_keeping_other_settings_and_says_when_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("watch.yaml");
        added(&args(
            &config,
            &["file", "/var/log/app.jsonl", "--delay", "30s"],
        ))
        .unwrap();

        let updated = added(&args(
            &config,
            &["file", "/var/log/app.jsonl", "--quiet-after", "3d"],
        ))
        .unwrap();
        let unchanged = added(&args(&config, &["file", "/var/log/app.jsonl"])).unwrap();

        let source = &written(&config)["sources"][0];
        assert_eq!(updated, "updated file:/var/log/app.jsonl");
        assert_eq!(unchanged, "unchanged file:/var/log/app.jsonl");
        assert_eq!(source["delay"], "30s");
        assert_eq!(source["quiet_after"], "72h");
    }

    #[test]
    fn add_writes_a_pull_request_with_its_exclude_rules() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("watch.yaml");

        let status = added(&args(
            &config,
            &[
                "github",
                "https://github.com/octo-org/octo-repo/pull/26",
                "--exclude",
                "{user: kroebot, text: '^🤖'}",
                "--start-after",
                "2026-08-01T16:00:00Z",
            ],
        ))
        .unwrap();

        assert_eq!(status, "added github:octo-org/octo-repo#26");
        assert_eq!(
            written(&config),
            serde_json::json!({"sources": [{
                "type": "github",
                "repo": "octo-org/octo-repo",
                "pull": 26,
                "exclude": [{"user": "kroebot", "text": "^🤖"}],
                "start_after": "2026-08-01T16:00:00.000Z",
            }]})
        );
    }

    #[test]
    fn parse_pull_request_reads_each_form() {
        let forms = [
            "octo-org/octo-repo#26",
            "octo-org/octo-repo/pull/26",
            "https://github.com/octo-org/octo-repo/pull/26",
            "https://github.com/octo-org/octo-repo/pull/26/files?w=1",
            "https://github.com/octo-org/octo-repo/pull/26#issuecomment-1",
        ];

        for form in forms {
            assert_eq!(
                parse_pull_request(form).unwrap(),
                ("octo-org/octo-repo".to_owned(), 26)
            );
        }

        assert!(parse_pull_request("octo-repo#26").is_err());
        assert!(parse_pull_request("octo-org/octo-repo#twenty-six").is_err());
    }

    #[test]
    fn add_refuses_a_setting_its_type_does_not_take() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("watch.yaml");

        let misplaced = added(&args(
            &config,
            &["file", "/var/log/app.jsonl", "--timeout", "5s"],
        ));

        assert!(misplaced.is_err());
        assert!(!config.exists());
    }

    #[test]
    fn add_writes_a_slack_thread_with_its_rules() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("watch.yaml");

        let status = added(&args(
            &config,
            &[
                "slack",
                "C0123456789",
                "--thread",
                "1785600000.000200",
                "--edit-window",
                "5m",
                "--exclude",
                "{user: U0123BOT}",
                "--start-after",
                "1785600000.000300",
            ],
        ))
        .unwrap();

        assert_eq!(status, "added slack:C0123456789/1785600000.000200");
        assert_eq!(
            written(&config),
            serde_json::json!({"sources": [{
                "type": "slack",
                "conversation": "C0123456789",
                "thread_ts": "1785600000.000200",
                "edit_window": "5m",
                "exclude": [{"user": "U0123BOT"}],
                "start_after": "1785600000.000300",
            }]})
        );
    }

    #[test]
    fn add_refuses_a_rule_that_repeats_a_key_naming_it() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("watch.yaml");

        let error = added(&args(
            &config,
            &[
                "slack",
                "C0123456789",
                "--exclude",
                "{username: ci-bot, unless: {text: failed}, unless: {text: deploy}}",
            ],
        ))
        .unwrap_err();

        assert!(format!("{error:#}").contains("unless"), "{error:#}");
        assert!(!config.exists());
    }

    #[test]
    fn add_turns_thread_discovery_on_and_off_and_refuses_it_on_a_thread() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("watch.yaml");

        added(&args(
            &config,
            &["slack", "C0123456789", "--discover-threads"],
        ))
        .unwrap();
        let on = written(&config)["sources"][0]["discover_threads"].clone();
        added(&args(
            &config,
            &["slack", "C0123456789", "--no-discover-threads"],
        ))
        .unwrap();
        let off = written(&config)["sources"][0]["discover_threads"].clone();
        let on_thread = added(&args(
            &config,
            &[
                "slack",
                "C0123456789",
                "--thread",
                "1785600000.000200",
                "--discover-threads",
            ],
        ));
        let misplaced = added(&args(
            &config,
            &[
                "file",
                "/var/log/app.jsonl",
                "--thread",
                "1785600000.000200",
            ],
        ));

        assert_eq!(on, Value::Bool(true));
        assert_eq!(off, Value::Bool(false));
        assert!(on_thread.is_err());
        assert!(misplaced.is_err());
    }

    #[test]
    fn remove_sources_drops_only_what_is_watched() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("watch.yaml");
        added(&args(&config, &["file", "/var/log/app.jsonl"])).unwrap();
        added(&args(&config, &["file", "/var/log/web.jsonl"])).unwrap();

        let removed = remove_sources(
            &types::registry().unwrap(),
            &config,
            &[
                "file:/var/log/app.jsonl".to_owned(),
                "file:/var/log/db.jsonl".to_owned(),
            ],
        )
        .unwrap();

        assert_eq!(
            removed,
            BTreeSet::from(["file:/var/log/app.jsonl".to_owned()])
        );
        assert_eq!(
            written(&config)["sources"],
            serde_json::json!([{"type": "file", "path": "/var/log/web.jsonl"}])
        );
    }

    #[test]
    fn add_watches_a_git_ref_by_its_full_name() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("watch.yaml");
        let repo = directory.path().join("botwatch");
        create_repository(&repo);
        let target = format!("{}/./", repo.display());

        let short = added(&args(&config, &["git", &target, "--ref", "main"])).unwrap();
        let full = added(&args(
            &config,
            &[
                "git",
                &target,
                "--ref",
                "refs/heads/release",
                "--delay",
                "1m",
            ],
        ))
        .unwrap();

        let repo = repo.to_string_lossy();
        assert_eq!(short, format!("added git:{repo}#refs/heads/main"));
        assert_eq!(full, format!("added git:{repo}#refs/heads/release"));
        assert_eq!(
            written(&config)["sources"],
            serde_json::json!([
                {"type": "git", "repo": repo, "ref": "refs/heads/main"},
                {"type": "git", "repo": repo, "ref": "refs/heads/release", "delay": "1m"},
            ])
        );
    }

    #[test]
    fn add_refuses_a_git_source_without_its_ref_and_a_ref_that_isnt_one() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("watch.yaml");
        let repo = directory.path().join("botwatch");
        create_repository(&repo);
        let repo = repo.to_string_lossy();

        let without = added(&args(&config, &["git", &repo]));
        let misplaced = added(&args(&config, &["file", &repo, "--ref", "main"]));
        let missing = added(&args(&config, &["git", &repo, "--ref", "release"]));
        let commit = added(&args(&config, &["git", &repo, "--ref", "HEAD~0"]));

        assert!(without.is_err());
        assert!(misplaced.is_err());
        assert!(missing.is_err());
        assert!(commit.is_err());
        assert!(!config.exists());
    }

    #[test]
    fn add_writes_pubsub_and_gcp_iam_sources() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("watch.yaml");

        let pubsub = added(&args(
            &config,
            &[
                "pubsub",
                "projects/my-project/subscriptions/alerts",
                "--topic",
                "projects/app-project/topics/alerts",
                "--include",
                "attributes.type=alert",
                "--max-message",
                "4096",
                "--start-after",
                "2026-08-01T16:00:00Z",
            ],
        ))
        .unwrap();
        let iam = added(&args(
            &config,
            &[
                "gcp_iam",
                "buckets/my-bucket",
                "--member",
                "user:alice@example.com",
                "--start-after",
                "[]",
            ],
        ))
        .unwrap();

        let expected = serde_json::json!({"sources": [
            {
                "type": "pubsub",
                "subscription": "projects/my-project/subscriptions/alerts",
                "topic": "projects/app-project/topics/alerts",
                "include": [{"attributes.type": "alert"}],
                "max_message": 4096,
                "start_after": "2026-08-01T16:00:00.000Z",
            },
            {
                "type": "gcp_iam",
                "resource": "buckets/my-bucket",
                "member": "user:alice@example.com",
                "start_after": [],
            },
        ]});
        assert_eq!(
            pubsub,
            "added pubsub:projects/my-project/subscriptions/alerts"
        );
        assert_eq!(
            iam,
            "added gcp_iam:buckets/my-bucket#user:alice@example.com"
        );
        assert_eq!(written(&config), expected);
    }

    #[test]
    fn add_refuses_a_topic_or_member_for_another_type() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("watch.yaml");

        let topic = added(&args(
            &config,
            &[
                "file",
                "/var/log/app.jsonl",
                "--topic",
                "projects/app-project/topics/alerts",
            ],
        ));
        let member = added(&args(
            &config,
            &[
                "pubsub",
                "projects/my-project/subscriptions/alerts",
                "--member",
                "allUsers",
            ],
        ));

        assert!(topic.is_err());
        assert!(member.is_err());
        assert!(!config.exists());
    }
}
