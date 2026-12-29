//! `ceiba-server`: serves one database file over TCP (ADR 0017, ADR 0018).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use ceiba::catalog::{CatalogError, Database};
use ceiba::server::{Server, ServerConfig};
use ceiba::storage::pager::disk::{Pager, PagerOptions};
use ceiba::storage::pager::error::PagerError;
use ceiba::storage::wal::log::wal_path;
use clap::Parser;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

/// Command line of the server.
#[derive(Debug, Parser)]
#[command(name = "ceiba-server", version, about)]
struct Args {
    /// Database file; created when it does not exist.
    #[arg(long, default_value = "ceiba.db")]
    db: PathBuf,
    /// Address to listen on. There is no authentication or TLS.
    #[arg(long, default_value = "127.0.0.1:7878")]
    listen: SocketAddr,
    /// Connections served at once.
    #[arg(long, default_value_t = 128)]
    max_connections: usize,
    /// Make a new empty WAL for a database that lost it, then start. Commits
    /// that were only in the lost WAL are gone. Fails if the WAL exists.
    #[arg(long)]
    recreate_wal: bool,
}

/// Makes a new empty WAL for the database at `path` (`--recreate-wal`).
fn recreate_wal(path: &Path) -> anyhow::Result<()> {
    let wal = wal_path(path);
    match Pager::recreate_wal(path) {
        Ok(()) => {
            warn!(
                wal = %wal.display(),
                "made a new empty WAL: commits may be lost, run `verify` to check the database"
            );
            Ok(())
        }
        Err(PagerError::Locked) => {
            bail!("database is in use by another process: {}", path.display())
        }
        Err(PagerError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!(
                "no database at {}: --recreate-wal does not create one",
                path.display()
            )
        }
        Err(PagerError::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!(
                "{} already exists: start without --recreate-wal",
                wal.display()
            )
        }
        Err(e) => Err(e).with_context(|| format!("cannot recreate the WAL of {}", path.display())),
    }
}

fn open_or_create(path: &Path) -> anyhow::Result<Database> {
    match Database::open(path) {
        Ok(db) => Ok(db),
        Err(CatalogError::Pager(PagerError::Locked)) => {
            bail!("database is in use by another process: {}", path.display())
        }
        Err(CatalogError::Pager(e @ PagerError::MissingWal { .. })) => {
            bail!(
                "cannot open {}: {e}. Restore that file, or start with --recreate-wal to open \
                 without it, which accepts losing the commits that were only in the WAL",
                path.display()
            )
        }
        Err(CatalogError::Pager(PagerError::Io(e))) if e.kind() == std::io::ErrorKind::NotFound => {
            let wal = wal_path(path);
            if wal.exists() {
                bail!(
                    "found {} without {}: remove it to start a new database",
                    wal.display(),
                    path.display()
                );
            }
            Database::create(path, PagerOptions::default())
                .with_context(|| format!("cannot create {}", path.display()))
        }
        Err(e) => Err(e).with_context(|| format!("cannot open {}", path.display())),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let args = Args::parse();
    if !args.listen.ip().is_loopback() {
        warn!(listen = %args.listen, "listening on a non-loopback address: there is no authentication or TLS");
    }
    if args.recreate_wal {
        recreate_wal(&args.db)?;
    }
    let database = open_or_create(&args.db)?;
    let mut config = ServerConfig::new(args.listen);
    config.max_connections = args.max_connections;
    let handle = Server::start(config, database)
        .await
        .with_context(|| format!("cannot listen on {}", args.listen))?;
    info!(addr = %handle.addr(), db = %args.db.display(), "ready");
    wait_for_stop_signal().await?;
    info!("stop signal received: shutting down");
    let report = handle
        .shutdown()
        .await
        .context("shutdown failed: the WAL is kept, and the next open recovers from it")?;
    info!(?report, "bye");
    Ok(())
}

/// Waits for Ctrl-C or SIGTERM.
#[cfg(unix)]
async fn wait_for_stop_signal() -> anyhow::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).context("cannot wait for SIGTERM")?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result.context("cannot wait for Ctrl-C"),
        _ = term.recv() => Ok(()),
    }
}

/// Waits for a console event that asks the program to stop: Ctrl-C, Ctrl-Break,
/// the console window closing, or the system shutting down.
///
/// After the last two, Windows ends the process within a few seconds, even if
/// the shutdown is not done (its deadline is longer, ADR 0017). Nothing
/// committed is lost: the next open recovers from the WAL.
#[cfg(windows)]
async fn wait_for_stop_signal() -> anyhow::Result<()> {
    use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_shutdown};
    let mut interrupt = ctrl_c().context("cannot wait for Ctrl-C")?;
    let mut brk = ctrl_break().context("cannot wait for Ctrl-Break")?;
    let mut close = ctrl_close().context("cannot wait for the console to close")?;
    let mut shutdown = ctrl_shutdown().context("cannot wait for the system shutdown")?;
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = brk.recv() => {}
        _ = close.recv() => {}
        _ = shutdown.recv() => {}
    }
    Ok(())
}
