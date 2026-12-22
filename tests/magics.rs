//! Pins the three magics as literal bytes, seen from outside the crate.
//!
//! They are opaque identifiers (ADR 0020): a rename of the project must not
//! change them, or existing database files, WAL files and version 1 clients
//! would be rejected. So these tests do not compare against the constants of
//! the code; they read the bytes that reach the disk and the socket.

use std::io::{ErrorKind, Read};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use ceiba::catalog::Database;
use ceiba::client::{Client, ClientConfig};
use ceiba::storage::pager::disk::PagerOptions;
use ceiba::storage::wal::log::wal_path;

const TIMEOUT: Duration = Duration::from_secs(5);

#[test]
fn database_file_magic() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    // Closed before the read: on Windows the open file is locked.
    drop(Database::create(&path, PagerOptions::default())?);
    let bytes = std::fs::read(&path)?;
    ensure!(bytes.get(16..24).context("short file")? == b"STENGDB\0");
    Ok(())
}

#[test]
fn wal_file_magic() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    drop(Database::create(&path, PagerOptions::default())?);
    let bytes = std::fs::read(wal_path(&path))?;
    ensure!(bytes.get(..8).context("short WAL")? == b"STENGWAL");
    Ok(())
}

/// Accepts one connection, giving up after `TIMEOUT`.
fn accept(listener: &TcpListener) -> anyhow::Result<TcpStream> {
    listener.set_nonblocking(true)?;
    let start = Instant::now();
    while start.elapsed() < TIMEOUT {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(TIMEOUT))?;
                return Ok(stream);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
            Err(e) => return Err(e.into()),
        }
    }
    bail!("the client did not connect")
}

/// The body of the first frame on `stream`: a 12-byte header that starts with
/// the body length (u32 LE), then the body.
fn read_body(stream: &mut TcpStream) -> anyhow::Result<Vec<u8>> {
    let mut header = [0u8; 12];
    stream.read_exact(&mut header)?;
    let len = header.first_chunk::<4>().context("short header")?;
    let len = usize::try_from(u32::from_le_bytes(*len))?;
    ensure!(len <= 1024, "a Hello body of {len} bytes");
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body)?;
    Ok(body)
}

#[test]
fn protocol_magic() -> anyhow::Result<()> {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    let addr = listener.local_addr()?;
    let client = thread::spawn(move || {
        let config = ClientConfig {
            read_timeout: Some(TIMEOUT),
            write_timeout: Some(TIMEOUT),
            ..ClientConfig::default()
        };
        Client::connect(addr, &config).map(drop)
    });

    let mut stream = accept(&listener)?;
    let body = read_body(&mut stream);
    // No reply: closing the socket makes the client return an error.
    drop(stream);
    let connected = client
        .join()
        .map_err(|_| anyhow::anyhow!("client panicked"))?;

    ensure!(body?.starts_with(b"STNP"));
    ensure!(connected.is_err(), "the client connected without a HelloOk");
    Ok(())
}
