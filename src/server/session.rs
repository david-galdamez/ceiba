//! The state of one connection that touches the database (ADR 0017): how a
//! statement gets the shared database, runs on a blocking thread and comes
//! back.
//!
//! Autocommit only for now. Every statement takes the lock, runs and releases
//! it. Step 8 adds the transaction that keeps the lock between requests: it
//! changes [`Session::with_database`] to keep the guard in the session instead
//! of dropping it, and nothing else in the connection.
//!
//! The handoff, in order:
//!
//! 1. `timeout(lock_wait, lock_owned())` on the async side. A timeout is
//!    [`StatementError::LockTimeout`] (retryable). The wait is cancel-safe.
//! 2. The `OwnedMutexGuard` and the connection's two buffers move into
//!    `spawn_blocking`. A blocking thread can own them, but it cannot borrow
//!    from the async task (ADR 0017).
//! 3. The closure runs with `&mut Database`, then drops the guard (the lock is
//!    free before the reply is written to a slow socket) and returns the
//!    buffers.
//! 4. A panic in the closure is a `JoinError`: the buffers are lost (the
//!    connection starts with empty ones), the guard is dropped by the unwind,
//!    and the caller answers `Internal`. The server keeps running.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, watch};
use tokio::task::spawn_blocking;
use tokio::time::timeout;
use tracing::{debug, error, warn};

use super::dispatch::{Outcome, execute_frame};
use crate::catalog::Database;
use crate::protocol::{FrameHeader, ProtocolError};

/// Why a statement got no reply from the database.
#[derive(Debug, thiserror::Error)]
pub(super) enum StatementError {
    /// The lock was not free within `lock_wait`. Retryable.
    #[error("timed out waiting for the database lock")]
    LockTimeout,
    /// The blocking task panicked.
    #[error("the statement panicked")]
    Panicked,
    /// The request did not decode or the reply could not be framed.
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
}

/// The database handle and limits of one connection.
#[derive(Debug)]
pub(super) struct Session {
    database: Arc<Mutex<Database>>,
    /// Told to stop when a statement meets a poisoned pager.
    stop: Arc<watch::Sender<bool>>,
    lock_wait: Duration,
}

impl Session {
    pub(super) const fn new(
        database: Arc<Mutex<Database>>,
        stop: Arc<watch::Sender<bool>>,
        lock_wait: Duration,
    ) -> Self {
        Self {
            database,
            stop,
            lock_wait,
        }
    }

    /// Runs the statement in `header`/`read_buf` and leaves the whole reply
    /// frame in `write_buf`. A poisoned pager (`Outcome::Fatal`) also stops the
    /// server (ADR 0018); step 9 makes that stop graceful.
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
        let outcome = self
            .with_database(read_buf, write_buf, move |db, body, out| {
                execute_frame(db, opcode, request_id, body, out)
            })
            .await??;
        if outcome == Outcome::Fatal {
            error!("the pager is poisoned: stopping the server");
            self.stop.send_replace(true);
        }
        Ok(outcome)
    }

    /// Takes the lock, then runs `f` on a blocking thread with the database,
    /// the request body and the reply buffer. See the module docs.
    async fn with_database<R: Send + 'static>(
        &self,
        read_buf: &mut Vec<u8>,
        write_buf: &mut Vec<u8>,
        f: impl FnOnce(&mut Database, &[u8], &mut Vec<u8>) -> R + Send + 'static,
    ) -> Result<R, StatementError> {
        let lock = Arc::clone(&self.database).lock_owned();
        let Ok(mut guard) = timeout(self.lock_wait, lock).await else {
            debug!("lock wait timed out");
            return Err(StatementError::LockTimeout);
        };
        // The buffers move into the blocking task and come back with the
        // result. A closure cannot borrow them across the thread boundary.
        let mut body = std::mem::take(read_buf);
        let mut out = std::mem::take(write_buf);
        let joined = spawn_blocking(move || {
            abort_leaked_transaction(&mut guard);
            let result = f(&mut guard, &body, &mut out);
            drop(guard);
            body.clear();
            (result, body, out)
        })
        .await;
        match joined {
            Ok((result, body, out)) => {
                *read_buf = body;
                *write_buf = out;
                Ok(result)
            }
            Err(e) => {
                error!(error = %e, "the blocking task failed");
                Err(StatementError::Panicked)
            }
        }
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
    use tokio::sync::OwnedMutexGuard;

    /// The guard moves into `spawn_blocking`, so it must be `Send`.
    const fn assert_send<T: Send>() {}
    const _: () = assert_send::<OwnedMutexGuard<Database>>();

    fn session(lock_wait: Duration) -> anyhow::Result<(tempfile::TempDir, Session)> {
        let dir = tempfile::tempdir()?;
        let db = Database::create(&dir.path().join("t.db"), PagerOptions::default())?;
        let (stop, _) = watch::channel(false);
        let session = Session::new(Arc::new(Mutex::new(db)), Arc::new(stop), lock_wait);
        Ok((dir, session))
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
    async fn a_panic_is_contained_and_frees_the_lock() -> anyhow::Result<()> {
        let (_dir, s) = session(Duration::from_secs(5))?;
        let (mut read, mut write) = (Vec::new(), Vec::new());
        let r = s
            .with_database(&mut read, &mut write, |_, _, _| {
                std::panic::resume_unwind(Box::new("test panic"))
            })
            .await;
        ensure!(matches!(r, Err(StatementError::Panicked)), "{r:?}");
        // The next statement works: the mutex was released by the unwind.
        let r = s
            .statement(&header(opcode::STATS), &mut read, &mut write)
            .await;
        ensure!(matches!(r, Ok(Outcome::Replied)), "{r:?}");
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
