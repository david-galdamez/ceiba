//! Runs one statement on the database and writes its reply frame (ADR 0018).
//!
//! Everything here is synchronous: the caller (`session`) runs it on a
//! blocking thread, either while it holds the database lock (ADR 0017) or, for
//! a read outside a write transaction, on a snapshot (ADR 0019). The reply is
//! written straight into the connection's write buffer, header included, so no
//! intermediate reply value is built. Error messages are the engine's `Display`
//! text, written into the same buffer; they never hold document values
//! (ADR 0012).
//!
//! Streaming requests (`Find`, `Aggregate`, `ListModels`, `ListIndexes`) are
//! served by `stream`. `Begin`, `Commit` and `Abort` run here like any other
//! statement; the session decides from `Database::in_transaction` whether it
//! keeps the lock afterwards. [`route`] tells the connection which path a
//! request takes.

use std::fmt::{self, Display, Write as _};
use std::time::{Duration, Instant};

use crate::catalog::{CatalogError, Database, ReadSource};
use crate::document::{DocumentBuilder, DocumentError, DocumentRef};
use crate::protocol::{
    BodyWriter, ErrorCode, FrameHeader, HEADER_LEN, ProtocolError, Request, Response, TxnState,
    classify_catalog, classify_document, classify_pager, classify_query, opcode, response_opcode,
};
use crate::query::QueryError;
use crate::query::exec;
use crate::query::filter::Filter;
use crate::query::update::Update;
use crate::storage::pager::error::PagerError;
use crate::storage::pager::snapshot::{DbSnapshot, ReadHandle};

/// The empty document `{}`: version byte, container length 8, zero entries.
/// A test checks that it parses and equals what the builder writes.
const EMPTY_DOC: [u8; 9] = [1, 8, 0, 0, 0, 0, 0, 0, 0];

/// Longest text of one `str` field on the wire.
const MAX_TEXT: usize = 65_535;

/// How the connection handles a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Route {
    /// `Ping`: answered without the database.
    Ping,
    /// A statement with one reply frame, run under the database lock or on a
    /// snapshot.
    Statement,
    /// A request that streams batches (`stream`).
    Streaming,
    /// `Begin`, `BeginRead`, `Commit` or `Abort`: statements that change what
    /// the session holds.
    Transaction,
    /// Anything else after the handshake (`Hello`).
    Unexpected,
}

/// Decides how `request` is served.
pub(super) const fn route(request: &Request<'_>) -> Route {
    match request {
        Request::Ping => Route::Ping,
        Request::CreateModel { .. }
        | Request::DropModel { .. }
        | Request::Insert { .. }
        | Request::Replace { .. }
        | Request::FindById { .. }
        | Request::DeleteById { .. }
        | Request::Count { .. }
        | Request::Explain(_)
        | Request::UpdateMany { .. }
        | Request::UpdateOne { .. }
        | Request::DeleteMany { .. }
        | Request::CreateIndex { .. }
        | Request::DropIndex { .. }
        | Request::Checkpoint
        | Request::Stats
        | Request::Verify => Route::Statement,
        Request::Find(_)
        | Request::Aggregate { .. }
        | Request::ListModels
        | Request::ListIndexes { .. } => Route::Streaming,
        Request::Begin | Request::BeginRead | Request::Commit | Request::Abort => {
            Route::Transaction
        }
        Request::Hello { .. } => Route::Unexpected,
    }
}

/// Whether `opcode` is a read that an idle session serves from a fresh
/// snapshot, without the database lock (ADR 0019, Q7). Inside a write
/// transaction the same requests run on the guard, so they see the
/// transaction's own writes (Q15).
pub(super) const fn reads_snapshot(opcode: u8) -> bool {
    matches!(
        opcode,
        opcode::FIND_BY_ID
            | opcode::COUNT
            | opcode::EXPLAIN
            | opcode::STATS
            | opcode::VERIFY
            | opcode::FIND
            | opcode::AGGREGATE
            | opcode::LIST_MODELS
            | opcode::LIST_INDEXES
    )
}

/// What a read-only transaction (`BeginRead`, ADR 0019) does with a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadTxnRoute {
    /// `Commit` or `Abort`: ends the transaction and drops the snapshot.
    End,
    /// `Begin` or `BeginRead`: a transaction is already open.
    Nested,
    /// A write or DDL statement: refused with `ReadOnlyTransaction` (408).
    Write,
    /// A read or a stream: served from the held snapshot.
    Snapshot,
    /// `Checkpoint`: runs on the writer like from any connection. It is
    /// answered `CheckpointBusy` if there is a commit newer than the held
    /// snapshot.
    Writer,
    /// Anything else (`Ping`, `Hello`): handled as outside a transaction.
    Other,
}

/// Decides how a read-only transaction serves `request`.
pub(super) const fn read_txn_route(request: &Request<'_>) -> ReadTxnRoute {
    match request {
        Request::Commit | Request::Abort => ReadTxnRoute::End,
        Request::Begin | Request::BeginRead => ReadTxnRoute::Nested,
        Request::CreateModel { .. }
        | Request::DropModel { .. }
        | Request::Insert { .. }
        | Request::Replace { .. }
        | Request::DeleteById { .. }
        | Request::UpdateMany { .. }
        | Request::UpdateOne { .. }
        | Request::DeleteMany { .. }
        | Request::CreateIndex { .. }
        | Request::DropIndex { .. } => ReadTxnRoute::Write,
        Request::FindById { .. }
        | Request::Count { .. }
        | Request::Explain(_)
        | Request::Stats
        | Request::Verify
        | Request::Find(_)
        | Request::Aggregate { .. }
        | Request::ListModels
        | Request::ListIndexes { .. } => ReadTxnRoute::Snapshot,
        Request::Checkpoint => ReadTxnRoute::Writer,
        Request::Ping | Request::Hello { .. } => ReadTxnRoute::Other,
    }
}

/// What [`execute`] wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    /// A reply or an error reply was written; the connection goes on.
    Replied,
    /// The pager is poisoned (`ErrorCode::Poisoned` was written): the server
    /// must stop (ADR 0018).
    Fatal,
}

/// Why a statement failed. The classifiers of step 3 give the wire code.
#[derive(Debug, thiserror::Error)]
pub(super) enum ExecError {
    #[error(transparent)]
    Query(#[from] QueryError),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error(transparent)]
    Pager(#[from] PagerError),
    #[error(transparent)]
    Document(#[from] DocumentError),
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    /// `Insert` and `Replace` need a document with a uuid `_id` (the client
    /// generates it, ADR 0018).
    #[error("the document must have a uuid _id")]
    MissingId,
    /// The snapshot of a read outlived `max_snapshot_age` (ADR 0019).
    #[error("the snapshot of this read outlived the maximum snapshot age")]
    SnapshotTooOld,
}

impl ExecError {
    pub(super) const fn code(&self) -> ErrorCode {
        match self {
            Self::Query(e) => classify_query(e),
            Self::Catalog(e) => classify_catalog(e),
            Self::Pager(e) => classify_pager(e),
            Self::Document(e) => classify_document(e),
            Self::Protocol(_) => ErrorCode::Internal,
            Self::MissingId => ErrorCode::MissingId,
            Self::SnapshotTooOld => ErrorCode::SnapshotTooOld,
        }
    }
}

/// Starts a frame in `out`: clears it and reserves the header.
pub(super) fn begin_frame(out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(&[0u8; HEADER_LEN]);
}

/// Fills in the header of the frame in `out` once its body is complete.
///
/// # Errors
/// `LengthOverflow` if the body does not fit a `u32`.
pub(super) fn finish_frame(
    out: &mut [u8],
    request_id: u32,
    opcode: u8,
    more: bool,
) -> Result<(), ProtocolError> {
    let body_len = out
        .len()
        .checked_sub(HEADER_LEN)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or(ProtocolError::LengthOverflow)?;
    let header = FrameHeader {
        body_len,
        opcode,
        more,
        request_id,
    };
    out.get_mut(..HEADER_LEN)
        .ok_or(ProtocolError::LengthOverflow)?
        .copy_from_slice(&header.encode());
    Ok(())
}

/// Decodes the request frame `body` and runs it. `idle` is the `txn_state` of
/// an error reply when the engine has no transaction open: `None`, or `Open`
/// for a connection inside a read-only transaction. The request is decoded
/// again here, on the blocking thread, because it borrows the buffer that was moved
/// there; the connection decoded it once to route it.
///
/// # Errors
/// A [`ProtocolError`] if the body does not decode (the connection checked it
/// already) or the reply frame cannot be framed.
pub(super) fn execute_frame(
    db: &mut Database,
    idle: TxnState,
    opcode: u8,
    request_id: u32,
    body: &[u8],
    out: &mut Vec<u8>,
) -> Result<Outcome, ProtocolError> {
    let request = Request::decode(opcode, body)?;
    execute_idle(db, idle, request_id, &request, out)
}

/// Runs a statement on `db` and writes the whole reply frame (an error frame
/// on failure) into `out`, which is cleared first. Autocommit: each write is
/// one pager operation, so a failed statement leaves the database as it was.
///
/// A request that is not a [`Route::Statement`] gets an `Internal` error.
///
/// # Errors
/// A [`ProtocolError`] only if the frame itself cannot be written (a body over
/// 4 GiB, which the 16 MiB limits rule out).
#[cfg(test)]
pub(super) fn execute(
    db: &mut Database,
    request_id: u32,
    request: &Request<'_>,
    out: &mut Vec<u8>,
) -> Result<Outcome, ProtocolError> {
    execute_idle(db, TxnState::None, request_id, request, out)
}

/// [`execute`] with the `txn_state` that an error reply reports while the
/// engine has no transaction open.
fn execute_idle(
    db: &mut Database,
    idle: TxnState,
    request_id: u32,
    request: &Request<'_>,
    out: &mut Vec<u8>,
) -> Result<Outcome, ProtocolError> {
    begin_frame(out);
    let result = run(db, request, out);
    settle(out, request_id, result, |code| {
        if db.in_transaction() {
            error_state(db, code)
        } else {
            idle
        }
    })
}

/// [`execute`] for a read on a fresh snapshot of `reader`, which takes no
/// lock (ADR 0019). The snapshot is taken here and dropped when this returns.
/// A read that finishes at least `max_age` after its snapshot was taken is
/// answered `SnapshotTooOld` instead of its result. There is no transaction on
/// this path, so an error reply reports `TxnState::None`. A poisoned pager gives
/// `Outcome::Fatal`, like the writer.
///
/// # Errors
/// A [`ProtocolError`] only if the frame itself cannot be written.
pub(super) fn execute_read(
    reader: &ReadHandle,
    max_age: Duration,
    request_id: u32,
    request: &Request<'_>,
    out: &mut Vec<u8>,
) -> Result<Outcome, ProtocolError> {
    begin_frame(out);
    let result = run_read(reader, max_age, request, out);
    settle(out, request_id, result, |_| TxnState::None)
}

/// Decodes the request frame `body` and runs it with [`execute_read`].
///
/// # Errors
/// A [`ProtocolError`] if the body does not decode or the reply cannot be
/// framed.
pub(super) fn execute_read_frame(
    reader: &ReadHandle,
    max_age: Duration,
    opcode: u8,
    request_id: u32,
    body: &[u8],
    out: &mut Vec<u8>,
) -> Result<Outcome, ProtocolError> {
    let request = Request::decode(opcode, body)?;
    execute_read(reader, max_age, request_id, &request, out)
}

/// The snapshot of a read-only transaction and what bounds its age.
#[derive(Debug, Clone, Copy)]
pub(super) struct HeldRead<'a> {
    /// Gives the pool counters of `Stats`, which belong to no snapshot.
    pub(super) reader: &'a ReadHandle,
    /// The held snapshot.
    pub(super) snapshot: &'a DbSnapshot,
    /// When the snapshot was taken.
    pub(super) taken: Instant,
    /// The server's `max_snapshot_age`.
    pub(super) max_age: Duration,
}

impl HeldRead<'_> {
    /// Whether the snapshot reached its maximum age.
    fn too_old(&self) -> bool {
        self.taken.elapsed() >= self.max_age
    }
}

/// Runs a read of a read-only transaction on its held snapshot (ADR 0019). A
/// read that finishes at least `max_age` after the snapshot was taken is
/// answered `SnapshotTooOld` instead of its result. An error reply reports
/// `Open`, except `SnapshotTooOld`, which reports `Lost`: the session drops the
/// snapshot then.
///
/// # Errors
/// A [`ProtocolError`] if the body does not decode or the reply cannot be
/// framed.
pub(super) fn execute_held_frame(
    held: &HeldRead<'_>,
    opcode: u8,
    request_id: u32,
    body: &[u8],
    out: &mut Vec<u8>,
) -> Result<Outcome, ProtocolError> {
    let request = Request::decode(opcode, body)?;
    begin_frame(out);
    let result = if held.too_old() {
        Err(ExecError::SnapshotTooOld)
    } else {
        let result = match &request {
            Request::Stats => held
                .reader
                .pool_stats()
                .map_err(ExecError::from)
                .and_then(|s| write_pool_stats(out, s)),
            Request::Verify => write_verify(out, held.snapshot),
            _ => run_query(held.snapshot, &request, out),
        };
        if held.too_old() {
            Err(ExecError::SnapshotTooOld)
        } else {
            result
        }
    };
    settle(out, request_id, result, held_state)
}

/// The `txn_state` of an error reply inside a read-only transaction.
pub(super) const fn held_state(code: ErrorCode) -> TxnState {
    match code {
        ErrorCode::SnapshotTooOld => TxnState::Lost,
        _ => TxnState::Open,
    }
}

/// Seals the reply of `result` in `out`, or replaces it with an error frame
/// whose `txn_state` comes from `state`.
fn settle(
    out: &mut Vec<u8>,
    request_id: u32,
    result: Result<u8, ExecError>,
    state: impl FnOnce(ErrorCode) -> TxnState,
) -> Result<Outcome, ProtocolError> {
    let result = result.and_then(|opcode| {
        finish_frame(out, request_id, opcode, false)?;
        Ok(())
    });
    match result {
        Ok(()) => Ok(Outcome::Replied),
        Err(e) => {
            let code = e.code();
            write_error(out, request_id, code, state(code), &e)?;
            Ok(if code == ErrorCode::Poisoned {
                Outcome::Fatal
            } else {
                Outcome::Replied
            })
        }
    }
}

/// The `txn_state` of an error reply for `code`, read after the statement
/// failed: `None` with no open transaction, `Doomed` if the transaction cannot
/// commit (ADR 0015), else `Open`.
pub(super) fn error_state(db: &Database, code: ErrorCode) -> TxnState {
    if !db.in_transaction() {
        TxnState::None
    } else if code == ErrorCode::TransactionAborted || is_doomed(db) {
        TxnState::Doomed
    } else {
        TxnState::Open
    }
}

/// Whether the open transaction is doomed. The pager keeps the flag private,
/// so this reads the catalog root page: a doomed transaction refuses every
/// read with `TransactionAborted` (ADR 0015). Costs one page read, so callers
/// use it only after a failure.
pub(super) fn is_doomed(db: &Database) -> bool {
    let pager = db.engine().pager();
    let Some(root) = pager.catalog_root() else {
        return false;
    };
    let mut page = vec![0u8; pager.page_size().as_usize()];
    matches!(
        pager.read_page(root, &mut page),
        Err(PagerError::TransactionAborted)
    )
}

/// Writes an `Error` frame into `out` (cleared first) that reports `state`.
pub(super) fn write_error(
    out: &mut Vec<u8>,
    request_id: u32,
    code: ErrorCode,
    state: TxnState,
    message: &dyn Display,
) -> Result<(), ProtocolError> {
    begin_frame(out);
    let mut w = BodyWriter::new(out);
    w.u16(code.to_u16());
    w.bool(code.retryable());
    w.u8(state.to_u8());
    write_text(out, message)?;
    finish_frame(out, request_id, response_opcode::ERROR, false)
}

/// Appends a wire `str` whose content is the `Display` text of `text`, with
/// no intermediate `String`. Text over [`MAX_TEXT`] bytes is cut at a
/// character boundary.
pub(super) fn write_text(out: &mut Vec<u8>, text: &dyn Display) -> Result<(), ProtocolError> {
    let len_at = out.len();
    out.extend_from_slice(&[0u8; 2]);
    let start = out.len();
    let mut sink = Sink { out, start };
    // An error here means the text was cut at the limit; what fits is kept.
    if write!(sink, "{text}").is_err() {
        tracing::debug!("reply text truncated");
    }
    let len = out
        .len()
        .checked_sub(start)
        .and_then(|n| u16::try_from(n).ok())
        .ok_or(ProtocolError::LengthOverflow)?;
    out.get_mut(len_at..start)
        .ok_or(ProtocolError::LengthOverflow)?
        .copy_from_slice(&len.to_le_bytes());
    Ok(())
}

/// A `fmt::Write` that appends to the reply buffer and stops at [`MAX_TEXT`].
struct Sink<'a> {
    out: &'a mut Vec<u8>,
    /// Where the text starts in `out`.
    start: usize,
}

impl fmt::Write for Sink<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let used = self.out.len().saturating_sub(self.start);
        let room = MAX_TEXT.saturating_sub(used);
        let take = if s.len() <= room {
            s.len()
        } else {
            (0..=room)
                .rev()
                .find(|i| s.is_char_boundary(*i))
                .unwrap_or(0)
        };
        self.out
            .extend_from_slice(s.get(..take).unwrap_or_default().as_bytes());
        if take < s.len() {
            Err(fmt::Error)
        } else {
            Ok(())
        }
    }
}

/// Appends a `doc` of key and int64 pairs to `out` (u32 length, then the
/// document) and returns the `Info` opcode.
fn write_info(out: &mut Vec<u8>, pairs: &[(&str, i64)]) -> Result<u8, ExecError> {
    let len_at = out.len();
    out.extend_from_slice(&[0u8; 4]);
    let start = out.len();
    let mut b = DocumentBuilder::new(out);
    for (key, value) in pairs {
        b.key(key)?;
        b.int64(*value)?;
    }
    b.finish()?;
    let len = out
        .len()
        .checked_sub(start)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or(ProtocolError::LengthOverflow)?;
    out.get_mut(len_at..start)
        .ok_or(ProtocolError::LengthOverflow)?
        .copy_from_slice(&len.to_le_bytes());
    Ok(response_opcode::INFO)
}

/// Saturating `u64` or `usize` to the `int64` of a document.
fn int(n: impl TryInto<i64>) -> i64 {
    n.try_into().unwrap_or(i64::MAX)
}

/// Encodes a simple reply after the header already in `out`.
fn reply(out: &mut Vec<u8>, response: &Response<'_>) -> Result<u8, ExecError> {
    Ok(response.encode(&mut BodyWriter::new(out))?)
}

/// Runs the statement and writes the reply body after the header already in
/// `out`. Returns the reply opcode.
fn run(db: &mut Database, request: &Request<'_>, out: &mut Vec<u8>) -> Result<u8, ExecError> {
    match request {
        Request::CreateModel { name, schema } => {
            db.create_model_with(name, schema.map(|d| d.root()))?;
            reply(out, &Response::Ok)
        }
        Request::DropModel { name } => {
            db.drop_model(name)?;
            reply(out, &Response::Ok)
        }
        Request::Insert { model, doc } => {
            let id = doc.id().ok_or(ExecError::MissingId)?;
            db.insert(model, id, doc.as_bytes())?;
            reply(out, &Response::Id(id))
        }
        Request::Replace { model, doc } => {
            let id = doc.id().ok_or(ExecError::MissingId)?;
            db.replace(model, id, doc.as_bytes())?;
            reply(out, &Response::Ok)
        }
        Request::Begin => {
            db.begin()?;
            reply(out, &Response::Ok)
        }
        Request::Commit => {
            db.commit()?;
            reply(out, &Response::Ok)
        }
        Request::Abort => {
            db.abort()?;
            reply(out, &Response::Ok)
        }
        Request::FindById { .. } | Request::Count { .. } | Request::Explain(_) => {
            run_query(db, request, out)
        }
        Request::DeleteById { model, id } => {
            let deleted = db.delete(model, *id)?;
            reply(out, &Response::Deleted(deleted))
        }
        Request::UpdateMany {
            model,
            filter,
            update,
        } => {
            let (filter, update) = (Filter::new(filter.root())?, Update::new(update.root())?);
            let r = exec::update_many(db, model, &filter, &update)?;
            write_result(out, r)
        }
        Request::UpdateOne {
            model,
            filter,
            update,
        } => {
            let (filter, update) = (Filter::new(filter.root())?, Update::new(update.root())?);
            let r = exec::update_one(db, model, &filter, &update)?;
            write_result(out, r)
        }
        Request::DeleteMany { model, filter } => {
            let n = exec::delete_many(db, model, &Filter::new(filter.root())?)?;
            reply(out, &Response::Count(n))
        }
        Request::CreateIndex { .. }
        | Request::DropIndex { .. }
        | Request::Checkpoint
        | Request::Stats
        | Request::Verify => run_admin(db, request, out),
        Request::Hello { .. }
        | Request::Ping
        | Request::BeginRead
        | Request::ListModels
        | Request::Find(_)
        | Request::Aggregate { .. }
        | Request::ListIndexes { .. } => Err(ExecError::Protocol(ProtocolError::UnknownOpcode(
            request.opcode(),
        ))),
    }
}

/// The point reads that run on any [`ReadSource`]: the guard of the writer or
/// a snapshot. One body for both, so the two paths cannot differ.
fn run_query(
    src: &impl ReadSource,
    request: &Request<'_>,
    out: &mut Vec<u8>,
) -> Result<u8, ExecError> {
    match request {
        Request::FindById { model, id } => find_by_id(src, model, *id, out),
        Request::Count { model, filter } => {
            let empty = DocumentRef::parse(&EMPTY_DOC)?;
            let root = filter.as_ref().unwrap_or(&empty).root();
            let n = exec::count(src, model, &Filter::new(root)?)?;
            reply(out, &Response::Count(n))
        }
        Request::Explain(find) => {
            let filter = Filter::new(find.filter.root())?;
            let written = exec::explain(src, find.model, &filter, |plan| write_text(out, plan))?;
            written?;
            Ok(response_opcode::TEXT)
        }
        _ => Err(ExecError::Protocol(ProtocolError::UnknownOpcode(
            request.opcode(),
        ))),
    }
}

/// The statements of [`reads_snapshot`] that are not streams, on a fresh
/// snapshot of `reader`. `Stats` reads the shared pool counters, which belong
/// to no snapshot.
fn run_read(
    reader: &ReadHandle,
    max_age: Duration,
    request: &Request<'_>,
    out: &mut Vec<u8>,
) -> Result<u8, ExecError> {
    if matches!(request, Request::Stats) {
        return write_pool_stats(out, reader.pool_stats()?);
    }
    let snapshot = reader.snapshot()?;
    let taken = Instant::now();
    let result = match request {
        Request::Verify => write_verify(out, &snapshot),
        _ => run_query(&snapshot, request, out),
    };
    // The snapshot is released first, whatever the verdict.
    drop(snapshot);
    if taken.elapsed() >= max_age {
        return Err(ExecError::SnapshotTooOld);
    }
    result
}

fn write_pool_stats(
    out: &mut Vec<u8>,
    s: crate::storage::pager::PoolStats,
) -> Result<u8, ExecError> {
    write_info(
        out,
        &[
            ("hits", int(s.hits)),
            ("misses", int(s.misses)),
            ("evictions", int(s.evictions)),
            ("write_backs", int(s.write_backs)),
        ],
    )
}

fn write_verify(out: &mut Vec<u8>, src: &impl ReadSource) -> Result<u8, ExecError> {
    let s = src.read_view()?.verify()?;
    write_info(
        out,
        &[
            ("height", int(s.height)),
            ("entries", int(s.entries)),
            ("node_pages", int(s.node_pages)),
            ("overflow_pages", int(s.overflow_pages)),
        ],
    )
}

/// The index and maintenance statements of [`run`].
fn run_admin(db: &mut Database, request: &Request<'_>, out: &mut Vec<u8>) -> Result<u8, ExecError> {
    match request {
        Request::CreateIndex {
            model,
            name,
            fields,
            unique,
        } => {
            db.create_index(model, name, fields, *unique)?;
            reply(out, &Response::Ok)
        }
        Request::DropIndex { model, name } => {
            db.drop_index(model, name)?;
            reply(out, &Response::Ok)
        }
        Request::Checkpoint => {
            let before = db.engine().pager().wal().end();
            db.engine_mut().pager_mut().checkpoint()?;
            let after = db.engine().pager().wal().end();
            write_info(
                out,
                &[("wal_before", int(before)), ("wal_after", int(after))],
            )
        }
        Request::Stats => write_pool_stats(out, db.engine().pager().pool_stats()?),
        Request::Verify => write_verify(out, db),
        _ => Err(ExecError::Protocol(ProtocolError::UnknownOpcode(
            request.opcode(),
        ))),
    }
}

fn write_result(out: &mut Vec<u8>, r: exec::UpdateResult) -> Result<u8, ExecError> {
    reply(
        out,
        &Response::WriteResult {
            matched: r.matched,
            modified: r.modified,
        },
    )
}

/// `FindById`: the document is read straight into `out`, and the header and
/// the `Found` prefix are inserted in front of it, so no second buffer is
/// needed (one `memmove` of the document).
fn find_by_id(
    src: &impl ReadSource,
    model: &str,
    id: crate::document::Uuid,
    out: &mut Vec<u8>,
) -> Result<u8, ExecError> {
    if !src.read_view()?.find(model, id, out)? {
        begin_frame(out);
        return reply(out, &Response::Found(None));
    }
    let len = u32::try_from(out.len()).map_err(|_| ProtocolError::LengthOverflow)?;
    let prefix = std::iter::repeat_n(0u8, HEADER_LEN)
        .chain(std::iter::once(1u8))
        .chain(len.to_le_bytes());
    drop(out.splice(0..0, prefix));
    Ok(response_opcode::FOUND)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{Uuid, Value};
    use crate::protocol::MAX_FRAME_BODY;
    use crate::query;
    use crate::storage::pager::disk::PagerOptions;
    use anyhow::{Context, ensure};

    fn temp_db() -> anyhow::Result<(tempfile::TempDir, Database)> {
        let dir = tempfile::tempdir()?;
        let db = Database::create(&dir.path().join("t.db"), PagerOptions::default())?;
        Ok((dir, db))
    }

    fn doc(json: &str) -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        query::parse_json(json, &mut out)?;
        Ok(out)
    }

    fn doc_with_id(id: Uuid, json: &str) -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut b = DocumentBuilder::new(&mut out);
        b.key("_id")?;
        b.uuid(id)?;
        crate::document::json::parse_into_mode(
            json,
            &mut b,
            crate::document::json::JsonMode::Extended,
        )?;
        b.finish()?;
        Ok(out)
    }

    /// Runs `request` and returns the reply frame header and body.
    fn call(db: &mut Database, request: &Request<'_>) -> anyhow::Result<(FrameHeader, Vec<u8>)> {
        let mut out = Vec::new();
        execute(db, 7, request, &mut out)?;
        let header = FrameHeader::decode(&out)?;
        ensure!(header.request_id == 7 && !header.more);
        ensure!(out.len().checked_sub(HEADER_LEN) == Some(usize::try_from(header.body_len)?));
        Ok((header, out.get(HEADER_LEN..).context("body")?.to_vec()))
    }

    fn error_code(db: &mut Database, request: &Request<'_>) -> anyhow::Result<ErrorCode> {
        let (h, body) = call(db, request)?;
        Response::decode(h.opcode, h.more, &body)?
            .error_code()
            .context("not an error reply")
    }

    #[test]
    fn empty_doc_constant_matches_the_builder() -> anyhow::Result<()> {
        let mut out = Vec::new();
        DocumentBuilder::new(&mut out).finish()?;
        ensure!(out == EMPTY_DOC);
        ensure!(DocumentRef::parse(&EMPTY_DOC)?.root().is_empty());
        Ok(())
    }

    /// Decodes `request`'s reply with `check`.
    fn expect(
        db: &mut Database,
        request: &Request<'_>,
        check: impl FnOnce(Response<'_>) -> bool,
    ) -> anyhow::Result<()> {
        let (h, b) = call(db, request)?;
        let response = Response::decode(h.opcode, h.more, &b)?;
        ensure!(check(response), "unexpected reply to {request:?}");
        Ok(())
    }

    /// A model `m` with an int64 schema for `n` and one document `{n: 1}`.
    fn model_with_one_doc(db: &mut Database) -> anyhow::Result<(Uuid, Vec<u8>)> {
        let schema = doc(r#"{"properties":{"n":{"type":"int64"}}}"#)?;
        let schema = Some(DocumentRef::parse(&schema)?);
        expect(db, &Request::CreateModel { name: "m", schema }, |r| {
            matches!(r, Response::Ok)
        })?;
        let id = Uuid::now_v7()?;
        let bytes = doc_with_id(id, r#"{"n":1}"#)?;
        let d = DocumentRef::parse(&bytes)?;
        expect(
            db,
            &Request::Insert { model: "m", doc: d },
            |r| matches!(r, Response::Id(i) if i == id),
        )?;
        Ok((id, bytes))
    }

    #[test]
    fn documents_round_trip_by_id() -> anyhow::Result<()> {
        let (_dir, mut db) = temp_db()?;
        let (id, bytes) = model_with_one_doc(&mut db)?;

        expect(
            &mut db,
            &Request::FindById { model: "m", id },
            |r| matches!(r, Response::Found(Some(d)) if d.as_bytes() == bytes),
        )?;
        let missing = Uuid::now_v7()?;
        let request = Request::FindById {
            model: "m",
            id: missing,
        };
        expect(&mut db, &request, |r| matches!(r, Response::Found(None)))?;

        let bytes2 = doc_with_id(id, r#"{"n":2}"#)?;
        let d2 = DocumentRef::parse(&bytes2)?;
        expect(
            &mut db,
            &Request::Replace {
                model: "m",
                doc: d2,
            },
            |r| matches!(r, Response::Ok),
        )?;
        expect(
            &mut db,
            &Request::FindById { model: "m", id },
            |r| matches!(r, Response::Found(Some(d)) if d.as_bytes() == bytes2),
        )?;

        let delete = Request::DeleteById { model: "m", id };
        expect(&mut db, &delete, |r| matches!(r, Response::Deleted(true)))?;
        expect(&mut db, &delete, |r| matches!(r, Response::Deleted(false)))?;
        expect(&mut db, &Request::DropModel { name: "m" }, |r| {
            matches!(r, Response::Ok)
        })
    }

    #[test]
    fn filters_updates_and_indexes() -> anyhow::Result<()> {
        let (_dir, mut db) = temp_db()?;
        model_with_one_doc(&mut db)?;
        let all = doc("{}")?;
        let all = DocumentRef::parse(&all)?;
        let count = |filter| Request::Count { model: "m", filter };
        expect(&mut db, &count(None), |r| matches!(r, Response::Count(1)))?;
        expect(&mut db, &count(Some(all)), |r| {
            matches!(r, Response::Count(1))
        })?;

        let upd = doc(r#"{"$inc":{"n":5}}"#)?;
        let update = DocumentRef::parse(&upd)?;
        let written = |r: Response<'_>| {
            matches!(
                r,
                Response::WriteResult {
                    matched: 1,
                    modified: 1
                }
            )
        };
        let (model, filter) = ("m", all);
        let many = Request::UpdateMany {
            model,
            filter,
            update,
        };
        expect(&mut db, &many, written)?;
        let one = Request::UpdateOne {
            model,
            filter,
            update,
        };
        expect(&mut db, &one, written)?;

        let create = Request::CreateIndex {
            model: "m",
            name: "by_n",
            fields: vec!["n"],
            unique: false,
        };
        expect(&mut db, &create, |r| matches!(r, Response::Ok))?;
        let filter_bytes = doc(r#"{"n":11}"#)?;
        let find = crate::protocol::FindRequest {
            model: "m",
            filter: DocumentRef::parse(&filter_bytes)?,
            projection: None,
            skip: 0,
            limit: None,
            reverse: false,
        };
        expect(
            &mut db,
            &Request::Explain(find),
            |r| matches!(r, Response::Text(t) if t.contains("by_n")),
        )?;
        let drop_index = Request::DropIndex {
            model: "m",
            name: "by_n",
        };
        expect(&mut db, &drop_index, |r| matches!(r, Response::Ok))?;

        let delete = Request::DeleteMany { model: "m", filter };
        expect(&mut db, &delete, |r| matches!(r, Response::Count(1)))?;
        expect(&mut db, &delete, |r| matches!(r, Response::Count(0)))
    }

    #[test]
    fn maintenance_replies_are_info_documents_with_fixed_keys() -> anyhow::Result<()> {
        let (_dir, mut db) = temp_db()?;
        model_with_one_doc(&mut db)?;
        for (request, keys) in [
            (Request::Checkpoint, ["wal_after", "wal_before"].as_slice()),
            (
                Request::Stats,
                ["evictions", "hits", "misses", "write_backs"].as_slice(),
            ),
            (
                Request::Verify,
                ["entries", "height", "node_pages", "overflow_pages"].as_slice(),
            ),
        ] {
            let (h, b) = call(&mut db, &request)?;
            let Response::Info(info) = Response::decode(h.opcode, false, &b)? else {
                anyhow::bail!("not Info");
            };
            let got: Vec<&str> = info.root().into_iter().map(|(k, _)| k).collect();
            ensure!(got == keys, "{got:?}");
            ensure!(
                info.root()
                    .into_iter()
                    .all(|(_, v)| matches!(v, Value::Int64(_)))
            );
        }
        Ok(())
    }

    #[test]
    fn errors_map_to_their_codes_with_the_engine_text() -> anyhow::Result<()> {
        let (_dir, mut db) = temp_db()?;
        let bytes = doc(r#"{"a":1}"#)?;
        let no_id = DocumentRef::parse(&bytes)?;
        ensure!(
            error_code(&mut db, &Request::DropModel { name: "nope" })? == ErrorCode::ModelNotFound
        );
        ensure!(
            error_code(&mut db, &Request::DropModel { name: "1bad" })? == ErrorCode::InvalidName
        );
        // MissingId is decided before the model is looked up.
        ensure!(
            error_code(
                &mut db,
                &Request::Insert {
                    model: "nope",
                    doc: no_id
                }
            )? == ErrorCode::MissingId
        );
        ensure!(
            error_code(
                &mut db,
                &Request::Replace {
                    model: "nope",
                    doc: no_id
                }
            )? == ErrorCode::MissingId
        );
        let schema = doc(r#"{"bogus":1}"#)?;
        ensure!(
            error_code(
                &mut db,
                &Request::CreateModel {
                    name: "m",
                    schema: Some(DocumentRef::parse(&schema)?)
                }
            )? == ErrorCode::InvalidSchema
        );
        let (h, b) = call(&mut db, &Request::DropModel { name: "nope" })?;
        match Response::decode(h.opcode, false, &b)? {
            Response::Error {
                retryable,
                txn_state,
                message,
                ..
            } => {
                ensure!(!retryable && txn_state == TxnState::None);
                ensure!(message == CatalogError::ModelNotFound.to_string());
            }
            other => anyhow::bail!("{other:?}"),
        }
        Ok(())
    }

    #[test]
    fn a_failed_statement_leaves_the_database_as_it_was() -> anyhow::Result<()> {
        let (_dir, mut db) = temp_db()?;
        let schema = doc(r#"{"required":["n"]}"#)?;
        call(
            &mut db,
            &Request::CreateModel {
                name: "m",
                schema: Some(DocumentRef::parse(&schema)?),
            },
        )?;
        let id = Uuid::now_v7()?;
        let bytes = doc_with_id(id, "{}")?;
        let d = DocumentRef::parse(&bytes)?;
        ensure!(
            error_code(&mut db, &Request::Insert { model: "m", doc: d })? == ErrorCode::Validation
        );
        let ok = doc_with_id(id, r#"{"n":1}"#)?;
        let ok = DocumentRef::parse(&ok)?;
        let (h, b) = call(
            &mut db,
            &Request::Insert {
                model: "m",
                doc: ok,
            },
        )?;
        ensure!(matches!(
            Response::decode(h.opcode, false, &b)?,
            Response::Id(_)
        ));
        ensure!(
            error_code(
                &mut db,
                &Request::Insert {
                    model: "m",
                    doc: ok
                }
            )? == ErrorCode::DuplicateId
        );
        db.verify()?;
        Ok(())
    }

    #[test]
    fn a_long_error_text_is_cut_on_a_character_boundary() -> anyhow::Result<()> {
        let long = "é".repeat(MAX_TEXT);
        let mut out = Vec::new();
        write_error(&mut out, 3, ErrorCode::Internal, TxnState::None, &long)?;
        let h = FrameHeader::decode(&out)?;
        let body = out.get(HEADER_LEN..).context("body")?;
        let Response::Error { message, .. } = Response::decode(h.opcode, false, body)? else {
            anyhow::bail!("not an error");
        };
        ensure!(message.len() <= MAX_TEXT && !message.is_empty());
        ensure!(message.chars().all(|c| c == 'é'));
        ensure!(out.len() <= MAX_FRAME_BODY);
        Ok(())
    }

    #[test]
    fn route_splits_the_opcodes() -> anyhow::Result<()> {
        ensure!(route(&Request::Ping) == Route::Ping);
        ensure!(route(&Request::Stats) == Route::Statement);
        ensure!(route(&Request::ListModels) == Route::Streaming);
        ensure!(route(&Request::Begin) == Route::Transaction);
        Ok(())
    }
}
