//! Tests for `server` (phase 12, step 9): reads of an idle session run on
//! snapshots and never wait for the database lock (ADR 0019). A stalled stream
//! does not block another connection's commit and keeps reading its own
//! snapshot, an idle read does not wait for another connection's open
//! transaction, `Verify` runs beside a writer, and a stop with a stream in
//! flight still ends with the final checkpoint. Step 10 adds the snapshot
//! age: a stalled stream or a slow read gets `SnapshotTooOld`. Ordering comes from
//! conditions, never from sleeps (polling a condition is allowed).

#[path = "support/wire.rs"]
mod wire;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use ceiba::catalog::Database;
use ceiba::client::{Client, ClientConfig, ClientError};
use ceiba::document::json::{JsonMode, parse_into_mode};
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid, Value};
use ceiba::protocol::{ErrorCode, FindRequest, Request, Response, TxnState, opcode};
use ceiba::query::parse_json;
use ceiba::server::{FaultHook, Server, ServerConfig, ServerHandle, ShutdownReport};
use ceiba::storage::pager::disk::PagerOptions;
use tempfile::TempDir;
use wire::Wire;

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

    /// Stops the server and waits until the database is closed.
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

/// Ids that sort by `n`.
const fn id(n: u16) -> Uuid {
    let [hi, lo] = n.to_be_bytes();
    Uuid::from_bytes([hi, lo, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 1])
}

fn insert(c: &mut Client, n: u16, pad: usize) -> anyhow::Result<()> {
    let pad = "x".repeat(pad);
    let bytes = doc_with_id(id(n), &format!(r#"{{"n":{n},"pad":"{pad}"}}"#))?;
    c.insert("m", &DocumentRef::parse(&bytes)?)?;
    Ok(())
}

/// A model `m` with 32 documents of 512 KiB: more than the socket buffers
/// hold, so an unread stream stalls its executor.
fn big_model(server: &TestServer) -> anyhow::Result<()> {
    let mut c = server.client()?;
    c.create_model("m", None)?;
    for n in 1..=32 {
        insert(&mut c, n, 512 * 1024)?;
    }
    Ok(())
}

fn find_every_document<'a>(filter: &'a DocumentRef<'a>) -> FindRequest<'a> {
    FindRequest {
        model: "m",
        filter: *filter,
        projection: None,
        skip: 0,
        limit: None,
        reverse: false,
    }
}

/// Reads the rest of a stream and returns the `n` of every document, in order.
fn drain_ns(w: &mut Wire) -> anyhow::Result<(Vec<i64>, u64)> {
    let mut ns = Vec::new();
    loop {
        match w.recv()?.response()? {
            Response::Batch { docs, .. } => {
                for d in docs.docs() {
                    if let Some(Value::Int64(n)) = d?.root().get("n") {
                        ns.push(n);
                    }
                }
            }
            Response::Done { total } => return Ok((ns, total)),
            other => anyhow::bail!("{other:?}"),
        }
    }
}

#[test]
fn a_paused_stream_blocks_no_commit_and_keeps_its_snapshot() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    big_model(&server)?;
    let filter = json_doc("{}")?;
    let mut a = server.wire()?;
    a.send(
        1,
        &Request::Find(find_every_document(&DocumentRef::parse(&filter)?)),
    )?;
    // One batch proves the stream runs; `a` then stops reading, so its
    // executor stalls with the snapshot pinned.
    let mut first = Vec::new();
    match a.recv()?.response()? {
        Response::Batch { docs, .. } => {
            for d in docs.docs() {
                if let Some(Value::Int64(n)) = d?.root().get("n") {
                    first.push(n);
                }
            }
        }
        other => anyhow::bail!("{other:?}"),
    }

    // Another connection commits a transaction, quickly: the stream holds no
    // lock.
    let mut b = server.client()?;
    let start = Instant::now();
    b.begin()?;
    insert(&mut b, 500, 8)?;
    b.commit()?;
    insert(&mut b, 501, 8)?;
    ensure!(
        start.elapsed() < Duration::from_secs(2),
        "the commit waited for the stream: {:?}",
        start.elapsed()
    );
    ensure!(b.count("m", None)? == 34);

    // The rest of `a` still comes from its own snapshot: 32 documents, none
    // of `b`'s.
    let (rest, total) = drain_ns(&mut a)?;
    first.extend(rest);
    ensure!(total == 32, "total {total}");
    ensure!(first == (1..=32).collect::<Vec<i64>>(), "{first:?}");
    // The next statement of `a` is a new snapshot and sees both inserts.
    drop(a);
    ensure!(server.client()?.count("m", None)? == 34);
    Ok(())
}

#[test]
fn an_idle_read_does_not_wait_for_an_open_write_transaction() -> anyhow::Result<()> {
    // The default lock wait is 5 s, so a read that waited would be slow.
    let server = TestServer::start(|_| {})?;
    let mut a = server.client()?;
    a.create_model("m", None)?;
    insert(&mut a, 1, 8)?;
    a.begin()?;
    insert(&mut a, 2, 8)?;
    insert(&mut a, 3, 8)?;

    let mut b = server.client()?;
    let start = Instant::now();
    // The last committed state: `a`'s writes are not there.
    ensure!(b.count("m", None)? == 1);
    ensure!(b.find_by_id("m", id(1))?.is_some());
    ensure!(b.find_by_id("m", id(2))?.is_none());
    let mut models = b.list_models()?;
    ensure!(models.next_document()?.is_some() && models.next_document()?.is_none());
    drop(models);
    b.stats()?;
    let all = json_doc("{}")?;
    let filter = DocumentRef::parse(&all)?;
    let mut cursor = b.find(&find_every_document(&filter))?;
    let mut seen = 0;
    while cursor.next_document()?.is_some() {
        seen += 1;
    }
    drop(cursor);
    ensure!(seen == 1, "{seen}");
    ensure!(
        start.elapsed() < Duration::from_secs(2),
        "a read waited: {:?}",
        start.elapsed()
    );

    // Inside its transaction `a` sees its own writes.
    ensure!(a.count("m", None)? == 3);
    a.commit()?;
    ensure!(b.count("m", None)? == 3);
    Ok(())
}

#[test]
fn verify_runs_while_a_write_transaction_is_open() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut a = server.client()?;
    a.create_model("m", None)?;
    a.create_index("m", "by_n", &["n"], false)?;
    insert(&mut a, 1, 8)?;
    a.begin()?;
    for n in 2..=40 {
        insert(&mut a, n, 64)?;
    }

    let mut b = server.client()?;
    let start = Instant::now();
    // The committed file as of its snapshot: the model and its one document,
    // the staged ones are not part of it.
    let stats = b.verify()?;
    ensure!(matches!(stats.root().get("entries"), Some(Value::Int64(n)) if n >= 1));
    ensure!(start.elapsed() < Duration::from_secs(2), "verify waited");
    a.commit()?;
    b.verify()?;
    Ok(())
}

#[test]
fn a_stop_with_a_stream_in_flight_still_checkpoints() -> anyhow::Result<()> {
    // A short deadline: the stalled stream cannot finish by itself, so its
    // connection task is aborted, and its snapshot goes when the executor
    // notices the closed channel. The final checkpoint waits for that.
    let mut server = TestServer::start(|c| c.shutdown_deadline = Duration::from_millis(300))?;
    big_model(&server)?;
    let filter = json_doc("{}")?;
    let mut a = server.wire()?;
    a.send(
        1,
        &Request::Find(find_every_document(&DocumentRef::parse(&filter)?)),
    )?;
    ensure!(matches!(a.recv()?.response()?, Response::Batch { .. }));
    // A commit after the snapshot, so the checkpoint has pages to wait for.
    let mut b = server.client()?;
    insert(&mut b, 500, 8)?;

    let report = server.stop()?;
    ensure!(report.forced == 1, "{report:?}");
    ensure!(report.checkpointed && !report.poisoned, "{report:?}");
    drop(a);

    let db = Database::open(&server.path)?;
    ensure!(db.engine().pager().recovery_report().records == 0);
    let mut out = Vec::new();
    ensure!(db.find("m", id(500), &mut out)?, "a committed insert lost");
    db.verify()?;
    Ok(())
}

#[test]
fn a_stream_that_finishes_before_the_stop_leaves_nothing_pinned() -> anyhow::Result<()> {
    let mut server = TestServer::start(|_| {})?;
    big_model(&server)?;
    let filter = json_doc("{}")?;
    let mut a = server.wire()?;
    a.send(
        1,
        &Request::Find(find_every_document(&DocumentRef::parse(&filter)?)),
    )?;
    let (ns, total) = drain_ns(&mut a)?;
    ensure!(total == 32 && ns.len() == 32);
    let mut b = server.client()?;
    insert(&mut b, 500, 8)?;
    // An explicit checkpoint works: the finished stream dropped its snapshot.
    b.checkpoint()?;
    let report = server.stop()?;
    ensure!(report.forced == 0 && report.checkpointed, "{report:?}");
    Ok(())
}

#[test]
fn a_malformed_read_is_rejected_before_it_takes_a_snapshot() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut w = server.wire()?;
    w.send_frame(2, opcode::FIND_BY_ID, &[1, 2, 3])?;
    let reply = w.recv()?;
    ensure!(reply.response()?.error_code() == Some(ErrorCode::MalformedFrame));
    w.expect_closed()
}

// Step 10: snapshot age (ADR 0019).

/// Reads the rest of a stream up to its `Error` frame, and returns the code,
/// the retryable flag and the `txn_state` of that frame.
fn drain_to_error(w: &mut Wire) -> anyhow::Result<(Option<ErrorCode>, bool, TxnState)> {
    loop {
        match w.recv()?.response()? {
            Response::Batch { .. } => {}
            r @ Response::Error {
                retryable,
                txn_state,
                ..
            } => return Ok((r.error_code(), retryable, txn_state)),
            other => anyhow::bail!("the stream ended without an error: {other:?}"),
        }
    }
}

#[test]
fn a_stream_paused_past_the_snapshot_age_gets_snapshot_too_old() -> anyhow::Result<()> {
    let age = Duration::from_secs(1);
    let server = TestServer::start(|c| c.max_snapshot_age = age)?;
    big_model(&server)?;
    let filter = json_doc("{}")?;
    let mut a = server.wire()?;
    a.send(
        1,
        &Request::Find(find_every_document(&DocumentRef::parse(&filter)?)),
    )?;
    ensure!(matches!(a.recv()?.response()?, Response::Batch { .. }));

    // A commit after the snapshot, so a checkpoint has pages to wait for: the
    // stalled stream pins its snapshot and the checkpoint is refused.
    let mut b = server.client()?;
    insert(&mut b, 500, 8)?;
    ensure!(b.checkpoint().is_err(), "the snapshot should block it");

    // The client stays away longer than the age; the stream then finds the
    // limit at its next batch boundary.
    std::thread::sleep(age + Duration::from_millis(500));
    let (code, retryable, state) = drain_to_error(&mut a)?;
    ensure!(code == Some(ErrorCode::SnapshotTooOld), "{code:?}");
    ensure!(retryable && state == TxnState::None);

    // The snapshot is gone: the checkpoint works, and a new request on the
    // same connection takes a fresh snapshot and succeeds.
    b.checkpoint()?;
    a.send(
        2,
        &Request::FindById {
            model: "m",
            id: id(500),
        },
    )?;
    ensure!(matches!(a.recv()?.response()?, Response::Found(Some(_))));
    Ok(())
}

#[test]
fn a_read_only_transaction_stream_that_expires_midway_says_lost() -> anyhow::Result<()> {
    let age = Duration::from_secs(1);
    let server = TestServer::start(|c| c.max_snapshot_age = age)?;
    big_model(&server)?;
    let filter = json_doc("{}")?;
    let mut a = server.wire()?;
    a.send(1, &Request::BeginRead)?;
    ensure!(matches!(a.recv()?.response()?, Response::Ok));
    a.send(
        2,
        &Request::Find(find_every_document(&DocumentRef::parse(&filter)?)),
    )?;
    // The stream started inside the age, so its own batch check ends it.
    ensure!(matches!(a.recv()?.response()?, Response::Batch { .. }));

    std::thread::sleep(age + Duration::from_millis(500));
    let (code, retryable, state) = drain_to_error(&mut a)?;
    ensure!(code == Some(ErrorCode::SnapshotTooOld), "{code:?}");
    ensure!(retryable && state == TxnState::Lost, "{state:?}");
    Ok(())
}

#[test]
fn a_point_read_older_than_the_age_gets_snapshot_too_old() -> anyhow::Result<()> {
    // A zero age is over before any read can finish.
    let server = TestServer::start(|c| c.max_snapshot_age = Duration::ZERO)?;
    let mut c = server.client()?;
    c.create_model("m", None)?;
    let err = c.count("m", None).err().context("it should fail")?;
    ensure!(
        matches!(
            err,
            ClientError::Server {
                error_code: Some(ErrorCode::SnapshotTooOld),
                retryable: true,
                txn_state: TxnState::None,
                ..
            }
        ),
        "{err:?}"
    );
    // The client is still usable: the next read is a new request (and, with
    // this age, fails the same way).
    ensure!(c.ping().is_ok());
    Ok(())
}

#[test]
fn the_default_age_lets_the_same_read_succeed() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut c = server.client()?;
    c.create_model("m", None)?;
    ensure!(c.count("m", None)? == 0);
    Ok(())
}

#[test]
fn a_read_whose_hook_outlives_the_age_still_works_with_a_fresh_snapshot() -> anyhow::Result<()> {
    // The hook runs before the snapshot is taken, so its delay is not part of
    // the snapshot's age: the read succeeds.
    let age = Duration::from_millis(100);
    let server = TestServer::start(|c| {
        c.max_snapshot_age = age;
        c.fault = Some(FaultHook::on_read(move |_| std::thread::sleep(age * 2)));
    })?;
    let mut c = server.client()?;
    c.create_model("m", None)?;
    ensure!(c.count("m", None)? == 0);
    Ok(())
}
