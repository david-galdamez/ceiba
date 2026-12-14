//! Tests for `server` (phase 11, step 6): every non-streaming statement over
//! TCP with the typed client, the shared database lock, and the errors a
//! statement can meet. The server runs in process on a temporary database.

use std::net::SocketAddr;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use storage_engine_rs::catalog::Database;
use storage_engine_rs::client::{Client, ClientConfig, ClientError, WriteResult};
use storage_engine_rs::document::json::{JsonMode, parse_into_mode};
use storage_engine_rs::document::{DocumentBuilder, DocumentRef, Uuid, Value};
use storage_engine_rs::protocol::{ErrorCode, FindRequest, Request};
use storage_engine_rs::query::parse_json;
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

    fn client(&self) -> anyhow::Result<Client> {
        let config = ClientConfig {
            read_timeout: Some(Duration::from_secs(10)),
            ..ClientConfig::default()
        };
        Ok(Client::connect(self.addr()?, &config)?)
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
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.rt.block_on(handle.shutdown());
        }
    }
}

fn json_doc(text: &str) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    parse_json(text, &mut out)?;
    Ok(out)
}

/// `{"_id": id, ...text}`, like a client library that fills in `_id`.
fn doc_with_id(id: Uuid, text: &str) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("_id")?;
    b.uuid(id)?;
    parse_into_mode(text, &mut b, JsonMode::Extended)?;
    b.finish()?;
    Ok(out)
}

/// The code of a `Server` error, or a failure for anything else.
fn server_code<T: std::fmt::Debug>(r: Result<T, ClientError>) -> anyhow::Result<ErrorCode> {
    match r {
        Err(ClientError::Server {
            error_code: Some(code),
            ..
        }) => Ok(code),
        other => bail!("expected a server error, got {other:?}"),
    }
}

fn keys(info: &DocumentRef<'_>) -> Vec<String> {
    info.root().into_iter().map(|(k, _)| k.to_owned()).collect()
}

#[test]
fn every_statement_works_over_tcp() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut c = server.client()?;

    let schema = json_doc(r#"{"required":["n"],"properties":{"n":{"type":"int64"}}}"#)?;
    c.create_model("m", Some(&DocumentRef::parse(&schema)?))?;

    let id = Uuid::now_v7()?;
    let bytes = doc_with_id(id, r#"{"n":1,"tag":"a"}"#)?;
    ensure!(c.insert("m", &DocumentRef::parse(&bytes)?)? == id);
    ensure!(c.find_by_id("m", id)?.context("missing")?.as_bytes() == bytes);
    ensure!(c.find_by_id("m", Uuid::now_v7()?)?.is_none());

    let bytes2 = doc_with_id(id, r#"{"n":2,"tag":"b"}"#)?;
    c.replace("m", &DocumentRef::parse(&bytes2)?)?;
    ensure!(c.find_by_id("m", id)?.context("missing")?.as_bytes() == bytes2);

    let other = doc_with_id(Uuid::now_v7()?, r#"{"n":10,"tag":"c"}"#)?;
    c.insert("m", &DocumentRef::parse(&other)?)?;
    ensure!(c.count("m", None)? == 2);
    let all = json_doc("{}")?;
    let all = DocumentRef::parse(&all)?;
    ensure!(c.count("m", Some(&all))? == 2);
    let big = json_doc(r#"{"n":{"$gt":5}}"#)?;
    ensure!(c.count("m", Some(&DocumentRef::parse(&big)?))? == 1);

    let inc = json_doc(r#"{"$inc":{"n":1}}"#)?;
    let inc = DocumentRef::parse(&inc)?;
    let both = WriteResult {
        matched: 2,
        modified: 2,
    };
    ensure!(c.update_many("m", &all, &inc)? == both);
    let first = WriteResult {
        matched: 1,
        modified: 1,
    };
    ensure!(c.update_one("m", &all, &inc)? == first);

    c.create_index("m", "by_n", &["n"], false)?;
    let eq = json_doc(r#"{"n":3}"#)?;
    let find = FindRequest {
        model: "m",
        filter: DocumentRef::parse(&eq)?,
        projection: None,
        skip: 0,
        limit: None,
        reverse: false,
    };
    ensure!(c.explain(&find)?.contains("by_n"));
    c.drop_index("m", "by_n")?;
    ensure!(!c.explain(&find)?.contains("by_n"));

    for (info, expected) in [
        (
            keys(&c.checkpoint()?),
            ["wal_after", "wal_before"].as_slice(),
        ),
        (
            keys(&c.stats()?),
            ["evictions", "hits", "misses", "write_backs"].as_slice(),
        ),
        (
            keys(&c.verify()?),
            ["entries", "height", "node_pages", "overflow_pages"].as_slice(),
        ),
    ] {
        ensure!(info == expected, "{info:?}");
    }
    let verify = c.verify()?;
    ensure!(matches!(verify.root().get("height"), Some(Value::Int64(h)) if h >= 1));

    ensure!(c.delete_by_id("m", id)?);
    ensure!(!c.delete_by_id("m", id)?);
    ensure!(c.delete_many("m", &all)? == 1);
    ensure!(c.count("m", None)? == 0);
    c.drop_model("m")?;
    ensure!(server_code(c.count("m", None))? == ErrorCode::ModelNotFound);
    Ok(())
}

#[test]
fn insert_and_replace_need_a_uuid_id() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut c = server.client()?;
    c.create_model("m", None)?;

    let none = json_doc(r#"{"a":1}"#)?;
    let none = DocumentRef::parse(&none)?;
    let not_uuid = json_doc(r#"{"_id":"x","a":1}"#)?;
    let not_uuid = DocumentRef::parse(&not_uuid)?;
    for doc in [&none, &not_uuid] {
        ensure!(server_code(c.insert("m", doc))? == ErrorCode::MissingId);
        ensure!(server_code(c.replace("m", doc))? == ErrorCode::MissingId);
    }
    // The connection is still good and nothing was written.
    ensure!(c.count("m", None)? == 0);
    Ok(())
}

#[test]
fn statement_errors_carry_their_codes() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut c = server.client()?;

    let bogus = json_doc(r#"{"bogus":1}"#)?;
    ensure!(
        server_code(c.create_model("m", Some(&DocumentRef::parse(&bogus)?)))?
            == ErrorCode::InvalidSchema
    );
    ensure!(server_code(c.create_model("1bad", None))? == ErrorCode::InvalidName);
    c.create_model("m", None)?;
    ensure!(server_code(c.create_model("m", None))? == ErrorCode::ModelExists);
    ensure!(server_code(c.drop_model("nope"))? == ErrorCode::ModelNotFound);

    let schema = json_doc(r#"{"required":["n"]}"#)?;
    c.create_model("v", Some(&DocumentRef::parse(&schema)?))?;
    let id = Uuid::now_v7()?;
    let invalid = doc_with_id(id, "{}")?;
    ensure!(server_code(c.insert("v", &DocumentRef::parse(&invalid)?))? == ErrorCode::Validation);

    let ok = doc_with_id(id, r#"{"n":1}"#)?;
    let ok = DocumentRef::parse(&ok)?;
    c.insert("v", &ok)?;
    ensure!(server_code(c.insert("v", &ok))? == ErrorCode::DuplicateId);
    ensure!(server_code(c.insert("nope", &ok))? == ErrorCode::ModelNotFound);
    let ghost = doc_with_id(Uuid::now_v7()?, r#"{"n":1}"#)?;
    ensure!(server_code(c.replace("v", &DocumentRef::parse(&ghost)?))? == ErrorCode::NotFound);

    let bad_filter = json_doc(r#"{"n":{"$bogus":1}}"#)?;
    let bad_filter = DocumentRef::parse(&bad_filter)?;
    ensure!(server_code(c.count("v", Some(&bad_filter)))? == ErrorCode::InvalidFilter);
    let all = json_doc("{}")?;
    let all = DocumentRef::parse(&all)?;
    let bad_update = json_doc(r#"{"$bogus":{"n":1}}"#)?;
    ensure!(
        server_code(c.update_many("v", &all, &DocumentRef::parse(&bad_update)?))?
            == ErrorCode::InvalidUpdate
    );
    let id_update = json_doc(r#"{"$set":{"_id":1}}"#)?;
    ensure!(
        server_code(c.update_one("v", &all, &DocumentRef::parse(&id_update)?))?
            == ErrorCode::ImmutableId
    );

    // An update that breaks the schema is rejected and changes nothing.
    let unset = json_doc(r#"{"$unset":{"n":1}}"#)?;
    ensure!(
        server_code(c.update_many("v", &all, &DocumentRef::parse(&unset)?))?
            == ErrorCode::Validation
    );
    ensure!(c.find_by_id("v", id)?.context("gone")?.as_bytes() == ok.as_bytes());

    // Indexes.
    ensure!(server_code(c.create_index("v", "i", &[], false))? == ErrorCode::InvalidIndex);
    ensure!(server_code(c.create_index("nope", "i", &["n"], false))? == ErrorCode::ModelNotFound);
    c.create_index("v", "u", &["n"], true)?;
    ensure!(server_code(c.create_index("v", "u", &["n"], true))? == ErrorCode::IndexExists);
    ensure!(server_code(c.drop_index("v", "nope"))? == ErrorCode::IndexNotFound);
    let dup = doc_with_id(Uuid::now_v7()?, r#"{"n":1}"#)?;
    ensure!(server_code(c.insert("v", &DocumentRef::parse(&dup)?))? == ErrorCode::DuplicateKey);
    ensure!(c.count("v", None)? == 1);
    c.verify()?;
    Ok(())
}

#[test]
fn streaming_and_transaction_requests_are_not_served_yet() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut c = server.client()?;
    // Steps 7 and 8 serve these; until then they are an `Internal` error and
    // the connection stays open.
    for request in [Request::ListModels, Request::Begin, Request::Commit] {
        ensure!(server_code(c.call(&request))? == ErrorCode::Internal);
    }
    c.ping()?;
    Ok(())
}

#[test]
fn two_clients_read_each_others_writes() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut a = server.client()?;
    let mut b = server.client()?;
    a.create_model("shared", None)?;

    let ida = Uuid::now_v7()?;
    let da = doc_with_id(ida, r#"{"from":"a"}"#)?;
    a.insert("shared", &DocumentRef::parse(&da)?)?;
    ensure!(
        b.find_by_id("shared", ida)?
            .context("b misses a")?
            .as_bytes()
            == da
    );

    let idb = Uuid::now_v7()?;
    let db = doc_with_id(idb, r#"{"from":"b"}"#)?;
    b.insert("shared", &DocumentRef::parse(&db)?)?;
    ensure!(
        a.find_by_id("shared", idb)?
            .context("a misses b")?
            .as_bytes()
            == db
    );
    ensure!(a.count("shared", None)? == 2 && b.count("shared", None)? == 2);

    a.drop_model("shared")?;
    ensure!(server_code(b.count("shared", None))? == ErrorCode::ModelNotFound);
    Ok(())
}

#[test]
fn concurrent_writers_and_readers_serialise() -> anyhow::Result<()> {
    const WRITERS: u64 = 4;
    const PER_WRITER: u64 = 25;
    let server = TestServer::start(|_| {})?;
    server.client()?.create_model("m", None)?;

    let addr = server.addr()?;
    let mut threads = Vec::new();
    for _ in 0..WRITERS {
        threads.push(thread::spawn(move || -> anyhow::Result<()> {
            let mut c = Client::connect(addr, &ClientConfig::default())?;
            let mut last = 0;
            for _ in 0..PER_WRITER {
                let bytes = doc_with_id(Uuid::now_v7()?, r#"{"x":1}"#)?;
                c.insert("m", &DocumentRef::parse(&bytes)?)?;
                // A count never goes backwards and sees this client's own write.
                let n = c.count("m", None)?;
                ensure!(n >= last && n >= 1, "count went from {last} to {n}");
                last = n;
            }
            Ok(())
        }));
    }
    for t in threads {
        t.join()
            .map_err(|_| anyhow::anyhow!("a client panicked"))??;
    }
    let mut c = server.client()?;
    ensure!(c.count("m", None)? == WRITERS * PER_WRITER);
    c.verify()?;
    Ok(())
}

#[test]
fn a_statement_waits_for_the_lock_and_runs_after_it() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut setup = server.client()?;
    setup.create_model("m", None)?;

    let guard = server.hold_lock()?;
    let addr = server.addr()?;
    let (tx, rx) = mpsc::channel();
    let writer = thread::spawn(move || -> anyhow::Result<()> {
        let mut c = Client::connect(addr, &ClientConfig::default())?;
        let bytes = doc_with_id(Uuid::now_v7()?, "{}")?;
        c.insert("m", &DocumentRef::parse(&bytes)?)?;
        Ok(tx.send(())?)
    });
    // While the lock is held the insert cannot complete.
    ensure!(
        rx.recv_timeout(Duration::from_millis(200)).is_err(),
        "the insert finished while the lock was held"
    );
    drop(guard);
    rx.recv_timeout(Duration::from_secs(10))
        .context("the insert did not finish after the lock was released")?;
    writer
        .join()
        .map_err(|_| anyhow::anyhow!("writer panicked"))??;
    ensure!(setup.count("m", None)? == 1);
    Ok(())
}

#[test]
fn a_long_wait_for_the_lock_is_a_retryable_error() -> anyhow::Result<()> {
    let server = TestServer::start(|c| c.lock_wait = Duration::from_millis(50))?;
    let mut c = server.client()?;
    c.create_model("m", None)?;

    let guard = server.hold_lock()?;
    match c.count("m", None) {
        Err(ClientError::Server {
            error_code: Some(ErrorCode::LockTimeout),
            retryable: true,
            ..
        }) => {}
        other => bail!("expected a retryable LockTimeout, got {other:?}"),
    }
    // Pings do not need the database, so the connection answers meanwhile.
    c.ping()?;
    drop(guard);
    ensure!(c.count("m", None)? == 0);
    Ok(())
}
