//! The state of one connection that touches the database (ADR 0017): how a
//! statement gets the shared database, runs on a blocking thread and comes
//! back.
//!
//! Autocommit only for now. Every statement takes the lock, runs and releases
//! it. Step 8 adds the transaction that keeps the lock between requests: it
//! changes [`Session::lock`] to keep the guard in the session instead of
//! dropping it, and nothing else in the connection.
//!
//! The handoff, in order:
//!
//! 1. `timeout(lock_wait, lock_owned())` on the async side. A timeout is
//!    [`StatementError::LockTimeout`] (retryable). The wait is cancel-safe.
//! 2. The `OwnedMutexGuard` and the connection's buffers move into
//!    `spawn_blocking`. A blocking thread can own them, but it cannot borrow
//!    from the async task (ADR 0017).
//! 3. The closure runs with `&mut Database`, then drops the guard (the lock is
//!    free before the reply is written to a slow socket) and returns the
//!    buffers. A stream does the same, but its closure sends frames to the
//!    connection while it runs ([`Session::stream`]).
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

use tokio::sync::{Mutex, OwnedMutexGuard, mpsc, watch};
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::timeout;
use tracing::{debug, error, warn};

use super::config::{FaultHook, ServerConfig};
use super::dispatch::{Outcome, execute_frame};
use super::stream::{Emitter, execute_stream};
use crate::catalog::Database;
use crate::protocol::{FrameHeader, ProtocolError};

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

/// The result of a blocking closure and the two buffers it took.
type Blocking<R> = JoinHandle<(R, Vec<u8>, Vec<u8>)>;

/// A stream running on a blocking thread. Finish it with
/// [`Session::finish_stream`] after the receiver is dropped or drained.
#[derive(Debug)]
pub(super) struct StreamTask(Blocking<Result<Outcome, ProtocolError>>);

/// The database handle and limits of one connection.
#[derive(Debug)]
pub(super) struct Session {
    database: Arc<Mutex<Database>>,
    /// Told to stop when the server is poisoned.
    stop: Arc<watch::Sender<bool>>,
    /// Shared by every connection: set by a panic or a poisoned pager.
    poisoned: Arc<AtomicBool>,
    config: Arc<ServerConfig>,
}

impl Session {
    pub(super) const fn new(
        database: Arc<Mutex<Database>>,
        stop: Arc<watch::Sender<bool>>,
        poisoned: Arc<AtomicBool>,
        config: Arc<ServerConfig>,
    ) -> Self {
        Self {
            database,
            stop,
            poisoned,
            config,
        }
    }

    /// Whether the server met a fatal error: every request is refused.
    pub(super) fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::SeqCst)
    }

    /// Asks the server to stop. The connection calls it after the reply that
    /// reports the fatal error is written, so the reply is not cut off.
    /// Step 9 makes the stop graceful.
    pub(super) fn stop_server(&self) {
        error!("the server is poisoned: stopping");
        self.stop.send_replace(true);
    }

    /// Runs the statement in `header`/`read_buf` and leaves the whole reply
    /// frame in `write_buf`. A poisoned pager (`Outcome::Fatal`) poisons the
    /// server too (ADR 0018); the caller stops it after writing the reply.
    ///
    /// # Errors
    /// [`StatementError`]: nothing was written to `write_buf` in that case.
    pub(super) async fn statement(
        &self,
        header: &FrameHeader,
        read_buf: &mut Vec<u8>,
        write_buf: &mut Vec<u8>,
    ) -> Result<Outcome, StatementError> {
        let (opcode, request_id) = (header.opcode, header.request_id);
        let task = self
            .spawn(opcode, read_buf, write_buf, move |db, body, out| {
                execute_frame(db, opcode, request_id, body, out)
            })
            .await?;
        let (result, body, out) = self.join(task).await?;
        *read_buf = body;
        *write_buf = out;
        Ok(self.note(result?))
    }

    /// Takes the lock and starts the stream of `header` on a blocking thread.
    /// The thread sends its frames on `frames`; `spare` brings buffers back
    /// for reuse. The caller must read `frames` and then call
    /// [`Session::finish_stream`].
    ///
    /// # Errors
    /// [`StatementError`]: nothing was started.
    pub(super) async fn stream(
        &self,
        header: &FrameHeader,
        read_buf: &mut Vec<u8>,
        frames: mpsc::Sender<Vec<u8>>,
        spare: std::sync::mpsc::Receiver<Vec<u8>>,
    ) -> Result<StreamTask, StatementError> {
        let (opcode, request_id) = (header.opcode, header.request_id);
        let target = self.config.batch_target;
        // A stream builds its frames in buffers of its own, so the reply
        // buffer is not used.
        let task = self
            .spawn(opcode, read_buf, &mut Vec::new(), move |db, body, _| {
                let mut emitter = Emitter::new(frames, spare, request_id, target);
                execute_stream(db, opcode, body, &mut emitter)
            })
            .await?;
        Ok(StreamTask(task))
    }

    /// Waits for a stream's blocking thread, which ends when it has sent its
    /// last frame or when the receiver is dropped, and takes the request
    /// buffer back.
    ///
    /// # Errors
    /// [`StatementError::Panicked`] (the server is poisoned) or `Cancelled`.
    pub(super) async fn finish_stream(
        &self,
        task: StreamTask,
        read_buf: &mut Vec<u8>,
    ) -> Result<Outcome, StatementError> {
        let (result, body, _) = self.join(task.0).await?;
        *read_buf = body;
        Ok(self.note(result?))
    }

    /// Takes the lock within `lock_wait`. A poisoned server refuses: another
    /// statement may have been waiting while one panicked.
    async fn lock(&self) -> Result<OwnedMutexGuard<Database>, StatementError> {
        let lock = Arc::clone(&self.database).lock_owned();
        let Ok(guard) = timeout(self.config.lock_wait, lock).await else {
            debug!("lock wait timed out");
            return Err(StatementError::LockTimeout);
        };
        if self.is_poisoned() {
            return Err(StatementError::Poisoned);
        }
        Ok(guard)
    }

    /// Takes the lock, then runs `f` on a blocking thread with the database,
    /// the request body and the reply buffer. The two buffers move into the
    /// task and come back with the result (a closure cannot borrow them across
    /// the thread boundary). The guard drops before the closure returns; a
    /// panic poisons the server (see the module docs).
    async fn spawn<R: Send + 'static>(
        &self,
        opcode: u8,
        read_buf: &mut Vec<u8>,
        write_buf: &mut Vec<u8>,
        f: impl FnOnce(&mut Database, &[u8], &mut Vec<u8>) -> R + Send + 'static,
    ) -> Result<Blocking<R>, StatementError> {
        let mut guard = self.lock().await?;
        let (mut body, mut out) = (std::mem::take(read_buf), std::mem::take(write_buf));
        let poisoned = Arc::clone(&self.poisoned);
        let fault: Option<FaultHook> = self.config.fault.clone();
        Ok(spawn_blocking(move || {
            // Declared after the guard, so it drops first on a panic.
            let _alarm = PoisonOnPanic(&poisoned);
            abort_leaked_transaction(&mut guard);
            if let Some(hook) = &fault {
                hook.call(opcode, &mut guard);
            }
            let result = f(&mut guard, &body, &mut out);
            drop(guard);
            body.clear();
            (result, body, out)
        }))
    }

    /// Waits for a blocking task. A panic is fatal: see the module docs.
    async fn join<R>(&self, task: Blocking<R>) -> Result<(R, Vec<u8>, Vec<u8>), StatementError> {
        match task.await {
            Ok(done) => Ok(done),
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

/// Autocommit never leaves a transaction open, so one found when the lock is
/// taken is a leak: abort it before the statement runs (ADR 0017).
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
        let session = Session::new(
            Arc::new(Mutex::new(db)),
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
        let (_dir, s) = session(Duration::from_secs(5))?;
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
        let (_dir, s) = session(Duration::from_millis(30))?;
        let held = Arc::clone(&s.database).lock_owned().await;
        let (mut read, mut write) = (Vec::new(), Vec::new());
        let r = s
            .statement(&header(opcode::STATS), &mut read, &mut write)
            .await;
        ensure!(matches!(r, Err(StatementError::LockTimeout)), "{r:?}");
        drop(held);
        let r = s
            .statement(&header(opcode::STATS), &mut read, &mut write)
            .await;
        ensure!(matches!(r, Ok(Outcome::Replied)), "{r:?}");
        Ok(())
    }

    #[tokio::test]
    async fn a_panic_poisons_the_server_and_frees_the_lock() -> anyhow::Result<()> {
        let (_dir, s) = session(Duration::from_secs(5))?;
        let (mut read, mut write) = (Vec::new(), Vec::new());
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
        let r = s.join::<()>(task).await;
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
        let (_dir, s) = session_with(|c| {
            c.fault = Some(FaultHook::new(move |op, _| {
                if let Ok(mut v) = sink.lock() {
                    v.push(op);
                }
            }));
        })?;
        let (mut read, mut write) = (Vec::new(), Vec::new());
        s.statement(&header(opcode::STATS), &mut read, &mut write)
            .await?;
        ensure!(seen.lock().map_err(|_| anyhow::anyhow!("lock"))?.as_slice() == [opcode::STATS]);
        Ok(())
    }

    #[tokio::test]
    async fn a_leaked_transaction_is_aborted_when_the_lock_is_taken() -> anyhow::Result<()> {
        let (_dir, s) = session(Duration::from_secs(5))?;
        s.database.lock().await.begin()?;
        ensure!(s.database.lock().await.in_transaction());
        let (mut read, mut write) = (Vec::new(), Vec::new());
        s.statement(&header(opcode::STATS), &mut read, &mut write)
            .await?;
        ensure!(!s.database.lock().await.in_transaction());
        Ok(())
    }
}
