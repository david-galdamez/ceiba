//! Tests for `server` (phase 11, step 8): connection-scoped transactions over
//! TCP. The lock follows the connection, a disconnect or an idle timeout
//! aborts, the `txn_state` of every error reply tells the truth, and many
//! connections doing transfers stay serializable. The server runs in process
//! on a temporary database. Ordering waits on conditions, never on sleeps.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use ceiba::catalog::Database;
use ceiba::client::{Client, ClientConfig, ClientError};
use ceiba::document::json::{JsonMode, parse_into_mode};
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid, Value};
use ceiba::protocol::{
    BodyWriter, ErrorCode, FindRequest, FrameHeader, HEADER_LEN, Request, TxnState, response_opcode,
};
use ceiba::query::parse_json;
use ceiba::server::{Server, ServerConfig, ServerHandle};
use ceiba::storage::pager::disk::PagerOptions;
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
            read_timeout: Some(Duration::from_secs(20)),
            ..ClientConfig::default()
        };
        Ok(Client::connect(self.addr()?, &config)?)
    }

    /// Whether the database lock is held right now.
    fn is_locked(&self) -> anyhow::Result<bool> {
        let db = self
            .handle
            .as_ref()
            .and_then(ServerHandle::database)
            .context("the server has stopped")?;
        Ok(db.try_lock().is_err())
    }

    /// Whether no transaction is open on the database. The lock must be free.
    fn no_transaction_open(&self) -> anyhow::Result<bool> {
        let db = self
            .handle
            .as_ref()
            .and_then(ServerHandle::database)
            .context("the server has stopped")?;
        let guard = db.try_lock().context("the lock is held")?;
        Ok(!guard.in_transaction())
    }

    /// Waits until the database lock is free: a condition, not a sleep. Gives
    /// up after 10 s.
    fn wait_until_unlocked(&self) -> anyhow::Result<()> {
        let db = self
            .handle
            .as_ref()
            .and_then(ServerHandle::database)
            .context("the server has stopped")?;
        let deadline = Instant::now()
            .checked_add(Duration::from_secs(10))
            .context("deadline")?;
        loop {
            if db.try_lock().is_ok() {
                return Ok(());
            }
            ensure!(Instant::now() < deadline, "the lock was never released");
            thread::yield_now();
        }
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

fn insert(c: &mut Client, model: &str, text: &str) -> anyhow::Result<Uuid> {
    let id = Uuid::now_v7()?;
    let bytes = doc_with_id(id, text)?;
    Ok(c.insert(model, &DocumentRef::parse(&bytes)?)?)
}

/// The code and `txn_state` of a `Server` error, or a failure for anything
/// else.
fn failure<T: std::fmt::Debug, E: Into<anyhow::Error>>(
    r: Result<T, E>,
) -> anyhow::Result<(ErrorCode, TxnState)> {
    match r.map_err(Into::into) {
        Err(e) => match e.downcast::<ClientError>() {
            Ok(ClientError::Server {
                error_code: Some(code),
                txn_state,
                ..
            }) => Ok((code, txn_state)),
            Ok(other) => bail!("expected a server error, got {other:?}"),
            Err(other) => Err(other),
        },
        Ok(v) => bail!("expected a server error, got {v:?}"),
    }
}

/// Whether `e` is a retryable server error (`LockTimeout`).
fn is_retryable(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<ClientError>(),
        Some(ClientError::Server {
            retryable: true,
            ..
        })
    )
}

fn count(c: &mut Client, model: &str) -> Result<u64, ClientError> {
    c.count(model, None)
}

#[test]
fn a_transaction_spans_requests_and_commit_keeps_it() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut a = server.client()?;
    a.create_model("m", None)?;
    a.begin()?;
    insert(&mut a, "m", r#"{"n":1}"#)?;
    insert(&mut a, "m", r#"{"n":2}"#)?;
    ensure!(
        count(&mut a, "m")? == 2,
        "a transaction reads its own writes"
    );
    a.commit()?;
    ensure!(count(&mut server.client()?, "m")? == 2);

    a.begin()?;
    insert(&mut a, "m", r#"{"n":3}"#)?;
    a.abort()?;
    ensure!(count(&mut a, "m")? == 2);
    Ok(())
}

#[test]
fn another_connection_waits_until_the_transaction_commits() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut a = server.client()?;
    a.create_model("m", None)?;
    a.begin()?;
    insert(&mut a, "m", r#"{"n":1}"#)?;
    let mut b = server.client()?;
    // A write of `b` cannot run while `a` holds the lock: it starts after the
    // commit, so it lands after both of `a`'s documents.
    let writer = thread::spawn(move || {
        insert(&mut b, "m", r#"{"n":3}"#)?;
        Ok::<_, anyhow::Error>(count(&mut b, "m")?)
    });
    insert(&mut a, "m", r#"{"n":2}"#)?;
    a.commit()?;
    let seen = writer.join().map_err(|_| anyhow::anyhow!("panic"))??;
    ensure!(seen == 3, "b saw {seen}");
    Ok(())
}

#[test]
fn a_waiting_statement_gets_a_retryable_lock_timeout() -> anyhow::Result<()> {
    let server = TestServer::start(|c| c.lock_wait = Duration::from_millis(50))?;
    let mut a = server.client()?;
    let mut b = server.client()?;
    a.create_model("m", None)?;
    a.begin()?;
    // A read does not wait (it sees the last commit); a write and `Begin` do.
    ensure!(count(&mut b, "m")? == 0);
    let write = insert(&mut b, "m", r#"{"n":1}"#).map(drop);
    for result in [write, b.begin().map_err(Into::into)] {
        let (code, state) = failure(result)?;
        ensure!(code == ErrorCode::LockTimeout && code.retryable());
        ensure!(state == TxnState::None, "b has no transaction: {state:?}");
    }
    a.commit()?;
    ensure!(count(&mut b, "m")? == 0, "retry works once it is free");
    Ok(())
}

#[test]
fn a_disconnect_aborts_the_transaction() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut a = server.client()?;
    a.create_model("m", None)?;
    a.begin()?;
    insert(&mut a, "m", r#"{"n":1}"#)?;
    drop(a);
    let mut b = server.client()?;
    ensure!(count(&mut b, "m")? == 0, "the writes are gone");
    insert(&mut b, "m", r#"{"n":2}"#)?;
    Ok(())
}

/// Sends one request on a raw socket (no `Client`, so a test can leave
/// replies unread).
fn raw_send(stream: &mut TcpStream, request_id: u32, request: &Request<'_>) -> anyhow::Result<()> {
    let mut buf = vec![0u8; HEADER_LEN];
    let opcode = request.encode(&mut BodyWriter::new(&mut buf))?;
    let header = FrameHeader {
        body_len: u32::try_from(buf.len().saturating_sub(HEADER_LEN))?,
        opcode,
        more: false,
        request_id,
    };
    buf.get_mut(..HEADER_LEN)
        .context("header space")?
        .copy_from_slice(&header.encode());
    stream.write_all(&buf)?;
    Ok(stream.flush()?)
}

/// Reads one reply and checks its request id and opcode.
fn raw_expect(stream: &mut TcpStream, request_id: u32, opcode: u8) -> anyhow::Result<()> {
    let mut raw = [0u8; HEADER_LEN];
    stream.read_exact(&mut raw)?;
    let header = FrameHeader::decode(&raw)?;
    let mut body = vec![0u8; usize::try_from(header.body_len)?];
    stream.read_exact(&mut body)?;
    ensure!(header.request_id == request_id, "request id");
    ensure!(header.opcode == opcode, "opcode {:#04x}", header.opcode);
    Ok(())
}

#[test]
fn an_abrupt_cut_aborts_the_transaction_too() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    server.client()?.create_model("m", None)?;

    let mut raw = TcpStream::connect(server.addr()?)?;
    raw.set_read_timeout(Some(Duration::from_secs(10)))?;
    raw_send(
        &mut raw,
        1,
        &Request::Hello {
            magic: *b"CEIB",
            min_version: 1,
            max_version: 1,
            client: "cut-test",
        },
    )?;
    raw_expect(&mut raw, 1, response_opcode::HELLO_OK)?;
    raw_send(&mut raw, 2, &Request::Begin)?;
    raw_expect(&mut raw, 2, response_opcode::OK)?;
    let bytes = doc_with_id(Uuid::now_v7()?, r#"{"n":1}"#)?;
    let doc = DocumentRef::parse(&bytes)?;
    raw_send(&mut raw, 3, &Request::Insert { model: "m", doc })?;
    raw_expect(&mut raw, 3, response_opcode::ID)?;
    ensure!(server.is_locked()?, "the transaction holds the lock");

    // Send one more request and leave without reading the reply. The reply
    // must have arrived first (`peek` waits for it and consumes nothing), so
    // closing the socket with unread data makes the operating system send a
    // reset, not a clean end of stream.
    raw_send(&mut raw, 4, &Request::Ping)?;
    let mut probe = [0u8; 1];
    ensure!(raw.peek(&mut probe)? == 1, "the reply never arrived");
    drop(raw);

    server.wait_until_unlocked()?;
    // The server aborted the transaction itself, it did not just drop the
    // lock (the next statement would abort a leaked one anyway).
    ensure!(
        server.no_transaction_open()?,
        "the transaction is still open"
    );
    let mut b = server.client()?;
    ensure!(count(&mut b, "m")? == 0, "the uncommitted write is gone");
    insert(&mut b, "m", r#"{"n":2}"#)?;
    ensure!(count(&mut b, "m")? == 1);
    Ok(())
}

#[test]
fn a_disconnect_in_the_middle_of_a_stream_aborts_too() -> anyhow::Result<()> {
    // Small batches, so the stream is still running when the client leaves.
    let server = TestServer::start(|c| c.batch_target = 64)?;
    let mut a = server.client()?;
    a.create_model("m", None)?;
    a.begin()?;
    for n in 0..200 {
        insert(&mut a, "m", &format!(r#"{{"n":{n}}}"#))?;
    }
    let all = json_doc("{}")?;
    let find = FindRequest {
        model: "m",
        filter: DocumentRef::parse(&all)?,
        projection: None,
        skip: 0,
        limit: None,
        reverse: false,
    };
    let mut cursor = a.find(&find)?;
    ensure!(cursor.next_document()?.is_some());
    drop(cursor);
    drop(a);
    server.wait_until_unlocked()?;
    ensure!(count(&mut server.client()?, "m")? == 0);
    Ok(())
}

#[test]
fn a_stream_inside_a_transaction_returns_the_lock_to_it() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut a = server.client()?;
    a.create_model("m", None)?;
    a.begin()?;
    insert(&mut a, "m", r#"{"n":1}"#)?;
    let all = json_doc("{}")?;
    let find = FindRequest {
        model: "m",
        filter: DocumentRef::parse(&all)?,
        projection: None,
        skip: 0,
        limit: None,
        reverse: false,
    };
    let mut seen = 0;
    {
        let mut cursor = a.find(&find)?;
        while cursor.next_document()?.is_some() {
            seen += 1;
        }
    }
    ensure!(seen == 1, "the stream sees the uncommitted write");
    {
        let mut models = a.list_models()?;
        ensure!(models.next_document()?.is_some());
        ensure!(models.next_document()?.is_none());
    }
    // Still inside the transaction: the state is `Open` on an error.
    let (_, state) = failure(a.begin())?;
    ensure!(state == TxnState::Open);
    a.commit()?;
    ensure!(count(&mut server.client()?, "m")? == 1);
    Ok(())
}

#[test]
fn begin_twice_and_commit_or_abort_without_a_transaction() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut a = server.client()?;
    for result in [a.commit(), a.abort()] {
        let (code, state) = failure(result)?;
        ensure!(code == ErrorCode::NoTransaction && state == TxnState::None);
    }
    a.begin()?;
    let (code, state) = failure(a.begin())?;
    ensure!(code == ErrorCode::TransactionInProgress && state == TxnState::Open);
    // The refused Begin did not end the transaction.
    a.commit()?;
    let (code, _) = failure(a.commit())?;
    ensure!(code == ErrorCode::NoTransaction);
    Ok(())
}

#[test]
fn a_checkpoint_inside_a_transaction_is_refused() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut a = server.client()?;
    a.create_model("m", None)?;
    a.begin()?;
    insert(&mut a, "m", r#"{"n":1}"#)?;
    let (code, state) = failure(a.checkpoint().map(|_| ()))?;
    ensure!(code == ErrorCode::OperationInProgress && state == TxnState::Open);
    // The refusal changed nothing: the transaction still commits.
    a.commit()?;
    ensure!(count(&mut a, "m")? == 1);
    a.checkpoint()?;
    Ok(())
}

#[test]
fn ddl_inside_a_transaction_follows_it() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut a = server.client()?;
    a.begin()?;
    a.create_model("m", None)?;
    insert(&mut a, "m", r#"{"n":1}"#)?;
    a.create_index("m", "by_n", &["n"], false)?;
    a.abort()?;
    let (code, _) = failure(count(&mut a, "m"))?;
    ensure!(
        code == ErrorCode::ModelNotFound,
        "the model was rolled back"
    );

    a.begin()?;
    a.create_model("m", None)?;
    a.commit()?;
    ensure!(count(&mut server.client()?, "m")? == 0);
    Ok(())
}

/// A model `u` with a unique index on `email` and one document `e1`.
fn unique_model(c: &mut Client) -> anyhow::Result<()> {
    c.create_model("u", None)?;
    c.create_index("u", "by_email", &["email"], true)?;
    insert(c, "u", r#"{"email":"e1"}"#)?;
    Ok(())
}

#[test]
fn a_failed_write_dooms_the_transaction_until_abort() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut a = server.client()?;
    unique_model(&mut a)?;
    a.begin()?;
    insert(&mut a, "u", r#"{"email":"fresh"}"#)?;
    // A failure before any page is staged keeps the transaction usable.
    let (code, state) = failure(a.drop_model("nope"))?;
    ensure!(code == ErrorCode::ModelNotFound && state == TxnState::Open);
    // The duplicate key fails after staging a page: doomed (ADR 0015).
    let (code, state) = failure(insert(&mut a, "u", r#"{"email":"e1"}"#))?;
    ensure!(code == ErrorCode::DuplicateKey && state == TxnState::Doomed);
    // Every later statement says so, and the doomed state stays.
    let (code, state) = failure(count(&mut a, "u"))?;
    ensure!(code == ErrorCode::TransactionAborted && state == TxnState::Doomed);
    let (code, state) = failure(a.begin())?;
    ensure!(code == ErrorCode::TransactionInProgress && state == TxnState::Doomed);
    // Others still wait: the doomed transaction keeps the lock until it ends.
    a.abort()?;
    let mut b = server.client()?;
    ensure!(
        count(&mut b, "u")? == 1,
        "nothing of the transaction stayed"
    );
    Ok(())
}

#[test]
fn committing_a_doomed_transaction_closes_it() -> anyhow::Result<()> {
    let server = TestServer::start(|_| {})?;
    let mut a = server.client()?;
    unique_model(&mut a)?;
    a.begin()?;
    insert(&mut a, "u", r#"{"email":"fresh"}"#)?;
    failure(insert(&mut a, "u", r#"{"email":"e1"}"#))?;
    // The engine closes it as an abort, so the error carries `None`.
    let (code, state) = failure(a.commit())?;
    ensure!(code == ErrorCode::TransactionAborted && state == TxnState::None);
    // The lock is free and the connection is Idle again.
    let (code, _) = failure(a.abort())?;
    ensure!(code == ErrorCode::NoTransaction);
    ensure!(count(&mut server.client()?, "u")? == 1);
    a.begin()?;
    a.abort()?;
    Ok(())
}

#[test]
fn an_idle_transaction_times_out_until_abort() -> anyhow::Result<()> {
    let server = TestServer::start(|c| c.idle_txn_timeout = Duration::from_millis(50))?;
    let mut a = server.client()?;
    a.create_model("m", None)?;
    a.begin()?;
    insert(&mut a, "m", r#"{"n":1}"#)?;
    // The server aborts on its own and frees the lock: nobody asks it to.
    server.wait_until_unlocked()?;
    let mut b = server.client()?;
    ensure!(count(&mut b, "m")? == 0, "a's writes are gone");

    // Sticky: everything but Abort says `TransactionTimedOut`, `Lost`.
    for result in [
        insert(&mut a, "m", r#"{"n":2}"#).map(drop),
        a.begin().map_err(Into::into),
        a.commit().map_err(Into::into),
        count(&mut a, "m").map(drop).map_err(Into::into),
    ] {
        let (code, state) = failure(result)?;
        ensure!(code == ErrorCode::TransactionTimedOut && state == TxnState::Lost);
    }
    // The lost connection holds nothing, so b is not blocked.
    insert(&mut b, "m", r#"{"n":3}"#)?;
    a.abort()?;
    // Idle again: a can work and begin anew.
    ensure!(count(&mut a, "m")? == 1);
    a.begin()?;
    a.commit()?;
    Ok(())
}

#[test]
fn a_request_in_time_keeps_the_transaction_alive() -> anyhow::Result<()> {
    let server = TestServer::start(|c| c.idle_txn_timeout = Duration::from_secs(60))?;
    let mut a = server.client()?;
    a.create_model("m", None)?;
    a.begin()?;
    insert(&mut a, "m", r#"{"n":1}"#)?;
    a.commit()?;
    ensure!(count(&mut a, "m")? == 1);
    Ok(())
}

/// Accounts, transfers inside transactions and readers outside them. Serializable
/// means every reader sees the total unchanged and every committed transfer
/// left exactly one ledger entry.
#[test]
fn concurrent_transfers_stay_serializable() -> anyhow::Result<()> {
    const ACCOUNTS: usize = 4;
    const WRITERS: usize = 6;
    const TRANSFERS: usize = 15;
    const START: i64 = 1000;
    /// The total that no transaction may change.
    const TOTAL: i64 = 4000;

    ensure!(
        TOTAL
            == i64::try_from(ACCOUNTS)?
                .checked_mul(START)
                .context("total")?
    );
    let server = TestServer::start(|c| c.lock_wait = Duration::from_millis(500))?;
    let mut setup = server.client()?;
    setup.create_model("acct", None)?;
    setup.create_model("ledger", None)?;
    let mut ids = Vec::new();
    for _ in 0..ACCOUNTS {
        let id = Uuid::now_v7()?;
        let bytes = doc_with_id(id, &format!(r#"{{"balance":{START}}}"#))?;
        setup.insert("acct", &DocumentRef::parse(&bytes)?)?;
        ids.push(id);
    }
    let ids = Arc::new(ids);
    let done = Arc::new(AtomicBool::new(false));
    let retries = Arc::new(AtomicU64::new(0));
    let addr = server.addr()?;
    let connect = move || -> anyhow::Result<Client> {
        let config = ClientConfig {
            read_timeout: Some(Duration::from_secs(30)),
            ..ClientConfig::default()
        };
        Ok(Client::connect(addr, &config)?)
    };

    let mut writers = Vec::new();
    for w in 0..WRITERS {
        let (ids, retries, connect) = (Arc::clone(&ids), Arc::clone(&retries), connect);
        writers.push(thread::spawn(move || -> anyhow::Result<()> {
            let mut c = connect()?;
            for t in 0..TRANSFERS {
                let from = *ids.get((w + t) % ACCOUNTS).context("id")?;
                let to = *ids.get((w + t + 1 + t % 2) % ACCOUNTS).context("id")?;
                ensure!(from != to);
                loop {
                    match transfer(&mut c, from, to, 7) {
                        Ok(()) => break,
                        Err(e) if is_retryable(&e) => {
                            retries.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            Ok(())
        }));
    }
    let mut readers = Vec::new();
    for _ in 0..2 {
        let (done, connect) = (Arc::clone(&done), connect);
        readers.push(thread::spawn(move || -> anyhow::Result<u64> {
            let mut c = connect()?;
            let mut reads = 0u64;
            while !done.load(Ordering::SeqCst) {
                match total(&mut c) {
                    Ok(sum) => {
                        ensure!(sum == TOTAL, "the total moved to {sum}");
                        reads += 1;
                    }
                    Err(e) if is_retryable(&e) => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(reads)
        }));
    }
    for w in writers {
        w.join().map_err(|_| anyhow::anyhow!("writer panicked"))??;
    }
    done.store(true, Ordering::SeqCst);
    for r in readers {
        r.join().map_err(|_| anyhow::anyhow!("reader panicked"))??;
    }
    ensure!(total(&mut setup)? == TOTAL);
    let entries = count(&mut setup, "ledger")?;
    ensure!(entries == u64::try_from(WRITERS * TRANSFERS)?, "{entries}");
    Ok(())
}

/// The sum of every balance, read in one autocommit stream.
fn total(c: &mut Client) -> anyhow::Result<i64> {
    let all = json_doc("{}")?;
    let find = FindRequest {
        model: "acct",
        filter: DocumentRef::parse(&all)?,
        projection: None,
        skip: 0,
        limit: None,
        reverse: false,
    };
    let mut cursor = c.find(&find)?;
    let mut sum: i64 = 0;
    while let Some(doc) = cursor.next_document()? {
        if let Some(Value::Int64(b)) = doc.root().get("balance") {
            sum = sum.checked_add(b).context("overflow")?;
        }
    }
    Ok(sum)
}

/// Moves `amount` between two accounts and appends a ledger entry, all in one
/// transaction. Aborts if anything fails, so a retry starts clean.
fn transfer(c: &mut Client, from: Uuid, to: Uuid, amount: i64) -> anyhow::Result<()> {
    c.begin()?;
    let result = (|| -> anyhow::Result<()> {
        for (id, delta) in [(from, amount.checked_neg().context("neg")?), (to, amount)] {
            let doc = c.find_by_id("acct", id)?.context("missing account")?;
            let Some(Value::Int64(balance)) = doc.root().get("balance") else {
                bail!("no balance");
            };
            let bytes = doc_with_id(
                id,
                &format!(
                    r#"{{"balance":{}}}"#,
                    balance.checked_add(delta).context("add")?
                ),
            )?;
            c.replace("acct", &DocumentRef::parse(&bytes)?)?;
        }
        insert(c, "ledger", r#"{"t":1}"#)?;
        Ok(c.commit()?)
    })();
    if result.is_err() {
        // Best effort: the connection may be gone.
        drop(c.abort());
    }
    result
}
