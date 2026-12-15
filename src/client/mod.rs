//! A blocking client for the wire protocol (ADR 0017 and ADR 0018), over
//! `std::net::TcpStream`. It needs no async runtime.
//!
//! [`Client::call`] sends one request and reads one reply frame into a reused
//! buffer. The returned [`Response`] borrows that buffer, so it must be dropped
//! before the next call; the `&mut self` receiver makes the compiler enforce
//! it. Streams (`Batch` frames) are read by a [`Cursor`] with the same helpers.

mod cursor;
mod error;
mod statements;

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

pub use cursor::Cursor;
pub use error::ClientError;
pub use statements::WriteResult;

use crate::protocol::{
    BodyWriter, FrameHeader, HEADER_LEN, MAX_FRAME_BODY, ProtocolError, Request, Response,
};

/// The `Hello` magic.
const MAGIC: [u8; 4] = *b"STNP";
/// The only protocol version this client speaks.
const PROTOCOL_VERSION: u16 = 1;
/// A buffer that grew past this is shrunk back before the next call.
const KEEP_BUFFER: usize = 1024 * 1024;

/// Settings of a [`Client`].
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Time to open the TCP connection, per resolved address.
    pub connect_timeout: Duration,
    /// Time a single socket read may block. `None` waits forever.
    pub read_timeout: Option<Duration>,
    /// Time a single socket write may block. `None` waits forever.
    pub write_timeout: Option<Duration>,
    /// Name sent in `Hello`, for the server's logs.
    pub client_name: String,
    /// Lowest protocol version offered in `Hello`. Only tests change it.
    pub min_version: u16,
    /// Highest protocol version offered in `Hello`. Only tests change it.
    pub max_version: u16,
}

impl Default for ClientConfig {
    /// Connect 10 s, read 30 s, write 30 s, version 1.
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            read_timeout: Some(Duration::from_secs(30)),
            write_timeout: Some(Duration::from_secs(30)),
            client_name: concat!("storage-engine-rs-client/", env!("CARGO_PKG_VERSION")).to_owned(),
            min_version: PROTOCOL_VERSION,
            max_version: PROTOCOL_VERSION,
        }
    }
}

/// A connection to a server, after the handshake.
#[derive(Debug)]
pub struct Client {
    stream: TcpStream,
    /// Holds the body of the current reply.
    read_buf: Vec<u8>,
    /// Holds the header and body of the current request.
    write_buf: Vec<u8>,
    next_id: u32,
    /// Set by an error that may have left the stream out of step.
    broken: bool,
    version: u16,
    max_frame_body: usize,
    batch_target: u32,
    server_name: String,
}

impl Client {
    /// Connects to `addr` and performs the `Hello` handshake.
    ///
    /// # Errors
    /// `Io` or `Timeout` when no address can be reached; `Server` when the
    /// server refuses the handshake (`BadMagic`, `UnsupportedVersion`,
    /// `TooManyConnections`); `BadHandshake` or `Protocol` for a broken reply.
    pub fn connect(addr: impl ToSocketAddrs, config: &ClientConfig) -> Result<Self, ClientError> {
        let stream = open(addr, config)?;
        let mut client = Self {
            stream,
            read_buf: Vec::new(),
            write_buf: Vec::new(),
            next_id: 1,
            broken: false,
            version: 0,
            max_frame_body: MAX_FRAME_BODY,
            batch_target: 0,
            server_name: String::new(),
        };
        client.handshake(config)?;
        Ok(client)
    }

    /// The protocol version the server chose.
    #[must_use]
    pub const fn version(&self) -> u16 {
        self.version
    }

    /// The largest frame body the server accepts.
    #[must_use]
    pub const fn max_frame_body(&self) -> usize {
        self.max_frame_body
    }

    /// The size in bytes at which the server closes a streamed batch.
    #[must_use]
    pub const fn batch_target(&self) -> u32 {
        self.batch_target
    }

    /// The server's name, from `HelloOk`.
    #[must_use]
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Checks that the server answers.
    ///
    /// # Errors
    /// Any error of [`Client::call`], or `UnexpectedResponse` if the reply is
    /// not `Pong`.
    pub fn ping(&mut self) -> Result<(), ClientError> {
        match self.call(&Request::Ping)? {
            Response::Pong => Ok(()),
            other => Err(ClientError::UnexpectedResponse {
                expected: "Pong",
                got: other.opcode(),
            }),
        }
    }

    /// Sends one request and reads one reply frame. The reply borrows the
    /// client's read buffer and must be dropped before the next call. An
    /// `Error` reply becomes [`ClientError::Server`].
    ///
    /// A request that streams (`Find`, `Aggregate`, ...) sends several frames;
    /// this reads only the first, so use [`Client::find`] and its siblings.
    ///
    /// # Errors
    /// `RequestTooLarge` before anything is sent; `ConnectionClosed`, `Io` or
    /// `Timeout` for socket failures; `Protocol` for a bad frame, including a
    /// body larger than the announced `max_frame_body`; `RequestIdMismatch`
    /// when the reply is for another request; `Server` for an `Error` reply.
    pub fn call(&mut self, request: &Request<'_>) -> Result<Response<'_>, ClientError> {
        let id = self.send(request)?;
        let header = self.read_frame()?;
        // An `Error` may carry id 0: the server could not trust the request
        // header (ADR 0018), so it has no id to echo.
        if header.request_id != id && header.request_id != 0 {
            self.broken = true;
            return Err(ClientError::RequestIdMismatch {
                expected: id,
                got: header.request_id,
            });
        }
        let response = Response::decode(header.opcode, header.more, &self.read_buf)
            .inspect_err(|_| self.broken = true)?;
        if header.request_id == 0 && !matches!(response, Response::Error { .. }) {
            self.broken = true;
            return Err(ClientError::RequestIdMismatch {
                expected: id,
                got: 0,
            });
        }
        into_result(response).inspect_err(|e| self.broken |= e.is_shutting_down())
    }

    /// Sends `Hello` and stores the server's answer.
    fn handshake(&mut self, config: &ClientConfig) -> Result<(), ClientError> {
        let hello = Request::Hello {
            magic: MAGIC,
            min_version: config.min_version,
            max_version: config.max_version,
            client: &config.client_name,
        };
        let (version, max_frame_body, batch_target, server) = match self.call(&hello)? {
            Response::HelloOk {
                version,
                max_frame_body,
                batch_target,
                server,
            } => (version, max_frame_body, batch_target, server.to_owned()),
            other => {
                return Err(ClientError::UnexpectedResponse {
                    expected: "HelloOk",
                    got: other.opcode(),
                });
            }
        };
        if !(config.min_version..=config.max_version).contains(&version) {
            return Err(ClientError::BadHandshake(
                "version outside the offered range",
            ));
        }
        let announced = usize::try_from(max_frame_body)
            .map_err(|_| ClientError::BadHandshake("max_frame_body does not fit usize"))?;
        if announced == 0 {
            return Err(ClientError::BadHandshake("max_frame_body is zero"));
        }
        self.version = version;
        // A server may not raise the limit past the protocol maximum.
        self.max_frame_body = announced.min(MAX_FRAME_BODY);
        self.batch_target = batch_target;
        self.server_name = server;
        Ok(())
    }

    /// Encodes `request` into the write buffer and writes the frame. Returns
    /// the request id used.
    fn send(&mut self, request: &Request<'_>) -> Result<u32, ClientError> {
        if self.broken {
            return Err(ClientError::ConnectionClosed);
        }
        shrink(&mut self.read_buf);
        shrink(&mut self.write_buf);
        let id = self.next_request_id();
        self.write_buf.clear();
        self.write_buf.extend_from_slice(&[0u8; HEADER_LEN]);
        let opcode = request.encode(&mut BodyWriter::new(&mut self.write_buf))?;
        let body_len = self.write_buf.len().saturating_sub(HEADER_LEN);
        if body_len > self.max_frame_body {
            return Err(ClientError::RequestTooLarge {
                len: body_len,
                max: self.max_frame_body,
            });
        }
        let header = FrameHeader {
            body_len: u32::try_from(body_len).map_err(|_| ProtocolError::LengthOverflow)?,
            opcode,
            more: false,
            request_id: id,
        };
        self.write_buf
            .get_mut(..HEADER_LEN)
            .ok_or(ProtocolError::LengthOverflow)?
            .copy_from_slice(&header.encode());
        self.stream
            .write_all(&self.write_buf)
            .and_then(|()| self.stream.flush())
            .map_err(|e| {
                self.broken = true;
                ClientError::from(e)
            })?;
        Ok(id)
    }

    /// Reads one reply frame: the header, the size check against the announced
    /// limit, and only then the body into the reused buffer.
    fn read_frame(&mut self) -> Result<FrameHeader, ClientError> {
        let mut raw = [0u8; HEADER_LEN];
        self.stream.read_exact(&mut raw).map_err(|e| {
            self.broken = true;
            ClientError::from(e)
        })?;
        let header = FrameHeader::decode(&raw).inspect_err(|_| self.broken = true)?;
        let len = usize::try_from(header.body_len).map_err(|_| {
            self.broken = true;
            ProtocolError::LengthOverflow
        })?;
        if len > self.max_frame_body {
            self.broken = true;
            return Err(ProtocolError::FrameTooLarge {
                len: header.body_len,
                max: self.max_frame_body,
            }
            .into());
        }
        self.read_buf.clear();
        self.read_buf.resize(len, 0);
        self.stream.read_exact(&mut self.read_buf).map_err(|e| {
            self.broken = true;
            ClientError::from(e)
        })?;
        Ok(header)
    }

    /// The next request id. Ids start at 1 and skip 0, which means unsolicited.
    const fn next_request_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = match id.wrapping_add(1) {
            0 => 1,
            n => n,
        };
        id
    }
}

/// Turns an `Error` reply into [`ClientError::Server`]; any other response is
/// passed through. Later steps reuse this for every statement.
fn into_result(response: Response<'_>) -> Result<Response<'_>, ClientError> {
    match response {
        Response::Error {
            code,
            retryable,
            txn_state,
            message,
        } => Err(ClientError::Server {
            code,
            error_code: crate::protocol::ErrorCode::from_u16(code),
            retryable,
            txn_state,
            message: message.to_owned(),
        }),
        other => Ok(other),
    }
}

/// Opens a TCP connection with the configured timeouts.
fn open(addr: impl ToSocketAddrs, config: &ClientConfig) -> Result<TcpStream, ClientError> {
    let mut last = None;
    for candidate in addr.to_socket_addrs()? {
        match TcpStream::connect_timeout(&candidate, config.connect_timeout) {
            Ok(stream) => {
                stream.set_read_timeout(config.read_timeout)?;
                stream.set_write_timeout(config.write_timeout)?;
                // Each request is one write; do not wait to batch small ones.
                stream.set_nodelay(true)?;
                return Ok(stream);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last
        .unwrap_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "no address to connect to")
        })
        .into())
}

/// Gives back memory of a buffer that grew past [`KEEP_BUFFER`].
fn shrink(buf: &mut Vec<u8>) {
    if buf.capacity() > KEEP_BUFFER {
        buf.clear();
        buf.shrink_to(KEEP_BUFFER);
    }
}
