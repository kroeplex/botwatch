//! `botwatch peek`: one bounded look at a watch set, printing what a run would report and
//! changing nothing, for a supervisor to tell a stalled caller with something waiting.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;

use anyhow::Context;
use anyhow::bail;
use botwatch::config::Config;
use botwatch::duration::Span;
use botwatch::peek;
use botwatch::peek::Peek;
use botwatch::peek::PeekOutcome;
use botwatch::registry::Policy;
use botwatch::registry::Registry;
use botwatch::state::Lock;
use botwatch::state::PeekLockError;
use botwatch::state::StateFile;
use botwatch::writer::Writer;
use tokio::signal::unix::SignalKind;
use tokio_util::sync::CancellationToken;

use crate::run;
use crate::types;

/// The exit status when every source finished its look and found nothing.
const NOTHING: i32 = 1;

/// The exit status for a live or recent run, and for a peek a newer run stopped.
const BUSY: i32 = 3;

/// The exit status when a source failed or wasn't fully looked at.
const INCOMPLETE: i32 = 4;

/// The exit status for SIGINT.
const INTERRUPTED: i32 = 128 + libc::SIGINT;

/// Look once at every source, from the state file, and print what a run would report, as
/// JSON lines, without consuming it. Exit 0 if a record would wake the caller, 1 if every
/// source found nothing, 4 if a source failed or was not fully looked at, 3 if a run holds
/// the state file or saved it within --idle, and 2 for an error or another peek holding it.
#[derive(clap::Args, Debug)]
pub struct PeekArgs {
    /// A YAML (or JSON) file naming the sources to watch.
    #[arg(long)]
    config: PathBuf,

    /// The caller's state file, which a peek reads and never saves.
    #[arg(long)]
    state: PathBuf,

    /// Exit 3, printing nothing, if the state file was saved less than DURATION ago, such as
    /// 5m, as by a caller still acting on its last run.
    #[arg(long, value_name = "DURATION")]
    idle: Option<Span>,

    /// How long to look, such as 30s; a newer run stops the look at once.
    #[arg(long, value_name = "DURATION", default_value = "10s", value_parser = parse_timeout)]
    timeout: Span,
}

/// A peek's `--timeout`: more than zero.
fn parse_timeout(text: &str) -> anyhow::Result<Span> {
    let timeout: Span = text.parse()?;

    if timeout.0.is_zero() {
        bail!("not more than 0s: {text}");
    }

    Ok(timeout)
}

/// The exit status a signal ends a peek with: 3 for SIGTERM, as a newer run sends, and 130
/// for SIGINT.
async fn wait_for_signal() -> anyhow::Result<i32> {
    let mut interrupt = tokio::signal::unix::signal(SignalKind::interrupt())?;
    let mut terminate = tokio::signal::unix::signal(SignalKind::terminate())?;

    let status = tokio::select! {
        _ = interrupt.recv() => INTERRUPTED,
        _ = terminate.recv() => BUSY,
    };

    Ok(status)
}

/// Whether the file at `path` was written less than `idle` ago.
fn is_recent(path: &Path, idle: Duration) -> bool {
    let age = std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .map(|modified| {
            SystemTime::now()
                .duration_since(modified)
                .unwrap_or_default()
        });

    age.is_some_and(|age| age < idle)
}

/// What the peek looks at: every configured source, started for one look from `state` with
/// the services they need, unless `stop` ends a service's start first. It fails if a token
/// a source reads isn't set.
async fn plan(
    registry: &Registry,
    config: &Config,
    config_path: &Path,
    state: &StateFile,
    timeout: Duration,
    stop: &CancellationToken,
) -> anyhow::Result<Peek> {
    types::check_tokens(config)?;

    let directory = run::config_directory(config_path)?;

    let (services, built) = registry
        .start(config, &directory, &state.sources, Policy::Peek, stop)
        .await
        .context("starting the sources")?;

    Ok(Peek {
        sources: built.sources,
        services,
        timeout,
    })
}

/// Takes the state file's lock for a peek, off the event loop, unless a signal ends the wait
/// first. Returns the lock, or the exit status to end with: 3 for a run holding it.
async fn lock(path: &Path, stop: &CancellationToken) -> anyhow::Result<Result<Lock, i32>> {
    let owned = path.to_path_buf();
    let taking = tokio::task::spawn_blocking(move || Lock::take_for_peek(&owned));

    let taken = tokio::select! {
        () = stop.cancelled() => None,
        taken = taking => Some(taken?),
    };

    let lock = match taken {
        None => Err(BUSY),
        Some(Ok(lock)) => Ok(lock),
        Some(Err(PeekLockError::Run { .. })) => Err(BUSY),
        Some(Err(error)) => {
            return Err(error)
                .with_context(|| format!("cannot lock the state file {}", path.display()));
        }
    };

    Ok(lock)
}

/// The exit status of a peek that ended `outcome`.
fn status(outcome: PeekOutcome) -> i32 {
    match outcome {
        PeekOutcome::Woken => 0,
        PeekOutcome::Nothing => NOTHING,
        PeekOutcome::Incomplete => INCOMPLETE,
        PeekOutcome::Stopped => BUSY,
    }
}

/// Looks at the watch set from its state file, and returns how the peek ended.
async fn look_at(
    args: &PeekArgs,
    registry: &Registry,
    config: &Config,
    stop: CancellationToken,
) -> anyhow::Result<PeekOutcome> {
    let state = StateFile::load(&args.state)
        .with_context(|| format!("bad state file {}", args.state.display()))?;

    run::check_places(registry, config, &state, &args.state)?;

    let output = run::open_output()?;

    let plan = plan(
        registry,
        config,
        &args.config,
        &state,
        args.timeout.0,
        &stop,
    )
    .await?;

    let writer = Writer::spawn(output);

    let outcome = peek::peek(plan, &state.buffer, writer, stop).await?;

    Ok(outcome)
}

/// Looks at the watch set, holding the lock, unless the state file was saved within
/// `--idle`, and returns the exit status.
async fn look(
    args: &PeekArgs,
    registry: &Registry,
    config: &Config,
    stop: CancellationToken,
) -> anyhow::Result<i32> {
    let is_busy = args
        .idle
        .is_some_and(|Span(idle)| is_recent(&args.state, idle));

    let status = if is_busy {
        BUSY
    } else {
        status(look_at(args, registry, config, stop).await?)
    };

    Ok(status)
}

/// Runs `botwatch peek`, returning its exit status.
pub async fn peek(args: PeekArgs) -> anyhow::Result<i32> {
    let registry = types::registry_beside(Some(&args.state))?;

    let config = registry
        .load(&args.config)
        .with_context(|| format!("bad config {}", args.config.display()))?;

    let stop = CancellationToken::new();
    let signalled = tokio::spawn({
        let stop = stop.clone();

        async move {
            let status = wait_for_signal().await;
            stop.cancel();

            status
        }
    });

    let status = match lock(&args.state, &stop).await? {
        Err(status) => Some(status),
        Ok(lock) => {
            let status = look(&args, &registry, &config, stop.clone()).await?;
            drop(lock);

            (!stop.is_cancelled()).then_some(status)
        }
    };

    let status = match status {
        Some(status) if !stop.is_cancelled() => status,
        _ => signalled.await??,
    };

    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_timeout_refuses_zero() {
        assert!(parse_timeout("0s").is_err());
        assert_eq!(parse_timeout("30s").unwrap(), Span(Duration::from_secs(30)));
    }

    #[test]
    fn is_recent_is_false_for_a_missing_file() {
        assert!(!is_recent(
            Path::new("/nonexistent/state.yaml"),
            Duration::from_secs(60)
        ));
    }
}
