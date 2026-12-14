//! One connection: frame reading and writing, the handshake and the request
//! loop (ADR 0017 and ADR 0018).
//!
//! Cancel safety: `read_exact` is not cancel-safe, so no read is ever inside a
//! `select!`. Deadlines wrap a whole frame read with `timeout`, and the
//! connection is closed when one expires.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tracing::{debug, trace};

use super::config::ServerConfig;
use super::dispatch::{self, Outcome, Route};
use super::session::{Session, StatementError};
use crate::protocol::{
    BodyWriter, ErrorCode, FrameHeader, HEADER_LEN, MAX_FRAME_BODY, MalformedReason, ProtocolError,
    Request, Response, TxnState, opcode,
};

/// The only protocol version this server speaks.
const PROTOCOL_VERSION: u16 = 1;
/// The `Hello` magic.
const MAGIC: [u8; 4] = *b"STNP";
/// Frames the executor may have built ahead of the socket (ADR 0017).
const STREAM_QUEUE: usize = 2;
/// Name sent in `HelloOk`.
const SERVER_NAME: &str = concat!("storage-engine-rs/", env!("CARGO_PKG_VERSION"));
/// A buffer that grew past this is shrunk back after the frame.
const KEEP_BUFFER: usize = 1024 * 1024;

/// Why a connection ended.
#[derive(Debug, thiserror::Error)]
enum ConnError {
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0} timed out")]
    Timeout(&'static str),
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),
    /// An error frame was sent; the connection must now close.
    #[error("closed after an error reply")]
    Rejected,
}

/// The reusable buffers and socket of one connection.
struct Conn<'a> {
    stream: TcpStream,
    config: &'a ServerConfig,
    /// Holds the body of the current request.
    read_buf: Vec<u8>,
    /// Holds the header and body of the current reply.
    write_buf: Vec<u8>,
}

/// Runs a connection until it ends. Errors are logged, never returned.
pub async fn serve(stream: TcpStream, config: &ServerConfig, session: Session) {
    let mut conn = Conn {
        stream,
        config,
        read_buf: Vec::new(),
        write_buf: Vec::new(),
    };
    match conn.run(&session).await {
        Ok(()) => {}
        Err(ConnError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            debug!("client disconnected");
        }
        Err(ConnError::Rejected) => debug!("closed after an error reply"),
        Err(e) => debug!(error = %e, "connection ended"),
    }
    // Best effort: the peer may already be gone.
    let _ = conn.stream.shutdown().await;
}

/// Sends `TooManyConnections` with request id 0 and closes the connection.
pub async fn reject_busy(stream: TcpStream, config: &ServerConfig) {
    let mut conn = Conn {
        stream,
        config,
        read_buf: Vec::new(),
        write_buf: Vec::new(),
    };
    let sent = conn
        .send_error(0, ErrorCode::TooManyConnections, "too many connections")
        .await;
    if let Err(e) = sent {
        debug!(error = %e, "could not send the rejection");
    }
    let _ = conn.stream.shutdown().await;
}

impl Conn<'_> {
    async fn run(&mut self, session: &Session) -> Result<(), ConnError> {
        self.handshake().await?;
        loop {
            // No deadline while idle: the frame deadline starts once the
            // header has arrived. Step 9 adds shutdown handling here, outside
            // any partial read.
            let header = self.read_header().await?;
            match timeout(self.config.frame_timeout, self.read_body(&header)).await {
                Ok(result) => result?,
                Err(_) => return Err(ConnError::Timeout("frame body")),
            }
            if session.is_poisoned() {
                return self.refuse_poisoned(header.request_id).await;
            }
            self.dispatch(&header, session).await?;
            shrink(&mut self.read_buf);
            shrink(&mut self.write_buf);
        }
    }

    /// The first frame must be a valid `Hello`, all within the handshake
    /// timeout.
    async fn handshake(&mut self) -> Result<(), ConnError> {
        let limit = self.config.handshake_timeout;
        let header = match timeout(limit, self.read_frame()).await {
            Ok(result) => result?,
            Err(_) => return Err(ConnError::Timeout("handshake")),
        };
        if header.opcode != opcode::HELLO {
            return self
                .reject(
                    header.request_id,
                    ErrorCode::HandshakeRequired,
                    "Hello must be the first frame",
                )
                .await;
        }
        let (magic, min_version, max_version) = match Request::decode(header.opcode, &self.read_buf)
        {
            Ok(Request::Hello {
                magic,
                min_version,
                max_version,
                ..
            }) => (magic, min_version, max_version),
            Ok(_) => return Err(ProtocolError::from(MalformedReason::Truncated).into()),
            Err(e) => return self.reject_protocol(header.request_id, e).await,
        };
        if magic != MAGIC {
            return self
                .reject(header.request_id, ErrorCode::BadMagic, "bad magic")
                .await;
        }
        if !(min_version..=max_version).contains(&PROTOCOL_VERSION) {
            return self
                .reject(
                    header.request_id,
                    ErrorCode::UnsupportedVersion,
                    "protocol version 1 is not in the offered range",
                )
                .await;
        }
        let max_frame_body = u32::try_from(MAX_FRAME_BODY).unwrap_or(u32::MAX);
        let hello_ok = Response::HelloOk {
            version: PROTOCOL_VERSION,
            max_frame_body,
            batch_target: self.config.batch_target,
            server: SERVER_NAME,
        };
        self.send(header.request_id, &hello_ok).await?;
        debug!("handshake done");
        Ok(())
    }

    /// Answers one fully read request frame.
    async fn dispatch(&mut self, header: &FrameHeader, session: &Session) -> Result<(), ConnError> {
        let id = header.request_id;
        let request = match Request::decode(header.opcode, &self.read_buf) {
            Ok(request) => request,
            // The frame was intact, so the connection stays open.
            Err(ProtocolError::UnknownOpcode(op)) => {
                trace!(opcode = op, "unknown opcode");
                return self
                    .send_error(id, ErrorCode::UnknownOpcode, "unknown opcode")
                    .await;
            }
            Err(e) => return self.reject_protocol(id, e).await,
        };
        trace!(opcode = header.opcode, request_id = id, "request");
        // The request borrows the read buffer, so only its route is kept: a
        // statement decodes the frame again on the blocking thread.
        match dispatch::route(&request) {
            Route::Ping => self.send(id, &Response::Pong).await,
            Route::Statement => self.statement(header, session).await,
            Route::Streaming => self.stream(header, session).await,
            // Step 8 adds the transaction.
            Route::Transaction => {
                self.send_error(id, ErrorCode::Internal, "transactions are not implemented")
                    .await
            }
            Route::Unexpected => {
                self.send_error(id, ErrorCode::Internal, "unexpected request")
                    .await
            }
        }
    }

    /// Runs a statement under the database lock and writes its reply.
    async fn statement(
        &mut self,
        header: &FrameHeader,
        session: &Session,
    ) -> Result<(), ConnError> {
        let id = header.request_id;
        let result = session
            .statement(header, &mut self.read_buf, &mut self.write_buf)
            .await;
        match result {
            Ok(Outcome::Replied) => self.write_out().await,
            Ok(Outcome::Fatal) => {
                self.write_out().await?;
                Self::stop_poisoned(session)
            }
            Err(e) => self.statement_failed(id, e, session).await,
        }
    }

    /// Runs a streaming request: the blocking executor builds the frames and
    /// this task only writes them, each under the write timeout. When a write
    /// fails the receiver is dropped before waiting for the executor, so its
    /// `blocking_send` fails, the scan stops and the lock is released.
    async fn stream(&mut self, header: &FrameHeader, session: &Session) -> Result<(), ConnError> {
        let id = header.request_id;
        let (frames, mut queue) = mpsc::channel(STREAM_QUEUE);
        let (spare_tx, spare_rx) = std::sync::mpsc::channel();
        let task = match session
            .stream(header, &mut self.read_buf, frames, spare_rx)
            .await
        {
            Ok(task) => task,
            Err(e) => return self.statement_failed(id, e, session).await,
        };
        let mut written = Ok(());
        while let Some(mut frame) = queue.recv().await {
            written = write_with_timeout(&mut self.stream, self.config.write_timeout, &frame).await;
            if written.is_err() {
                break;
            }
            frame.clear();
            // A closed channel only means the executor is done with buffers.
            drop(spare_tx.send(frame));
        }
        drop(queue);
        let finished = session.finish_stream(task, &mut self.read_buf).await;
        written?;
        match finished {
            Ok(Outcome::Replied) => Ok(()),
            // The `Error(Poisoned)` frame was the last of the stream.
            Ok(Outcome::Fatal) => Self::stop_poisoned(session),
            Err(e) => self.statement_failed(id, e, session).await,
        }
    }

    /// Answers a statement that got no reply from the database.
    async fn statement_failed(
        &mut self,
        id: u32,
        error: StatementError,
        session: &Session,
    ) -> Result<(), ConnError> {
        match error {
            StatementError::LockTimeout => {
                self.send_error(
                    id,
                    ErrorCode::LockTimeout,
                    "timed out waiting for the database lock",
                )
                .await
            }
            StatementError::Panicked => {
                self.reply_poisoned(id, "a statement panicked: the server is stopping")
                    .await?;
                Self::stop_poisoned(session)
            }
            StatementError::Poisoned => self.refuse_poisoned(id).await,
            StatementError::Cancelled => Err(ConnError::Rejected),
            StatementError::Protocol(e) => self.reject_protocol(id, e).await,
        }
    }

    /// Ends the connection of the statement that poisoned the server, and
    /// stops the server. The reply is already written.
    fn stop_poisoned<T>(session: &Session) -> Result<T, ConnError> {
        session.stop_server();
        Err(ConnError::Rejected)
    }

    /// Answers `Poisoned` to a request and ends the connection.
    async fn refuse_poisoned<T>(&mut self, id: u32) -> Result<T, ConnError> {
        self.reject(
            id,
            ErrorCode::Poisoned,
            "the server is stopping after a fatal error",
        )
        .await
    }

    /// Answers `Poisoned` and keeps the connection (the caller ends it).
    async fn reply_poisoned(&mut self, id: u32, message: &str) -> Result<(), ConnError> {
        self.send_error(id, ErrorCode::Poisoned, message).await
    }

    /// Reads a whole frame: header, size check, then body.
    async fn read_frame(&mut self) -> Result<FrameHeader, ConnError> {
        let header = self.read_header().await?;
        // The handshake deadline wraps this whole call, so the body read has
        // no timeout of its own here.
        self.read_body(&header).await?;
        Ok(header)
    }

    /// Reads and checks the 12-byte header. The size limit is checked here,
    /// before any body buffer grows.
    async fn read_header(&mut self) -> Result<FrameHeader, ConnError> {
        let mut raw = [0u8; HEADER_LEN];
        self.stream.read_exact(&mut raw).await?;
        match FrameHeader::decode(&raw) {
            Ok(header) => Ok(header),
            // The header could not be trusted, so there is no request id.
            Err(e) => self.reject_protocol(0, e).await,
        }
    }

    /// Reads `header.body_len` bytes into the reused read buffer. The caller
    /// sets the deadline.
    async fn read_body(&mut self, header: &FrameHeader) -> Result<(), ConnError> {
        let len = usize::try_from(header.body_len).map_err(|_| ProtocolError::FrameTooLarge {
            len: header.body_len,
            max: MAX_FRAME_BODY,
        })?;
        self.read_buf.clear();
        self.read_buf.resize(len, 0);
        self.stream.read_exact(&mut self.read_buf).await?;
        Ok(())
    }

    /// Encodes `response` into the write buffer and writes it.
    async fn send(&mut self, request_id: u32, response: &Response<'_>) -> Result<(), ConnError> {
        dispatch::begin_frame(&mut self.write_buf);
        let opcode = response.encode(&mut BodyWriter::new(&mut self.write_buf))?;
        dispatch::finish_frame(&mut self.write_buf, request_id, opcode, response.more())?;
        self.write_out().await
    }

    /// Writes the frame in the write buffer under the write timeout.
    async fn write_out(&mut self) -> Result<(), ConnError> {
        write_with_timeout(&mut self.stream, self.config.write_timeout, &self.write_buf).await
    }

    /// Sends an `Error` frame. No transaction exists yet, so the state is
    /// `None`. Messages are fixed text and never hold document values.
    async fn send_error(
        &mut self,
        request_id: u32,
        code: ErrorCode,
        message: &str,
    ) -> Result<(), ConnError> {
        let response = Response::error(code, TxnState::None, message);
        self.send(request_id, &response).await
    }

    /// Sends an `Error` and ends the connection.
    async fn reject<T>(
        &mut self,
        request_id: u32,
        code: ErrorCode,
        message: &str,
    ) -> Result<T, ConnError> {
        self.send_error(request_id, code, message).await?;
        Err(ConnError::Rejected)
    }

    /// Maps a codec error to its wire code, sends it and ends the connection.
    async fn reject_protocol<T>(
        &mut self,
        request_id: u32,
        error: ProtocolError,
    ) -> Result<T, ConnError> {
        let (code, message) = match &error {
            ProtocolError::FrameTooLarge { .. } => (ErrorCode::FrameTooLarge, "frame too large"),
            ProtocolError::InvalidDocument(_) => (ErrorCode::InvalidDocument, "invalid document"),
            ProtocolError::UnknownOpcode(_) => (ErrorCode::UnknownOpcode, "unknown opcode"),
            ProtocolError::MalformedFrame(_) | ProtocolError::LengthOverflow => {
                (ErrorCode::MalformedFrame, "malformed frame")
            }
        };
        debug!(%error, "rejecting frame");
        self.reject(request_id, code, message).await
    }
}

/// Writes `bytes` and flushes, all within `limit`.
async fn write_with_timeout(
    stream: &mut TcpStream,
    limit: Duration,
    bytes: &[u8],
) -> Result<(), ConnError> {
    let write = async {
        stream.write_all(bytes).await?;
        stream.flush().await
    };
    match timeout(limit, write).await {
        Ok(result) => Ok(result?),
        Err(_) => Err(ConnError::Timeout("write")),
    }
}

/// Gives back memory of a buffer that grew past [`KEEP_BUFFER`].
fn shrink(buf: &mut Vec<u8>) {
    if buf.capacity() > KEEP_BUFFER {
        buf.clear();
        buf.shrink_to(KEEP_BUFFER);
    }
}
