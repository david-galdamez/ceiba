//! Typed errors for the pager.

use std::path::PathBuf;

use crate::storage::{
    pager::{page::PageType, types::PageId},
    wal::error::WalError,
};

/// Errors from encoding, decoding, and validating page contents in memory (no I/O).
#[derive(Debug, Clone, Copy, thiserror::Error, PartialEq, Eq)]
pub enum PageError {
    /// An access of `len` bytes at `offset` does not fit in a buffer of `buf_len` bytes.
    #[error("Out of bounds error: offset: {offset}, len: {len}, buf_len: {buf_len}")]
    OutOfBounds {
        /// Byte offset where the access starts.
        offset: usize,
        /// Number of bytes accessed.
        len: usize,
        /// Length of the buffer in bytes.
        buf_len: usize,
    },
    /// The page size is not a power of two in `[512, 65536]`. Field `size` is the rejected value.
    #[error("Invalid size: {size}")]
    InvalidPageSize { size: u32 },

    /// The page type byte is not a known [`PageType`]. Field `value` is the byte read.
    #[error("Unknown page type: {value}")]
    UnknownPageType { value: u8 },

    /// The page has a valid type, but not the one the caller needs.
    #[error("Unexpected page type, expected: {expected} - found: {found}")]
    UnexpectedPageType { expected: PageType, found: PageType },

    /// The stored checksum does not match the page contents. Field `stored` is
    /// the value at offset 0; field `computed` is the CRC32 of `[4, len)`.
    #[error("Checksum mismatch, stored: {stored:#010x} - computed: {computed:#010x}")]
    ChecksumMismatch { stored: u32, computed: u32 },

    /// Page 0 does not start with the database magic number, so the file is not
    /// a database of this engine (or its first page is destroyed). Field `found`
    /// holds the 8 bytes read instead of the magic.
    #[error("Bad magic: expected \"CEIBADB\\0\", found {found:02x?}")]
    BadMagic { found: [u8; 8] },

    /// The file was written with a format version this build cannot read.
    /// Field `version` is the version stored in the file header.
    #[error("Unsupported format version: {version}")]
    UnsupportedVersion { version: u16 },

    /// The file header fields contradict each other (ADR 0003 rules), for
    /// example a free list head past the end of the file. Field `reason` names
    /// the rule that failed.
    #[error("Corrupt file header: {reason}")]
    CorruptHeader { reason: &'static str },

    /// The slotted page layout is inconsistent (ADR 0003 invariants), for
    /// example a slot points outside the cell area. Field `reason` names the
    /// rule that failed.
    #[error("Corrupt slotted page: {reason}")]
    CorruptSlottedPage { reason: &'static str },

    /// A cell is longer than the largest cell a page can hold. Field `len` is
    /// the rejected length; field `max` is the limit for the page size.
    #[error("Cell too large, len: {len} - max: {max}")]
    CellTooLarge { len: usize, max: usize },

    /// A cell has zero length. Empty cells are not allowed, because a slot with
    /// `len == 0` would be indistinguishable from an unused slot.
    #[error("Cell is empty")]
    EmptyCell,

    /// A slot index is not below the cell count. Field `index` is the requested
    /// index; field `cell_count` is the number of cells in the page.
    #[error("Slot out of range, index: {index} - cell count: {cell_count}")]
    SlotOutOfRange { index: usize, cell_count: usize },

    /// The page has no contiguous room for a new cell. Field
    /// `needed` is the bytes required (cell length plus one slot); field
    /// `contiguous` is the contiguous free space; field `total_free` adds the
    /// fragmented bytes.
    #[error("Page is full, needed: {needed} - contiguous: {contiguous} - total free: {total_free}")]
    PageFull {
        needed: usize,
        contiguous: usize,
        total_free: usize,
    },
}

/// Errors from the file-backed pager.
#[derive(Debug, thiserror::Error)]
pub enum PagerError {
    /// The database file is locked by another pager or process (ADR 0015).
    /// Nothing was changed: the WAL was not opened and recovery did not run.
    #[error("The database is in use by another process or handle")]
    Locked,
    /// The database requires its WAL (ADR 0023) and the file is not there, so
    /// commits that had not reached the database file may be lost. Nothing was
    /// created or changed. Field `wal` is the path where the WAL was expected.
    #[error(
        "The write-ahead log {} is missing: committed changes may be lost",
        .wal.display()
    )]
    MissingWal { wal: PathBuf },
    /// An operating-system I/O error.
    #[error("Io error: {0}")]
    Io(#[from] std::io::Error),
    /// The write-ahead log failed: corrupt header, page size mismatch, or I/O.
    #[error("WAL error: {0}")]
    Wal(#[from] WalError),
    /// A page or header could not be decoded or encoded.
    #[error("Format error: {0}")]
    Format(#[from] PageError),
    /// A page failed validation. Field `page` is the page that failed; field `source` is the underlying page error.
    #[error("Corrupted error, page_id: {page}, source: {source}")]
    Corrupted { page: PageId, source: PageError },

    /// The buffer passed to `read_page` or `write_page` is not exactly one
    /// page long. Field `expected` is the page size; field `actual` is the
    /// length of the buffer, both in bytes.
    #[error("Wrong buffer size, expected: {expected} - actual: {actual}")]
    BufferSize { expected: usize, actual: usize },

    /// The page does not exist yet: its id is not below `page_count`. Field
    /// `page` is the requested page; field `page_count` is the number of pages
    /// in the file, including page 0.
    #[error("Page out of bounds, page: {page} with count: {page_count}")]
    PageOutOfBounds { page: PageId, page_count: u32 },

    /// The page is reserved for the pager and callers cannot write it. Today
    /// this is only page 0, which holds the file header. Field `page` is the
    /// rejected page.
    #[error("Reserved page with id: {page}")]
    ReservedPage { page: PageId },

    /// The file is too short to hold even the file header prefix (512 bytes,
    /// the smallest page size), so it cannot be a database. Field `len` is the
    /// length of the file in bytes.
    #[error("File too small with len: {len}")]
    FileTooSmall { len: u64 },

    /// The file length is not `page_count * page_size` from the file header:
    /// the file was truncated, has extra bytes, or the header is wrong. Fields
    /// `expected` and `actual` are lengths in bytes.
    #[error("File size mismatch, expected: {expected} - actual: {actual}")]
    FileSizeMismatch { expected: u64, actual: u64 },

    /// No page can be allocated: `page_count` is already `u32::MAX`, the
    /// largest number of pages a page id can address.
    #[error("Database is full")]
    DatabaseFull,

    /// The free list does not match the file header: a page in it is not a
    /// free page, a `next_free` link points past the end of the file, or the
    /// list is shorter or longer than `freelist_count` (a double free shows
    /// up as a cycle, so as a list that is too long). Field `page` is the page
    /// that holds the bad link, or 0 when it is the file header; field
    /// `reason` names the check that failed.
    #[error("Free list with page_id : {page} is corrupted: {reason}")]
    FreelistCorrupted { page: PageId, reason: &'static str },

    /// A commit failed at or after the WAL fsync, so the state of the files is
    /// unknown (ADR 0006, D5), or a panic happened while a thread held one of
    /// the pager's locks (ADR 0019, Q16), so the shared state cannot be
    /// trusted. Every call fails until the file is reopened, which runs
    /// recovery.
    #[error("Pager is poisoned by a failed commit; reopen the database")]
    Poisoned,

    /// The WAL index rejected an entry (for example a non-increasing LSN).
    /// Internal invariant: commit LSNs always increase. Raised after the WAL
    /// fsync, so the pager is poisoned.
    #[error("WAL index error: {0}")]
    WalIndex(#[from] crate::storage::pager::wal_index::WalIndexError),

    /// A write was attempted outside an operation. Internal invariant: the
    /// public writers always run inside [`Pager::atomic`](crate::storage::pager::disk::Pager::atomic).
    #[error("No active operation")]
    NoActiveOperation,

    /// A checkpoint was requested while an atomic operation is open. The
    /// operation's pages are not in the WAL yet, so the WAL cannot be reset.
    /// Reachable through the `&mut Pager` handed to the closure of
    /// [`Pager::atomic`](crate::storage::pager::disk::Pager::atomic).
    #[error("Cannot checkpoint inside an atomic operation")]
    OperationInProgress,

    /// `begin_transaction` was called while an operation or a transaction is
    /// already open. There is one transaction at a time (ADR 0015).
    #[error("A transaction is already in progress")]
    TransactionInProgress,

    /// `commit_transaction` or `abort_transaction` was called with no
    /// explicit transaction open.
    #[error("No transaction in progress")]
    NoTransaction,

    /// The open transaction is doomed: a statement failed after it had staged
    /// at least one page, so the transaction may hold a half-applied
    /// statement. Reads, writes and `commit_transaction` return this; commit
    /// closes the transaction as an abort, and `abort_transaction` closes it
    /// too (ADR 0015).
    #[error("Transaction aborted by a failed statement")]
    TransactionAborted,

    /// An explicit [`Pager::checkpoint`](crate::storage::pager::disk::Pager::checkpoint)
    /// was refused because a snapshot still reads the WAL at an LSN below its
    /// end (ADR 0019). Nothing was changed. Retryable: call again after the
    /// snapshot is dropped. The automatic checkpoints (WAL threshold, `sync`,
    /// drop) never return it; they defer silently.
    #[error("Checkpoint busy: a reader snapshot still needs the WAL")]
    CheckpointBusy,
}
