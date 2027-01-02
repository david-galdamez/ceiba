//! Streamed replies on the client (ADR 0018): `Batch* Done` or `Batch* Error`.
//!
//! A [`Cursor`] reads one frame at a time into the client's read buffer and
//! lends the documents of the current batch from it, one per
//! [`Cursor::next_document`] call. It is not an `Iterator`: a lent document borrows the
//! cursor, so it must be dropped before the next call (a lending iterator).
//!
//! Dropping a cursor before the end closes the connection: the rest of the
//! stream is not read, so the client cannot go on using the same socket. The
//! server notices at its next write and stops the scan. Draining instead would
//! block the caller for a whole result it does not want. To stop early without
//! losing the connection, ask for fewer documents (`limit`).
//!
//! The server holds the database lock for a stream only inside a write
//! transaction; closing the connection aborts it and frees the lock. Any other
//! stream reads from a snapshot and takes no lock. Closing the connection frees
//! that snapshot (ADR 0017, ADR 0019).

use std::net::Shutdown;

use super::statements::unexpected;
use super::{Client, ClientError, into_result};
use crate::document::DocumentRef;
use crate::protocol::{BodyReader, FindRequest, ProtocolError, Request, Response};

/// Bytes of a `Batch` body before the documents: the `u32` count.
const COUNT_LEN: usize = 4;

/// Where the stream is, to check the order of the frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// No batch yet: a `Batch` or `Done` may come.
    Start,
    /// The last batch had `MORE`: a `Batch` or an `Error` must follow.
    More,
    /// The last batch had no `MORE`: `Done` (or an `Error`) must follow.
    Last,
    /// `Done` or an `Error` was read: nothing follows.
    Ended,
}

/// The documents of one streamed reply, lent one at a time.
#[derive(Debug)]
pub struct Cursor<'c> {
    client: &'c mut Client,
    request_id: u32,
    phase: Phase,
    /// Documents of the current batch not lent yet.
    left: u32,
    /// Offset in the read buffer of the next document (its length prefix).
    pos: usize,
    /// Documents received in all batches, checked against `Done`.
    received: u64,
}

impl<'c> Cursor<'c> {
    /// Sends `request` and reads the first frame, so a server error (an
    /// unknown model, an invalid filter) is returned here and not by the first
    /// [`Cursor::next_document`].
    fn open(client: &'c mut Client, request: &Request<'_>) -> Result<Self, ClientError> {
        let request_id = client.send(request)?;
        let mut cursor = Self {
            client,
            request_id,
            phase: Phase::Start,
            left: 0,
            pos: COUNT_LEN,
            received: 0,
        };
        cursor.fill()?;
        Ok(cursor)
    }

    /// The next document, or `None` at the end of the stream. The document
    /// borrows the client's read buffer.
    ///
    /// # Errors
    /// `Server` when the stream ends in an `Error` (the documents before it were
    /// already returned; the connection stays usable); `ConnectionClosed`,
    /// `Io`, `Timeout` or `Protocol` for socket failures and frames that break
    /// ADR 0018, after which the connection is unusable.
    pub fn next_document(&mut self) -> Result<Option<DocumentRef<'_>>, ClientError> {
        if !self.fill()? {
            return Ok(None);
        }
        self.take().map(Some)
    }

    /// Reads frames until a document is ready (`true`) or the stream ended
    /// (`false`).
    fn fill(&mut self) -> Result<bool, ClientError> {
        while self.left == 0 {
            if self.phase == Phase::Ended {
                return Ok(false);
            }
            self.read_frame()?;
        }
        Ok(true)
    }

    /// Reads one frame and applies it to the stream state.
    fn read_frame(&mut self) -> Result<(), ClientError> {
        let client = &mut *self.client;
        let header = client.read_frame()?;
        if header.request_id != self.request_id && header.request_id != 0 {
            client.broken = true;
            return Err(ClientError::RequestIdMismatch {
                expected: self.request_id,
                got: header.request_id,
            });
        }
        let response = Response::decode(header.opcode, header.more, &client.read_buf)
            .inspect_err(|_| client.broken = true)?;
        match (response, self.phase) {
            (Response::Batch { more, docs }, Phase::Start | Phase::More) => {
                self.left = docs.len();
                self.pos = COUNT_LEN;
                self.received = self.received.saturating_add(u64::from(docs.len()));
                self.phase = if more { Phase::More } else { Phase::Last };
                Ok(())
            }
            (Response::Done { total }, Phase::Start | Phase::Last) if total == self.received => {
                self.phase = Phase::Ended;
                Ok(())
            }
            (error @ Response::Error { .. }, _) => {
                self.phase = Phase::Ended;
                into_result(error)
                    .map(drop)
                    .inspect_err(|e| client.broken |= e.is_shutting_down())
            }
            (other, _) => {
                client.broken = true;
                Err(unexpected("Batch, Done or Error in order", &other))
            }
        }
    }

    /// Lends the next document of the current batch. `fill` made sure there is
    /// one.
    fn take(&mut self) -> Result<DocumentRef<'_>, ClientError> {
        let bytes = self.client.read_buf.get(self.pos..);
        let Some(bytes) = bytes else {
            self.client.broken = true;
            return Err(ProtocolError::from(crate::protocol::MalformedReason::Truncated).into());
        };
        let mut reader = BodyReader::new(bytes);
        let doc = reader.doc().inspect_err(|_| self.client.broken = true)?;
        self.pos = self
            .pos
            .saturating_add(bytes.len().saturating_sub(reader.remaining()));
        self.left = self.left.saturating_sub(1);
        Ok(doc)
    }
}

impl Drop for Cursor<'_> {
    fn drop(&mut self) {
        if self.phase != Phase::Ended {
            self.client.broken = true;
            // Best effort: the socket may already be dead.
            drop(self.client.stream.shutdown(Shutdown::Both));
        }
    }
}

impl Client {
    /// Runs a query and returns its documents as a [`Cursor`]. Inside a write
    /// transaction the stream runs under the database lock. Otherwise it reads
    /// from a snapshot and takes no lock (see the module docs of `cursor`).
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `ModelNotFound`,
    /// `InvalidFilter` or `InvalidProjection` (returned here, before any
    /// document).
    pub fn find(&mut self, find: &FindRequest<'_>) -> Result<Cursor<'_>, ClientError> {
        Cursor::open(self, &Request::Find(*find))
    }

    /// Runs an aggregation pipeline, `{"pipeline": [...]}`, and returns the
    /// output documents.
    ///
    /// # Errors
    /// As [`Client::find`], with `InvalidPipeline` and `MemoryLimit`. A
    /// `MemoryLimit` or a corrupt document met later comes from
    /// [`Cursor::next_document`].
    pub fn aggregate(
        &mut self,
        model: &str,
        pipeline: &DocumentRef<'_>,
    ) -> Result<Cursor<'_>, ClientError> {
        Cursor::open(
            self,
            &Request::Aggregate {
                model,
                pipeline: *pipeline,
                explain: false,
            },
        )
    }

    /// Returns the plan line of an aggregation, without running it. The text
    /// borrows the client's read buffer.
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `ModelNotFound` or
    /// `InvalidPipeline`.
    pub fn explain_aggregate(
        &mut self,
        model: &str,
        pipeline: &DocumentRef<'_>,
    ) -> Result<&str, ClientError> {
        match self.call(&Request::Aggregate {
            model,
            pipeline: *pipeline,
            explain: true,
        })? {
            Response::Text(plan) => Ok(plan),
            other => Err(unexpected("Text", &other)),
        }
    }

    /// Lists the models as documents `{name, schema?}`, in name order.
    ///
    /// # Errors
    /// Any error of [`Client::call`].
    pub fn list_models(&mut self) -> Result<Cursor<'_>, ClientError> {
        Cursor::open(self, &Request::ListModels)
    }

    /// Lists the indexes of `model` as documents `{name, fields: [...],
    /// unique}`, in creation order.
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `ModelNotFound`.
    pub fn list_indexes(&mut self, model: &str) -> Result<Cursor<'_>, ClientError> {
        Cursor::open(self, &Request::ListIndexes { model })
    }
}
