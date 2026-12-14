//! The accept loop, the connection limit and shutdown.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Semaphore, TryAcquireError, watch};
use tokio::task::JoinSet;
use tracing::{Instrument, debug, error, info, info_span, warn};

use super::config::ServerConfig;
use super::conn;
use super::session::Session;
use crate::catalog::Database;

/// Entry point of the server.
#[derive(Debug)]
pub struct Server;

impl Server {
    /// Binds `config.listen` and starts accepting connections on a spawned
    /// task. The database is held for the life of the server, so its file lock
    /// stays taken until [`ServerHandle::shutdown`] returns.
    ///
    /// # Errors
    /// The I/O error of binding the listener.
    pub async fn start(config: ServerConfig, database: Database) -> io::Result<ServerHandle> {
        let listener = TcpListener::bind(config.listen).await?;
        let addr = listener.local_addr()?;
        let (stop_tx, stop_rx) = watch::channel(false);
        // The sender is shared: a poisoned server stops itself from a
        // connection (ADR 0017, ADR 0018).
        let stop_tx = Arc::new(stop_tx);
        let database = Arc::new(Mutex::new(database));
        let weak = Arc::downgrade(&database);
        let task = tokio::spawn(accept_loop(
            listener,
            Arc::new(config),
            database,
            Arc::clone(&stop_tx),
            stop_rx,
        ));
        info!(%addr, "listening");
        Ok(ServerHandle {
            addr,
            stop_tx,
            database: weak,
            task,
        })
    }
}

/// A running server.
#[derive(Debug)]
pub struct ServerHandle {
    addr: SocketAddr,
    stop_tx: Arc<watch::Sender<bool>>,
    /// Weak, so the handle never keeps the database open after the server
    /// stopped (the accept loop owns it).
    database: Weak<Mutex<Database>>,
    task: tokio::task::JoinHandle<()>,
}

impl ServerHandle {
    /// The address the listener is bound to (the real port when 0 was asked).
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The shared database, or `None` once the server has stopped. Holding
    /// its lock blocks every statement, so tests use it to make a statement
    /// wait. Drop the clone before [`ServerHandle::shutdown`]: the database
    /// is closed (and checkpointed) when the last clone goes.
    #[must_use]
    pub fn database(&self) -> Option<Arc<Mutex<Database>>> {
        self.database.upgrade()
    }

    /// Stops accepting, closes the connections and drops the database on a
    /// blocking thread (the drop checkpoints the WAL).
    ///
    /// shortcut: connections are aborted at once. Step 9 drains them with a
    /// deadline and sends `ShuttingDown`.
    pub async fn shutdown(self) {
        let Self { stop_tx, task, .. } = self;
        // `send_replace` works even when the loop (the only receiver) is gone.
        stop_tx.send_replace(true);
        if let Err(e) = task.await {
            error!(error = %e, "accept task failed");
        }
    }
}

async fn accept_loop(
    listener: TcpListener,
    config: Arc<ServerConfig>,
    database: Arc<Mutex<Database>>,
    stop_tx: Arc<watch::Sender<bool>>,
    mut stop: watch::Receiver<bool>,
) {
    let permits = Arc::new(Semaphore::new(config.max_connections));
    let mut conns: JoinSet<()> = JoinSet::new();
    let mut next_id: u64 = 0;
    // Set by a panic or a poisoned pager; every connection checks it.
    let poisoned = Arc::new(AtomicBool::new(false));
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            // Reap finished connection tasks so the set does not grow.
            Some(_) = conns.join_next() => {}
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(e) => {
                        warn!(error = %e, "accept failed");
                        continue;
                    }
                };
                next_id = next_id.wrapping_add(1);
                let span = info_span!("conn", conn_id = next_id, %peer);
                let session = Session::new(
                    Arc::clone(&database),
                    Arc::clone(&stop_tx),
                    Arc::clone(&poisoned),
                    Arc::clone(&config),
                );
                spawn_connection(&mut conns, &permits, &config, session, stream, span);
            }
        }
    }
    info!("shutting down");
    conns.abort_all();
    while conns.join_next().await.is_some() {}
    // Dropping the database checkpoints the WAL: blocking I/O.
    let closed = tokio::task::spawn_blocking(move || drop(database)).await;
    if let Err(e) = closed {
        error!(error = %e, "closing the database failed");
    }
    info!("stopped");
}

fn spawn_connection(
    conns: &mut JoinSet<()>,
    permits: &Arc<Semaphore>,
    config: &Arc<ServerConfig>,
    session: Session,
    stream: TcpStream,
    span: tracing::Span,
) {
    let config = Arc::clone(config);
    match Arc::clone(permits).try_acquire_owned() {
        Ok(permit) => {
            conns.spawn(
                async move {
                    debug!("accepted");
                    conn::serve(stream, &config, session).await;
                    drop(permit);
                    debug!("closed");
                }
                .instrument(span),
            );
        }
        Err(TryAcquireError::NoPermits) => {
            conns.spawn(
                async move {
                    warn!("rejected: too many connections");
                    conn::reject_busy(stream, &config).await;
                }
                .instrument(span),
            );
        }
        Err(TryAcquireError::Closed) => {}
    }
}
