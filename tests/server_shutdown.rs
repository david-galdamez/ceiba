//! Tests for `server` (phase 11, step 9): graceful shutdown. Open
//! transactions are aborted and committed data survives, idle and running
//! connections get `ShuttingDown`, a stuck connection is aborted at the
//! deadline, and the listener is closed.
//!
//! Ordering comes from conditions, never from sleeps: a `FaultHook` that
//! blocks a statement on a channel keeps a request in flight while the stop
//! is sent, and a stalled stream or a connection that never says `Hello`
//! cannot finish by itself, so the deadline path is taken for sure.

#[path = "support/wire.rs"]
mod wire;

use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use storage_engine_rs::catalog::Database;
use storage_engine_rs::client::{Client, ClientConfig, ClientError};
use storage_engine_rs::document::json::{JsonMode, parse_into_mode};
use storage_engine_rs::document::{DocumentBuilder, DocumentRef, Uuid};
use storage_engine_rs::protocol::{ErrorCode, FindRequest, Request, Response, TxnState, opcode};
use storage_engine_rs::query::parse_json;
use storage_engine_rs::server::{FaultHook, Server, ServerConfig, ServerHandle, ShutdownReport};
use storage_engine_rs::storage::pager::disk::PagerOptions;
use tempfile::TempDir;
use wire::{Frame, Wire};

/// A server on a temporary database and a loopback port chosen by the OS.
struct TestServer {
    rt: tokio::runtime::Runtime,
    handle: Option<ServerHandle>,
    path: PathBuf,
    _dir: TempDir,
}

impl TestServer {
    fn start(tune: impl FnOnce(&mut ServerConfig)) -> anyhow::Result<Self> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("t.db");
        let db = Database::create(&path, PagerOptions::default())?;
        let rt = tokio::runtime::Runtime::new()?;
        let mut config = ServerConfig::new(SocketAddr::from(([127, 0, 0, 1], 0)));
        tune(&mut config);
        let handle = rt.block_on(Server::start(config, db))?;
        Ok(Self {
            rt,
            handle: Some(handle),
            path,
            _dir: dir,
        })
    }

    fn addr(&self) -> anyhow::Result<SocketAddr> {
        Ok(self.handle.as_ref().context("stopped")?.addr())
    }

    fn client(&self) -> anyhow::Result<Client> {
        let config = ClientConfig {
            read_timeout: Some(Duration::from_secs(20)),
            ..ClientConfig::default()
        };
        Ok(Client::connect(self.addr()?, &config)?)
    }

    /// A raw connection that finished the handshake.
    fn wire(&self) -> anyhow::Result<Wire> {
        let mut w = Wire::connect(self.addr()?)?;
        w.hello(1)?;
        ensure!(matches!(w.recv()?.response()?, Response::HelloOk { .. }));
        Ok(w)
    }

    /// Stops the server and waits for the report.
    fn stop(&mut self) -> anyhow::Result<ShutdownReport> {
        let handle = self.handle.take().context("already stopped")?;
        Ok(self.rt.block_on(handle.shutdown())?)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            drop(self.rt.block_on(handle.shutdown()));
        }
    }
}

fn json_doc(text: &str) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    parse_json(text, &mut out)?;
    Ok(out)
}

/// `{"_id": id, ...text}`.
fn doc_with_id(id: Uuid, text: &str) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("_id")?;
    b.uuid(id)?;
    parse_into_mode(text, &mut b, JsonMode::Extended)?;
    b.finish()?;
    Ok(out)
}

fn insert(c: &mut Client, text: &str) -> anyhow::Result<Uuid> {
    let id = Uuid::now_v7()?;
    let bytes = doc_with_id(id, text)?;
    Ok(c.insert("m", &DocumentRef::parse(&bytes)?)?)
}

/// Checks that `frame` is the unsolicited `ShuttingDown` error.
fn ensure_shutting_down(frame: &Frame) -> anyhow::Result<()> {
    ensure!(frame.header.request_id == 0, "request id");
    ensure!(
        frame.response()?.error_code() == Some(ErrorCode::ShuttingDown),
        "not ShuttingDown"
    );
    Ok(())
}

#[test]
fn a_stop_aborts_the_open_transaction_and_keeps_committed_data() -> anyhow::Result<()> {
    let mut server = TestServer::start(|_| {})?;
    let mut a = server.client()?;
    a.create_model("m", None)?;
    let kept = insert(&mut a, r#"{"n":1}"#)?;
    a.begin()?;
    let staged = insert(&mut a, r#"{"n":2}"#)?;

    // `a` is idle inside its transaction and holds the database lock. It is
    // told to go, its session aborts the transaction, and the checkpoint runs.
    let report = server.stop()?;
    ensure!(report.forced == 0, "{report:?}");
    ensure!(report.checkpointed && !report.poisoned, "{report:?}");
    // The connection aborted it, so the final step found nothing to abort.
    ensure!(!report.aborted_transaction, "{report:?}");

    let db = Database::open(&server.path)?;
    // A clean checkpoint left an empty WAL: nothing to replay.
    ensure!(db.engine().pager().recovery_report().records == 0);
    let mut out = Vec::new();
    ensure!(db.find("m", kept, &mut out)?, "committed document lost");
    out.clear();
    ensure!(!db.find("m", staged, &mut out)?, "staged write survived");
    db.verify()?;
    Ok(())
}

#[test]
fn idle_connections_get_shutting_down_then_eof_and_the_port_closes() -> anyhow::Result<()> {
    let mut server = TestServer::start(|_| {})?;
    let addr = server.addr()?;
    let mut a = server.wire()?;
    let mut b = server.wire()?;
    let report = server.stop()?;
    ensure!(report.forced == 0 && report.checkpointed, "{report:?}");
    for w in [&mut a, &mut b] {
        let frame = w.recv()?;
        ensure_shutting_down(&frame)?;
        ensure!(matches!(
            frame.response()?,
            Response::Error {
                txn_state: TxnState::None,
                retryable: false,
                ..
            }
        ));
        w.expect_closed()?;
    }
    // The listener is gone: new connections are refused.
    ensure!(TcpStream::connect(addr).is_err(), "the port still accepts");
    Ok(())
}

#[test]
fn a_running_statement_finishes_and_then_the_connection_is_told_to_go() -> anyhow::Result<()> {
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let started_tx = Mutex::new(started_tx);
    let release_rx = Mutex::new(release_rx);
    let mut server = TestServer::start(move |c| {
        c.fault = Some(FaultHook::new(move |op, _| {
            if op != opcode::BEGIN {
                return;
            }
            // The statement is running on the blocking thread, holding the
            // lock, until the test lets it go.
            if let Ok(tx) = started_tx.lock() {
                tx.send(()).ok();
            }
            if let Ok(rx) = release_rx.lock() {
                rx.recv().ok();
            }
        }));
    })?;
    let mut a = server.wire()?;
    let mut c = server.client()?;
    a.send_frame(5, opcode::BEGIN, &[])?;
    started_rx.recv()?;

    // The stop arrives while the request runs.
    let handle = server.handle.take().context("stopped")?;
    let stopping = server.rt.spawn(handle.shutdown());
    release_tx.send(())?;

    // The request finishes with its own reply, then the unsolicited
    // `ShuttingDown`, then EOF. The transaction `Begin` opened is aborted when
    // the connection closes.
    let reply = a.recv()?;
    ensure!(reply.header.request_id == 5);
    ensure!(matches!(reply.response()?, Response::Ok));
    ensure_shutting_down(&a.recv()?)?;
    a.expect_closed()?;

    // The typed client reports the stop and treats the connection as closed.
    let first = c.ping();
    match first {
        Err(e) if e.is_shutting_down() => {}
        // The server closed before the request left: also a closed client.
        Err(ClientError::ConnectionClosed) => {}
        other => bail!("{other:?}"),
    }
    ensure!(matches!(c.ping(), Err(ClientError::ConnectionClosed)));

    let report = server.rt.block_on(stopping)??;
    ensure!(report.forced == 0 && report.checkpointed, "{report:?}");
    Ok(())
}

#[test]
fn a_connection_that_never_says_hello_is_aborted_at_the_deadline() -> anyhow::Result<()> {
    let mut server = TestServer::start(|c| {
        c.max_connections = 1;
        c.shutdown_deadline = Duration::from_millis(300);
        c.handshake_timeout = Duration::from_secs(60);
    })?;
    // `stuck` is in the handshake, which does not look at the stop signal. A
    // second connection gets `TooManyConnections`, which proves `stuck` was
    // accepted before the stop.
    let mut stuck = Wire::connect(server.addr()?)?;
    stuck.send_raw(&[b'S', b'T', b'N', b'P', 0, 0])?;
    let mut second = Wire::connect(server.addr()?)?;
    ensure!(second.recv()?.response()?.error_code() == Some(ErrorCode::TooManyConnections));

    let start = Instant::now();
    let report = server.stop()?;
    ensure!(report.forced == 1, "{report:?}");
    ensure!(report.checkpointed, "{report:?}");
    ensure!(start.elapsed() < Duration::from_secs(10), "too slow");
    stuck.expect_closed()?;
    Ok(())
}

#[test]
fn a_connection_forced_at_the_deadline_with_a_transaction_is_aborted() -> anyhow::Result<()> {
    let mut server = TestServer::start(|c| c.shutdown_deadline = Duration::from_millis(300))?;
    let mut c = server.client()?;
    c.create_model("m", None)?;
    // More than the socket buffers hold, so an unread stream stalls.
    let pad = "x".repeat(512 * 1024);
    let mut kept = Vec::new();
    for n in 0..32 {
        kept.push(insert(&mut c, &format!(r#"{{"n":{n},"pad":"{pad}"}}"#))?);
    }

    let mut a = server.wire()?;
    a.send(1, &Request::Begin)?;
    ensure!(matches!(a.recv()?.response()?, Response::Ok));
    let staged = Uuid::now_v7()?;
    let bytes = doc_with_id(staged, r#"{"staged":true}"#)?;
    a.send(
        2,
        &Request::Insert {
            model: "m",
            doc: DocumentRef::parse(&bytes)?,
        },
    )?;
    ensure!(matches!(a.recv()?.response()?, Response::Id(_)));
    let filter = json_doc("{}")?;
    a.send(
        3,
        &Request::Find(FindRequest {
            model: "m",
            filter: DocumentRef::parse(&filter)?,
            projection: None,
            skip: 0,
            limit: None,
            reverse: false,
        }),
    )?;
    // The first frame proves the stream runs inside the transaction. `a`
    // reads nothing more, so the stream cannot finish: the connection is
    // still in its request at the deadline and is aborted with the guard of
    // the transaction.
    ensure!(matches!(a.recv()?.response()?, Response::Batch { .. }));

    let start = Instant::now();
    let report = server.stop()?;
    ensure!(report.forced == 1, "{report:?}");
    // The aborted task could not abort its transaction: the final step did.
    ensure!(report.aborted_transaction, "{report:?}");
    ensure!(report.checkpointed, "{report:?}");
    ensure!(start.elapsed() < Duration::from_secs(10), "too slow");

    let db = Database::open(&server.path)?;
    ensure!(db.engine().pager().recovery_report().records == 0);
    let mut out = Vec::new();
    for id in &kept {
        out.clear();
        ensure!(db.find("m", *id, &mut out)?, "committed document lost");
    }
    out.clear();
    ensure!(!db.find("m", staged, &mut out)?, "staged write survived");
    db.verify()?;
    Ok(())
}
