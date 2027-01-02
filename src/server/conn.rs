//! One connection: frame reading and writing, the handshake and the request
//! loop (ADR 0017 and ADR 0018).
//!
//! Cancel safety: `read_exact` is not cancel-safe, so no read is ever inside a
//! `select!`. Deadlines wrap a whole frame read with `timeout`, and the
//! connection is closed when one expires. The idle-transaction timeout does
//! not wrap a read at all: it waits with `TcpStream::peek`, which consumes no
//! byte, so a timeout cannot cut a header in two. (`readable` is not enough:
//! its cached readiness can be stale after a read that did not hit
//! `WouldBlock`.)

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tracing::{debug, trace};

use super::config::ServerConfig;
use super::dispatch::{self, Outcome, ReadTxnRoute, Route};
use super::session::{Session, StatementError, StreamTask};
use crate::protocol::{
    BodyWriter, ErrorCode, FrameHeader, HEADER_LEN, MAX_FRAME_BODY, MalformedReason, ProtocolError,
    Request, Response, TxnState, classify_pager, opcode,
};

/// The only protocol version this server speaks.
const PROTOCOL_VERSION: u16 = 1;
/// The `Hello` magic.
const MAGIC: [u8; 4] = *b"CEIB";
/// Frames the executor may have built ahead of the socket (ADR 0017).
const STREAM_QUEUE: usize = 2;
/// Name sent in `HelloOk`.
const SERVER_NAME: &str = concat!("ceiba/", env!("CARGO_PKG_VERSION"));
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
    /// A statement panicked and its error reply is written: the server must
    /// stop (the session is not borrowed across the reply, so [`serve`] stops
    /// it).
    #[error("a statement panicked")]
    Poisoned,
    /// An error frame was sent; the connection must now close.
    #[error("closed after an error reply")]
    Rejected,
}

/// The reusable buffers and socket of one connection.
struct Conn<'a> {
    /// The `txn_state` that `Error` replies carry; refreshed from the session
    /// for each request.
    txn_state: TxnState,
    stream: TcpStream,
    config: &'a ServerConfig,
    /// Holds the body of the current request.
    read_buf: Vec<u8>,
    /// Holds the header and body of the current reply.
    write_buf: Vec<u8>,
}

/// Runs a connection until it ends. Errors are logged, never returned.
pub async fn serve(stream: TcpStream, config: &ServerConfig, mut session: Session) {
    let mut conn = Conn {
        txn_state: TxnState::None,
        stream,
        config,
        read_buf: Vec::new(),
        write_buf: Vec::new(),
    };
    let ended = conn.run(&mut session).await;
    // Whatever ended the connection, its transaction ends with it.
    session.close().await;
    match ended {
        Ok(()) => {}
        Err(ConnError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            debug!("client disconnected");
        }
        Err(ConnError::Rejected) => debug!("closed after an error reply"),
        Err(ConnError::Poisoned) => session.stop_server(),
        Err(e) => debug!(error = %e, "connection ended"),
    }
    // Best effort: the peer may already be gone.
    let _ = conn.stream.shutdown().await;
}

/// Sends `TooManyConnections` with request id 0 and closes the connection.
pub async fn reject_busy(stream: TcpStream, config: &ServerConfig) {
    let mut conn = Conn {
        txn_state: TxnState::None,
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
    async fn run(&mut self, session: &mut Session) -> Result<(), ConnError> {
        let mut stop = session.subscribe_stop();
        self.handshake().await?;
        loop {
            // Between requests the connection waits for the first byte of the
            // next header or for the stop signal, with `peek` (cancel-safe:
            // it consumes nothing, so a stop never cuts a frame in two). A
            // request that is already running is never interrupted: it
            // finishes, and the stop is seen here.
            if session.is_stopping() {
                self.txn_state = session.txn_state();
                return self.refuse_shutting_down(0, session.is_poisoned()).await;
            }
            let mut probe = [0u8; 1];
            let idle = if session.holds_transaction() {
                Some(self.config.idle_txn_timeout)
            } else {
                None
            };
            let ready = tokio::select! {
                () = stopped(&mut stop) => {
                    self.txn_state = session.txn_state();
                    return self.refuse_shutting_down(0, session.is_poisoned()).await;
                }
                // The idle timeout only applies inside a transaction.
                ready = async {
                    match idle {
                        Some(limit) => timeout(limit, self.stream.peek(&mut probe)).await.ok(),
                        None => Some(self.stream.peek(&mut probe).await),
                    }
                } => ready,
            };
            // An I/O error or EOF here is for the real read below to report.
            let header = if session.holds_transaction() {
                if ready.is_none() {
                    // Nothing was read, so the stream is still on a frame
                    // boundary. The session is `Lost` now and holds no lock or
                    // snapshot.
                    session.expire().await;
                    continue;
                }
                // The client holds the lock or a snapshot, so even a header
                // that stalls halfway gets a deadline.
                match timeout(self.config.frame_timeout, self.read_header()).await {
                    Ok(result) => result?,
                    Err(_) => return Err(ConnError::Timeout("frame header")),
                }
            } else {
                self.read_header().await?
            };
            match timeout(self.config.frame_timeout, self.read_body(&header)).await {
                Ok(result) => result?,
                Err(_) => return Err(ConnError::Timeout("frame body")),
            }
            self.txn_state = session.txn_state();
            if session.is_poisoned() {
                return self.refuse_poisoned(header.request_id).await;
            }
            // The stop came while this request was being read: it is not
            // started.
            if session.is_stopping() {
                return self.refuse_shutting_down(header.request_id, false).await;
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
    async fn dispatch(
        &mut self,
        header: &FrameHeader,
        session: &mut Session,
    ) -> Result<(), ConnError> {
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
        let route = dispatch::route(&request);
        let read_route = dispatch::read_txn_route(&request);
        let (begin, abort) = (
            matches!(request, Request::Begin),
            matches!(request, Request::Abort),
        );
        let begin_read = matches!(request, Request::BeginRead);
        if session.is_lost() {
            // Sticky until the client acknowledges with `Abort` (ADR 0017).
            if abort {
                session.acknowledge_lost();
                self.txn_state = TxnState::None;
                return self.send(id, &Response::Ok).await;
            }
            return self
                .send_error(
                    id,
                    ErrorCode::TransactionTimedOut,
                    "the transaction timed out and was aborted: send Abort",
                )
                .await;
        }
        if session.in_read_txn() && read_route != ReadTxnRoute::Other {
            return self.read_txn_request(header, read_route, session).await;
        }
        if begin_read {
            return self.begin_read(id, session).await;
        }
        match route {
            Route::Ping => self.send(id, &Response::Pong).await,
            Route::Streaming => self.stream(header, session).await,
            // `Commit` and `Abort` with nothing open need no lock to be
            // refused. Otherwise they run like any statement.
            Route::Transaction if !begin && !session.in_transaction() => {
                self.send_error(id, ErrorCode::NoTransaction, "no transaction is open")
                    .await
            }
            Route::Statement | Route::Transaction => self.statement(header, session).await,
            Route::Unexpected => {
                self.send_error(id, ErrorCode::Internal, "unexpected request")
                    .await
            }
        }
    }

    /// `BeginRead` from a session that holds no read-only transaction: takes
    /// the snapshot, with no database lock. A transaction of the other kind
    /// is already open: `TransactionInProgress`, as `Begin` answers.
    async fn begin_read(&mut self, id: u32, session: &mut Session) -> Result<(), ConnError> {
        if session.in_transaction() {
            return self
                .send_error(
                    id,
                    ErrorCode::TransactionInProgress,
                    "a transaction is already open",
                )
                .await;
        }
        match session.begin_read().await {
            Ok(Ok(())) => {
                self.txn_state = session.txn_state();
                self.send(id, &Response::Ok).await
            }
            Ok(Err(e)) => {
                let code = classify_pager(&e);
                self.send_error(id, code, &e.to_string()).await?;
                if code == ErrorCode::Poisoned {
                    return Self::stop_poisoned(session);
                }
                Ok(())
            }
            Err(e) => self.statement_failed(id, e).await,
        }
    }

    /// A request inside a read-only transaction (ADR 0019). `Commit` and
    /// `Abort` drop the snapshot. A snapshot past `max_snapshot_age` is
    /// dropped and the request is answered `SnapshotTooOld`, and the
    /// transaction is lost until `Abort`. Writes are refused, reads and
    /// streams use the held snapshot, and `Checkpoint` runs as from any
    /// connection (it gets `CheckpointBusy` if there is a commit newer than
    /// this snapshot).
    async fn read_txn_request(
        &mut self,
        header: &FrameHeader,
        route: ReadTxnRoute,
        session: &mut Session,
    ) -> Result<(), ConnError> {
        let id = header.request_id;
        if route == ReadTxnRoute::End {
            session.end_read();
            self.txn_state = TxnState::None;
            return self.send(id, &Response::Ok).await;
        }
        if session.read_expired() {
            session.expire_read();
            self.txn_state = session.txn_state();
            return self
                .send_error(
                    id,
                    ErrorCode::SnapshotTooOld,
                    "the snapshot of the read-only transaction is too old: send Abort",
                )
                .await;
        }
        match route {
            ReadTxnRoute::Nested => {
                self.send_error(
                    id,
                    ErrorCode::TransactionInProgress,
                    "a transaction is already open",
                )
                .await
            }
            ReadTxnRoute::Write => {
                self.send_error(
                    id,
                    ErrorCode::ReadOnlyTransaction,
                    "the transaction is read-only",
                )
                .await
            }
            ReadTxnRoute::Snapshot if is_stream(header.opcode) => {
                self.stream(header, session).await
            }
            ReadTxnRoute::Snapshot | ReadTxnRoute::Writer => self.statement(header, session).await,
            ReadTxnRoute::End | ReadTxnRoute::Other => {
                self.send_error(id, ErrorCode::Internal, "unexpected request")
                    .await
            }
        }
    }

    /// Runs a statement (under the database lock or on a snapshot) and writes
    /// its reply.
    async fn statement(
        &mut self,
        header: &FrameHeader,
        session: &mut Session,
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
            Err(e) => self.statement_failed(id, e).await,
        }
    }

    /// Runs a streaming request: the blocking executor builds the frames and
    /// this task only writes them, each under the write timeout. When a write
    /// fails the receiver is dropped before waiting for the executor, so its
    /// `blocking_send` fails and the scan stops, which frees its lock or
    /// snapshot.
    async fn stream(
        &mut self,
        header: &FrameHeader,
        session: &mut Session,
    ) -> Result<(), ConnError> {
        let id = header.request_id;
        let (frames, queue) = mpsc::channel(STREAM_QUEUE);
        let (spare_tx, spare_rx) = std::sync::mpsc::channel();
        let started = session
            .stream(header, &mut self.read_buf, frames, spare_rx)
            .await;
        match started {
            Ok(task) => self.pump(task, queue, spare_tx, session, id).await,
            Err(e) => self.statement_failed(id, e).await,
        }
    }

    /// Writes the frames of a running stream, then waits for its thread (which
    /// hands the transaction lock back, if there is one) and reports how it
    /// ended. A write error is returned only after the thread has finished, so
    /// the connection never leaves with the lock still on a blocking thread.
    async fn pump(
        &mut self,
        task: StreamTask,
        mut queue: mpsc::Receiver<Vec<u8>>,
        spare_tx: std::sync::mpsc::Sender<Vec<u8>>,
        session: &mut Session,
        id: u32,
    ) -> Result<(), ConnError> {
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
            Err(e) => self.statement_failed(id, e).await,
        }
    }

    /// Answers a statement that got no reply from the database.
    async fn statement_failed(&mut self, id: u32, error: StatementError) -> Result<(), ConnError> {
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
                Err(ConnError::Poisoned)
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

    /// Answers `ShuttingDown` and ends the connection. `request_id` is 0 for
    /// the unsolicited frame sent to an idle connection (ADR 0018). The
    /// session is closed by [`serve`] right after, which aborts a transaction.
    async fn refuse_shutting_down<T>(
        &mut self,
        request_id: u32,
        poisoned: bool,
    ) -> Result<T, ConnError> {
        if poisoned {
            return self.refuse_poisoned(request_id).await;
        }
        self.reject(
            request_id,
            ErrorCode::ShuttingDown,
            "the server is shutting down",
        )
        .await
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

    /// Sends an `Error` frame with the connection's transaction state.
    /// Messages are fixed text and never hold document values.
    async fn send_error(
        &mut self,
        request_id: u32,
        code: ErrorCode,
        message: &str,
    ) -> Result<(), ConnError> {
        let response = Response::error(code, self.txn_state, message);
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

/// Whether `op` is a request that streams batches.
const fn is_stream(op: u8) -> bool {
    matches!(
        op,
        opcode::FIND | opcode::AGGREGATE | opcode::LIST_MODELS | opcode::LIST_INDEXES
    )
}

/// Completes when the stop state is (or already was) true, or when the server
/// is gone. Cancel-safe.
async fn stopped(stop: &mut tokio::sync::watch::Receiver<bool>) {
    // An error means the sender is gone, which also means the server stopped.
    drop(stop.wait_for(|stopping| *stopping).await);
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
