//! Tests for `server` (phase 11, step 4): accept, handshake and the request
//! loop answered over a real socket, with the server running in process.

#[path = "support/wire.rs"]
mod wire;

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, ensure};
use ceiba::catalog::Database;
use ceiba::protocol::{ErrorCode, MAX_FRAME_BODY, Request, Response, opcode, response_opcode};
use ceiba::server::{Server, ServerConfig, ServerHandle};
use ceiba::storage::pager::disk::PagerOptions;
use tempfile::TempDir;
use wire::Wire;

/// A server on a temporary database and a loopback port chosen by the OS.
struct TestServer {
    rt: tokio::runtime::Runtime,
    handle: Option<ServerHandle>,
    _dir: TempDir,
}

impl TestServer {
    fn start(tune: impl FnOnce(&mut ServerConfig)) -> anyhow::Result<Self> {
        let dir = tempfile::tempdir()?;
        let db = Database::create(&dir.path().join("t.db"), PagerOptions::default())?;
        let rt = tokio::runtime::Runtime::new()?;
        let mut config = ServerConfig::new(SocketAddr::from(([127, 0, 0, 1], 0)));
        tune(&mut config);
        let handle = rt.block_on(Server::start(config, db))?;
        Ok(Self {
            rt,
            handle: Some(handle),
            _dir: dir,
        })
    }

    fn addr(&self) -> anyhow::Result<SocketAddr> {
        Ok(self.handle.as_ref().context("stopped")?.addr())
    }

    fn client(&self) -> anyhow::Result<Wire> {
        Wire::connect(self.addr()?)
    }

    fn connected(&self) -> anyhow::Result<Wire> {
        let mut w = self.client()?;
        w.hello(1)?;
        let reply = w.recv()?;
        ensure!(matches!(reply.response()?, Response::HelloOk { .. }));
        Ok(w)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            drop(self.rt.block_on(handle.shutdown()));
        }
    }
}

fn expect_error(w: &mut Wire, request_id: u32, code: ErrorCode) -> anyhow::Result<()> {
    let reply = w.recv()?;
    ensure!(reply.header.request_id == request_id, "request id");
    ensure!(reply.header.opcode == response_opcode::ERROR, "opcode");
    ensure!(reply.response()?.error_code() == Some(code), "error code");
    Ok(())
}

#[test]
fn good_hello() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut w = server.client()?;
    w.hello(42)?;
    let reply = w.recv()?;
    ensure!(reply.header.request_id == 42);
    match reply.response()? {
        Response::HelloOk {
            version,
            max_frame_body,
            ..
        } => {
            ensure!(version == 1);
            ensure!(usize::try_from(max_frame_body)? == MAX_FRAME_BODY);
        }
        other => anyhow::bail!("unexpected reply {other:?}"),
    }
    Ok(())
}

#[test]
fn bad_magic() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut w = server.client()?;
    w.send(
        3,
        &Request::Hello {
            magic: *b"NOPE",
            min_version: 1,
            max_version: 1,
            client: "t",
        },
    )?;
    expect_error(&mut w, 3, ErrorCode::BadMagic)?;
    w.expect_closed()
}

#[test]
fn unsupported_version() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut w = server.client()?;
    w.send(
        4,
        &Request::Hello {
            magic: *b"CEIB",
            min_version: 2,
            max_version: 5,
            client: "t",
        },
    )?;
    expect_error(&mut w, 4, ErrorCode::UnsupportedVersion)?;
    w.expect_closed()
}

#[test]
fn request_before_hello() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut w = server.client()?;
    w.send(5, &Request::Ping)?;
    expect_error(&mut w, 5, ErrorCode::HandshakeRequired)?;
    w.expect_closed()
}

#[test]
fn oversized_frame_before_hello() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut w = server.client()?;
    let too_big = u32::try_from(MAX_FRAME_BODY)?.saturating_add(1);
    // Only the header is sent: the server must refuse before reading a body.
    w.send_raw(&frame_header(too_big, opcode::HELLO, 6))?;
    expect_error(&mut w, 0, ErrorCode::FrameTooLarge)?;
    w.expect_closed()
}

#[test]
fn oversized_frame_after_hello() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut w = server.connected()?;
    let too_big = u32::try_from(MAX_FRAME_BODY)?.saturating_add(1);
    w.send_raw(&frame_header(too_big, opcode::INSERT, 7))?;
    expect_error(&mut w, 0, ErrorCode::FrameTooLarge)?;
    w.expect_closed()
}

#[test]
fn malformed_body_closes() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut w = server.connected()?;
    // Ping has an empty body; a trailing byte is malformed.
    w.send_frame(8, opcode::PING, &[0])?;
    expect_error(&mut w, 8, ErrorCode::MalformedFrame)?;
    w.expect_closed()
}

#[test]
fn too_many_connections() -> anyhow::Result<()> {
    let server = TestServer::start(|c| c.max_connections = 1)?;
    // The handshake proves the first connection holds the only permit.
    let mut first = server.connected()?;
    let mut second = server.client()?;
    expect_error(&mut second, 0, ErrorCode::TooManyConnections)?;
    second.expect_closed()?;
    // The first connection still works, and its permit frees on close.
    first.send(9, &Request::Ping)?;
    ensure!(first.recv()?.header.opcode == response_opcode::PONG);
    drop(first);
    let mut again = retry_connect(&server)?;
    again.send(10, &Request::Ping)?;
    ensure!(again.recv()?.header.opcode == response_opcode::PONG);
    Ok(())
}

/// A refused client that already sent its `Hello` must still read the reason.
///
/// The server writes the error and closes the socket without reading the
/// `Hello`. Closing a socket with unread bytes makes the OS send a reset, and
/// on Windows a reset can destroy a reply the client has not read yet. This
/// test never retries a cut before the reply is read.
///
/// The `Hello` may arrive before or after the server closes. If the reset
/// came first, sending can fail with a reset or a broken pipe. That alone does
/// not lose the reply, so a cut while sending is tolerated, but the reply must
/// still be read. Half of the tries wait a few ms between the send and the
/// read, so the reset has time to arrive before the client reads.
#[test]
fn a_refused_client_that_already_sent_hello_gets_the_reason() -> anyhow::Result<()> {
    let server = TestServer::start(|c| c.max_connections = 1)?;
    let mut first = server.connected()?;
    for attempt in 0..200_u32 {
        let mut w = server.client()?;
        match w.hello(1) {
            Ok(()) => {}
            Err(e) if is_cut(&e) => {}
            Err(e) => return Err(e.context(format!("try {attempt}: sending the Hello"))),
        }
        if attempt % 2 == 1 {
            std::thread::sleep(Duration::from_millis(3));
        }
        expect_error(&mut w, 0, ErrorCode::TooManyConnections)
            .with_context(|| format!("try {attempt}: the reply was lost before it was read"))?;
        w.expect_closed()
            .with_context(|| format!("try {attempt}: the server did not close"))?;
    }
    first.send(9, &Request::Ping)?;
    ensure!(first.recv()?.header.opcode == response_opcode::PONG);
    Ok(())
}

/// The permit of a closed connection frees when the server notices the
/// close, so retry until a handshake works.
///
/// A rejected connection is closed with the client's `Hello` still unread, so
/// the peer may get a reset before it has read the reply. That cut is
/// retried, at any step; every other error fails the test. A clean rejection
/// blocks on the socket until the server closes, which paces the loop. A cut
/// does not block, and 200 quick tries could end before the server has
/// noticed the close of the first connection (under load), so a cut waits
/// 5 ms: the 200 tries then last at least one second.
fn retry_connect(server: &TestServer) -> anyhow::Result<Wire> {
    for _ in 0..200 {
        match try_handshake(server) {
            Ok(Some(w)) => return Ok(w),
            Ok(None) => std::thread::yield_now(),
            Err(e) if is_cut(&e) => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => return Err(e),
        }
    }
    anyhow::bail!("the permit was never released")
}

/// One handshake try: the connection when it works, `None` when the server
/// refused and closed cleanly.
fn try_handshake(server: &TestServer) -> anyhow::Result<Option<Wire>> {
    let mut w = server.client()?;
    w.hello(1)?;
    let reply = w.recv()?;
    if matches!(reply.response()?, Response::HelloOk { .. }) {
        return Ok(Some(w));
    }
    w.expect_closed()?;
    Ok(None)
}

/// Whether an `io::Error` in the chain of `e` is a cut connection.
fn is_cut(e: &anyhow::Error) -> bool {
    use std::io::ErrorKind as K;
    e.chain()
        .filter_map(|c| c.downcast_ref::<std::io::Error>())
        .any(|io| {
            matches!(
                io.kind(),
                K::ConnectionReset | K::ConnectionAborted | K::BrokenPipe | K::UnexpectedEof
            )
        })
}

#[test]
fn ping_after_handshake() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut w = server.connected()?;
    w.send(77, &Request::Ping)?;
    let reply = w.recv()?;
    ensure!(reply.header.request_id == 77);
    ensure!(matches!(reply.response()?, Response::Pong));
    Ok(())
}

#[test]
fn unknown_opcode_keeps_the_connection() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut w = server.connected()?;
    w.send_frame(11, 0x7F, &[1, 2, 3])?;
    expect_error(&mut w, 11, ErrorCode::UnknownOpcode)?;
    w.send(12, &Request::Ping)?;
    let reply = w.recv()?;
    ensure!(reply.header.request_id == 12);
    ensure!(matches!(reply.response()?, Response::Pong));
    Ok(())
}

#[test]
fn a_refused_request_is_an_error_and_keeps_the_connection() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut w = server.connected()?;
    // `Commit` with no transaction open is refused without touching the lock.
    w.send(13, &Request::Commit)?;
    expect_error(&mut w, 13, ErrorCode::NoTransaction)?;
    // The connection stays open.
    w.send(14, &Request::Ping)?;
    ensure!(matches!(w.recv()?.response()?, Response::Pong));
    Ok(())
}

#[test]
fn handshake_timeout() -> anyhow::Result<()> {
    let server = TestServer::start(|c| c.handshake_timeout = Duration::from_millis(100))?;
    let mut w = server.client()?;
    // Send nothing: the server closes when the deadline expires.
    w.expect_closed()
}

#[test]
fn frame_timeout_after_header() -> anyhow::Result<()> {
    let server = TestServer::start(|c| c.frame_timeout = Duration::from_millis(100))?;
    let mut w = server.connected()?;
    // A header that promises a body that never comes.
    w.send_raw(&frame_header(16, opcode::INSERT, 15))?;
    w.expect_closed()
}

fn frame_header(body_len: u32, opcode: u8, request_id: u32) -> Vec<u8> {
    let mut v = body_len.to_le_bytes().to_vec();
    v.extend_from_slice(&[opcode, 0, 0, 0]);
    v.extend_from_slice(&request_id.to_le_bytes());
    v
}
