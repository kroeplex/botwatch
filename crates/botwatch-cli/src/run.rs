//! `botwatch run`: wait for events at the configured sources, write them as JSON lines, and
//! exit, holding the state file's lock for as long as it runs.

use std::ffi::CString;
use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::bail;
use anyhow::ensure;
use botwatch::config::Config;
use botwatch::engine;
use botwatch::engine::Outcome;
use botwatch::engine::Run;
use botwatch::engine::RunError;
use botwatch::github;
use botwatch::github::cache;
use botwatch::pubsub::rings;
use botwatch::registry::Registry;
use botwatch::state::Lock;
use botwatch::state::StateFile;
use botwatch::state::StateStore;
use botwatch::writer::Writer;
use tokio::signal::unix::SignalKind;
use tokio_util::sync::CancellationToken;

use crate::types;

/// The exit status for SIGINT.
pub const INTERRUPTED: i32 = 128 + libc::SIGINT;

/// The exit status for SIGTERM, as a newer run sends.
pub const TERMINATED: i32 = 128 + libc::SIGTERM;

/// The exit status for a bad command line, config, state file or environment, and for a
/// run whose save or output failed.
pub const USAGE_ERROR: i32 = 2;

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

/// Checks that this process may write the state file at `path`.
pub fn check_writable(path: &Path) -> anyhow::Result<()> {
    let directory = path.parent().unwrap_or(Path::new("."));

    ensure!(
        is_writable(directory),
        "cannot write a state file in {}",
        directory.display()
    );

    Ok(())
}

/// `state` without the buffered events `--ack SEQ` acknowledges. A `seq` never issued
/// acknowledges nothing, with a warning.
pub fn acknowledge(state: StateFile, seq: u64) -> StateFile {
    let is_issued = seq == 0 || state.is_issued(seq);

    if is_issued {
        state.acknowledge(seq)
    } else {
        eprintln!("botwatch: warning: --ack {seq} was never issued, so it acknowledges nothing");

        state
    }
}

/// The directory of the config file at `config_path`, made absolute, where a command runs
/// unless it sets its own.
pub fn config_directory(config_path: &Path) -> anyhow::Result<PathBuf> {
    let absolute = std::path::absolute(config_path)?;

    Ok(absolute.parent().unwrap_or(Path::new("/")).to_path_buf())
}

/// Checks that each place in `state`, which the file at `path` holds, can be read. Without
/// this, a thread that's followed would be dropped with what's new in it.
pub fn check_places(
    registry: &Registry,
    config: &Config,
    state: &StateFile,
    path: &Path,
) -> anyhow::Result<()> {
    registry
        .check_stored(config, &state.sources)
        .with_context(|| format!("bad state file {}", path.display()))
}

/// What the run runs, as [`engine::plan`] has it, for the config at `config_path`. It fails
/// if a token a source reads isn't set, or a source's place can't be read. It deletes what the GitHub sources of an earlier run
/// left beside the state file at `state_path`, if this one has none.
pub async fn plan(
    registry: &Registry,
    config: &Config,
    config_path: &Path,
    state: &StateFile,
    state_path: Option<&Path>,
    stop: &CancellationToken,
) -> anyhow::Result<Run> {
    types::check_tokens(config)?;

    if let Some(state_path) = state_path {
        check_places(registry, config, state, state_path)?;

        if !types::watches(config, github::TYPE) {
            cache::discard(state_path);
        }
    }

    let directory = config_directory(config_path)?;
    let has_state_file = state_path.is_some();
    let run = engine::plan(registry, config, &directory, state, has_state_file, stop).await?;

    Ok(run)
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

/// Points stdout at the null device, once its reader has gone, so that nothing on exit
/// fails writing to it again.
fn discard_output() {
    if let Ok(null) = File::options().write(true).open("/dev/null") {
        use std::os::fd::AsRawFd;

        // SAFETY: both descriptors are open for the duration of the call.
        unsafe { libc::dup2(null.as_raw_fd(), libc::STDOUT_FILENO) };
    }
}

/// Whether a run that ended with `outcome` finished, rather than being stopped, unless it
/// failed.
pub fn has_finished(outcome: Result<Outcome, RunError>) -> anyhow::Result<bool> {
    match outcome {
        Ok(Outcome::Finished(_)) => Ok(true),
        Ok(Outcome::Stopped) => Ok(false),
        Err(RunError::Output(error)) => {
            discard_output();

            bail!(error)
        }
        Err(error) => bail!(error),
    }
}

/// Loads the state, applies `--ack`, and runs the engine until it departs or `stop` ends
/// it, returning the exit status.
async fn watch(
    args: &RunArgs,
    registry: &Registry,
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

    let output = open_output()?;

    let run = plan(
        registry,
        config,
        &args.config,
        &state,
        args.state.as_deref(),
        &stop,
    )
    .await?;

    let writer = Writer::spawn(output);

    let outcome = engine::run(run, state, store, writer, stop).await;

    Ok(has_finished(outcome)?.then_some(0))
}

/// Runs `botwatch run`, returning its exit status: 0 once it has departed and saved, or the
/// status of the signal that ended it.
pub async fn run(args: RunArgs) -> anyhow::Result<i32> {
    if args.ack.is_some() && args.state.is_none() {
        bail!("--ack needs --state, which holds what it acknowledges");
    }

    let mut registry = types::registry_beside(args.state.as_deref())?;

    let config = registry
        .load(&args.config)
        .with_context(|| format!("bad config {}", args.config.display()))?;

    // A run rings its config's doorbell; a peek never does, since that would lease its rings.
    rings::register_doorbell(&mut registry, &config)?;

    if let Some(path) = &args.state {
        check_writable(path)?;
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
        watch(&args, &registry, &config, stop.clone()).await?
    };

    drop(lock);

    let status = match status {
        Some(status) => status,
        None => signalled.await??,
    };

    Ok(status)
}
