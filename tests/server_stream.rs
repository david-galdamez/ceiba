//! Tests for `server` (phase 11, step 7): streamed replies over TCP (`Find`,
//! `Aggregate`, `ListModels`, `ListIndexes`), backpressure and the lock, and
//! the fatal handling of a panic in a statement. The server runs in process on
//! a temporary database; small batches (`batch_target`) force many frames
//! without much data, and a few tests use megabytes to fill the socket buffers.

#[path = "support/wire.rs"]
mod wire;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use storage_engine_rs::catalog::Database;
use storage_engine_rs::client::{Client, ClientConfig, ClientError};
use storage_engine_rs::document::json::{JsonMode, parse_into_mode};
use storage_engine_rs::document::{DocumentBuilder, DocumentRef, Uuid, Value};
use storage_engine_rs::protocol::{ErrorCode, FindRequest, Request, Response, opcode};
use storage_engine_rs::query::{parse_json, parse_pipeline};
use storage_engine_rs::server::{FaultHook, Server, ServerConfig, ServerHandle, ShutdownReport};
use storage_engine_rs::storage::btree::BTree;
use storage_engine_rs::storage::pager::disk::PagerOptions;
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

    /// Takes the database lock until the guard is dropped.
    fn hold_lock(&self) -> anyhow::Result<tokio::sync::OwnedMutexGuard<Database>> {
        let db = self
            .handle
            .as_ref()
            .and_then(ServerHandle::database)
            .context("the server has stopped")?;
        Ok(self.rt.block_on(db.lock_owned()))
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

/// Ids that sort by `n`, so the scan order is the insertion order.
const fn id(n: u16) -> Uuid {
    let [hi, lo] = n.to_be_bytes();
    Uuid::from_bytes([hi, lo, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 1])
}

/// A model `m` with documents `{n, pad}` for `n` in `1..=count`.
fn fill(c: &mut Client, count: u16, pad: usize) -> anyhow::Result<()> {
    c.create_model("m", None)?;
    let pad = "x".repeat(pad);
    for n in 1..=count {
        let bytes = doc_with_id(id(n), &format!(r#"{{"n":{n},"pad":"{pad}"}}"#))?;
        c.insert("m", &DocumentRef::parse(&bytes)?)?;
    }
    Ok(())
}

fn server_code<T: std::fmt::Debug>(r: Result<T, ClientError>) -> anyhow::Result<ErrorCode> {
    match r {
        Err(ClientError::Server {
            error_code: Some(code),
            ..
        }) => Ok(code),
        other => bail!("expected a server error, got {other:?}"),
    }
}

/// Reads the whole reply of a stream from a raw connection: the batches
/// (`MORE` flag and documents) and the last frame.
/// The batches of a stream: the `MORE` flag and the documents of each.
type Batches = Vec<(bool, Vec<Vec<u8>>)>;

fn read_stream(w: &mut Wire) -> anyhow::Result<(Batches, wire::Frame)> {
    let mut batches = Vec::new();
    loop {
        let frame = w.recv()?;
        let Response::Batch { more, docs } = frame.response()? else {
            return Ok((batches, frame));
        };
        let docs = docs
            .docs()
            .map(|d| d.map(|d| d.as_bytes().to_vec()))
            .collect::<Result<Vec<_>, _>>()?;
        batches.push((more, docs));
    }
}

#[test]
fn a_result_larger_than_a_batch_arrives_complete_and_in_order() -> anyhow::Result<()> {
    let server = TestServer::start(|c| c.batch_target = 512)?;
    let mut c = server.client()?;
    ensure!(
        c.batch_target() == 512,
        "HelloOk announces the batch target"
    );
    fill(&mut c, 300, 40)?;

    // The raw frames: several batches, MORE on all but the last, then Done.
    let filter = json_doc("{}")?;
    let mut w = server.wire()?;
    w.send(
        7,
        &Request::Find(FindRequest {
            model: "m",
            filter: DocumentRef::parse(&filter)?,
            projection: None,
            skip: 0,
            limit: None,
            reverse: false,
        }),
    )?;
    let (batches, last) = read_stream(&mut w)?;
    ensure!(batches.len() > 10, "{} batches", batches.len());
    ensure!(last.header.request_id == 7);
    ensure!(matches!(last.response()?, Response::Done { total: 300 }));
    let (init, end) = batches.split_at(batches.len().saturating_sub(1));
    ensure!(init.iter().all(|(more, docs)| *more && !docs.is_empty()));
    ensure!(end.iter().all(|(more, docs)| !*more && !docs.is_empty()));
    // The connection serves the next request.
    w.send(8, &Request::Ping)?;
    ensure!(matches!(w.recv()?.response()?, Response::Pong));

    // The typed cursor sees the same documents, in `_id` order.
    let request = FindRequest {
        model: "m",
        filter: DocumentRef::parse(&filter)?,
        projection: None,
        skip: 0,
        limit: None,
        reverse: false,
    };
    let mut cursor = c.find(&request)?;
    let mut seen = 0u16;
    while let Some(doc) = cursor.next_document()? {
        seen = seen.checked_add(1).context("count")?;
        ensure!(doc.id() == Some(id(seen)), "document {seen} out of order");
        ensure!(matches!(doc.root().get("n"), Some(Value::Int64(n)) if n == i64::from(seen)));
    }
    drop(cursor);
    ensure!(seen == 300);
    // A drained cursor leaves the connection usable.
    c.ping()?;
    Ok(())
}

#[test]
fn skip_limit_and_reverse_stop_the_scan_early() -> anyhow::Result<()> {
    let server = TestServer::start(|c| c.batch_target = 512)?;
    let mut c = server.client()?;
    fill(&mut c, 50, 40)?;
    let filter = json_doc("{}")?;
    let base = FindRequest {
        model: "m",
        filter: DocumentRef::parse(&filter)?,
        projection: None,
        skip: 0,
        limit: None,
        reverse: false,
    };
    let ids = |c: &mut Client, request: &FindRequest<'_>| -> anyhow::Result<Vec<Uuid>> {
        let mut cursor = c.find(request)?;
        let mut ids = Vec::new();
        while let Some(doc) = cursor.next_document()? {
            ids.push(doc.id().context("no _id")?);
        }
        Ok(ids)
    };
    let limited = FindRequest {
        limit: Some(5),
        ..base
    };
    ensure!(ids(&mut c, &limited)? == (1..=5).map(id).collect::<Vec<_>>());
    let paged = FindRequest {
        skip: 10,
        limit: Some(3),
        ..base
    };
    ensure!(ids(&mut c, &paged)? == (11..=13).map(id).collect::<Vec<_>>());
    let last = FindRequest {
        reverse: true,
        limit: Some(2),
        ..base
    };
    ensure!(ids(&mut c, &last)? == [id(50), id(49)]);
    let none = FindRequest {
        limit: Some(0),
        ..base
    };
    ensure!(ids(&mut c, &none)?.is_empty());
    // The projection applies to every streamed document.
    let projection = json_doc(r#"{"n":1,"_id":0}"#)?;
    let projected = FindRequest {
        projection: Some(DocumentRef::parse(&projection)?),
        limit: Some(1),
        ..base
    };
    let mut cursor = c.find(&projected)?;
    let doc = cursor.next_document()?.context("no document")?;
    ensure!(doc.root().len() == 1 && doc.root().get("n").is_some());
    drop(cursor);
    Ok(())
}

#[test]
fn an_empty_result_is_just_done() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut c = server.client()?;
    c.create_model("m", None)?;
    let filter = json_doc("{}")?;
    let request = FindRequest {
        model: "m",
        filter: DocumentRef::parse(&filter)?,
        projection: None,
        skip: 0,
        limit: None,
        reverse: false,
    };
    // On the wire: no Batch frame at all.
    let mut w = server.wire()?;
    w.send(3, &Request::Find(request))?;
    let first = w.recv()?;
    ensure!(matches!(first.response()?, Response::Done { total: 0 }));
    w.send(4, &Request::ListModels)?;
    let (batches, last) = read_stream(&mut w)?;
    ensure!(batches.len() == 1 && matches!(last.response()?, Response::Done { total: 1 }));

    // With the cursor: no document.
    let mut cursor = c.find(&request)?;
    ensure!(cursor.next_document()?.is_none());
    ensure!(cursor.next_document()?.is_none(), "stays at the end");
    drop(cursor);
    c.ping()?;
    Ok(())
}

#[test]
fn an_error_in_the_middle_of_a_stream_arrives_after_the_earlier_batches() -> anyhow::Result<()> {
    let server = TestServer::start(|c| c.batch_target = 512)?;
    let mut c = server.client()?;
    fill(&mut c, 60, 40)?;
    // A value that is not a document, after every real one in `_id` order.
    plant_junk(&mut *server.hold_lock()?)?;
    let filter = json_doc("{}")?;
    let request = FindRequest {
        model: "m",
        filter: DocumentRef::parse(&filter)?,
        projection: None,
        skip: 0,
        limit: None,
        reverse: false,
    };

    let mut w = server.wire()?;
    w.send(5, &Request::Find(request))?;
    let (batches, last) = read_stream(&mut w)?;
    ensure!(batches.len() > 3);
    // The failure was not known yet: every batch before it says "more".
    ensure!(batches.iter().all(|(more, _)| *more));
    let sent: usize = batches.iter().map(|(_, docs)| docs.len()).sum();
    ensure!(sent == 60, "{sent} documents before the error");
    ensure!(matches!(last.response()?, Response::Error { .. }));
    w.send(6, &Request::Ping)?;
    ensure!(matches!(w.recv()?.response()?, Response::Pong));

    // The cursor returns the 60 documents, then the error, and stays usable.
    let mut cursor = c.find(&request)?;
    let mut seen = 0;
    let failure = loop {
        match cursor.next_document() {
            Ok(Some(_)) => seen += 1,
            Ok(None) => bail!("the stream ended without the error"),
            Err(e) => break e,
        }
    };
    drop(cursor);
    ensure!(seen == 60);
    ensure!(matches!(failure, ClientError::Server { .. }), "{failure:?}");
    c.ping()?;
    // The failed statement released the lock: a counting scan reads keys only
    // and does not meet the bad value.
    let mut other = server.client()?;
    ensure!(other.count("m", None)? == 61);
    Ok(())
}

/// Puts a value that is not a document in model `m`, after every real one in
/// `_id` order (behind the catalog's back, like a corrupt page).
fn plant_junk(db: &mut Database) -> anyhow::Result<()> {
    let mut root = None;
    db.models(|_, d| {
        root = Some(d.root);
        Ok(())
    })?;
    let raw = db.engine_mut().pager_mut();
    let tree = BTree::open(raw, root.context("no model")?)?;
    tree.put(raw, id(1000).as_bytes(), b"junk")?;
    Ok(())
}

/// A model `m` with `count` documents of `pad` bytes: more than the socket
/// buffers hold, so an unread stream stalls the executor.
fn big_model(server: &TestServer) -> anyhow::Result<()> {
    let mut c = server.client()?;
    fill(&mut c, 32, 512 * 1024)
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

#[test]
fn a_slow_reader_gets_the_full_result() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    big_model(&server)?;
    let mut c = server.client()?;
    let filter = json_doc("{}")?;
    let filter = DocumentRef::parse(&filter)?;
    let mut cursor = c.find(&find_every_document(&filter))?;
    let mut seen = 0u16;
    while let Some(doc) = cursor.next_document()? {
        seen = seen.checked_add(1).context("count")?;
        ensure!(doc.id() == Some(id(seen)));
        ensure!(matches!(doc.root().get("pad"), Some(Value::String(p)) if p.len() == 512 * 1024));
        if seen == 1 {
            // The executor fills the socket buffers and the channel, then
            // waits. Nothing is lost while the reader is away.
            std::thread::sleep(Duration::from_millis(300));
        }
    }
    ensure!(seen == 32);
    Ok(())
}

#[test]
fn a_client_that_disconnects_mid_stream_releases_its_snapshot() -> anyhow::Result<()> {
    let server = TestServer::start(|c| c.lock_wait = Duration::from_millis(500))?;
    big_model(&server)?;
    let filter = json_doc("{}")?;
    let mut a = server.wire()?;
    a.send(
        1,
        &Request::Find(find_every_document(&DocumentRef::parse(&filter)?)),
    )?;
    // The first frame proves the stream runs. `a` reads nothing more, so the
    // executor stalls on a full channel. It holds a snapshot, not the lock:
    // a second client reads and writes freely (ADR 0019).
    ensure!(matches!(a.recv()?.response()?, Response::Batch { .. }));
    let mut b = server.client()?;
    ensure!(b.count("m", None)? == 32);
    let extra = doc_with_id(id(500), r#"{"n":500,"pad":""}"#)?;
    b.insert("m", &DocumentRef::parse(&extra)?)?;
    // The stalled stream pins its snapshot, behind the commit above, so an
    // explicit checkpoint is busy (reported as the retryable `LockTimeout`
    // until step 11 adds its own code).
    ensure!(server_code(b.checkpoint().map(drop))? == ErrorCode::LockTimeout);

    // `a` goes away with data unread. The write fails, the receiver is
    // dropped, the scan breaks and the snapshot is released.
    drop(a);
    let start = Instant::now();
    loop {
        match b.checkpoint() {
            Ok(_) => break,
            Err(ClientError::Server {
                error_code: Some(ErrorCode::LockTimeout),
                ..
            }) if start.elapsed() < Duration::from_secs(15) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => bail!("{e:?}"),
        }
    }
    ensure!(b.count("m", None)? == 33);
    Ok(())
}

#[test]
fn a_reader_that_stalls_is_cut_by_the_write_timeout() -> anyhow::Result<()> {
    let server = TestServer::start(|c| c.write_timeout = Duration::from_millis(300))?;
    big_model(&server)?;
    let filter = json_doc("{}")?;
    let mut a = server.wire()?;
    a.send(
        1,
        &Request::Find(find_every_document(&DocumentRef::parse(&filter)?)),
    )?;
    ensure!(matches!(a.recv()?.response()?, Response::Batch { .. }));
    // `a` stays connected and silent. The write times out, the receiver is
    // dropped and the stream ends: a checkpoint, which needs every snapshot
    // gone, succeeds once that has happened.
    let mut b = server.client()?;
    ensure!(b.count("m", None)? == 32);
    let extra = doc_with_id(id(500), r#"{"n":500,"pad":""}"#)?;
    b.insert("m", &DocumentRef::parse(&extra)?)?;
    let start = Instant::now();
    loop {
        match b.checkpoint() {
            Ok(_) => break,
            Err(ClientError::Server {
                error_code: Some(ErrorCode::LockTimeout),
                ..
            }) if start.elapsed() < Duration::from_secs(15) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => bail!("{e:?}"),
        }
    }
    drop(a);
    Ok(())
}

#[test]
fn a_cursor_dropped_early_closes_the_connection_and_frees_the_lock() -> anyhow::Result<()> {
    let server = TestServer::start(|c| c.batch_target = 512)?;
    let mut c = server.client()?;
    fill(&mut c, 200, 40)?;
    let filter = json_doc("{}")?;
    let filter = DocumentRef::parse(&filter)?;
    let mut cursor = c.find(&find_every_document(&filter))?;
    ensure!(cursor.next_document()?.is_some());
    drop(cursor);
    // The rest of the stream was not read, so the socket cannot be reused.
    ensure!(matches!(c.ping(), Err(ClientError::ConnectionClosed)));
    ensure!(matches!(
        c.count("m", None),
        Err(ClientError::ConnectionClosed)
    ));
    // The server noticed: the lock is free for another connection.
    let mut other = server.client()?;
    ensure!(other.count("m", None)? == 200);
    Ok(())
}

#[test]
fn list_models_and_list_indexes_have_fixed_shapes() -> anyhow::Result<()> {
    let server = TestServer::start(|c| c.batch_target = 64)?;
    let mut c = server.client()?;
    let schema = json_doc(r#"{"required":["a"],"properties":{"a":{"type":"int64"}}}"#)?;
    c.create_model("b_model", Some(&DocumentRef::parse(&schema)?))?;
    c.create_model("a_model", None)?;

    let mut cursor = c.list_models()?;
    let first = cursor.next_document()?.context("first")?;
    ensure!(first.root().len() == 1);
    ensure!(matches!(
        first.root().get("name"),
        Some(Value::String("a_model"))
    ));
    let second = cursor.next_document()?.context("second")?;
    ensure!(second.root().len() == 2);
    ensure!(matches!(
        second.root().get("name"),
        Some(Value::String("b_model"))
    ));
    let Some(Value::Object(stored)) = second.root().get("schema") else {
        bail!("no schema");
    };
    ensure!(stored.get("required").is_some());
    ensure!(cursor.next_document()?.is_none());
    drop(cursor);

    c.create_index("a_model", "by_a", &["a"], false)?;
    c.create_index("a_model", "by_ab", &["a", "b.c"], true)?;
    let mut cursor = c.list_indexes("a_model")?;
    let mut shapes = Vec::new();
    while let Some(doc) = cursor.next_document()? {
        let root = doc.root();
        ensure!(root.len() == 3);
        let (Some(Value::String(name)), Some(Value::Array(fields)), Some(Value::Bool(unique))) =
            (root.get("name"), root.get("fields"), root.get("unique"))
        else {
            bail!("wrong shape");
        };
        let fields = fields
            .into_iter()
            .map(|f| match f {
                Value::String(s) => Ok(s.to_owned()),
                other => bail!("{other:?}"),
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        shapes.push((name.to_owned(), fields, unique));
    }
    drop(cursor);
    ensure!(
        shapes
            == [
                ("by_a".to_owned(), vec!["a".to_owned()], false),
                (
                    "by_ab".to_owned(),
                    vec!["a".to_owned(), "b.c".to_owned()],
                    true
                ),
            ],
        "{shapes:?}"
    );

    // No index: no document. Unknown model: the error comes from the call.
    c.create_model("plain", None)?;
    ensure!(c.list_indexes("plain")?.next_document()?.is_none());
    ensure!(server_code(c.list_indexes("nope").map(drop))? == ErrorCode::ModelNotFound);
    c.ping()?;
    Ok(())
}

#[test]
fn aggregate_streams_the_output_and_explains() -> anyhow::Result<()> {
    let server = TestServer::start(|c| c.batch_target = 64)?;
    let mut c = server.client()?;
    fill(&mut c, 10, 4)?;
    let pipeline = |text: &str| -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        parse_pipeline(text, &mut out)?;
        Ok(out)
    };

    let sorted = pipeline(
        r#"[{"$match":{"n":{"$gt":3}}},{"$sort":{"n":-1}},{"$project":{"n":1,"_id":0}}]"#,
    )?;
    let mut cursor = c.aggregate("m", &DocumentRef::parse(&sorted)?)?;
    let mut ns = Vec::new();
    while let Some(doc) = cursor.next_document()? {
        let Some(Value::Int64(n)) = doc.root().get("n") else {
            bail!("no n");
        };
        ns.push(n);
    }
    drop(cursor);
    ensure!(ns == [10, 9, 8, 7, 6, 5, 4], "{ns:?}");

    let count = pipeline(r#"[{"$count":"total"}]"#)?;
    let mut cursor = c.aggregate("m", &DocumentRef::parse(&count)?)?;
    let doc = cursor.next_document()?.context("no count")?;
    ensure!(matches!(doc.root().get("total"), Some(Value::Int64(10))));
    ensure!(cursor.next_document()?.is_none());
    drop(cursor);

    let plan = c.explain_aggregate("m", &DocumentRef::parse(&sorted)?)?;
    ensure!(!plan.is_empty());
    c.ping()?;

    // A pipeline the server rejects is a plain `Error`, before any document.
    let bad = pipeline(r#"[{"$nope":1}]"#)?;
    ensure!(
        server_code(c.aggregate("m", &DocumentRef::parse(&bad)?).map(drop))?
            == ErrorCode::InvalidPipeline
    );
    let missing = DocumentRef::parse(&sorted)?;
    ensure!(server_code(c.aggregate("nope", &missing).map(drop))? == ErrorCode::ModelNotFound);
    c.ping()?;
    Ok(())
}

#[test]
fn a_panic_in_a_statement_poisons_the_server_and_commits_nothing() -> anyhow::Result<()> {
    let ghost = id(900);
    let ghost_doc = doc_with_id(ghost, r#"{"n":900}"#)?;
    // Armed after the setup inserts, so only the probe panics.
    let armed = Arc::new(AtomicBool::new(false));
    let hook_armed = Arc::clone(&armed);
    let mut server = TestServer::start(move |c| {
        c.fault = Some(FaultHook::new(move |op, db| {
            if op != opcode::INSERT || !hook_armed.load(Ordering::SeqCst) {
                return;
            }
            // Stage a write that is never committed, then panic: the pager
            // holds a half-finished transaction in memory. `resume_unwind`
            // panics without printing a message.
            if db.begin().is_ok() && db.insert("m", ghost, &ghost_doc).is_ok() {
                std::panic::resume_unwind(Box::new("injected panic"));
            }
        }));
    })?;
    let mut c = server.client()?;
    let mut bystander = server.client()?;
    fill(&mut c, 3, 8)?;
    bystander.ping()?;
    armed.store(true, Ordering::SeqCst);

    // The statement that panics gets `Poisoned`, and its connection closes.
    let mut w = server.wire()?;
    let probe = doc_with_id(id(901), r#"{"n":901}"#)?;
    w.send(
        21,
        &Request::Insert {
            model: "m",
            doc: DocumentRef::parse(&probe)?,
        },
    )?;
    let reply = w.recv()?;
    ensure!(reply.header.request_id == 21);
    ensure!(reply.response()?.error_code() == Some(ErrorCode::Poisoned));
    w.expect_closed()?;
    // Another connection: `Poisoned`, or already closed by the shutdown.
    match bystander.ping() {
        Ok(()) => bail!("a poisoned server answered"),
        Err(
            ClientError::Server {
                error_code: Some(ErrorCode::Poisoned),
                ..
            }
            | ClientError::ConnectionClosed
            | ClientError::Io(_),
        ) => {}
        Err(e) => bail!("{e:?}"),
    }

    // The server stopped itself: wait for the final drop of the database.
    let report = server.stop()?;
    ensure!(report.poisoned && !report.checkpointed, "{report:?}");
    let db = Database::open(&server.path)?;
    let mut out = Vec::new();
    for n in 1..=3 {
        out.clear();
        ensure!(
            db.find("m", id(n), &mut out)?,
            "committed document {n} lost"
        );
    }
    out.clear();
    ensure!(
        !db.find("m", ghost, &mut out)?,
        "the staged write reached the file"
    );
    db.verify()?;
    Ok(())
}

#[test]
fn a_panic_during_a_stream_ends_it_with_poisoned() -> anyhow::Result<()> {
    let server = TestServer::start(|c| {
        // `ListModels` of an idle session runs on a snapshot, so this is the
        // hook of the read path.
        c.fault = Some(FaultHook::on_read(|op| {
            if op == opcode::LIST_MODELS {
                std::panic::resume_unwind(Box::new("injected panic"));
            }
        }));
    })?;
    let mut c = server.client()?;
    c.create_model("m", None)?;
    let failure = c.list_models().map(drop);
    ensure!(server_code(failure)? == ErrorCode::Poisoned);
    Ok(())
}

#[test]
fn a_malformed_stream_request_is_rejected_and_closes_the_connection() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut w = server.wire()?;
    w.send_frame(2, opcode::FIND, &[1, 2, 3])?;
    let reply = w.recv()?;
    ensure!(reply.response()?.error_code() == Some(ErrorCode::MalformedFrame));
    w.expect_closed()
}
