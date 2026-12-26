//! Errors of the blocking client.

use crate::protocol::{ErrorCode, ProtocolError, TxnState};

/// Why a client call failed.
///
/// Every variant except [`ClientError::Server`] leaves the connection unusable
/// (the stream may be out of step with the server), so later calls on the same
/// client return [`ClientError::ConnectionClosed`]. A `Server` error is an
/// ordinary reply: the connection stays open unless the server closes it.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// A socket error other than a timeout or a closed connection.
    #[error("i/o error: {0}")]
    Io(#[source] std::io::Error),
    /// A read, write or connect deadline expired.
    #[error("timed out: {0}")]
    Timeout(#[source] std::io::Error),
    /// The peer closed the connection, or an earlier call already broke it.
    #[error("connection closed")]
    ConnectionClosed,
    /// A frame or body broke a rule of ADR 0018, including a frame larger than
    /// the size the server announced.
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),
    /// The server answered with an `Error` frame.
    #[error("server error {code}: {message}")]
    Server {
        /// The wire number, kept raw because a newer server may send a number
        /// this build does not know.
        code: u16,
        /// The code, when this build knows it.
        error_code: Option<ErrorCode>,
        /// Whether the same request may be retried.
        retryable: bool,
        /// State of the connection's transaction.
        txn_state: TxnState,
        /// Text for people.
        message: String,
    },
    /// The reply echoes a request id other than the one sent.
    #[error("reply for request {got}, expected {expected}")]
    RequestIdMismatch {
        /// The id of the request.
        expected: u32,
        /// The id in the reply header.
        got: u32,
    },
    /// The reply is a valid response, but not the kind this call expects.
    #[error("unexpected response {got:#04x}, expected {expected}")]
    UnexpectedResponse {
        /// What the call expected, for people.
        expected: &'static str,
        /// The opcode that arrived.
        got: u8,
    },
    /// The server's `HelloOk` breaks the handshake rules (ADR 0017).
    #[error("bad handshake: {0}")]
    BadHandshake(&'static str),
    /// The request body is larger than the server accepts. Nothing was sent.
    #[error("request body of {len} bytes is larger than the server limit of {max}")]
    RequestTooLarge {
        /// Size of the encoded body.
        len: usize,
        /// The `max_frame_body` the server announced.
        max: usize,
    },
}

impl ClientError {
    /// Whether the server refused because it is shutting down. The server
    /// closes the connection after this error, so the client is unusable.
    #[must_use]
    pub const fn is_shutting_down(&self) -> bool {
        matches!(
            self,
            Self::Server {
                error_code: Some(ErrorCode::ShuttingDown),
                ..
            }
        )
    }
}

impl From<std::io::Error> for ClientError {
    fn from(e: std::io::Error) -> Self {
        use std::io::ErrorKind as K;
        match e.kind() {
            K::UnexpectedEof | K::ConnectionReset | K::ConnectionAborted | K::BrokenPipe => {
                Self::ConnectionClosed
            }
            K::WouldBlock | K::TimedOut => Self::Timeout(e),
            _ => Self::Io(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind};

    use super::ClientError;

    #[test]
    fn io_errors_map_by_kind() {
        for kind in [
            ErrorKind::UnexpectedEof,
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionAborted,
            ErrorKind::BrokenPipe,
        ] {
            assert!(
                matches!(
                    ClientError::from(Error::from(kind)),
                    ClientError::ConnectionClosed
                ),
                "{kind:?} must become ConnectionClosed"
            );
        }
        for kind in [ErrorKind::WouldBlock, ErrorKind::TimedOut] {
            assert!(
                matches!(
                    ClientError::from(Error::from(kind)),
                    ClientError::Timeout(_)
                ),
                "{kind:?} must become Timeout"
            );
        }
        assert!(matches!(
            ClientError::from(Error::from(ErrorKind::PermissionDenied)),
            ClientError::Io(_)
        ));
    }
}
