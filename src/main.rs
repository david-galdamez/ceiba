use std::path::PathBuf;

use clap::Parser;

mod cmd;

/// Command line of the test REPL.
#[derive(Debug, Parser)]
#[command(name = "ceiba-repl", version)]
struct Args {
    /// Database file; created when it does not exist.
    #[arg(default_value = "repl.db")]
    db: PathBuf,
    /// Make a new empty WAL for a database that lost it, then start. Commits
    /// that were only in the lost WAL are gone. Fails if the WAL exists.
    #[arg(long)]
    recreate_wal: bool,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    Ok(cmd::run(&args.db, args.recreate_wal)?)
}
