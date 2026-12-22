//! The state of one connection that touches the database (ADR 0017): how a
//! statement gets the shared database, runs on a blocking thread and comes
//! back, and how a transaction keeps the lock between requests.
//!
//! The handoff, in order:
//!
//! 1. Idle: `timeout(lock_wait, lock_owned())` on the async side. A timeout is
//!    [`StatementError::LockTimeout`] (retryable). The wait is cancel-safe.
//!    In a transaction the session already holds the guard, so there is no
//!    wait.
//! 2. The `OwnedMutexGuard` and the connection's buffers move into
//!    `spawn_blocking`. A blocking thread can own them, but it cannot borrow
//!    from the async task (ADR 0017).
//! 3. The closure runs with `&mut Database`, then asks the database whether a
//!    transaction is still open. If not, it drops the guard (the lock is free
//!    before the reply is written to a slow socket). If so, it hands the guard
//!    back with the buffers and [`Session::join`] puts it in the session.
//!    `Begin` is how an Idle session gets there, and `Commit`, `Abort` or a
//!    commit the engine closed as an abort are how it leaves, so the session
//!    never second-guesses the engine. A stream does the same, but its closure
//!    sends frames to the connection while it runs ([`Session::stream`]).
//!
//! Reads of an idle session (`FindById`, `Count`, `Explain`, `Stats`, `Verify`
//! and the streams) skip steps 1 and 2: they run on a blocking thread with a
//! clone of the [`ReadHandle`], take a fresh snapshot there (one per
//! statement) and never touch the mutex, so they have no lock wait and no
//! `LockTimeout` (ADR 0019). A stream's snapshot lives in its blocking closure
//! until the stream ends, fails or loses its receiver. Inside a transaction the
//! same requests use the held guard, so they see the transaction's writes.
//!
//! The session is in one of three states ([`Txn`]): `Idle`, `Open` (it holds
//! the guard, and remembers whether the transaction is doomed) and `Lost` (the
//! idle timeout aborted the transaction; sticky until the client sends
//! `Abort`). The connection ends a transaction with [`Session::close`] when it
//! ends for any reason.
//!
//! A panic in the closure is fatal. The unwind drops the guard, so the lock is
//! free while the in-memory state of the pager (a half-staged operation, a
//! half-updated tree) cannot be trusted. Two things keep anyone from using it:
//! a drop guard inside the closure sets the shared `poisoned` flag before the
//! lock is released, and every statement checks the flag right after it takes
//! the lock. The server then stops; the final drop of the database aborts the
//! staged operation and checkpoints only committed pages (the pager is
//! no-steal), so nothing uncommitted reaches the file.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::{Mutex, OwnedMutexGuard, mpsc, watch};
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::timeout;
use tracing::{debug, error, warn};

use super::config::{FaultHook, ServerConfig};
use super::dispatch::{
    Outcome, error_state, execute_frame, execute_read_frame, is_doomed, reads_snapshot,
};
use super::stream::{Emitter, execute_snapshot_stream, execute_stream};
use crate::catalog::Database;
use crate::protocol::{FrameHeader, ProtocolError, TxnState, response_opcode};
use crate::storage::pager::snapshot::ReadHandle;

/// Why a statement got no reply from the database.
#[derive(Debug, thiserror::Error)]
pub(super) enum StatementError {
    /// The lock was not free within `lock_wait`. Retryable.
    #[error("timed out waiting for the database lock")]
    LockTimeout,
    /// The blocking task panicked: the server is poisoned (fatal).
    #[error("the statement panicked")]
    Panicked,
    /// An earlier statement panicked or met a poisoned pager.
    #[error("the server is poisoned")]
    Poisoned,
    /// The blocking task was cancelled (the runtime is shutting down).
    #[error("the statement was cancelled")]
    Cancelled,
    /// The request did not decode or the reply could not be framed.
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
}

/// Sets the poisoned flag when the thread unwinds from a panic. It lives in
/// the blocking closure, declared after the lock guard, so it drops first:
/// the flag is set before the lock is released.
struct PoisonOnPanic<'a>(&'a AtomicBool);

impl Drop for PoisonOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, Ordering::SeqCst);
        }
    }
}

/// What a blocking closure gives back: its result, the two buffers it took and
/// the guard, if a transaction is still open.
#[derive(Debug)]
struct Done<R> {
    result: R,
    body: Vec<u8>,
    out: Vec<u8>,
    held: Option<Held>,
}

/// The lock of an open transaction, and whether it is doomed.
#[derive(Debug)]
struct Held {
    guard: OwnedMutexGuard<Database>,
    doomed: bool,
}

type Blocking<R> = JoinHandle<Done<R>>;

/// Where the connection is in the life of a transaction.
#[derive(Debug)]
enum Txn {
    /// No transaction: each statement takes the lock and releases it.
    Idle,
    /// A transaction is open and this connection holds the lock.
    Open(Held),
    /// The idle timeout aborted the transaction. Every request but `Abort` is
    /// answered `TransactionTimedOut`.
    Lost,
}

/// A stream running on a blocking thread. Finish it with
/// [`Session::finish_stream`] after the receiver is dropped or drained.
#[derive(Debug)]
pub(super) struct StreamTask(Blocking<Result<Outcome, ProtocolError>>);

/// The database handle and limits of one connection.
#[derive(Debug)]
pub(super) struct Session {
    txn: Txn,
    database: Arc<Mutex<Database>>,
    /// Takes the snapshots of idle reads, without the mutex (ADR 0019).
    reader: ReadHandle,
    /// Told to stop when the server is poisoned.
    stop: Arc<watch::Sender<bool>>,
    /// Shared by every connection: set by a panic or a poisoned pager.
    poisoned: Arc<AtomicBool>,
    config: Arc<ServerConfig>,
}

impl Session {
    pub(super) const fn new(
        database: Arc<Mutex<Database>>,
        reader: ReadHandle,
        stop: Arc<watch::Sender<bool>>,
        poisoned: Arc<AtomicBool>,
        config: Arc<ServerConfig>,
    ) -> Self {
        Self {
            txn: Txn::Idle,
            database,
            reader,
            stop,
            poisoned,
            config,
        }
    }

    /// Whether the server met a fatal error: every request is refused.
    pub(super) fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::SeqCst)
    }

    /// Asks the server to stop (gracefully: see the listener). The connection
    /// calls it after the reply that reports the fatal error is written, so
    /// the reply is not cut off.
    pub(super) fn stop_server(&self) {
        error!("the server is poisoned: stopping");
        self.stop.send_replace(true);
    }

    /// A receiver of the stop state, for the connection to wait on.
    pub(super) fn subscribe_stop(&self) -> watch::Receiver<bool> {
        self.stop.subscribe()
    }

    /// Whether the server was asked to stop.
    pub(super) fn is_stopping(&self) -> bool {
        *self.stop.borrow()
    }

    /// Whether this connection holds the lock for an open transaction.
    pub(super) const fn in_transaction(&self) -> bool {
        matches!(self.txn, Txn::Open(_))
    }

    /// Whether the idle timeout aborted the transaction and the client has not
    /// acknowledged it with `Abort`.
    pub(super) const fn is_lost(&self) -> bool {
        matches!(self.txn, Txn::Lost)
    }

    /// The `txn_state` that every error reply carries.
    pub(super) const fn txn_state(&self) -> TxnState {
        match &self.txn {
            Txn::Idle => TxnState::None,
            Txn::Open(Held { doomed: false, .. }) => TxnState::Open,
            Txn::Open(Held { doomed: true, .. }) => TxnState::Doomed,
            Txn::Lost => TxnState::Lost,
        }
    }

    /// `Abort` after the idle timeout: the client knows, so the session is
    /// Idle again.
    pub(super) fn acknowledge_lost(&mut self) {
        if self.is_lost() {
            self.txn = Txn::Idle;
        }
    }

    /// The idle timeout: aborts the open transaction, releases the lock and
    /// moves to `Lost`. Does nothing without a transaction.
    pub(super) async fn expire(&mut self) {
        if let Txn::Open(held) = std::mem::replace(&mut self.txn, Txn::Idle) {
            warn!("idle transaction timed out: aborting it");
            release(Arc::clone(&self.poisoned), held.guard).await;
            self.txn = Txn::Lost;
        }
    }

    /// The connection ended: aborts the open transaction, if any, and
    /// releases the lock.
    pub(super) async fn close(&mut self) {
        if let Txn::Open(held) = std::mem::replace(&mut self.txn, Txn::Idle) {
            debug!("connection ended inside a transaction: aborting it");
            release(Arc::clone(&self.poisoned), held.guard).await;
        }
    }

    /// Runs the statement in `header`/`read_buf` and leaves the whole reply
    /// frame in `write_buf`. A poisoned pager (`Outcome::Fatal`) poisons the
    /// server too (ADR 0018); the caller stops it after writing the reply.
    ///
    /// # Errors
    /// [`StatementError`]: nothing was written to `write_buf` in that case.
    pub(super) async fn statement(
        &mut self,
        header: &FrameHeader,
        read_buf: &mut Vec<u8>,
        write_buf: &mut Vec<u8>,
    ) -> Result<Outcome, StatementError> {
        let (opcode, request_id) = (header.opcode, header.request_id);
        let (result, body, out) = if self.reads_on_snapshot(opcode) {
            let max_age = self.config.max_snapshot_age;
            let task = self.spawn_read(opcode, read_buf, write_buf, move |reader, body, out| {
                execute_read_frame(reader, max_age, opcode, request_id, body, out)
            })?;
            self.join(task).await?
        } else {
            let task = self
                .spawn(opcode, read_buf, write_buf, move |db, body, out| {
                    execute_frame(db, opcode, request_id, body, out)
                })
                .await?;
            self.join(task).await?
        };
        *read_buf = body;
        *write_buf = out;
        Ok(self.note(result?))
    }

    /// Starts the stream of `header` on a blocking thread, with the lock the
    /// session holds or takes. The thread sends its frames on `frames`; `spare`
    /// brings buffers back for reuse. The caller must read `frames` and then
    /// call [`Session::finish_stream`], which gives the lock back.
    ///
    /// # Errors
    /// [`StatementError`]: nothing was started.
    pub(super) async fn stream(
        &mut self,
        header: &FrameHeader,
        read_buf: &mut Vec<u8>,
        frames: mpsc::Sender<Vec<u8>>,
        spare: std::sync::mpsc::Receiver<Vec<u8>>,
    ) -> Result<StreamTask, StatementError> {
        let (opcode, request_id) = (header.opcode, header.request_id);
        let target = self.config.batch_target;
        let max_age = self.config.max_snapshot_age;
        // A stream builds its frames in buffers of its own, so the reply
        // buffer is not used.
        let task = if self.reads_on_snapshot(opcode) {
            // The snapshot is taken on the blocking thread and lives in this
            // closure: it drops when the stream ends, fails or loses its
            // receiver, whichever comes first.
            self.spawn_read(opcode, read_buf, &mut Vec::new(), move |reader, body, _| {
                let mut emitter = Emitter::new(frames, spare, request_id, target);
                execute_snapshot_stream(reader, max_age, opcode, body, &mut emitter)
            })?
        } else {
            self.spawn(opcode, read_buf, &mut Vec::new(), move |db, body, _| {
                let mut emitter = Emitter::new(frames, spare, request_id, target);
                execute_stream(db, opcode, body, &mut emitter, |code| error_state(db, code))
            })
            .await?
        };
        Ok(StreamTask(task))
    }

    /// Waits for a stream's blocking thread, which ends when it has sent its
    /// last frame or when the receiver is dropped, and takes the request
    /// buffer and the lock (inside a transaction) back.
    ///
    /// # Errors
    /// [`StatementError::Panicked`] (the server is poisoned) or `Cancelled`.
    pub(super) async fn finish_stream(
        &mut self,
        task: StreamTask,
        read_buf: &mut Vec<u8>,
    ) -> Result<Outcome, StatementError> {
        let (result, body, _) = self.join(task.0).await?;
        *read_buf = body;
        Ok(self.note(result?))
    }

    /// Gets the database, then runs `f` on a blocking thread with it, the
    /// request body and the reply buffer. Inside a transaction the guard is
    /// the one the session holds (it moves out of the session until
    /// [`Session::join`] puts it back); otherwise the lock is taken here. The
    /// two buffers move into the task and come back with the result (a closure
    /// cannot borrow them across the thread boundary). A panic poisons the
    /// server (see the module docs).
    async fn spawn<R: Send + 'static>(
        &mut self,
        opcode: u8,
        read_buf: &mut Vec<u8>,
        write_buf: &mut Vec<u8>,
        f: impl FnOnce(&mut Database, &[u8], &mut Vec<u8>) -> R + Send + 'static,
    ) -> Result<Blocking<R>, StatementError> {
        let (mut guard, was_doomed, fresh) = if self.in_transaction() {
            if self.is_poisoned() {
                return Err(StatementError::Poisoned);
            }
            match std::mem::replace(&mut self.txn, Txn::Idle) {
                Txn::Open(held) => (held.guard, held.doomed, false),
                _ => return Err(StatementError::Cancelled),
            }
        } else {
            (
                lock(
                    Arc::clone(&self.database),
                    self.config.lock_wait,
                    &self.poisoned,
                )
                .await?,
                false,
                true,
            )
        };
        let (mut body, mut out) = (std::mem::take(read_buf), std::mem::take(write_buf));
        let poisoned = Arc::clone(&self.poisoned);
        let fault: Option<FaultHook> = self.config.fault.clone();
        Ok(spawn_blocking(move || {
            // Declared after the guard, so it drops first on a panic.
            let _alarm = PoisonOnPanic(&poisoned);
            if fresh {
                abort_leaked_transaction(&mut guard);
            }
            if let Some(hook) = &fault {
                hook.call(opcode, &mut guard);
            }
            let result = f(&mut guard, &body, &mut out);
            body.clear();
            // The engine decides: a closed transaction frees the lock here,
            // before the reply is written.
            let held = guard.in_transaction().then(|| {
                // Only a failed write can newly doom a transaction, and a
                // failed one leaves an error frame in `out`.
                let doomed = was_doomed || (is_error_frame(&out) && is_doomed(&guard));
                Held { guard, doomed }
            });
            Done {
                result,
                body,
                out,
                held,
            }
        }))
    }

    /// Whether `opcode` runs on a fresh snapshot: a read from a session that
    /// holds no transaction (ADR 0019). A session inside a transaction uses
    /// its guard, so it sees its own writes.
    const fn reads_on_snapshot(&self, opcode: u8) -> bool {
        matches!(self.txn, Txn::Idle) && reads_snapshot(opcode)
    }

    /// Runs `f` on a blocking thread with the [`ReadHandle`], the request body
    /// and the reply buffer, without the database lock: `f` takes its own
    /// snapshot and drops it before it returns. There is no lock wait, so no
    /// `LockTimeout`. A panic poisons the server, as in [`Session::spawn`].
    fn spawn_read<R: Send + 'static>(
        &self,
        opcode: u8,
        read_buf: &mut Vec<u8>,
        write_buf: &mut Vec<u8>,
        f: impl FnOnce(&ReadHandle, &[u8], &mut Vec<u8>) -> R + Send + 'static,
    ) -> Result<Blocking<R>, StatementError> {
        if self.is_poisoned() {
            return Err(StatementError::Poisoned);
        }
        let (mut body, mut out) = (std::mem::take(read_buf), std::mem::take(write_buf));
        let poisoned = Arc::clone(&self.poisoned);
        let reader = self.reader.clone();
        let fault: Option<FaultHook> = self.config.fault.clone();
        Ok(spawn_blocking(move || {
            let _alarm = PoisonOnPanic(&poisoned);
            if let Some(hook) = &fault {
                hook.call_read(opcode);
            }
            let result = f(&reader, &body, &mut out);
            body.clear();
            Done {
                result,
                body,
                out,
                held: None,
            }
        }))
    }

    /// Waits for a blocking task and takes back the guard of a transaction
    /// that is still open. A panic is fatal: see the module docs.
    async fn join<R>(
        &mut self,
        task: Blocking<R>,
    ) -> Result<(R, Vec<u8>, Vec<u8>), StatementError> {
        match task.await {
            Ok(done) => {
                if let Some(held) = done.held {
                    self.txn = Txn::Open(held);
                }
                Ok((done.result, done.body, done.out))
            }
            Err(e) if e.is_panic() => {
                error!("a statement panicked: the in-memory state is not trusted");
                self.poisoned.store(true, Ordering::SeqCst);
                Err(StatementError::Panicked)
            }
            Err(e) => {
                warn!(error = %e, "the blocking task was cancelled");
                Err(StatementError::Cancelled)
            }
        }
    }

    /// A poisoned pager poisons the server.
    fn note(&self, outcome: Outcome) -> Outcome {
        if outcome == Outcome::Fatal {
            self.poisoned.store(true, Ordering::SeqCst);
        }
        outcome
    }
}

/// Takes the lock within `lock_wait`. A poisoned server refuses: another
/// statement may have been waiting while one panicked. Not a method, so the
/// future does not borrow the session (its guard is not `Sync`).
async fn lock(
    database: Arc<Mutex<Database>>,
    lock_wait: Duration,
    poisoned: &AtomicBool,
) -> Result<OwnedMutexGuard<Database>, StatementError> {
    let Ok(guard) = timeout(lock_wait, database.lock_owned()).await else {
        debug!("lock wait timed out");
        return Err(StatementError::LockTimeout);
    };
    if poisoned.load(Ordering::SeqCst) {
        return Err(StatementError::Poisoned);
    }
    Ok(guard)
}

/// Aborts the transaction of `guard` on a blocking thread and drops the guard.
async fn release(poisoned: Arc<AtomicBool>, mut guard: OwnedMutexGuard<Database>) {
    let flag = Arc::clone(&poisoned);
    let task = spawn_blocking(move || {
        // Declared after the guard, so it drops first on a panic.
        let _alarm = PoisonOnPanic(&flag);
        if guard.in_transaction()
            && let Err(e) = guard.abort()
        {
            error!(error = %e, "aborting the transaction failed");
        }
    });
    if task.await.is_err() {
        error!("the abort task did not finish: the server is poisoned");
        poisoned.store(true, Ordering::SeqCst);
    }
}

/// Whether `frame` is an `Error` reply.
fn is_error_frame(frame: &[u8]) -> bool {
    FrameHeader::decode(frame).is_ok_and(|h| h.opcode == response_opcode::ERROR)
}

/// A session that takes the lock from Idle never finds a transaction open, so
/// one found there is a leak: abort it before the statement runs (ADR 0017).
fn abort_leaked_transaction(db: &mut Database) {
    if db.in_transaction() {
        warn!("a transaction was open when the lock was taken: aborting it");
        if let Err(e) = db.abort() {
            error!(error = %e, "aborting the leaked transaction failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{HEADER_LEN, Response, opcode};
    use crate::storage::pager::disk::PagerOptions;
    use anyhow::{Context, ensure};
    use std::time::Duration;

    /// The guard moves into `spawn_blocking`, so it must be `Send`.
    const fn assert_send<T: Send>() {}
    const _: () = assert_send::<OwnedMutexGuard<Database>>();

    fn session_with(
        tune: impl FnOnce(&mut ServerConfig),
    ) -> anyhow::Result<(tempfile::TempDir, Session)> {
        let dir = tempfile::tempdir()?;
        let db = Database::create(&dir.path().join("t.db"), PagerOptions::default())?;
        let (stop, _) = watch::channel(false);
        let mut config = ServerConfig::new(([127, 0, 0, 1], 0).into());
        tune(&mut config);
        let reader = db.read_handle();
        let session = Session::new(
            Arc::new(Mutex::new(db)),
            reader,
            Arc::new(stop),
            Arc::new(AtomicBool::new(false)),
            Arc::new(config),
        );
        Ok((dir, session))
    }

    fn session(lock_wait: Duration) -> anyhow::Result<(tempfile::TempDir, Session)> {
        session_with(|c| c.lock_wait = lock_wait)
    }

    fn header(op: u8) -> FrameHeader {
        FrameHeader {
            body_len: 0,
            opcode: op,
            more: false,
            request_id: 5,
        }
    }

    #[tokio::test]
    async fn a_statement_runs_and_returns_both_buffers() -> anyhow::Result<()> {
        let (_dir, mut s) = session(Duration::from_secs(5))?;
        let (mut read, mut write) = (Vec::new(), Vec::new());
        let outcome = s
            .statement(&header(opcode::STATS), &mut read, &mut write)
            .await?;
        ensure!(outcome == Outcome::Replied);
        let h = FrameHeader::decode(&write)?;
        let body = write.get(HEADER_LEN..).context("body")?;
        ensure!(matches!(
            Response::decode(h.opcode, false, body)?,
            Response::Info(_)
        ));
        ensure!(h.request_id == 5);
        // The lock is free again.
        ensure!(s.database.try_lock().is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn a_held_lock_times_out_and_is_retryable_later() -> anyhow::Result<()> {
        let (_dir, mut s) = session(Duration::from_millis(30))?;
        let held = Arc::clone(&s.database).lock_owned().await;
        let (mut read, mut write) = (Vec::new(), Vec::new());
        let r = s
            .statement(&header(opcode::CHECKPOINT), &mut read, &mut write)
            .await;
        ensure!(matches!(r, Err(StatementError::LockTimeout)), "{r:?}");
        drop(held);
        let r = s
            .statement(&header(opcode::CHECKPOINT), &mut read, &mut write)
            .await;
        ensure!(matches!(r, Ok(Outcome::Replied)), "{r:?}");
        Ok(())
    }

    #[tokio::test]
    async fn an_idle_read_takes_no_lock_and_a_write_does() -> anyhow::Result<()> {
        let (_dir, mut s) = session(Duration::from_millis(30))?;
        let held = Arc::clone(&s.database).lock_owned().await;
        let (mut read, mut write) = (Vec::new(), Vec::new());
        // Reads run on a snapshot while another task holds the lock.
        for op in [opcode::STATS, opcode::VERIFY] {
            let r = s.statement(&header(op), &mut read, &mut write).await;
            ensure!(matches!(r, Ok(Outcome::Replied)), "{op}: {r:?}");
            let h = FrameHeader::decode(&write)?;
            ensure!(h.opcode == response_opcode::INFO, "{op}");
        }
        let r = s
            .statement(&header(opcode::CHECKPOINT), &mut read, &mut write)
            .await;
        ensure!(matches!(r, Err(StatementError::LockTimeout)), "{r:?}");
        drop(held);
        Ok(())
    }

    #[tokio::test]
    async fn a_read_inside_a_transaction_uses_the_guard() -> anyhow::Result<()> {
        let (_dir, mut s) = session(Duration::from_millis(30))?;
        run(&mut s, opcode::BEGIN).await?;
        ensure!(!s.reads_on_snapshot(opcode::COUNT));
        ensure!(run(&mut s, opcode::VERIFY).await?.is_none());
        ensure!(s.in_transaction());
        run(&mut s, opcode::ABORT).await?;
        ensure!(s.reads_on_snapshot(opcode::COUNT));
        ensure!(!s.reads_on_snapshot(opcode::INSERT));
        Ok(())
    }

    #[tokio::test]
    async fn a_panic_poisons_the_server_and_frees_the_lock() -> anyhow::Result<()> {
        let (_dir, mut s) = session(Duration::from_secs(5))?;
        let (mut read, mut write) = (Vec::new(), Vec::new());
        let r = {
            let task = s
                .spawn(opcode::STATS, &mut read, &mut write, |_, _, _| {
                    std::panic::resume_unwind(Box::new("test panic"))
                })
                .await?;
            // The flag is already set when the lock is free again: nobody can
            // take the lock and see the half-updated state.
            let waiter = Arc::clone(&s.database).lock_owned().await;
            ensure!(s.is_poisoned(), "the flag is set before the lock is freed");
            drop(waiter);
            s.join::<()>(task).await
        };
        ensure!(matches!(r, Err(StatementError::Panicked)), "{r:?}");
        // Every later statement is refused, and the lock is not left held.
        let r = s
            .statement(&header(opcode::STATS), &mut read, &mut write)
            .await;
        ensure!(matches!(r, Err(StatementError::Poisoned)), "{r:?}");
        ensure!(s.database.try_lock().is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn a_fault_hook_runs_under_the_lock_before_the_statement() -> anyhow::Result<()> {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let (_dir, mut s) = session_with(|c| {
            c.fault = Some(FaultHook::new(move |op, _| {
                if let Ok(mut v) = sink.lock() {
                    v.push(op);
                }
            }));
        })?;
        let (mut read, mut write) = (Vec::new(), Vec::new());
        s.statement(&header(opcode::CHECKPOINT), &mut read, &mut write)
            .await?;
        ensure!(
            seen.lock().map_err(|_| anyhow::anyhow!("lock"))?.as_slice() == [opcode::CHECKPOINT]
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_leaked_transaction_is_aborted_when_the_lock_is_taken() -> anyhow::Result<()> {
        let (_dir, mut s) = session(Duration::from_secs(5))?;
        s.database.lock().await.begin()?;
        ensure!(s.database.lock().await.in_transaction());
        let (mut read, mut write) = (Vec::new(), Vec::new());
        s.statement(&header(opcode::CHECKPOINT), &mut read, &mut write)
            .await?;
        ensure!(!s.database.lock().await.in_transaction());
        Ok(())
    }

    /// Runs the body-less request `op` and returns the `txn_state` byte of an
    /// error reply, or `None` for any other reply.
    async fn run(s: &mut Session, op: u8) -> anyhow::Result<Option<TxnState>> {
        let (mut read, mut write) = (Vec::new(), Vec::new());
        s.statement(&header(op), &mut read, &mut write).await?;
        let h = FrameHeader::decode(&write)?;
        let body = write.get(HEADER_LEN..).context("body")?;
        Ok(match Response::decode(h.opcode, false, body)? {
            Response::Error { txn_state, .. } => Some(txn_state),
            _ => None,
        })
    }

    #[tokio::test]
    async fn begin_keeps_the_lock_until_commit() -> anyhow::Result<()> {
        let (_dir, mut s) = session(Duration::from_millis(30))?;
        ensure!(run(&mut s, opcode::BEGIN).await?.is_none());
        ensure!(s.in_transaction() && s.txn_state() == TxnState::Open);
        // Held between requests: nobody else can take it.
        ensure!(s.database.try_lock().is_err());
        // A statement inside the transaction needs no lock wait.
        ensure!(run(&mut s, opcode::STATS).await?.is_none());
        ensure!(s.in_transaction());
        // A second Begin is the engine's error, and the state is `Open`.
        ensure!(run(&mut s, opcode::BEGIN).await? == Some(TxnState::Open));
        ensure!(run(&mut s, opcode::COMMIT).await?.is_none());
        ensure!(!s.in_transaction() && s.txn_state() == TxnState::None);
        ensure!(s.database.try_lock().is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn a_checkpoint_inside_a_transaction_is_refused() -> anyhow::Result<()> {
        let (_dir, mut s) = session(Duration::from_secs(5))?;
        run(&mut s, opcode::BEGIN).await?;
        ensure!(run(&mut s, opcode::CHECKPOINT).await? == Some(TxnState::Open));
        ensure!(s.in_transaction());
        ensure!(run(&mut s, opcode::ABORT).await?.is_none());
        ensure!(s.database.try_lock().is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn expire_aborts_and_is_lost_until_acknowledged() -> anyhow::Result<()> {
        let (_dir, mut s) = session(Duration::from_secs(5))?;
        run(&mut s, opcode::BEGIN).await?;
        s.expire().await;
        ensure!(s.is_lost() && s.txn_state() == TxnState::Lost);
        ensure!(!s.in_transaction());
        let db = s.database.try_lock()?;
        ensure!(!db.in_transaction());
        drop(db);
        // `expire` does nothing without a transaction.
        s.acknowledge_lost();
        ensure!(!s.is_lost());
        s.expire().await;
        ensure!(!s.is_lost());
        Ok(())
    }

    #[tokio::test]
    async fn close_aborts_and_frees_the_lock() -> anyhow::Result<()> {
        let (_dir, mut s) = session(Duration::from_secs(5))?;
        run(&mut s, opcode::BEGIN).await?;
        s.close().await;
        ensure!(!s.in_transaction());
        ensure!(!s.database.try_lock()?.in_transaction());
        Ok(())
    }

    #[tokio::test]
    async fn a_commit_without_a_transaction_has_no_state() -> anyhow::Result<()> {
        let (_dir, mut s) = session(Duration::from_secs(5))?;
        // Commit with nothing open, from Idle: the engine's error, no state.
        ensure!(run(&mut s, opcode::COMMIT).await? == Some(TxnState::None));
        ensure!(!s.in_transaction());
        Ok(())
    }
}
