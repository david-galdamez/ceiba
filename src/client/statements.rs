//! Typed methods for every request that gets one reply frame (ADR 0018).
//! Each builds a [`Request`], sends it with [`Client::call`] and checks the
//! shape of the reply. A reply that holds a document or text lends it from the
//! client's read buffer, so it must be dropped before the next call.
//!
//! The streaming requests (`Find`, `Aggregate`, `ListModels`, `ListIndexes`)
//! are in `cursor`.

use super::{Client, ClientError};
use crate::document::{DocumentRef, Uuid};
use crate::protocol::{FindRequest, Request, Response};

/// The reply of [`Client::update_many`] and [`Client::update_one`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteResult {
    /// Documents that matched the filter.
    pub matched: u64,
    /// Matched documents whose content changed.
    pub modified: u64,
}

pub(super) const fn unexpected(expected: &'static str, got: &Response<'_>) -> ClientError {
    ClientError::UnexpectedResponse {
        expected,
        got: got.opcode(),
    }
}

impl Client {
    /// Sends `request` and expects `Ok`.
    fn call_ok(&mut self, request: &Request<'_>) -> Result<(), ClientError> {
        match self.call(request)? {
            Response::Ok => Ok(()),
            other => Err(unexpected("Ok", &other)),
        }
    }

    /// Sends `request` and expects `Count`.
    fn call_count(&mut self, request: &Request<'_>) -> Result<u64, ClientError> {
        match self.call(request)? {
            Response::Count(n) => Ok(n),
            other => Err(unexpected("Count", &other)),
        }
    }

    /// Sends `request` and expects `WriteResult`.
    fn call_write(&mut self, request: &Request<'_>) -> Result<WriteResult, ClientError> {
        match self.call(request)? {
            Response::WriteResult { matched, modified } => Ok(WriteResult { matched, modified }),
            other => Err(unexpected("WriteResult", &other)),
        }
    }

    /// Sends `request` and expects `Info`.
    fn call_info(&mut self, request: &Request<'_>) -> Result<DocumentRef<'_>, ClientError> {
        match self.call(request)? {
            Response::Info(doc) => Ok(doc),
            other => Err(unexpected("Info", &other)),
        }
    }

    /// Opens a transaction. The server holds the database lock for this
    /// connection until [`Client::commit`] or [`Client::abort`]. Other
    /// connections can still read, on snapshots; their writes, DDL, `begin`
    /// and `checkpoint` wait for the lock (ADR 0015, ADR 0017, ADR 0019).
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `TransactionInProgress`,
    /// `TransactionTimedOut` (send [`Client::abort`] first) or the retryable
    /// `LockTimeout`.
    pub fn begin(&mut self) -> Result<(), ClientError> {
        self.call_ok(&Request::Begin)
    }

    /// Opens a read-only transaction: the server pins one snapshot of the
    /// database for this connection, so every read and stream until
    /// [`Client::commit`] or [`Client::abort`] sees the same commits, and no
    /// database lock is held (ADR 0019). A write or DDL statement gets
    /// `ReadOnlyTransaction`. Once there is a commit newer than the snapshot,
    /// a `Checkpoint` from any connection gets the retryable `CheckpointBusy`
    /// while the snapshot lives. The server drops the snapshot after the idle
    /// timeout (`TransactionTimedOut`) or the maximum snapshot age
    /// (`SnapshotTooOld`); send [`Client::abort`] then.
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `TransactionInProgress` or
    /// `TransactionTimedOut` (send [`Client::abort`] first).
    pub fn begin_read(&mut self) -> Result<(), ClientError> {
        self.call_ok(&Request::BeginRead)
    }

    /// Commits the open transaction as one durable record.
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `NoTransaction`,
    /// `TransactionAborted` (the transaction was doomed and is now closed) or
    /// `TransactionTimedOut`.
    pub fn commit(&mut self) -> Result<(), ClientError> {
        self.call_ok(&Request::Commit)
    }

    /// Aborts the open transaction, doomed or not. After a
    /// `TransactionTimedOut` error it acknowledges the lost transaction.
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `NoTransaction`.
    pub fn abort(&mut self) -> Result<(), ClientError> {
        self.call_ok(&Request::Abort)
    }

    /// Creates a model, with an optional validation schema (ADR 0011).
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `InvalidName`,
    /// `InvalidSchema` or `ModelExists`.
    pub fn create_model(
        &mut self,
        name: &str,
        schema: Option<&DocumentRef<'_>>,
    ) -> Result<(), ClientError> {
        self.call_ok(&Request::CreateModel {
            name,
            schema: schema.copied(),
        })
    }

    /// Drops a model and its indexes.
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `ModelNotFound`.
    pub fn drop_model(&mut self, name: &str) -> Result<(), ClientError> {
        self.call_ok(&Request::DropModel { name })
    }

    /// Inserts `doc`, which must have a uuid `_id`: the client generates it
    /// (ADR 0018). Returns that `_id`.
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `MissingId`,
    /// `DuplicateId`, `Validation`, `ModelNotFound`, `DuplicateKey`...
    pub fn insert(&mut self, model: &str, doc: &DocumentRef<'_>) -> Result<Uuid, ClientError> {
        match self.call(&Request::Insert { model, doc: *doc })? {
            Response::Id(id) => Ok(id),
            other => Err(unexpected("Id", &other)),
        }
    }

    /// Replaces the document with the same `_id` as `doc`.
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `MissingId`, `NotFound`,
    /// `Validation`, `ModelNotFound`, `DuplicateKey`...
    pub fn replace(&mut self, model: &str, doc: &DocumentRef<'_>) -> Result<(), ClientError> {
        self.call_ok(&Request::Replace { model, doc: *doc })
    }

    /// Reads one document. The document borrows the client's read buffer.
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `ModelNotFound`.
    pub fn find_by_id(
        &mut self,
        model: &str,
        id: Uuid,
    ) -> Result<Option<DocumentRef<'_>>, ClientError> {
        match self.call(&Request::FindById { model, id })? {
            Response::Found(doc) => Ok(doc),
            other => Err(unexpected("Found", &other)),
        }
    }

    /// Deletes one document. Returns whether it existed.
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `ModelNotFound`.
    pub fn delete_by_id(&mut self, model: &str, id: Uuid) -> Result<bool, ClientError> {
        match self.call(&Request::DeleteById { model, id })? {
            Response::Deleted(deleted) => Ok(deleted),
            other => Err(unexpected("Deleted", &other)),
        }
    }

    /// Counts the documents that match `filter` (all of them when `None`).
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `ModelNotFound` or
    /// `InvalidFilter`.
    pub fn count(
        &mut self,
        model: &str,
        filter: Option<&DocumentRef<'_>>,
    ) -> Result<u64, ClientError> {
        self.call_count(&Request::Count {
            model,
            filter: filter.copied(),
        })
    }

    /// Returns the plan line of a `find`, without running it. The text
    /// borrows the client's read buffer.
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `ModelNotFound` or
    /// `InvalidFilter`.
    pub fn explain(&mut self, find: &FindRequest<'_>) -> Result<&str, ClientError> {
        match self.call(&Request::Explain(*find))? {
            Response::Text(plan) => Ok(plan),
            other => Err(unexpected("Text", &other)),
        }
    }

    /// Applies `update` to every document that matches `filter`.
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `InvalidFilter`,
    /// `InvalidUpdate`, `ImmutableId`, `TypeMismatch`, `Overflow`,
    /// `Validation`, `DuplicateKey`...
    pub fn update_many(
        &mut self,
        model: &str,
        filter: &DocumentRef<'_>,
        update: &DocumentRef<'_>,
    ) -> Result<WriteResult, ClientError> {
        self.call_write(&Request::UpdateMany {
            model,
            filter: *filter,
            update: *update,
        })
    }

    /// Applies `update` to the first document that matches `filter`.
    ///
    /// # Errors
    /// As [`Client::update_many`].
    pub fn update_one(
        &mut self,
        model: &str,
        filter: &DocumentRef<'_>,
        update: &DocumentRef<'_>,
    ) -> Result<WriteResult, ClientError> {
        self.call_write(&Request::UpdateOne {
            model,
            filter: *filter,
            update: *update,
        })
    }

    /// Deletes every document that matches `filter`. Returns how many.
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `ModelNotFound` or
    /// `InvalidFilter`.
    pub fn delete_many(
        &mut self,
        model: &str,
        filter: &DocumentRef<'_>,
    ) -> Result<u64, ClientError> {
        self.call_count(&Request::DeleteMany {
            model,
            filter: *filter,
        })
    }

    /// Creates an index over `fields` and fills it from the existing
    /// documents (ADR 0014).
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `InvalidIndex`,
    /// `IndexExists`, `ModelNotFound`, `DuplicateKey`, `IndexedArray`...
    pub fn create_index(
        &mut self,
        model: &str,
        name: &str,
        fields: &[&str],
        unique: bool,
    ) -> Result<(), ClientError> {
        self.call_ok(&Request::CreateIndex {
            model,
            name,
            fields: fields.to_vec(),
            unique,
        })
    }

    /// Drops an index.
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `ModelNotFound` or
    /// `IndexNotFound`.
    pub fn drop_index(&mut self, model: &str, name: &str) -> Result<(), ClientError> {
        self.call_ok(&Request::DropIndex { model, name })
    }

    /// Writes the WAL into the database file. The reply document has the
    /// int64 keys `wal_before` and `wal_after` (WAL size in bytes).
    ///
    /// # Errors
    /// Any error of [`Client::call`].
    pub fn checkpoint(&mut self) -> Result<DocumentRef<'_>, ClientError> {
        self.call_info(&Request::Checkpoint)
    }

    /// Buffer pool counters. The reply document has the int64 keys `hits`,
    /// `misses`, `evictions` and `write_backs`.
    ///
    /// # Errors
    /// Any error of [`Client::call`].
    pub fn stats(&mut self) -> Result<DocumentRef<'_>, ClientError> {
        self.call_info(&Request::Stats)
    }

    /// Checks every tree of the database. The reply document has the int64
    /// keys `height`, `entries`, `node_pages` and `overflow_pages`.
    ///
    /// # Errors
    /// Any error of [`Client::call`]; `Server` with `Corrupt` for a broken
    /// file.
    pub fn verify(&mut self) -> Result<DocumentRef<'_>, ClientError> {
        self.call_info(&Request::Verify)
    }
}
