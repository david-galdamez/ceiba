//! Tests for `client` (phase 11, step 5): the blocking client against a real
//! server in the same process, and against small fake servers that send bytes
//! the real server never would.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use storage_engine_rs::catalog::Database;
use storage_engine_rs::client::{Client, ClientConfig, ClientError};
use storage_engine_rs::protocol::{
    BodyWriter, ErrorCode, FrameHeader, HEADER_LEN, MAX_FRAME_BODY, ProtocolError, Request,
    Response, TxnState, response_opcode,
};
use storage_engine_rs::server::{Server, ServerConfig, ServerHandle};
use storage_engine_rs::storage::pager::disk::PagerOptions;
use tempfile::TempDir;

/// A server on a temporary database and a loopback port chosen by the OS.
struct TestServer {
    rt: tokio::runtime::Runtime,
    handle: Option<ServerHandle>,
    _dir: TempDir,
}

impl TestServer {
    fn start() -> anyhow::Result<Self> {
        let dir = tempfile::tempdir()?;
        let db = Database::create(&dir.path().join("t.db"), PagerOptions::default())?;
        let rt = tokio::runtime::Runtime::new()?;
        let config = ServerConfig::new(SocketAddr::from(([127, 0, 0, 1], 0)));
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
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            drop(self.rt.block_on(handle.shutdown()));
        }
    }
}

fn short_config() -> ClientConfig {
    ClientConfig {
        read_timeout: Some(Duration::from_secs(5)),
        write_timeout: Some(Duration::from_secs(5)),
        ..ClientConfig::default()
    }
}

/// A fake server: accepts one connection and runs `script` on it.
fn fake_server(
    script: impl FnOnce(&mut TcpStream) -> anyhow::Result<()> + Send + 'static,
) -> anyhow::Result<(SocketAddr, JoinHandle<anyhow::Result<()>>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let addr = listener.local_addr()?;
    let thread = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept()?;
        script(&mut stream)
    });
    Ok((addr, thread))
}

/// Reads one request frame and returns its header.
fn read_request(stream: &mut TcpStream) -> anyhow::Result<FrameHeader> {
    let mut raw = [0u8; HEADER_LEN];
    stream.read_exact(&mut raw)?;
    let header = FrameHeader::decode(&raw)?;
    let mut body = vec![0u8; usize::try_from(header.body_len)?];
    stream.read_exact(&mut body)?;
    Ok(header)
}

fn write_response(
    stream: &mut TcpStream,
    request_id: u32,
    response: &Response<'_>,
) -> anyhow::Result<()> {
    let mut buf = vec![0u8; HEADER_LEN];
    let opcode = response.encode(&mut BodyWriter::new(&mut buf))?;
    let header = FrameHeader {
        body_len: u32::try_from(buf.len().saturating_sub(HEADER_LEN))?,
        opcode,
        more: response.more(),
        request_id,
    };
    buf.get_mut(..HEADER_LEN)
        .context("header space")?
        .copy_from_slice(&header.encode());
    stream.write_all(&buf)?;
    Ok(stream.flush()?)
}

/// Answers the `Hello` with a `HelloOk` that announces `max_frame_body`.
fn fake_handshake(stream: &mut TcpStream, max_frame_body: u32) -> anyhow::Result<()> {
    let hello = read_request(stream)?;
    write_response(
        stream,
        hello.request_id,
        &Response::HelloOk {
            version: 1,
            max_frame_body,
            batch_target: 4096,
            server: "fake",
        },
    )
}

fn join(thread: JoinHandle<anyhow::Result<()>>) -> anyhow::Result<()> {
    thread
        .join()
        .map_err(|_| anyhow::anyhow!("fake panicked"))?
}

#[test]
fn connect_and_ping() -> anyhow::Result<()> {
    let server = TestServer::start()?;
    let mut client = Client::connect(server.addr()?, &short_config())?;
    ensure!(client.version() == 1);
    ensure!(client.max_frame_body() == MAX_FRAME_BODY);
    ensure!(client.batch_target() > 0);
    ensure!(client.server_name().starts_with("storage-engine-rs/"));
    client.ping()?;
    client.ping()?;
    Ok(())
}

#[test]
fn raw_call_returns_a_borrowed_response() -> anyhow::Result<()> {
    let server = TestServer::start()?;
    let mut client = Client::connect(server.addr()?, &short_config())?;
    ensure!(matches!(client.call(&Request::Ping)?, Response::Pong));
    ensure!(matches!(client.call(&Request::Ping)?, Response::Pong));
    Ok(())
}

#[test]
fn server_error_is_typed_and_the_connection_survives() -> anyhow::Result<()> {
    let server = TestServer::start()?;
    let mut client = Client::connect(server.addr()?, &short_config())?;
    // A statement the model does not satisfy is an ordinary reply: the
    // connection stays open.
    match client.call(&Request::DropModel { name: "missing" }) {
        Err(ClientError::Server {
            code,
            error_code,
            retryable,
            txn_state,
            ..
        }) => {
            ensure!(error_code == Some(ErrorCode::ModelNotFound));
            ensure!(code == ErrorCode::ModelNotFound.to_u16());
            ensure!(!retryable);
            ensure!(txn_state == TxnState::None);
        }
        other => bail!("unexpected result {other:?}"),
    }
    client.ping()?;
    Ok(())
}

#[test]
fn unsupported_version_is_a_typed_error() -> anyhow::Result<()> {
    let server = TestServer::start()?;
    let config = ClientConfig {
        min_version: 2,
        max_version: 5,
        ..short_config()
    };
    match Client::connect(server.addr()?, &config) {
        Err(ClientError::Server { error_code, .. }) => {
            ensure!(error_code == Some(ErrorCode::UnsupportedVersion));
            Ok(())
        }
        other => bail!("unexpected result {other:?}"),
    }
}

#[test]
fn connection_refused_is_an_io_error() -> anyhow::Result<()> {
    // Bind and drop to get a port nobody listens on.
    let addr = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?;
    match Client::connect(addr, &short_config()) {
        Err(ClientError::Io(_)) => Ok(()),
        other => bail!("unexpected result {other:?}"),
    }
}

#[test]
fn closed_connection_is_reported_and_stays_closed() -> anyhow::Result<()> {
    let (addr, fake) = fake_server(|s| {
        fake_handshake(s, 4096)?;
        // Read the ping, then hang up without answering.
        read_request(s)?;
        Ok(())
    })?;
    let mut client = Client::connect(addr, &short_config())?;
    ensure!(matches!(client.ping(), Err(ClientError::ConnectionClosed)));
    join(fake)?;
    ensure!(matches!(client.ping(), Err(ClientError::ConnectionClosed)));
    Ok(())
}

#[test]
fn reply_larger_than_the_announced_limit_is_refused_unread() -> anyhow::Result<()> {
    let (addr, fake) = fake_server(|s| {
        fake_handshake(s, 1024)?;
        let ping = read_request(s)?;
        // The header promises 2048 bytes; no body ever follows. A client that
        // tried to read it would block until its read timeout.
        let header = FrameHeader {
            body_len: 2048,
            opcode: response_opcode::PONG,
            more: false,
            request_id: ping.request_id,
        };
        s.write_all(&header.encode())?;
        Ok(())
    })?;
    let mut client = Client::connect(addr, &short_config())?;
    ensure!(client.max_frame_body() == 1024);
    match client.ping() {
        Err(ClientError::Protocol(ProtocolError::FrameTooLarge {
            len: 2048,
            max: 1024,
        })) => {}
        other => bail!("unexpected result {other:?}"),
    }
    join(fake)?;
    ensure!(matches!(client.ping(), Err(ClientError::ConnectionClosed)));
    Ok(())
}

#[test]
fn reply_larger_than_the_protocol_maximum_is_refused() -> anyhow::Result<()> {
    let (addr, fake) = fake_server(|s| {
        fake_handshake(s, u32::try_from(MAX_FRAME_BODY)?)?;
        read_request(s)?;
        let mut header = vec![0u8; HEADER_LEN];
        header
            .get_mut(..4)
            .context("length bytes")?
            .copy_from_slice(&u32::MAX.to_le_bytes());
        header.insert(4, response_opcode::PONG);
        header.truncate(HEADER_LEN);
        s.write_all(&header)?;
        Ok(())
    })?;
    let mut client = Client::connect(addr, &short_config())?;
    match client.ping() {
        Err(ClientError::Protocol(ProtocolError::FrameTooLarge { .. })) => {}
        other => bail!("unexpected result {other:?}"),
    }
    join(fake)
}

#[test]
fn request_id_mismatch_is_detected() -> anyhow::Result<()> {
    let (addr, fake) = fake_server(|s| {
        fake_handshake(s, 4096)?;
        let ping = read_request(s)?;
        write_response(s, ping.request_id.wrapping_add(1), &Response::Pong)
    })?;
    let mut client = Client::connect(addr, &short_config())?;
    match client.ping() {
        Err(ClientError::RequestIdMismatch { expected, got }) => {
            ensure!(got == expected.wrapping_add(1));
        }
        other => bail!("unexpected result {other:?}"),
    }
    join(fake)?;
    ensure!(matches!(client.ping(), Err(ClientError::ConnectionClosed)));
    Ok(())
}

#[test]
fn request_ids_increase() -> anyhow::Result<()> {
    let (addr, fake) = fake_server(|s| {
        fake_handshake(s, 4096)?;
        let mut last = 0;
        for _ in 0..3 {
            let ping = read_request(s)?;
            ensure!(ping.request_id > last, "ids must increase");
            ensure!(ping.request_id != 0);
            last = ping.request_id;
            write_response(s, ping.request_id, &Response::Pong)?;
        }
        Ok(())
    })?;
    let mut client = Client::connect(addr, &short_config())?;
    for _ in 0..3 {
        client.ping()?;
    }
    join(fake)
}

#[test]
fn wrong_response_kind_is_unexpected() -> anyhow::Result<()> {
    let (addr, fake) = fake_server(|s| {
        fake_handshake(s, 4096)?;
        let ping = read_request(s)?;
        write_response(s, ping.request_id, &Response::Ok)
    })?;
    let mut client = Client::connect(addr, &short_config())?;
    match client.ping() {
        Err(ClientError::UnexpectedResponse { got, .. }) => {
            ensure!(got == response_opcode::OK);
        }
        other => bail!("unexpected result {other:?}"),
    }
    join(fake)
}

#[test]
fn rejection_with_request_id_zero_is_a_server_error() -> anyhow::Result<()> {
    // `TooManyConnections` is sent before any `Hello` is read, with id 0.
    let (addr, fake) = fake_server(|s| {
        write_response(
            s,
            0,
            &Response::error(ErrorCode::TooManyConnections, TxnState::None, "full"),
        )
    })?;
    match Client::connect(addr, &short_config()) {
        Err(ClientError::Server { error_code, .. }) => {
            ensure!(error_code == Some(ErrorCode::TooManyConnections));
        }
        other => bail!("unexpected result {other:?}"),
    }
    join(fake)
}

#[test]
fn request_larger_than_the_server_limit_is_not_sent() -> anyhow::Result<()> {
    let (addr, fake) = fake_server(|s| {
        fake_handshake(s, 64)?;
        // The oversized request is never written, so the next frame is the ping.
        let ping = read_request(s)?;
        write_response(s, ping.request_id, &Response::Pong)
    })?;
    let mut client = Client::connect(addr, &short_config())?;
    let name = "m".repeat(100);
    match client.call(&Request::DropModel { name: &name }) {
        Err(ClientError::RequestTooLarge { len, max: 64 }) => ensure!(len > 64),
        other => bail!("unexpected result {other:?}"),
    }
    // Nothing was sent, so the connection is still in step.
    client.ping()?;
    join(fake)
}
