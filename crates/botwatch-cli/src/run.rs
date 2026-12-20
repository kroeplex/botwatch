//! `botwatch run`: wait for events at the configured sources, write them as JSON lines, and
//! exit, holding the state file's lock for as long as it runs.

use std::ffi::CString;
use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use anyhow::bail;
use anyhow::ensure;
use botwatch::command;
use botwatch::config::Config;
use botwatch::engine;
use botwatch::engine::Outcome;
use botwatch::engine::Policy;
use botwatch::engine::Run;
use botwatch::engine::RunError;
use botwatch::engine::Service;
use botwatch::engine::Watched;
use botwatch::file;
use botwatch::gcp_iam::GcpIamType;
use botwatch::git;
use botwatch::github;
use botwatch::github::GitHubType;
use botwatch::pubsub::PubsubType;
use botwatch::pubsub::engine::Engine;
use botwatch::pubsub::rings::RingConfig;
use botwatch::pubsub::rings::RingSource;
use botwatch::registry::Context as BuildContext;
use botwatch::registry::Independent;
use botwatch::registry::Registry;
use botwatch::slack;
use botwatch::slack::SlackType;
use botwatch::slack::web::WebApi;
use botwatch::state::Lock;
use botwatch::state::StateFile;
use botwatch::state::StateStore;
use botwatch::writer::Writer;
use tokio::signal::unix::SignalKind;
use tokio_util::sync::CancellationToken;

use crate::clients;
use crate::clients::Clients;

/// The exit status for SIGINT.
pub const INTERRUPTED: i32 = 128 + libc::SIGINT;

/// The exit status for SIGTERM, as a newer run sends.
pub const TERMINATED: i32 = 128 + libc::SIGTERM;

/// The exit status for a bad command line, config, state file or environment, and for a
/// run whose save or output failed.
pub const USAGE_ERROR: i32 = 2;

/// The variable holding the token Slack sources read with.
const SLACK_TOKEN: &str = "SLACK_TOKEN";

/// The test setting that points Slack sources at a fake of the Web API.
const SLACK_API_URL: &str = "BOTWATCH_SLACK_API_URL";

/// Wait until something happens at a configured source, write the events to stdout as JSON
/// lines, and exit, first writing again those not yet acknowledged.
#[derive(clap::Args, Debug)]
pub struct RunArgs {
    /// A YAML (or JSON) file naming the sources to watch.
    #[arg(long)]
    config: PathBuf,

    /// Where to keep how far each source got, between runs; without it, every run starts
    /// each source from its start_after, or else from now.
    #[arg(long)]
    state: Option<PathBuf>,

    /// Acknowledge the output up to and including the record with this seq, the last the
    /// caller handled, so it is not printed again; 0 acknowledges nothing; needs --state.
    #[arg(long, value_name = "SEQ")]
    ack: Option<u64>,
}

/// Which signal ended the run, as its exit status.
async fn wait_for_signal() -> anyhow::Result<i32> {
    let mut interrupt = tokio::signal::unix::signal(SignalKind::interrupt())?;
    let mut terminate = tokio::signal::unix::signal(SignalKind::terminate())?;

    let status = tokio::select! {
        _ = interrupt.recv() => INTERRUPTED,
        _ = terminate.recv() => TERMINATED,
    };

    Ok(status)
}

/// Whether this process may create files in `directory`.
fn is_writable(directory: &Path) -> bool {
    let directory = if directory.as_os_str().is_empty() {
        Path::new(".")
    } else {
        directory
    };

    CString::new(directory.as_os_str().as_bytes()).is_ok_and(|text| {
        // SAFETY: `text` is a valid NUL-terminated string for the duration of the call.
        unsafe { libc::access(text.as_ptr(), libc::W_OK) == 0 }
    })
}

/// `state` without the buffered events `--ack SEQ` acknowledges. A `seq` never issued
/// acknowledges nothing, with a warning.
fn acknowledge(state: StateFile, seq: u64) -> StateFile {
    let is_issued = seq == 0 || state.is_issued(seq);

    if is_issued {
        state.acknowledge(seq)
    } else {
        eprintln!("botwatch: warning: --ack {seq} was never issued, so it acknowledges nothing");

        state
    }
}

/// The variable GitHub sources read their token from.
const GITHUB_TOKEN: &str = "GITHUB_TOKEN";

/// A test setting: the GitHub REST API's base URL, in place of GitHub's.
const GITHUB_API_URL: &str = "BOTWATCH_GITHUB_API_URL";

/// The environment variable `name`, if it's set and not empty.
fn read_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// The Slack source type, calling the Web API with `$SLACK_TOKEN`, at
/// `$BOTWATCH_SLACK_API_URL` if that's set.
fn slack_type() -> anyhow::Result<SlackType> {
    let token = read_env(SLACK_TOKEN).with_context(|| format!("set {SLACK_TOKEN}"))?;
    let api = WebApi::new(&token, read_env(SLACK_API_URL).as_deref())?;

    Ok(SlackType::new(Arc::new(api)))
}

/// The source types botwatch runs for `config`: the Slack type only if it has Slack sources,
/// and the Google Cloud ones on `clients`, where a source needs them. It fails when `config`
/// watches a GitHub or Slack source whose token isn't set.
pub fn registry(config: &Config, clients: &Clients) -> anyhow::Result<Registry> {
    let token = read_env(GITHUB_TOKEN);

    let needs_token = config
        .sources()
        .iter()
        .any(|source| source.kind() == github::TYPE);

    ensure!(token.is_some() || !needs_token, "set {GITHUB_TOKEN}");

    let github = GitHubType::new(token.unwrap_or_default(), read_env(GITHUB_API_URL));

    let mut registry = Registry::default();
    registry.register(Box::new(Independent(file::TYPE)));
    registry.register(Box::new(Independent(git::TYPE)));
    registry.register(Box::new(Independent(command::TYPE)));
    registry.register(Box::new(github));

    let has_slack = config
        .sources()
        .iter()
        .any(|source| source.kind() == slack::TYPE);

    if has_slack {
        registry.register(Box::new(slack_type()?));
    }

    if let Some(engine) = &clients.engine {
        registry.register(Box::new(PubsubType(engine.clone())));
    }

    if let Some(iam) = &clients.iam {
        registry.register(Box::new(GcpIamType(iam.clone())));
    }

    Ok(registry)
}

/// What the sources are built with: one look each, with `once`, and commands run in the
/// config file's directory unless they set their own.
pub fn build_context(config_path: &Path, once: bool) -> anyhow::Result<BuildContext> {
    let absolute = std::path::absolute(config_path)?;

    Ok(BuildContext {
        once,
        config_directory: absolute.parent().unwrap_or(Path::new("/")).to_path_buf(),
    })
}

/// Starts the ring source, the doorbell, on `engine`, before any source starts, so that a
/// message posted after a source's opening poll rings, unless `stop` ends the wait first.
async fn start_ring(ring: &RingConfig, engine: &Engine, stop: &CancellationToken) -> RingSource {
    let ring_source = ring.create(engine);

    tokio::select! {
        () = stop.cancelled() => {}
        () = ring_source.start() => {}
    }

    ring_source
}

/// What the run runs: its policy, its services, the Pub/Sub engine and the doorbell where
/// the config needs them, and every configured source, built from `state`.
async fn plan(
    config: &Config,
    config_path: &Path,
    state: &StateFile,
    stop: &CancellationToken,
) -> anyhow::Result<Run> {
    let context = build_context(config_path, false)?;
    let ring = config.ring();
    let mut clients = Clients::of(config, ring.is_some())?;
    let mut services: Vec<Box<dyn Service>> = Vec::new();

    if let Some(engine) = &clients.engine {
        services.push(Box::new(engine.clone()));

        if let Some(ring) = &ring {
            services.push(Box::new(start_ring(ring, engine, stop).await));
        }
    }

    let built = registry(config, &clients)?
        .build(config, &state.sources, &context)
        .context("starting the sources")?;

    let watched = config
        .sources()
        .iter()
        .map(|source| Watched {
            key: source.key(),
            quiet_after: config.resolve(source).quiet_after(),
        })
        .collect();

    let policy = Policy {
        quiet_timeout: config.quiet_timeout(),
        linger: config.linger(),
        ack: config.ack(),
    };

    Ok(Run {
        policy,
        watched,
        sources: built.sources,
        keep: built.keep,
        services,
        outages: clients.outages.take(),
    })
}

/// stdout, through a descriptor of its own, so that a write stuck on a reader that has
/// stopped draining it never holds up the exit.
pub fn open_output() -> anyhow::Result<File> {
    let descriptor = std::io::stdout().as_fd().try_clone_to_owned()?;

    Ok(File::from(descriptor))
}

/// Takes the state file's lock at `path`, off the event loop, unless a signal ends the wait
/// first, which leaves it untaken.
async fn take_lock(path: &Path, stop: &CancellationToken) -> anyhow::Result<Option<Lock>> {
    let owned = path.to_path_buf();
    let taking = tokio::task::spawn_blocking(move || Lock::take(&owned));

    let taken = tokio::select! {
        () = stop.cancelled() => None,
        taken = taking => Some(taken),
    };

    taken
        .map(|taken| {
            taken?.with_context(|| format!("cannot lock the state file {}", path.display()))
        })
        .transpose()
}

/// Loads the state, applies `--ack`, and runs the engine until it departs or `stop` ends
/// it, returning the exit status.
async fn watch(
    args: &RunArgs,
    config: &Config,
    stop: CancellationToken,
) -> anyhow::Result<Option<i32>> {
    let opened = match &args.state {
        Some(path) => {
            let (store, state) = StateStore::open(path)
                .with_context(|| format!("bad state file {}", path.display()))?;

            (Some(store), state)
        }
        None => (None, StateFile::default()),
    };

    let (store, mut state) = opened;

    if let Some(seq) = args.ack {
        state = acknowledge(state, seq);
    }

    let run = plan(config, &args.config, &state, &stop).await?;
    let writer = Writer::spawn(open_output()?);

    let outcome = engine::run(run, state, store, writer, stop).await;

    let status = match outcome {
        Ok(Outcome::Finished(_)) => Some(0),
        Ok(Outcome::Stopped) => None,
        Err(RunError::Output(error)) => {
            discard_output();

            bail!(error)
        }
        Err(error) => bail!(error),
    };

    Ok(status)
}

/// Points stdout at the null device, once its reader has gone, so that nothing on exit
/// fails writing to it again.
fn discard_output() {
    if let Ok(null) = File::options().write(true).open("/dev/null") {
        use std::os::fd::AsRawFd;

        // SAFETY: both descriptors are open for the duration of the call.
        unsafe { libc::dup2(null.as_raw_fd(), libc::STDOUT_FILENO) };
    }
}

/// Runs `botwatch run`, returning its exit status: 0 once it has departed and saved, or the
/// status of the signal that ended it.
pub async fn run(args: RunArgs) -> anyhow::Result<i32> {
    if args.ack.is_some() && args.state.is_none() {
        bail!("--ack needs --state, which holds what it acknowledges");
    }

    let config = Config::load(&args.config)
        .with_context(|| format!("bad config {}", args.config.display()))?;

    if args.state.is_none() && clients::has_pubsub(&config) {
        bail!(
            "a Pub/Sub source needs --state: it consumes the messages it reports, so it needs a \
             durable record of them"
        );
    }

    if let Some(path) = &args.state {
        let directory = path.parent().unwrap_or(Path::new("."));

        if !is_writable(directory) {
            bail!("cannot write a state file in {}", directory.display());
        }
    }

    let stop = CancellationToken::new();
    let signalled = tokio::spawn({
        let stop = stop.clone();

        async move {
            let status = wait_for_signal().await;
            stop.cancel();

            status
        }
    });

    let lock = match &args.state {
        Some(path) => take_lock(path, &stop).await?,
        None => None,
    };

    let status = if stop.is_cancelled() {
        None
    } else {
        watch(&args, &config, stop.clone()).await?
    };

    drop(lock);

    let status = match status {
        Some(status) => status,
        None => signalled.await??,
    };

    Ok(status)
}
