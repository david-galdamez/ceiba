//! The accept loop, the connection limit and shutdown.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Semaphore, TryAcquireError, watch};
use tokio::task::JoinSet;
use tracing::{Instrument, debug, error, info, info_span, warn};

use super::config::ServerConfig;
use super::conn;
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
        // Step 6 hands clones of this to the connections.
        let database = Arc::new(Mutex::new(database));
        let task = tokio::spawn(accept_loop(listener, Arc::new(config), database, stop_rx));
        info!(%addr, "listening");
        Ok(ServerHandle {
            addr,
            stop_tx,
            task,
        })
    }
}

/// A running server.
#[derive(Debug)]
pub struct ServerHandle {
    addr: SocketAddr,
    stop_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl ServerHandle {
    /// The address the listener is bound to (the real port when 0 was asked).
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stops accepting, closes the connections and drops the database on a
    /// blocking thread (the drop checkpoints the WAL).
    ///
    /// shortcut: connections are aborted at once. Step 9 drains them with a
    /// deadline and sends `ShuttingDown`.
    pub async fn shutdown(self) {
        // The receiver is gone only if the loop already ended.
        let _ = self.stop_tx.send(true);
        if let Err(e) = self.task.await {
            error!(error = %e, "accept task failed");
        }
    }
}

async fn accept_loop(
    listener: TcpListener,
    config: Arc<ServerConfig>,
    database: Arc<Mutex<Database>>,
    mut stop: watch::Receiver<bool>,
) {
    let permits = Arc::new(Semaphore::new(config.max_connections));
    let mut conns: JoinSet<()> = JoinSet::new();
    let mut next_id: u64 = 0;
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
                spawn_connection(&mut conns, &permits, &config, stream, span);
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
    stream: TcpStream,
    span: tracing::Span,
) {
    let config = Arc::clone(config);
    match Arc::clone(permits).try_acquire_owned() {
        Ok(permit) => {
            conns.spawn(
                async move {
                    debug!("accepted");
                    conn::serve(stream, &config).await;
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
