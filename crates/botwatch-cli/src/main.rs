//! The `botwatch` command: block until something happens at a configured source, then write
//! the events to stdout as JSON lines. `run` is the default command.

mod clients;
mod types;
mod edit;
mod defaults;
mod show;
mod run;
mod peek;

use std::ffi::OsString;

use clap::Parser;
use clap::Subcommand;
use tracing_subscriber::EnvFilter;

/// The variable that sets which diagnostics botwatch logs to stderr, such as `debug`.
const LOG_VARIABLE: &str = "BOTWATCH_LOG";

/// Block until something happens at a configured source, then write the events to stdout as
/// JSON lines. run is the default command; botwatch COMMAND -h describes each.
#[derive(Debug, Parser)]
#[command(name = "botwatch", version)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Wait for events and write them as JSON lines (the default).
    Run(run::RunArgs),

    /// Print what a run would report, without consuming it.
    Peek(peek::PeekArgs),

    /// Watch a source, creating the config if needed.
    Add(Box<edit::AddArgs>),

    /// Set the settings every source of a type falls back on.
    Defaults(defaults::DefaultsArgs),

    /// Stop watching sources.
    Remove(edit::RemoveArgs),

    /// Check and list the sources, and where each is up to.
    Show(show::ShowArgs),
}

/// The command line with `run` put first when it starts with an option of `run`'s own, since
/// `run` takes only options.
fn with_default_command(arguments: Vec<OsString>) -> Vec<OsString> {
    let first = arguments.get(1).and_then(|argument| argument.to_str());

    let is_run = first.is_some_and(|first| {
        first.starts_with('-') && !matches!(first, "-h" | "--help" | "-V" | "--version")
    });

    if is_run {
        let mut with_run = arguments;
        with_run.insert(1, OsString::from("run"));

        with_run
    } else {
        arguments
    }
}

/// Runs `botwatch run` on a runtime of its own, which it shuts down without waiting for a
/// blocking task, such as a lock still being waited for.
fn run_command(args: run::RunArgs) -> anyhow::Result<i32> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let status = runtime.block_on(run::run(args));
    runtime.shutdown_background();

    status
}

/// Runs `botwatch peek` on a runtime of its own, shut down as `run_command`'s is.
fn peek_command(args: peek::PeekArgs) -> anyhow::Result<i32> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let status = runtime.block_on(peek::peek(args));
    runtime.shutdown_background();

    status
}

fn main() {
    let filter = EnvFilter::try_from_env(LOG_VARIABLE).unwrap_or_else(|_| EnvFilter::new("warn"));

    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .without_time()
        .with_target(false)
        .init();

    let arguments = Arguments::parse_from(with_default_command(std::env::args_os().collect()));

    let status = match arguments.command {
        Command::Run(args) => run_command(args),
        Command::Peek(args) => peek_command(args),
        Command::Add(args) => edit::add(*args).map(|()| 0),
        Command::Defaults(args) => defaults::defaults(args).map(|()| 0),
        Command::Remove(args) => edit::remove(args).map(|()| 0),
        Command::Show(args) => show::show(args).map(|()| 0),
    };

    let code = status.unwrap_or_else(|error| {
        eprintln!("botwatch: {error:#}");

        run::USAGE_ERROR
    });

    // Exiting at once, rather than returning, so a write stuck in the output's thread on a
    // reader that has stopped reading never holds up the exit.
    std::process::exit(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    #[test]
    fn with_default_command_puts_run_before_an_option() {
        let given = arguments(&["botwatch", "--config", "watch.yaml"]);

        assert_eq!(
            with_default_command(given),
            arguments(&["botwatch", "run", "--config", "watch.yaml"])
        );
    }

    #[test]
    fn with_default_command_leaves_help_and_commands() {
        let help = arguments(&["botwatch", "--help"]);
        let show = arguments(&["botwatch", "show", "--config", "watch.yaml"]);

        assert_eq!(with_default_command(help.clone()), help);
        assert_eq!(with_default_command(show.clone()), show);
    }
}
