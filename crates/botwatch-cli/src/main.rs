//! The `botwatch` command.

mod edit;
mod show;

use clap::Parser;
use clap::Subcommand;

/// Block until something happens at a configured source.
#[derive(Debug, Parser)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Watch a source, creating the config if needed.
    Add(Box<edit::AddArgs>),

    /// Stop watching sources.
    Remove(edit::RemoveArgs),

    /// Check and list the sources, and where each is up to.
    Show(show::ShowArgs),
}

fn main() {
    let result = match Arguments::parse().command {
        Command::Add(args) => edit::add(*args),
        Command::Remove(args) => edit::remove(args),
        Command::Show(args) => show::show(args),
    };

    if let Err(error) = result {
        eprintln!("botwatch: {error:#}");
        std::process::exit(2);
    }
}
