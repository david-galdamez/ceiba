//! Typed errors for the protocol codec (ADR 0018).

use crate::catalog::CatalogError;
use crate::document::DocumentError;
use crate::query::QueryError;
use crate::storage::btree::error::BTreeError;
use crate::storage::pager::error::PagerError;
use crate::storage::wal::error::WalError;

/// Why a frame or a body is malformed. Each reason maps to the wire error
/// `MalformedFrame` (101) in a later step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MalformedReason {
    /// The input ends before the field is complete.
    #[error("input is truncated")]
    Truncated,
    /// A header flag bit other than `MORE` is set.
    #[error("unknown flag bits are set")]
    UnknownFlags,
    /// The reserved header field is not 0.
    #[error("reserved field is not zero")]
    ReservedNotZero,
    /// A `bool` byte is neither 0 nor 1.
    #[error("bool is not 0 or 1")]
    InvalidBool,
    /// An `opt` tag byte is neither 0 nor 1.
    #[error("option tag is not 0 or 1")]
    InvalidTag,
    /// A `str` is not valid UTF-8.
    #[error("string is not valid UTF-8")]
    InvalidUtf8,
    /// Bytes remain after the last field of a body.
    #[error("trailing bytes after the last field")]
    TrailingBytes,
    /// A response other than `Batch` has the `MORE` flag set.
    #[error("MORE flag on a response that is not a batch")]
    UnexpectedMore,
    /// A `txn_state` byte is not 0, 1, 2 or 3.
    #[error("unknown transaction state")]
    InvalidTxnState,
}

/// Errors from encoding and decoding frames and bodies.
#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    /// The frame or body breaks a rule of ADR 0018.
    #[error("Malformed frame: {0}")]
    MalformedFrame(#[from] MalformedReason),
    /// `body_len` is larger than `MAX_FRAME_BODY`. The reader cannot find the
    /// next frame, so the connection must be closed.
    #[error("Frame body of {len} bytes is larger than {max}")]
    FrameTooLarge {
        /// The announced body length.
        len: u32,
        /// The limit, `MAX_FRAME_BODY`.
        max: usize,
    },
    /// A `doc` field does not parse as an ADR 0008 document.
    #[error("Invalid document: {0}")]
    InvalidDocument(#[from] DocumentError),
    /// The opcode of a request frame is not in ADR 0018. The frame is intact,
    /// so the server answers `UnknownOpcode` (103) and keeps the connection.
    #[error("Unknown opcode {0:#04x}")]
    UnknownOpcode(u8),
    /// A value is too long for its length prefix (a `str` or `strs` over
    /// `u16::MAX`, a `doc` over `u32::MAX`). Only the writer returns this.
    #[error("Value too long for its length prefix")]
    LengthOverflow,
}

/// Defines [`ErrorCode`] from one table, so the enum, the number mapping and
/// [`ErrorCode::ALL`] cannot drift apart.
macro_rules! error_codes {
    ($($(#[$doc:meta])* $name:ident = $num:literal,)*) => {
        /// A wire error code of ADR 0018. The numbers are stable for protocol
        /// version 1: the hundreds digit is the category (1 protocol, 2 bad
        /// input, 3 state, 4 transactions, 5 server).
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum ErrorCode {
            $($(#[$doc])* $name,)*
        }

        impl ErrorCode {
            /// Every code, in numeric order.
            pub const ALL: &'static [Self] = &[$(Self::$name,)*];

            /// The number sent on the wire.
            #[must_use]
            pub const fn to_u16(self) -> u16 {
                match self {
                    $(Self::$name => $num,)*
                }
            }

            /// The code with this number, or `None` for a number that
            /// version 1 does not define.
            #[must_use]
            pub const fn from_u16(n: u16) -> Option<Self> {
                match n {
                    $($num => Some(Self::$name),)*
                    _ => None,
                }
            }
        }
    };
}

error_codes! {
    /// 101: a frame or body breaks a rule of the protocol.
    MalformedFrame = 101,
    /// 102: `body_len` is over `MAX_FRAME_BODY`.
    FrameTooLarge = 102,
    /// 103: the request opcode is unknown.
    UnknownOpcode = 103,
    /// 104: no protocol version in the client's range is supported.
    UnsupportedVersion = 104,
    /// 105: the `Hello` magic is wrong.
    BadMagic = 105,
    /// 106: a frame arrived before `Hello`.
    HandshakeRequired = 106,
    /// 107: the server is at its connection limit.
    TooManyConnections = 107,
    /// 108: the server is shutting down.
    ShuttingDown = 108,
    /// 201: a model name breaks the naming rules.
    InvalidName = 201,
    /// 202: a schema breaks the rules of ADR 0011.
    InvalidSchema = 202,
    /// 203: a document does not match the model schema.
    Validation = 203,
    /// 204: a filter breaks the grammar.
    InvalidFilter = 204,
    /// 205: a projection breaks the rules.
    InvalidProjection = 205,
    /// 206: an aggregation pipeline breaks the rules.
    InvalidPipeline = 206,
    /// 207: an update breaks the rules.
    InvalidUpdate = 207,
    /// 208: an update tries to change `_id`.
    ImmutableId = 208,
    /// 209: an operator met a value of the wrong type.
    TypeMismatch = 209,
    /// 210: a document is not valid.
    InvalidDocument = 210,
    /// 211: an index definition breaks the rules.
    InvalidIndex = 211,
    /// 212: an index key is too large.
    IndexKeyTooLarge = 212,
    /// 213: an indexed field is an array.
    IndexedArray = 213,
    /// 214: a key is too large.
    KeyTooLarge = 214,
    /// 215: integer arithmetic overflowed.
    Overflow = 215,
    /// 216: a blocking stage exceeded the memory limit.
    MemoryLimit = 216,
    /// 217: an insert has no uuid `_id`.
    MissingId = 217,
    /// 301: no model has this name.
    ModelNotFound = 301,
    /// 302: a model with this name exists.
    ModelExists = 302,
    /// 303: the model has no index with this name.
    IndexNotFound = 303,
    /// 304: an index with this name exists.
    IndexExists = 304,
    /// 305: a document with this `_id` exists.
    DuplicateId = 305,
    /// 306: a unique index already holds this key.
    DuplicateKey = 306,
    /// 307: the document does not exist.
    NotFound = 307,
    /// 308: the `_id` in the document does not match its key.
    IdMismatch = 308,
    /// 401: the transaction is doomed by a failed statement.
    TransactionAborted = 401,
    /// 402: a transaction is already open.
    TransactionInProgress = 402,
    /// 403: no transaction is open.
    NoTransaction = 403,
    /// 404: an operation is already in progress.
    OperationInProgress = 404,
    /// 405: the database lock was not obtained in time.
    LockTimeout = 405,
    /// 406: the transaction was rolled back after an idle timeout.
    TransactionTimedOut = 406,
    /// 407: a read outlived the server's maximum snapshot age.
    SnapshotTooOld = 407,
    /// 408: a write or DDL statement inside a read-only transaction.
    ReadOnlyTransaction = 408,
    /// 409: a checkpoint cannot run while a snapshot reads the WAL.
    CheckpointBusy = 409,
    /// 501: an I/O error.
    Io = 501,
    /// 502: the database file is corrupt.
    Corrupt = 502,
    /// 503: the pager is poisoned. Fatal: the server shuts down.
    Poisoned = 503,
    /// 504: the database file is locked by another process.
    Locked = 504,
    /// 505: an error with no better code.
    Internal = 505,
}

impl ErrorCode {
    /// Whether the client may retry the same request: `LockTimeout`,
    /// `SnapshotTooOld` (a new request takes a fresh snapshot) and
    /// `CheckpointBusy` (the readers end).
    #[must_use]
    pub const fn retryable(self) -> bool {
        matches!(
            self,
            Self::LockTimeout | Self::SnapshotTooOld | Self::CheckpointBusy
        )
    }
}

/// The state of the connection's transaction, sent in every `Error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TxnState {
    /// No transaction is open.
    None,
    /// A transaction is open.
    Open,
    /// The transaction is doomed: only `Abort` (or `Commit`, which aborts) works.
    Doomed,
    /// The server rolled the transaction back (idle timeout, ADR 0017).
    Lost,
}

impl TxnState {
    /// The byte sent on the wire.
    #[must_use]
    pub const fn to_u8(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Open => 1,
            Self::Doomed => 2,
            Self::Lost => 3,
        }
    }

    /// The state with this byte, or `None` for an unknown byte.
    #[must_use]
    pub const fn from_u8(n: u8) -> Option<Self> {
        match n {
            0 => Some(Self::None),
            1 => Some(Self::Open),
            2 => Some(Self::Doomed),
            3 => Some(Self::Lost),
            _ => Option::None,
        }
    }
}

/// Maps a pager error to its code. There is no wildcard arm: a new variant
/// does not compile until it gets a code here.
#[must_use]
pub const fn classify_pager(e: &PagerError) -> ErrorCode {
    match e {
        PagerError::Locked => ErrorCode::Locked,
        PagerError::Io(_) => ErrorCode::Io,
        PagerError::Wal(w) => classify_wal(w),
        // Only seen while opening a file, never inside a request. Version 1 is
        // frozen (ADR 0018), and `Corrupt` is the closest code: the database
        // on disk is incomplete, and a retry cannot help.
        PagerError::MissingWal { .. }
        | PagerError::Format(_)
        | PagerError::Corrupted { .. }
        | PagerError::PageOutOfBounds { .. }
        | PagerError::FileTooSmall { .. }
        | PagerError::FileSizeMismatch { .. }
        | PagerError::FreelistCorrupted { .. } => ErrorCode::Corrupt,
        PagerError::Poisoned => ErrorCode::Poisoned,
        PagerError::CheckpointBusy => ErrorCode::CheckpointBusy,
        PagerError::OperationInProgress => ErrorCode::OperationInProgress,
        PagerError::TransactionInProgress => ErrorCode::TransactionInProgress,
        PagerError::NoTransaction => ErrorCode::NoTransaction,
        PagerError::TransactionAborted => ErrorCode::TransactionAborted,
        PagerError::BufferSize { .. }
        | PagerError::ReservedPage { .. }
        | PagerError::DatabaseFull
        | PagerError::WalIndex(_)
        | PagerError::NoActiveOperation => ErrorCode::Internal,
    }
}

/// Maps a WAL error to its code: I/O stays `Io`, a bad log is `Corrupt`.
#[must_use]
pub const fn classify_wal(e: &WalError) -> ErrorCode {
    match e {
        WalError::Io(_) => ErrorCode::Io,
        WalError::CorruptHeader
        | WalError::BadMagic { .. }
        | WalError::UnsupportedVersion { .. }
        | WalError::PageSizeMismatch { .. }
        | WalError::EmptyRecord
        | WalError::ImageLength { .. }
        | WalError::Page(_) => ErrorCode::Corrupt,
        WalError::RecordTooLarge => ErrorCode::Internal,
    }
}

/// Maps a B+Tree error to its code, unwrapping the pager error inside.
#[must_use]
pub const fn classify_btree(e: &BTreeError) -> ErrorCode {
    match e {
        BTreeError::Pager(p) => classify_pager(p),
        BTreeError::Node { .. }
        | BTreeError::InvalidRoot { .. }
        | BTreeError::CorruptTree { .. }
        | BTreeError::Invariant { .. } => ErrorCode::Corrupt,
        BTreeError::KeyTooLarge { .. } => ErrorCode::KeyTooLarge,
        // A value over `u32::MAX` bytes is a document over the 16 MiB limit.
        BTreeError::ValueTooLarge { .. } => ErrorCode::InvalidDocument,
    }
}

/// Maps a document error to its code. A failed read of the randomness source is
/// `Io`; a builder used out of order is a bug, so `Internal`.
#[must_use]
pub const fn classify_document(e: &DocumentError) -> ErrorCode {
    match e {
        DocumentError::Io(_) => ErrorCode::Io,
        DocumentError::Builder(_) => ErrorCode::Internal,
        DocumentError::BadUuid
        | DocumentError::Truncated
        | DocumentError::BadVersion(_)
        | DocumentError::BadTag(_)
        | DocumentError::Malformed(_)
        | DocumentError::InvalidUtf8
        | DocumentError::DuplicateKey
        | DocumentError::TooLarge
        | DocumentError::TooDeep
        | DocumentError::Json(_)
        | DocumentError::Extended(_) => ErrorCode::InvalidDocument,
    }
}

/// Maps a catalog error to its code, unwrapping the document, pager and B+Tree
/// errors inside.
#[must_use]
pub const fn classify_catalog(e: &CatalogError) -> ErrorCode {
    match e {
        CatalogError::InvalidName(_) => ErrorCode::InvalidName,
        CatalogError::InvalidSchema { .. } => ErrorCode::InvalidSchema,
        CatalogError::Validation { .. } => ErrorCode::Validation,
        CatalogError::CorruptCatalog(_) => ErrorCode::Corrupt,
        CatalogError::Document(d) => classify_document(d),
        CatalogError::Pager(p) => classify_pager(p),
        CatalogError::Engine(b) => classify_btree(b),
        CatalogError::ModelExists => ErrorCode::ModelExists,
        CatalogError::ModelNotFound => ErrorCode::ModelNotFound,
        CatalogError::IdMismatch => ErrorCode::IdMismatch,
        CatalogError::DuplicateId => ErrorCode::DuplicateId,
        CatalogError::NotFound => ErrorCode::NotFound,
        // Only seen while opening a file, never inside a request.
        CatalogError::NoCatalog => ErrorCode::Internal,
        CatalogError::IndexExists => ErrorCode::IndexExists,
        CatalogError::IndexNotFound => ErrorCode::IndexNotFound,
        CatalogError::InvalidIndex(_) => ErrorCode::InvalidIndex,
        CatalogError::DuplicateKey => ErrorCode::DuplicateKey,
        CatalogError::IndexKeyTooLarge => ErrorCode::IndexKeyTooLarge,
        CatalogError::IndexedArray => ErrorCode::IndexedArray,
    }
}

/// Maps a query error to its code, unwrapping every nesting depth
/// (`QueryError` to `CatalogError` to `BTreeError` to `PagerError`).
#[must_use]
pub const fn classify_query(e: &QueryError) -> ErrorCode {
    match e {
        QueryError::InvalidFilter { .. } => ErrorCode::InvalidFilter,
        QueryError::InvalidProjection { .. } => ErrorCode::InvalidProjection,
        QueryError::InvalidPipeline { .. } => ErrorCode::InvalidPipeline,
        QueryError::InvalidUpdate { .. } => ErrorCode::InvalidUpdate,
        QueryError::ImmutableId => ErrorCode::ImmutableId,
        QueryError::TypeMismatch { .. } => ErrorCode::TypeMismatch,
        QueryError::Overflow { .. } => ErrorCode::Overflow,
        QueryError::MemoryLimit { .. } => ErrorCode::MemoryLimit,
        QueryError::Catalog(c) => classify_catalog(c),
        QueryError::Document(d) => classify_document(d),
        // Cannot happen for valid documents (see `KeyError`).
        QueryError::Key(_) => ErrorCode::Internal,
        QueryError::Engine(b) => classify_btree(b),
        QueryError::Pager(p) => classify_pager(p),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::ensure;

    /// Every number of ADR 0018, written out so a change shows in review.
    const PINNED: &[(ErrorCode, u16)] = &[
        (ErrorCode::MalformedFrame, 101),
        (ErrorCode::FrameTooLarge, 102),
        (ErrorCode::UnknownOpcode, 103),
        (ErrorCode::UnsupportedVersion, 104),
        (ErrorCode::BadMagic, 105),
        (ErrorCode::HandshakeRequired, 106),
        (ErrorCode::TooManyConnections, 107),
        (ErrorCode::ShuttingDown, 108),
        (ErrorCode::InvalidName, 201),
        (ErrorCode::InvalidSchema, 202),
        (ErrorCode::Validation, 203),
        (ErrorCode::InvalidFilter, 204),
        (ErrorCode::InvalidProjection, 205),
        (ErrorCode::InvalidPipeline, 206),
        (ErrorCode::InvalidUpdate, 207),
        (ErrorCode::ImmutableId, 208),
        (ErrorCode::TypeMismatch, 209),
        (ErrorCode::InvalidDocument, 210),
        (ErrorCode::InvalidIndex, 211),
        (ErrorCode::IndexKeyTooLarge, 212),
        (ErrorCode::IndexedArray, 213),
        (ErrorCode::KeyTooLarge, 214),
        (ErrorCode::Overflow, 215),
        (ErrorCode::MemoryLimit, 216),
        (ErrorCode::MissingId, 217),
        (ErrorCode::ModelNotFound, 301),
        (ErrorCode::ModelExists, 302),
        (ErrorCode::IndexNotFound, 303),
        (ErrorCode::IndexExists, 304),
        (ErrorCode::DuplicateId, 305),
        (ErrorCode::DuplicateKey, 306),
        (ErrorCode::NotFound, 307),
        (ErrorCode::IdMismatch, 308),
        (ErrorCode::TransactionAborted, 401),
        (ErrorCode::TransactionInProgress, 402),
        (ErrorCode::NoTransaction, 403),
        (ErrorCode::OperationInProgress, 404),
        (ErrorCode::LockTimeout, 405),
        (ErrorCode::TransactionTimedOut, 406),
        (ErrorCode::SnapshotTooOld, 407),
        (ErrorCode::ReadOnlyTransaction, 408),
        (ErrorCode::CheckpointBusy, 409),
        (ErrorCode::Io, 501),
        (ErrorCode::Corrupt, 502),
        (ErrorCode::Poisoned, 503),
        (ErrorCode::Locked, 504),
        (ErrorCode::Internal, 505),
    ];

    #[test]
    fn numbers_are_pinned() -> anyhow::Result<()> {
        ensure!(
            PINNED.len() == ErrorCode::ALL.len(),
            "table covers every code"
        );
        for (code, n) in PINNED {
            ensure!(code.to_u16() == *n, "{code:?}");
            ensure!(ErrorCode::ALL.contains(code), "{code:?} is in ALL");
        }
        Ok(())
    }

    #[test]
    fn codes_round_trip_and_are_unique() -> anyhow::Result<()> {
        let mut seen = std::collections::BTreeSet::new();
        for &c in ErrorCode::ALL {
            ensure!(ErrorCode::from_u16(c.to_u16()) == Some(c));
            ensure!(seen.insert(c.to_u16()), "{c:?} repeats a number");
        }
        // Every other u16 is rejected.
        for n in 0..=u16::MAX {
            ensure!(ErrorCode::from_u16(n).is_some() == seen.contains(&n), "{n}");
        }
        Ok(())
    }

    #[test]
    fn only_lock_timeout_snapshot_too_old_and_checkpoint_busy_are_retryable() -> anyhow::Result<()>
    {
        for &c in ErrorCode::ALL {
            let expected = matches!(
                c,
                ErrorCode::LockTimeout | ErrorCode::SnapshotTooOld | ErrorCode::CheckpointBusy
            );
            ensure!(c.retryable() == expected, "{c:?}");
        }
        Ok(())
    }

    #[test]
    fn txn_state_numbers() -> anyhow::Result<()> {
        let all = [
            (TxnState::None, 0),
            (TxnState::Open, 1),
            (TxnState::Doomed, 2),
            (TxnState::Lost, 3),
        ];
        for (s, n) in all {
            ensure!(s.to_u8() == n && TxnState::from_u8(n) == Some(s));
        }
        ensure!(TxnState::from_u8(4).is_none() && TxnState::from_u8(255).is_none());
        Ok(())
    }

    fn io() -> std::io::Error {
        std::io::Error::other("x")
    }

    fn check<const N: usize>(cases: [(ErrorCode, ErrorCode); N]) -> anyhow::Result<()> {
        for (i, (got, want)) in cases.into_iter().enumerate() {
            ensure!(got == want, "case {i}: {got:?} != {want:?}");
        }
        Ok(())
    }

    #[test]
    fn doomed_maps_at_every_depth() -> anyhow::Result<()> {
        use ErrorCode as C;
        let doomed = || PagerError::TransactionAborted;
        let cases = [
            // The doomed transaction, at each wrapping depth.
            (classify_pager(&doomed()), C::TransactionAborted),
            (
                classify_btree(&BTreeError::Pager(doomed())),
                C::TransactionAborted,
            ),
            (
                classify_catalog(&CatalogError::Pager(doomed())),
                C::TransactionAborted,
            ),
            (
                classify_catalog(&CatalogError::Engine(BTreeError::Pager(doomed()))),
                C::TransactionAborted,
            ),
            (
                classify_query(&QueryError::Pager(doomed())),
                C::TransactionAborted,
            ),
            (
                classify_query(&QueryError::Engine(BTreeError::Pager(doomed()))),
                C::TransactionAborted,
            ),
            (
                classify_query(&QueryError::Catalog(CatalogError::Pager(doomed()))),
                C::TransactionAborted,
            ),
            (
                classify_query(&QueryError::Catalog(CatalogError::Engine(
                    BTreeError::Pager(doomed()),
                ))),
                C::TransactionAborted,
            ),
        ];
        check(cases)
    }

    #[test]
    fn pager_and_btree_errors_map_to_codes() -> anyhow::Result<()> {
        use ErrorCode as C;
        let cases = [
            // Other deep pager errors.
            (
                classify_query(&QueryError::Catalog(CatalogError::Pager(
                    PagerError::Locked,
                ))),
                C::Locked,
            ),
            (
                classify_query(&QueryError::Catalog(CatalogError::Engine(
                    BTreeError::Pager(PagerError::Poisoned),
                ))),
                C::Poisoned,
            ),
            (classify_pager(&PagerError::Io(io())), C::Io),
            (
                classify_pager(&PagerError::CheckpointBusy),
                C::CheckpointBusy,
            ),
            (classify_pager(&PagerError::Wal(WalError::Io(io()))), C::Io),
            (
                classify_pager(&PagerError::Wal(WalError::CorruptHeader)),
                C::Corrupt,
            ),
            (
                classify_pager(&PagerError::TransactionInProgress),
                C::TransactionInProgress,
            ),
            (classify_pager(&PagerError::NoTransaction), C::NoTransaction),
            (
                classify_pager(&PagerError::OperationInProgress),
                C::OperationInProgress,
            ),
            // B+Tree.
            (
                classify_btree(&BTreeError::KeyTooLarge { len: 9, max: 1 }),
                C::KeyTooLarge,
            ),
            (
                classify_btree(&BTreeError::CorruptTree {
                    page: crate::storage::pager::types::PageId::new(1),
                    reason: "x",
                }),
                C::Corrupt,
            ),
        ];
        check(cases)
    }

    #[test]
    fn catalog_and_query_errors_map_to_codes() -> anyhow::Result<()> {
        use ErrorCode as C;
        let cases = [
            // Catalog.
            (
                classify_catalog(&CatalogError::ModelNotFound),
                C::ModelNotFound,
            ),
            (classify_catalog(&CatalogError::DuplicateId), C::DuplicateId),
            (
                classify_catalog(&CatalogError::DuplicateKey),
                C::DuplicateKey,
            ),
            (
                classify_catalog(&CatalogError::InvalidName("x")),
                C::InvalidName,
            ),
            (
                classify_catalog(&CatalogError::Document(DocumentError::Truncated)),
                C::InvalidDocument,
            ),
            (
                classify_catalog(&CatalogError::Document(DocumentError::Io(io()))),
                C::Io,
            ),
            (
                classify_catalog(&CatalogError::CorruptCatalog("x")),
                C::Corrupt,
            ),
            // Query.
            (
                classify_query(&QueryError::InvalidFilter {
                    path: String::new(),
                    reason: "x",
                }),
                C::InvalidFilter,
            ),
            (classify_query(&QueryError::ImmutableId), C::ImmutableId),
            (
                classify_query(&QueryError::MemoryLimit { stage: "$sort" }),
                C::MemoryLimit,
            ),
            (
                classify_query(&QueryError::Document(DocumentError::Builder("x"))),
                C::Internal,
            ),
            (
                classify_query(&QueryError::Catalog(CatalogError::IndexedArray)),
                C::IndexedArray,
            ),
        ];
        check(cases)
    }
}
