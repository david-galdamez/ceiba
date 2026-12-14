//! Server configuration (ADR 0017, section 4).

use std::net::SocketAddr;
use std::time::Duration;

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
}

impl ServerConfig {
    /// The defaults of ADR 0017: 128 connections, handshake 10 s, frame body
    /// 30 s, write 30 s, lock wait 5 s.
    #[must_use]
    pub const fn new(listen: SocketAddr) -> Self {
        Self {
            listen,
            max_connections: 128,
            handshake_timeout: Duration::from_secs(10),
            frame_timeout: Duration::from_secs(30),
            write_timeout: Duration::from_secs(30),
            lock_wait: Duration::from_secs(5),
        }
    }
}
