//! Tests for `server` (phase 12, step 11): read-only transactions over TCP
//! (ADR 0019). `BeginRead` holds one snapshot for the connection, so reads and
//! streams see a stable view across requests, with no database lock. Writes
//! and DDL get `ReadOnlyTransaction` (408), an explicit `Checkpoint` gets
//! `CheckpointBusy` (409) while the snapshot lives, and the idle timeout, the
//! snapshot age, `Commit`, `Abort` and a disconnect all release it. Ordering
//! waits on conditions; the two age tests sleep past a short limit.

use std::net::SocketAddr;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use storage_engine_rs::catalog::Database;
use storage_engine_rs::client::{Client, ClientConfig, ClientError};
use storage_engine_rs::document::json::{JsonMode, parse_into_mode};
use storage_engine_rs::document::{DocumentBuilder, DocumentRef, Uuid};
use storage_engine_rs::protocol::{ErrorCode, FindRequest, TxnState};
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

    fn client(&self) -> anyhow::Result<Client> {
        let addr = self.handle.as_ref().context("stopped")?.addr();
        let config = ClientConfig {
            read_timeout: Some(Duration::from_secs(20)),
            ..ClientConfig::default()
        };
        Ok(Client::connect(addr, &config)?)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            drop(self.rt.block_on(handle.shutdown()));
        }
    }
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

fn insert(c: &mut Client, n: i64) -> anyhow::Result<Uuid> {
    let id = Uuid::now_v7()?;
    let bytes = doc_with_id(id, &format!(r#"{{"n":{n}}}"#))?;
    Ok(c.insert("m", &DocumentRef::parse(&bytes)?)?)
}

/// A model `m` with one document, from a fresh connection.
fn seed(server: &TestServer) -> anyhow::Result<(Client, Uuid)> {
    let mut c = server.client()?;
    c.create_model("m", None)?;
    let id = insert(&mut c, 1)?;
    Ok((c, id))
}

/// Everything of a `Server` error that these tests check.
#[derive(Debug, PartialEq, Eq)]
struct Failed {
    code: ErrorCode,
    retryable: bool,
    state: TxnState,
}

fn failure<T: std::fmt::Debug>(r: Result<T, ClientError>) -> anyhow::Result<Failed> {
    match r {
        Err(ClientError::Server {
            error_code: Some(code),
            retryable,
            txn_state,
            ..
        }) => Ok(Failed {
            code,
            retryable,
            state: txn_state,
        }),
        Err(other) => bail!("expected a server error, got {other:?}"),
        Ok(v) => bail!("expected a server error, got {v:?}"),
    }
}

/// The number of documents a `Find` with `filter` streams.
fn stream_all(c: &mut Client, filter: DocumentRef<'_>) -> Result<usize, ClientError> {
    let mut cursor = c.find(&FindRequest {
        model: "m",
        filter,
        projection: None,
        skip: 0,
        limit: None,
        reverse: false,
    })?;
    let mut seen = 0;
    while cursor.next_document()?.is_some() {
        seen = usize::saturating_add(seen, 1);
    }
    Ok(seen)
}

/// The number of documents a `Find` of everything streams.
fn find_all(c: &mut Client) -> anyhow::Result<usize> {
    let mut all = Vec::new();
    parse_json("{}", &mut all)?;
    Ok(stream_all(c, DocumentRef::parse(&all)?)?)
}

/// Retries a checkpoint until it works: it fails while a snapshot lives.
fn wait_for_checkpoint(c: &mut Client) -> anyhow::Result<()> {
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(10))
        .context("deadline")?;
    loop {
        match c.checkpoint() {
            Ok(_) => return Ok(()),
            Err(ClientError::Server {
                error_code: Some(ErrorCode::CheckpointBusy),
                ..
            }) => {}
            Err(e) => return Err(e.into()),
        }
        ensure!(Instant::now() < deadline, "the snapshot was never released");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_read_only_transaction_sees_a_stable_view() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let (mut b, first) = seed(&server)?;
    for end_with_commit in [false, true] {
        let mut a = server.client()?;
        let before = usize::try_from(a.count("m", None)?)?;
        a.begin_read()?;
        let second = insert(&mut b, 2)?;
        insert(&mut b, 3)?;
        // Two commits by another connection are invisible, request after
        // request, to a point read, a count and a stream.
        for _ in 0..2 {
            ensure!(usize::try_from(a.count("m", None)?)? == before);
            ensure!(a.find_by_id("m", first)?.is_some());
            ensure!(a.find_by_id("m", second)?.is_none());
            ensure!(find_all(&mut a)? == before);
        }
        if end_with_commit {
            a.commit()?;
        } else {
            a.abort()?;
        }
        // A new read sees them.
        ensure!(usize::try_from(a.count("m", None)?)? == before + 2);
        ensure!(a.find_by_id("m", second)?.is_some());
        ensure!(find_all(&mut a)? == before + 2);
        // The transaction is closed.
        ensure!(failure(a.commit())?.code == ErrorCode::NoTransaction);
    }
    Ok(())
}

#[test]
fn writes_and_ddl_get_read_only_transaction_and_it_stays_usable() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let (mut a, first) = seed(&server)?;
    let doc = doc_with_id(Uuid::now_v7()?, r#"{"n":9}"#)?;
    let doc = DocumentRef::parse(&doc)?;
    a.begin_read()?;
    let refused = Failed {
        code: ErrorCode::ReadOnlyTransaction,
        retryable: false,
        state: TxnState::Open,
    };
    ensure!(failure(a.insert("m", &doc))? == refused);
    ensure!(failure(a.create_index("m", "by_n", &["n"], false))? == refused);
    ensure!(failure(a.replace("m", &doc))? == refused);
    ensure!(failure(a.delete_by_id("m", first))? == refused);
    ensure!(failure(a.create_model("other", None))? == refused);
    ensure!(failure(a.drop_model("m"))? == refused);
    ensure!(failure(a.delete_many("m", &doc))? == refused);
    // Nothing happened, and the transaction still reads.
    ensure!(a.count("m", None)? == 1);
    ensure!(a.find_by_id("m", first)?.is_some());
    a.abort()?;
    ensure!(a.count("m", None)? == 1);
    let mut models = a.list_models()?;
    ensure!(models.next_document()?.is_some() && models.next_document()?.is_none());
    Ok(())
}

#[test]
fn an_idle_read_only_transaction_times_out_and_frees_its_snapshot() -> anyhow::Result<()> {
    let server = TestServer::start(|c| c.idle_txn_timeout = Duration::from_millis(100))?;
    let (mut b, first) = seed(&server)?;
    let mut a = server.client()?;
    a.begin_read()?;
    insert(&mut b, 2)?;
    // The snapshot is dropped on its own: the checkpoint, which an open
    // snapshot refuses, then works.
    wait_for_checkpoint(&mut b)?;
    // Sticky until Abort, with `Lost`.
    let lost = Failed {
        code: ErrorCode::TransactionTimedOut,
        retryable: false,
        state: TxnState::Lost,
    };
    ensure!(failure(a.count("m", None))? == lost);
    ensure!(failure(a.find_by_id("m", first))? == lost);
    ensure!(failure(a.begin_read())? == lost);
    ensure!(failure(a.commit())? == lost);
    a.abort()?;
    // Idle again: autocommit reads see everything, and a new one begins.
    ensure!(a.count("m", None)? == 2);
    a.begin_read()?;
    ensure!(a.count("m", None)? == 2);
    a.commit()?;
    Ok(())
}

#[test]
fn a_checkpoint_during_a_read_only_transaction_gets_checkpoint_busy() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let (mut b, _) = seed(&server)?;
    let mut a = server.client()?;
    a.begin_read()?;
    insert(&mut b, 2)?;
    let busy = failure(b.checkpoint())?;
    ensure!(
        busy == Failed {
            code: ErrorCode::CheckpointBusy,
            retryable: true,
            state: TxnState::None,
        },
        "{busy:?}"
    );
    // The holder is refused too, because its own snapshot pins the WAL, and
    // its transaction goes on.
    let own = failure(a.checkpoint())?;
    ensure!(
        own == Failed {
            code: ErrorCode::CheckpointBusy,
            retryable: true,
            state: TxnState::Open,
        },
        "{own:?}"
    );
    ensure!(a.count("m", None)? == 1);
    a.abort()?;
    b.checkpoint()?;
    Ok(())
}

#[test]
fn a_disconnect_frees_the_snapshot() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let (mut b, _) = seed(&server)?;
    let mut a = server.client()?;
    a.begin_read()?;
    insert(&mut b, 2)?;
    ensure!(failure(b.checkpoint())?.code == ErrorCode::CheckpointBusy);
    drop(a);
    wait_for_checkpoint(&mut b)
}

#[test]
fn the_snapshot_age_applies_and_the_snapshot_is_released() -> anyhow::Result<()> {
    let age = Duration::from_millis(300);
    let server = TestServer::start(|c| c.max_snapshot_age = age)?;
    let (mut b, _) = seed(&server)?;
    let mut a = server.client()?;
    a.begin_read()?;
    insert(&mut b, 2)?;
    ensure!(failure(b.checkpoint())?.code == ErrorCode::CheckpointBusy);

    thread::sleep(age + Duration::from_millis(300));
    // The request after the age: retryable `SnapshotTooOld`, and the
    // transaction is lost (its view cannot go on).
    let old = failure(a.count("m", None))?;
    ensure!(
        old == Failed {
            code: ErrorCode::SnapshotTooOld,
            retryable: true,
            state: TxnState::Lost,
        },
        "{old:?}"
    );
    // The snapshot is already gone.
    b.checkpoint()?;
    let lost = failure(a.count("m", None))?;
    ensure!(lost.code == ErrorCode::TransactionTimedOut && lost.state == TxnState::Lost);
    a.abort()?;
    ensure!(a.count("m", None)? == 2);
    Ok(())
}

#[test]
fn a_stream_past_the_age_gets_snapshot_too_old_too() -> anyhow::Result<()> {
    let age = Duration::from_millis(300);
    let server = TestServer::start(|c| c.max_snapshot_age = age)?;
    let (_b, _) = seed(&server)?;
    let mut a = server.client()?;
    a.begin_read()?;
    thread::sleep(age + Duration::from_millis(300));
    let mut all = Vec::new();
    parse_json("{}", &mut all)?;
    let old = failure(stream_all(&mut a, DocumentRef::parse(&all)?))?;
    ensure!(old.code == ErrorCode::SnapshotTooOld && old.state == TxnState::Lost);
    a.abort()?;
    Ok(())
}

#[test]
fn begin_read_with_a_transaction_open_is_an_error() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let (mut a, _) = seed(&server)?;
    let busy = |state| Failed {
        code: ErrorCode::TransactionInProgress,
        retryable: false,
        state,
    };
    a.begin()?;
    ensure!(failure(a.begin_read())? == busy(TxnState::Open));
    // The write transaction is untouched.
    insert(&mut a, 2)?;
    a.commit()?;

    a.begin_read()?;
    ensure!(failure(a.begin_read())? == busy(TxnState::Open));
    ensure!(failure(a.begin())? == busy(TxnState::Open));
    // Both refusals left the read-only transaction as it was.
    ensure!(a.count("m", None)? == 2);
    a.abort()?;
    Ok(())
}

#[test]
fn read_only_and_write_transactions_do_not_block_each_other() -> anyhow::Result<()> {
    // The default lock wait is 5 s, so a wait would show.
    let server = TestServer::start(|_| {})?;
    let (mut w, _) = seed(&server)?;
    let mut r = server.client()?;
    r.begin_read()?;
    let start = Instant::now();
    w.begin()?;
    insert(&mut w, 2)?;
    w.commit()?;
    ensure!(
        start.elapsed() < Duration::from_secs(2),
        "the write waited for the reader: {:?}",
        start.elapsed()
    );
    ensure!(r.count("m", None)? == 1);
    r.commit()?;

    // And the other way round: a reader begins and reads while a write
    // transaction holds the lock.
    w.begin()?;
    insert(&mut w, 3)?;
    let start = Instant::now();
    r.begin_read()?;
    ensure!(r.count("m", None)? == 2);
    ensure!(
        start.elapsed() < Duration::from_secs(2),
        "the reader waited"
    );
    w.commit()?;
    ensure!(r.count("m", None)? == 2);
    r.abort()?;
    ensure!(r.count("m", None)? == 3);
    Ok(())
}
