//! Server configuration (ADR 0017, section 4).

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::catalog::Database;

/// A function the server calls on the blocking thread before it runs a
/// statement or a stream. It gets the opcode, and the database when the
/// statement runs under the database lock.
///
/// This is fault injection for tests: a test hands one in to make a statement
/// panic, and checks that the server stops instead of serving a database whose
/// in-memory state it cannot trust. It is `None` in every real configuration.
///
/// A hook made with [`FaultHook::new`] runs for statements that take the lock
/// (writes, and every statement inside a write transaction). A hook made with
/// [`FaultHook::on_read`] runs for reads served from a snapshot, which take no
/// lock and so have no database to give (ADR 0019).
#[derive(Clone)]
pub struct FaultHook(Hook);

#[derive(Clone)]
enum Hook {
    Locked(Arc<LockedFn>),
    Snapshot(Arc<SnapshotFn>),
}

type LockedFn = dyn Fn(u8, &mut Database) + Send + Sync;
type SnapshotFn = dyn Fn(u8) + Send + Sync;

impl FaultHook {
    /// Wraps `hook`, which runs under the database lock.
    pub fn new(hook: impl Fn(u8, &mut Database) + Send + Sync + 'static) -> Self {
        Self(Hook::Locked(Arc::new(hook)))
    }

    /// Wraps `hook`, which runs for a read served from a snapshot.
    pub fn on_read(hook: impl Fn(u8) + Send + Sync + 'static) -> Self {
        Self(Hook::Snapshot(Arc::new(hook)))
    }

    /// Runs the hook of a statement that holds the lock.
    pub(super) fn call(&self, opcode: u8, db: &mut Database) {
        if let Hook::Locked(hook) = &self.0 {
            hook(opcode, db);
        }
    }

    /// Runs the hook of a read on a snapshot.
    pub(super) fn call_read(&self, opcode: u8) {
        if let Hook::Snapshot(hook) = &self.0 {
            hook(opcode);
        }
    }
}

impl fmt::Debug for FaultHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FaultHook(..)")
    }
}

/// Settings of a [`Server`](super::Server). Every limit can be changed so that
/// tests can use milliseconds.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Address to listen on. Port 0 picks a free port.
    pub listen: SocketAddr,
    /// Connections served at once; one more gets `TooManyConnections`.
    pub max_connections: usize,
    /// Time a new connection has to finish the handshake (header, body and
    /// reply of `Hello`).
    pub handshake_timeout: Duration,
    /// Time to read the body of a frame once its header has arrived.
    pub frame_timeout: Duration,
    /// Time a single reply write may take before the connection is closed.
    pub write_timeout: Duration,
    /// Time a statement waits for the database lock before it gets the
    /// retryable `LockTimeout` (ADR 0017).
    pub lock_wait: Duration,
    /// Time an open transaction may wait for its next request. After it the
    /// server aborts the transaction, releases the lock and answers
    /// `TransactionTimedOut` until the client sends `Abort` (ADR 0017).
    pub idle_txn_timeout: Duration,
    /// Time the connections have after the stop signal to finish their
    /// current request. Past it the remaining connection tasks are aborted
    /// (ADR 0017, section 6).
    pub shutdown_deadline: Duration,
    /// Size in bytes at which a streamed batch is closed (ADR 0017). It is
    /// announced in `HelloOk`. A batch always holds at least one document, and
    /// a value of 0 is treated as 1.
    pub batch_target: u32,
    /// Longest a snapshot taken for a read may live, counted from the moment
    /// it was taken. A point read that finishes after it, or a stream that is
    /// about to send a batch after it, gets the retryable `SnapshotTooOld`
    /// and the snapshot is dropped, so a stalled client cannot hold back a
    /// checkpoint for long (ADR 0019). Only the server enforces it: the
    /// library has no limit.
    pub max_snapshot_age: Duration,
    /// Test-only fault injection; see [`FaultHook`].
    pub fault: Option<FaultHook>,
}

impl ServerConfig {
    /// The defaults of ADR 0017: 128 connections, handshake 10 s, frame body
    /// 30 s, write 30 s, lock wait 5 s, idle transaction 30 s, shutdown 10 s, batches of 1 MiB, snapshot age 60 s.
    #[must_use]
    pub const fn new(listen: SocketAddr) -> Self {
        Self {
            listen,
            max_connections: 128,
            handshake_timeout: Duration::from_secs(10),
            frame_timeout: Duration::from_secs(30),
            write_timeout: Duration::from_secs(30),
            lock_wait: Duration::from_secs(5),
            idle_txn_timeout: Duration::from_secs(30),
            shutdown_deadline: Duration::from_secs(10),
            batch_target: 1024 * 1024,
            max_snapshot_age: Duration::from_secs(60),
            fault: None,
        }
    }
}
