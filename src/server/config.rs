//! Server configuration (ADR 0017, section 4).

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::catalog::Database;

/// A function the server calls on the blocking thread, under the database
/// lock, before it runs a statement or a stream. It gets the opcode and the
/// database.
///
/// This is fault injection for tests: a test hands one in to make a statement
/// panic, and checks that the server stops instead of serving a database whose
/// in-memory state it cannot trust. It is `None` in every real configuration.
#[derive(Clone)]
pub struct FaultHook(Arc<HookFn>);

type HookFn = dyn Fn(u8, &mut Database) + Send + Sync;

impl FaultHook {
    /// Wraps `hook`.
    pub fn new(hook: impl Fn(u8, &mut Database) + Send + Sync + 'static) -> Self {
        Self(Arc::new(hook))
    }

    /// Runs the hook.
    pub(super) fn call(&self, opcode: u8, db: &mut Database) {
        (self.0)(opcode, db);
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
    /// Test-only fault injection; see [`FaultHook`].
    pub fault: Option<FaultHook>,
}

impl ServerConfig {
    /// The defaults of ADR 0017: 128 connections, handshake 10 s, frame body
    /// 30 s, write 30 s, lock wait 5 s, idle transaction 30 s, shutdown 10 s, batches of 1 MiB.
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
            fault: None,
        }
    }
}
