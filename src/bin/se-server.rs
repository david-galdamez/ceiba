//! `se-server`: serves one database file over TCP (ADR 0017, ADR 0018).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::Parser;
use storage_engine_rs::catalog::{CatalogError, Database};
use storage_engine_rs::server::{Server, ServerConfig};
use storage_engine_rs::storage::pager::disk::PagerOptions;
use storage_engine_rs::storage::pager::error::PagerError;
use storage_engine_rs::storage::wal::log::wal_path;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

/// Command line of the server.
#[derive(Debug, Parser)]
#[command(name = "se-server", version, about)]
struct Args {
    /// Database file; created when it does not exist.
    #[arg(long, default_value = "se.db")]
    db: PathBuf,
    /// Address to listen on. There is no authentication or TLS.
    #[arg(long, default_value = "127.0.0.1:7878")]
    listen: SocketAddr,
    /// Connections served at once.
    #[arg(long, default_value_t = 128)]
    max_connections: usize,
}

fn open_or_create(path: &Path) -> anyhow::Result<Database> {
    match Database::open(path) {
        Ok(db) => Ok(db),
        Err(CatalogError::Pager(PagerError::Locked)) => {
            bail!("database is in use by another process: {}", path.display())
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

/// Waits for Ctrl-C, or for SIGTERM on unix.
///
/// shortcut: SIGTERM is unix-only, so Windows stops on Ctrl-C only. This is
/// the cross-platform port item in CLAUDE.md section 10.
async fn wait_for_stop_signal() -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).context("cannot wait for SIGTERM")?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result.context("cannot wait for Ctrl-C"),
            _ = term.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c()
            .await
            .context("cannot wait for Ctrl-C")
    }
}
