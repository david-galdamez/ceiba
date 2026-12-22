//! The accept loop, the connection limit and shutdown.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Semaphore, TryAcquireError, watch};
use tokio::task::JoinError;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tracing::{Instrument, debug, error, info, info_span, warn};

use super::config::ServerConfig;
use super::conn;
use super::session::Session;
use crate::catalog::Database;
use crate::storage::pager::error::PagerError;
use crate::storage::pager::snapshot::ReadHandle;

/// How long the final checkpoint waits for readers that outlived their
/// connection to drop their snapshots.
const READER_DRAIN: Duration = Duration::from_secs(5);
/// Pause between the checks of the final checkpoint.
const READER_POLL: Duration = Duration::from_millis(10);

/// Why a shutdown did not finish cleanly.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    /// The final checkpoint failed. The WAL is kept, so reopening the
    /// database recovers every committed transaction (ADR 0006).
    #[error("the final checkpoint failed: {0}")]
    Checkpoint(#[source] PagerError),
    /// The accept task or the final blocking task panicked or was cancelled.
    #[error("a server task failed: {0}")]
    Task(#[from] JoinError),
}

/// What a completed shutdown did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownReport {
    /// Connection tasks still running at the deadline, which were aborted.
    pub forced: usize,
    /// Whether the final step found a transaction open and aborted it. This
    /// happens when a connection was forced while it held the lock.
    pub aborted_transaction: bool,
    /// Whether the final checkpoint ran. It is skipped when the server was
    /// poisoned (ADR 0017): the pager state is not trusted, and the next open
    /// recovers from the WAL.
    pub checkpointed: bool,
    /// Whether the server had met a fatal error (a panic or a poisoned pager).
    pub poisoned: bool,
}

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
        // Reads take snapshots through this handle, without the mutex
        // (ADR 0019). It is taken once, before the database is shared.
        let reader = database.read_handle();
        let database = Arc::new(Mutex::new(database));
        let weak = Arc::downgrade(&database);
        let task = tokio::spawn(accept_loop(
            listener,
            Arc::new(config),
            database,
            reader,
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
    task: tokio::task::JoinHandle<Result<ShutdownReport, ServerError>>,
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

    /// Stops the server gracefully (ADR 0017, section 6) and waits for it:
    ///
    /// 1. The stop state is set and the listener closes: no new connections.
    /// 2. Each connection finishes the request it is running (a stream runs to
    ///    its end), sends `ShuttingDown` with request id 0 and closes. A
    ///    connection that closes aborts its open transaction.
    /// 3. Past `shutdown_deadline` the remaining connection tasks are
    ///    aborted.
    /// 4. On a blocking thread: take the lock, abort any transaction left
    ///    open by an aborted task, checkpoint (skipped when poisoned; waits up
    ///    to 5 s for a reader that outlived its connection to drop its
    ///    snapshot, then skips it) and drop the database, which releases the file lock.
    ///
    /// The server may already be stopping (a poisoned server stops itself);
    /// this then just waits for it and returns the same report.
    ///
    /// # Errors
    /// [`ServerError::Checkpoint`] if the final checkpoint failed, or
    /// [`ServerError::Task`] if a server task panicked.
    pub async fn shutdown(self) -> Result<ShutdownReport, ServerError> {
        let Self { stop_tx, task, .. } = self;
        // `send_replace` works even when the loop (the only receiver) is gone.
        stop_tx.send_replace(true);
        task.await?
    }
}

async fn accept_loop(
    listener: TcpListener,
    config: Arc<ServerConfig>,
    database: Arc<Mutex<Database>>,
    reader: ReadHandle,
    stop_tx: Arc<watch::Sender<bool>>,
    mut stop: watch::Receiver<bool>,
) -> Result<ShutdownReport, ServerError> {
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
                    reader.clone(),
                    Arc::clone(&stop_tx),
                    Arc::clone(&poisoned),
                    Arc::clone(&config),
                );
                spawn_connection(&mut conns, &permits, &config, session, stream, span);
            }
        }
    }
    info!("shutting down: no longer accepting");
    // Closing the listener makes the OS refuse new connections at once.
    drop(listener);
    let forced = drain(&mut conns, config.shutdown_deadline).await;
    let poisoned = poisoned.load(Ordering::SeqCst);
    info!(forced, poisoned, "connections closed: closing the database");
    let report = close_database(database, reader, forced, poisoned).await;
    match &report {
        Ok(report) => info!(?report, "stopped"),
        Err(e) => error!(error = %e, "stopped with an error"),
    }
    report
}

/// Waits for every connection task. Past `deadline` the rest are aborted;
/// returns how many. An aborted task may hold a transaction guard: its drop
/// releases the lock without an abort, so [`close_database`] aborts it.
async fn drain(conns: &mut JoinSet<()>, deadline: Duration) -> usize {
    let finished = timeout(deadline, async {
        while conns.join_next().await.is_some() {}
    });
    if finished.await.is_ok() {
        return 0;
    }
    let forced = conns.len();
    warn!(forced, "shutdown deadline passed: aborting connections");
    conns.abort_all();
    while conns.join_next().await.is_some() {}
    forced
}

/// The final step, on a blocking thread (it waits for the lock and does file
/// I/O): abort a transaction left open, checkpoint unless poisoned, and drop
/// the database so its file lock is released.
///
/// shortcut: a poisoned server skips the checkpoint, because its pager state
/// cannot be trusted (ADR 0017). The pager has no query for "poisoned", so
/// this relies on the server flag; a pager poisoned by a failed checkpoint
/// still answers `Poisoned`, which is reported as skipped too.
///
/// If a caller still holds a clone of the database (tests do), the lock and
/// the checkpoint are done but the file stays open until that clone drops.
async fn close_database(
    database: Arc<Mutex<Database>>,
    reader: ReadHandle,
    forced: usize,
    poisoned: bool,
) -> Result<ShutdownReport, ServerError> {
    tokio::task::spawn_blocking(move || {
        let mut guard = database.blocking_lock();
        let aborted_transaction = guard.in_transaction();
        if aborted_transaction {
            warn!("a transaction was still open: aborting it");
            if let Err(e) = guard.abort() {
                error!(error = %e, "aborting the transaction failed");
            }
        }
        let checkpointed = if poisoned {
            warn!("the server is poisoned: skipping the final checkpoint");
            false
        } else {
            match checkpoint_when_readers_leave(&mut guard) {
                Ok(done) => done,
                Err(e) => return Err(ServerError::Checkpoint(e)),
            }
        };
        drop(guard);
        drop(database);
        drop(reader);
        Ok(ShutdownReport {
            forced,
            aborted_transaction,
            checkpointed,
            poisoned,
        })
    })
    .await?
}

/// The final checkpoint. A snapshot read by a task that outlived its
/// connection (an aborted one) may still be pinned, and then the pager says
/// `CheckpointBusy` (ADR 0019): wait up to [`READER_DRAIN`] for it to end,
/// polling. Returns whether the checkpoint ran. If a snapshot still blocks it
/// after the wait, the checkpoint is skipped and reported as not done, which
/// loses nothing: the WAL is durable and the next open recovers from it
/// (ADR 0006). A poisoned pager is skipped the same way.
///
/// Note: this polls, because the pager has no way to wait for the last
/// reader to leave. The wait is on a blocking thread and only at shutdown.
fn checkpoint_when_readers_leave(db: &mut Database) -> Result<bool, PagerError> {
    let start = Instant::now();
    loop {
        match db.engine_mut().pager_mut().checkpoint() {
            Ok(()) => return Ok(true),
            Err(PagerError::Poisoned) => {
                warn!("the pager is poisoned: skipped the final checkpoint");
                return Ok(false);
            }
            Err(PagerError::CheckpointBusy) if start.elapsed() < READER_DRAIN => {
                std::thread::sleep(READER_POLL);
            }
            Err(PagerError::CheckpointBusy) => {
                warn!("a reader still holds a snapshot: skipped the final checkpoint");
                return Ok(false);
            }
            Err(e) => return Err(e),
        }
    }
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
