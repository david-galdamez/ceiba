//! Streamed replies (ADR 0017 and ADR 0018): `Find`, `Aggregate`,
//! `ListModels` and `ListIndexes`.
//!
//! The statement runs on a blocking thread under the database lock and hands
//! finished frames to the connection task through a bounded channel. The
//! connection only writes them: it knows nothing about batches. An
//! [`Emitter`] on the blocking side builds the frames.
//!
//! A stream is `Batch* Done` or `Batch* Error`. `MORE` is set on every batch
//! but the last, so the emitter holds one finished batch back until it knows
//! whether another one follows. A stream with no document is just `Done(0)`,
//! and an `Error` can follow any number of batches (the batches before it have
//! `MORE` set, because the failure was not known when they were sent).
//!
//! Backpressure: `blocking_send` waits when the channel is full, so a slow
//! reader stalls the scan and keeps the lock (ADR 0017, section 4). When the
//! connection drops the receiver, `blocking_send` fails, [`Emitter::push`]
//! returns `Break`, the engine stops the scan and the lock is released.
//!
//! Frame buffers cross the channel by move. The connection sends each one back
//! through the `spare` channel after writing it, so a long stream reuses a few
//! buffers instead of allocating one per batch.

use std::fmt::Display;
use std::ops::ControlFlow;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::Sender;

use super::dispatch::{ExecError, Outcome, begin_frame, finish_frame, write_error, write_text};
use crate::catalog::{CatalogError, ReadSource};
use crate::document::{DocumentBuilder, Value};
use crate::protocol::{
    BodyWriter, ErrorCode, HEADER_LEN, MAX_FRAME_BODY, ProtocolError, Request, Response, TxnState,
    response_opcode,
};
use crate::query::exec::{self, FindOptions};
use crate::query::filter::Filter;
use crate::query::projection::Projection;
use crate::query::{self, Pipeline, QueryError};
use crate::storage::engine::Direction;
use crate::storage::pager::snapshot::ReadHandle;

/// Bytes of a `Batch` body before the documents: the `u32` count.
const COUNT_LEN: usize = 4;
/// Bytes in front of each document of a batch: its `u32` length.
const DOC_PREFIX: usize = 4;
/// Room kept below the frame limit for the batch count and the length prefix of
/// one document.
const FRAME_MARGIN: usize = 64;

/// What the statement left to send once it finished without an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// The documents are all pushed: send the last batch and `Done`.
    Done,
    /// The statement already sent its whole reply (an `explain` text).
    Sent,
}

/// Builds the frames of one stream and sends them to the connection.
pub(super) struct Emitter {
    frames: Sender<Vec<u8>>,
    spare: Receiver<Vec<u8>>,
    request_id: u32,
    /// Body size at which a batch is closed.
    target: usize,
    /// The batch being filled: header space, count space and documents.
    current: Vec<u8>,
    count: u32,
    /// A closed batch waiting for the next one, so its `MORE` flag is known.
    held: Option<(Vec<u8>, u32)>,
    /// Documents pushed so far.
    total: u64,
    /// The receiver is gone: stop building and sending.
    closed: bool,
    /// A frame could not be built; reported as `Internal` at the end.
    fault: Option<ProtocolError>,
    /// When the snapshot of the stream is too old to send another batch
    /// (`None`: no limit, as for a stream under the database lock).
    deadline: Option<Instant>,
    /// A batch was about to be sent after the deadline: the scan stops, no
    /// more batches go out and the stream ends with `SnapshotTooOld`.
    expired: bool,
}

impl Emitter {
    /// An emitter that sends on `frames` and takes empty buffers from `spare`.
    /// `target` is the batch size in bytes (at least 1).
    pub(super) fn new(
        frames: Sender<Vec<u8>>,
        spare: Receiver<Vec<u8>>,
        request_id: u32,
        target: u32,
    ) -> Self {
        let max = MAX_FRAME_BODY.saturating_sub(FRAME_MARGIN).max(1);
        let target = usize::try_from(target).unwrap_or(max).clamp(1, max);
        let mut current = spare.try_recv().unwrap_or_default();
        start_batch(&mut current);
        Self {
            frames,
            spare,
            request_id,
            target,
            current,
            count: 0,
            held: None,
            total: 0,
            closed: false,
            fault: None,
            deadline: None,
            expired: false,
        }
    }

    /// Limits the stream to `max_age` from now: the snapshot was taken just
    /// before. A batch that would be sent at or after that time is dropped
    /// and the stream ends with `SnapshotTooOld`. The check runs at each
    /// batch boundary, so a client that stalls the channel finds the error
    /// when it reads on.
    pub(super) fn expire_after(&mut self, max_age: Duration) {
        self.deadline = Instant::now().checked_add(max_age);
    }

    /// Limits the stream to a fixed `deadline`, for a snapshot that was taken
    /// earlier (a read-only transaction). `None` means no limit.
    pub(super) const fn expire_at(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    /// Adds one document to the stream. `Break` means the stream is over (the
    /// receiver is gone or a frame could not be built): stop the scan.
    pub(super) fn push(&mut self, doc: &[u8]) -> ControlFlow<()> {
        if self.closed || self.expired || self.fault.is_some() {
            return ControlFlow::Break(());
        }
        let Ok(len) = u32::try_from(doc.len()) else {
            self.fault = Some(ProtocolError::LengthOverflow);
            return ControlFlow::Break(());
        };
        // Close the batch before it would pass the target, unless it is empty:
        // a batch holds at least one document, and a single document is at
        // most `MAX_DOCUMENT_SIZE`, which fits a frame.
        let body = self.current.len().saturating_sub(HEADER_LEN);
        let grown = body.saturating_add(DOC_PREFIX).saturating_add(doc.len());
        if self.count > 0 && grown > self.target {
            self.rotate();
        }
        self.current.extend_from_slice(&len.to_le_bytes());
        self.current.extend_from_slice(doc);
        self.count = self.count.saturating_add(1);
        self.total = self.total.saturating_add(1);
        if self.closed || self.expired {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }

    /// Sends `text` as the whole reply (the `Text` of an `explain`).
    fn send_text(&mut self, text: &dyn Display) -> Result<(), ProtocolError> {
        let mut buf = self.buffer();
        begin_frame(&mut buf);
        write_text(&mut buf, text)?;
        finish_frame(&mut buf, self.request_id, response_opcode::TEXT, false)?;
        self.send(buf);
        Ok(())
    }

    /// Sends the end of the stream: the last batch and `Done`, or the batches
    /// and an `Error`. A stream whose last batches cannot be sent (too old, or
    /// a frame that cannot be built) ends with the `Error`. `state` gives the
    /// `txn_state` of that frame from the code it sends, which need not be the
    /// one in `result`. Does nothing when the receiver is gone.
    fn finish(
        &mut self,
        result: Result<Ending, ExecError>,
        state: impl FnOnce(ErrorCode) -> TxnState,
    ) -> Result<Outcome, ProtocolError> {
        // Send the last batches before choosing the ending: this can expire
        // the stream or set a fault, and then there must be no `Done`.
        if matches!(result, Ok(Ending::Done)) && self.fault.is_none() {
            self.flush(false);
        }
        let result = self
            .fault
            .take()
            .map_or(result, |fault| Err(ExecError::Protocol(fault)));
        // An expired stream reports it even if the scan reached its end.
        let result = if self.expired && result.is_ok() {
            Err(ExecError::SnapshotTooOld)
        } else {
            result
        };
        match result {
            Ok(Ending::Sent) => Ok(Outcome::Replied),
            Ok(Ending::Done) => {
                let mut buf = self.buffer();
                begin_frame(&mut buf);
                let opcode =
                    Response::Done { total: self.total }.encode(&mut BodyWriter::new(&mut buf))?;
                finish_frame(&mut buf, self.request_id, opcode, false)?;
                self.send(buf);
                Ok(Outcome::Replied)
            }
            Err(e) => {
                // The batches already built were announced as not last.
                self.flush(true);
                let code = e.code();
                let mut buf = self.buffer();
                write_error(&mut buf, self.request_id, code, state(code), &e)?;
                self.send(buf);
                Ok(if code == ErrorCode::Poisoned {
                    Outcome::Fatal
                } else {
                    Outcome::Replied
                })
            }
        }
    }

    /// An empty buffer: one the connection sent back, or a new one.
    fn buffer(&self) -> Vec<u8> {
        self.spare.try_recv().unwrap_or_default()
    }

    /// Closes the current batch and sends the one held before it.
    fn rotate(&mut self) {
        let mut next = self.buffer();
        start_batch(&mut next);
        let full = std::mem::replace(&mut self.current, next);
        let count = std::mem::take(&mut self.count);
        if let Some((prev, n)) = self.held.replace((full, count)) {
            self.send_batch(prev, n, true);
        }
    }

    /// Sends every batch built so far. `more` is the flag of the last one.
    fn flush(&mut self, more: bool) {
        if self.count > 0 {
            let full = std::mem::take(&mut self.current);
            let count = std::mem::take(&mut self.count);
            if let Some((prev, n)) = self.held.replace((full, count)) {
                self.send_batch(prev, n, true);
            }
        }
        if let Some((last, n)) = self.held.take() {
            self.send_batch(last, n, more);
        }
    }

    /// Writes the count and the header of a batch frame and sends it.
    fn send_batch(&mut self, mut buf: Vec<u8>, count: u32, more: bool) {
        if self.expired || self.deadline.is_some_and(|at| Instant::now() >= at) {
            self.expired = true;
            return;
        }
        let sealed = buf
            .get_mut(HEADER_LEN..HEADER_LEN.saturating_add(COUNT_LEN))
            .map(|slot| slot.copy_from_slice(&count.to_le_bytes()))
            .ok_or(ProtocolError::LengthOverflow)
            .and_then(|()| finish_frame(&mut buf, self.request_id, response_opcode::BATCH, more));
        match sealed {
            Ok(()) => self.send(buf),
            Err(e) => self.fault = Some(e),
        }
    }

    /// Hands a frame to the connection; waits while the channel is full. A
    /// closed channel marks the stream as over.
    fn send(&mut self, frame: Vec<u8>) {
        if !self.closed && self.frames.blocking_send(frame).is_err() {
            self.closed = true;
        }
    }
}

/// Starts a batch frame in `buf`: the header space and the count space.
fn start_batch(buf: &mut Vec<u8>) {
    begin_frame(buf);
    buf.extend_from_slice(&[0u8; COUNT_LEN]);
}

/// Decodes the request frame `body`, runs it on `src` (the writer's guard or a
/// snapshot) and sends its frames through `emitter`. `state` gives the
/// `txn_state` of an error reply from its code.
///
/// Like the statements, Like `dispatch::execute_frame`, the request is decoded again
/// here because it borrows the buffer that moved to the blocking thread.
///
/// # Errors
/// A [`ProtocolError`] if the body does not decode or a frame cannot be built.
pub(super) fn execute_stream(
    src: &impl ReadSource,
    opcode: u8,
    body: &[u8],
    emitter: &mut Emitter,
    state: impl FnOnce(ErrorCode) -> TxnState,
) -> Result<Outcome, ProtocolError> {
    let request = Request::decode(opcode, body)?;
    let result = run(src, &request, emitter);
    emitter.finish(result, state)
}

/// [`execute_stream`] on a fresh snapshot of `reader`, which takes no lock
/// (ADR 0019). The snapshot lives until the stream ends: when it finishes,
/// fails, or the receiver is dropped (the emitter then breaks the scan). It is
/// dropped before this returns, so a checkpoint is blocked no longer than the
/// stream runs. There is no transaction here, so errors report
/// `TxnState::None`.
///
/// The snapshot may live `max_age` (see [`Emitter::expire_after`]). The scan
/// runs, then the snapshot is dropped, and only then is the last frame (the
/// final batch and `Done`, or the `Error`) sent, so a client that stalls on a
/// full channel cannot pin the snapshot with it.
///
/// # Errors
/// A [`ProtocolError`] if the body does not decode or a frame cannot be built.
pub(super) fn execute_snapshot_stream(
    reader: &ReadHandle,
    max_age: Duration,
    opcode: u8,
    body: &[u8],
    emitter: &mut Emitter,
) -> Result<Outcome, ProtocolError> {
    match reader.snapshot() {
        Ok(snapshot) => {
            emitter.expire_after(max_age);
            let request = Request::decode(opcode, body)?;
            let result = run(&snapshot, &request, emitter);
            drop(snapshot);
            emitter.finish(result, |_| TxnState::None)
        }
        Err(e) => emitter.finish(Err(ExecError::Pager(e)), |_| TxnState::None),
    }
}

fn run(db: &impl ReadSource, request: &Request<'_>, em: &mut Emitter) -> Result<Ending, ExecError> {
    match request {
        Request::Find(f) => {
            let filter = Filter::new(f.filter.root())?;
            let projection = f
                .projection
                .map(|p| Projection::new(p.root()))
                .transpose()?;
            let options = FindOptions {
                projection: projection.as_ref(),
                skip: f.skip,
                limit: f.limit,
                direction: if f.reverse {
                    Direction::Reverse
                } else {
                    Direction::Forward
                },
            };
            exec::find(db, f.model, &filter, options, |doc| {
                Ok(em.push(doc.as_bytes()))
            })?;
            Ok(Ending::Done)
        }
        Request::Aggregate {
            model,
            pipeline,
            explain,
        } => {
            let Some(Value::Array(stages)) = pipeline.root().get("pipeline") else {
                return Err(QueryError::InvalidPipeline {
                    path: String::new(),
                    reason: "a pipeline must be an array",
                }
                .into());
            };
            let p = Pipeline::new(stages)?;
            if *explain {
                query::explain_aggregate(db, model, &p, |plan| em.send_text(plan))??;
                return Ok(Ending::Sent);
            }
            query::aggregate(db, model, &p, |doc| Ok(em.push(doc.as_bytes())))?;
            Ok(Ending::Done)
        }
        Request::ListModels => {
            list_models(db, em)?;
            Ok(Ending::Done)
        }
        Request::ListIndexes { model } => {
            list_indexes(db, model, em)?;
            Ok(Ending::Done)
        }
        _ => Err(ExecError::Protocol(ProtocolError::UnknownOpcode(
            request.opcode(),
        ))),
    }
}

/// One document `{name, schema?}` per model, in name order. After the stream
/// is over the catalog scan finishes without building more documents: it is a
/// few entries, so it is not worth an early exit.
fn list_models(db: &impl ReadSource, em: &mut Emitter) -> Result<(), CatalogError> {
    let mut doc = Vec::new();
    db.read_view()?.models(|name, descriptor| {
        doc.clear();
        let mut b = DocumentBuilder::new(&mut doc);
        b.key("name")?;
        b.string(name.as_str())?;
        if let Some(schema) = descriptor.schema {
            b.key("schema")?;
            b.value(Value::Object(schema))?;
        }
        b.finish()?;
        let _ = em.push(&doc);
        Ok(())
    })
}

/// One document `{name, fields: [...], unique}` per index, in creation order.
fn list_indexes(db: &impl ReadSource, model: &str, em: &mut Emitter) -> Result<(), CatalogError> {
    let mut doc = Vec::new();
    db.read_view()?.indexes(model, |index| {
        doc.clear();
        let mut b = DocumentBuilder::new(&mut doc);
        b.key("name")?;
        b.string(index.name())?;
        b.key("fields")?;
        b.begin_array()?;
        for field in index.fields() {
            b.string(field)?;
        }
        b.end()?;
        b.key("unique")?;
        b.bool(index.unique())?;
        b.finish()?;
        let _ = em.push(&doc);
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{FrameHeader, opcode};
    use crate::storage::pager::disk::PagerOptions;
    use anyhow::{Context, bail, ensure};
    use tokio::sync::mpsc;

    /// A frame the emitter sent, decoded to what the tests check.
    #[derive(Debug, PartialEq, Eq)]
    enum Seen {
        Batch { more: bool, docs: Vec<Vec<u8>> },
        Done(u64),
        Error(u16),
    }

    fn decode(frame: &[u8]) -> anyhow::Result<Seen> {
        let header = FrameHeader::decode(frame)?;
        ensure!(header.request_id == 9);
        let body = frame.get(HEADER_LEN..).context("body")?;
        ensure!(usize::try_from(header.body_len)? == body.len());
        Ok(match Response::decode(header.opcode, header.more, body)? {
            Response::Batch { more, docs } => Seen::Batch {
                more,
                docs: docs
                    .docs()
                    .map(|d| d.map(|d| d.as_bytes().to_vec()))
                    .collect::<Result<_, _>>()?,
            },
            Response::Done { total } => Seen::Done(total),
            Response::Error { code, .. } => Seen::Error(code),
            other => bail!("{other:?}"),
        })
    }

    fn doc(n: u8) -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut b = DocumentBuilder::new(&mut out);
        b.key("n")?;
        b.int64(i64::from(n))?;
        b.finish()?;
        Ok(out)
    }

    /// Pushes `n` documents with batches of `target` bytes, ends with `end`,
    /// and returns the frames in order.
    fn run_emitter(
        n: u8,
        target: u32,
        end: Result<Ending, ExecError>,
    ) -> anyhow::Result<Vec<Seen>> {
        run_emitter_until(n, target, None, end)
    }

    /// [`run_emitter`] with a `deadline` that is set after the pushes, so only
    /// the batches that `finish` sends are checked against it.
    fn run_emitter_until(
        n: u8,
        target: u32,
        deadline: Option<Instant>,
        end: Result<Ending, ExecError>,
    ) -> anyhow::Result<Vec<Seen>> {
        let (tx, mut rx) = mpsc::channel(256);
        let (_spare_tx, spare_rx) = std::sync::mpsc::channel();
        let mut em = Emitter::new(tx, spare_rx, 9, target);
        for i in 0..n {
            ensure!(em.push(&doc(i)?).is_continue());
        }
        em.expire_at(deadline);
        em.finish(end, |_| TxnState::None)?;
        drop(em);
        let mut seen = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            seen.push(decode(&frame)?);
        }
        Ok(seen)
    }

    fn batch_docs(seen: &[Seen]) -> Vec<usize> {
        seen.iter()
            .filter_map(|s| match s {
                Seen::Batch { docs, .. } => Some(docs.len()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn an_empty_stream_is_just_done() -> anyhow::Result<()> {
        ensure!(run_emitter(0, 1024, Ok(Ending::Done))? == [Seen::Done(0)]);
        Ok(())
    }

    #[test]
    fn more_is_set_on_every_batch_but_the_last() -> anyhow::Result<()> {
        // A document is 33 bytes, 37 in a batch: 3 fit in 120 bytes.
        let seen = run_emitter(7, 120, Ok(Ending::Done))?;
        ensure!(batch_docs(&seen) == [3, 3, 1], "{seen:?}");
        let flags: Vec<bool> = seen
            .iter()
            .filter_map(|s| match s {
                Seen::Batch { more, .. } => Some(*more),
                _ => None,
            })
            .collect();
        ensure!(flags == [true, true, false]);
        ensure!(seen.last() == Some(&Seen::Done(7)));
        let mut all = Vec::new();
        for s in &seen {
            if let Seen::Batch { docs, .. } = s {
                all.extend(docs.iter().cloned());
            }
        }
        let expected = (0..7).map(doc).collect::<Result<Vec<_>, _>>()?;
        ensure!(all == expected, "documents out of order");
        Ok(())
    }

    #[test]
    fn a_full_last_batch_is_not_followed_by_an_empty_one() -> anyhow::Result<()> {
        let seen = run_emitter(6, 120, Ok(Ending::Done))?;
        ensure!(batch_docs(&seen) == [3, 3], "{seen:?}");
        ensure!(matches!(seen.get(1), Some(Seen::Batch { more: false, .. })));
        Ok(())
    }

    #[test]
    fn every_batch_holds_at_least_one_document() -> anyhow::Result<()> {
        let seen = run_emitter(4, 1, Ok(Ending::Done))?;
        ensure!(batch_docs(&seen) == [1, 1, 1, 1], "{seen:?}");
        // A target of 0 is treated as 1.
        let seen = run_emitter(2, 0, Ok(Ending::Done))?;
        ensure!(batch_docs(&seen) == [1, 1]);
        Ok(())
    }

    #[test]
    fn an_error_follows_the_batches_already_built() -> anyhow::Result<()> {
        let failure = ExecError::Query(QueryError::MemoryLimit { stage: "$sort" });
        let seen = run_emitter(5, 120, Err(failure))?;
        ensure!(batch_docs(&seen) == [3, 2], "{seen:?}");
        // Both batches say that more follows: the error was not known yet.
        ensure!(
            seen.iter()
                .all(|s| !matches!(s, Seen::Batch { more: false, .. }))
        );
        ensure!(seen.last() == Some(&Seen::Error(ErrorCode::MemoryLimit.to_u16())));
        Ok(())
    }

    #[test]
    fn an_expired_only_batch_ends_in_snapshot_too_old_not_done() -> anyhow::Result<()> {
        let seen = run_emitter_until(1, 1024, Some(Instant::now()), Ok(Ending::Done))?;
        let too_old = Seen::Error(ErrorCode::SnapshotTooOld.to_u16());
        ensure!(seen == [too_old], "{seen:?}");
        Ok(())
    }

    #[test]
    fn an_expired_stream_reports_the_state_of_snapshot_too_old() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("t.db");
        let mut db = crate::catalog::Database::create(&path, PagerOptions::default())?;
        db.create_model("m", None)?;
        let (tx, mut rx) = mpsc::channel(8);
        let (_spare_tx, spare_rx) = std::sync::mpsc::channel();
        let mut em = Emitter::new(tx, spare_rx, 9, 1024);
        // The scan succeeds: only `finish` finds the stream expired.
        em.expire_at(Some(Instant::now()));
        execute_stream(&db, opcode::LIST_MODELS, &[], &mut em, |code| {
            if code == ErrorCode::SnapshotTooOld {
                TxnState::Lost
            } else {
                TxnState::Open
            }
        })?;
        let frame = rx.try_recv()?;
        let body = frame.get(HEADER_LEN..).context("body")?;
        let reply = Response::decode(response_opcode::ERROR, false, body)?;
        ensure!(
            matches!(
                reply,
                Response::Error {
                    txn_state: TxnState::Lost,
                    ..
                }
            ),
            "{reply:?}"
        );
        Ok(())
    }

    #[test]
    fn a_deadline_before_the_last_flush_ends_in_snapshot_too_old() -> anyhow::Result<()> {
        // 4 batches (3, 3, 3, 1): the pushes send the first two.
        let seen = run_emitter_until(10, 120, Some(Instant::now()), Ok(Ending::Done))?;
        ensure!(batch_docs(&seen) == [3, 3], "{seen:?}");
        ensure!(
            seen.iter()
                .all(|s| !matches!(s, Seen::Batch { more: false, .. }))
        );
        ensure!(seen.len() == 3, "no `Done`: {seen:?}");
        ensure!(seen.last() == Some(&Seen::Error(ErrorCode::SnapshotTooOld.to_u16())));
        Ok(())
    }

    #[test]
    fn a_deadline_not_yet_passed_ends_in_done() -> anyhow::Result<()> {
        let later = Instant::now().checked_add(Duration::from_secs(3600));
        let seen = run_emitter_until(4, 120, later, Ok(Ending::Done))?;
        ensure!(batch_docs(&seen) == [3, 1], "{seen:?}");
        ensure!(matches!(seen.get(1), Some(Seen::Batch { more: false, .. })));
        ensure!(seen.last() == Some(&Seen::Done(4)));
        Ok(())
    }

    #[test]
    fn a_dropped_receiver_breaks_the_scan() -> anyhow::Result<()> {
        let (tx, rx) = mpsc::channel(1);
        let (_spare_tx, spare_rx) = std::sync::mpsc::channel();
        let mut em = Emitter::new(tx, spare_rx, 9, 1);
        drop(rx);
        // A batch is sent when the one after it closes (it is held back for
        // its `MORE` flag), so the failure shows on the third document.
        ensure!(em.push(&doc(0)?).is_continue());
        ensure!(em.push(&doc(1)?).is_continue());
        ensure!(em.push(&doc(2)?).is_break());
        ensure!(em.push(&doc(3)?).is_break());
        // Finishing sends nothing and does not panic or block.
        em.finish(Ok(Ending::Done), |_| TxnState::None)?;
        Ok(())
    }

    #[test]
    fn buffers_come_back_through_the_spare_channel() -> anyhow::Result<()> {
        let (tx, mut rx) = mpsc::channel(8);
        let (spare_tx, spare_rx) = std::sync::mpsc::channel();
        spare_tx.send(Vec::with_capacity(4096))?;
        let mut em = Emitter::new(tx, spare_rx, 9, 1);
        ensure!(em.current.capacity() >= 4096, "the spare buffer is reused");
        ensure!(em.push(&doc(0)?).is_continue());
        em.finish(Ok(Ending::Done), |_| TxnState::None)?;
        let first = rx.try_recv()?;
        ensure!(matches!(decode(&first)?, Seen::Batch { more: false, .. }));
        Ok(())
    }
}
