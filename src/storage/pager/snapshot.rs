//! Read handles and snapshots (ADR 0019).
//!
//! A [`ReadHandle`] is a cheap, thread-safe door to the committed state of a
//! pager. [`ReadHandle::snapshot`] pins the WAL end `S` at that moment and
//! returns a [`DbSnapshot`]: a [`PageRead`] view that sees every commit with
//! `lsn < S` and nothing later, whatever the writer does afterwards. Dropping
//! the snapshot releases the pin, which lets a checkpoint reset the WAL.

use std::{fmt, sync::Arc};

use crate::storage::pager::{
    disk::Shared,
    error::PagerError,
    file_header::FileHeader,
    pool::PoolStats,
    read::PageRead,
    types::{PageId, PageSize},
};

/// Takes snapshots of a pager's committed state from any thread.
///
/// Cloning is cheap (one `Arc`). A handle keeps the database file and the WAL
/// descriptor open, so it stays usable after the [`Pager`](crate::storage::pager::disk::Pager)
/// is dropped; the file lock is held until the last handle and snapshot go.
/// (`Arc<Shared>` is the owned case of ADR 0019: the shared state must outlive
/// the writer's borrow.)
#[derive(Debug, Clone)]
pub struct ReadHandle {
    shared: Arc<Shared>,
}

impl ReadHandle {
    pub(super) const fn new(shared: Arc<Shared>) -> Self {
        Self { shared }
    }

    /// Pins the current WAL end as the snapshot LSN `S` and returns the view as
    /// of it: every commit published so far, none after.
    ///
    /// A pinned snapshot keeps checkpoints from resetting the WAL (an explicit
    /// checkpoint returns [`PagerError::CheckpointBusy`]), so hold it only as
    /// long as needed. The library sets no age limit.
    ///
    /// # Errors
    ///
    /// - [`PagerError::Poisoned`] if the pager is poisoned.
    pub fn snapshot(&self) -> Result<DbSnapshot, PagerError> {
        let (lsn, header) = self.shared.pin_snapshot()?;
        Ok(DbSnapshot {
            shared: Arc::clone(&self.shared),
            lsn,
            header,
        })
    }

    /// Returns the buffer pool counters (the `Stats` statement). They are
    /// shared by the writer and every reader, so they belong to no snapshot.
    ///
    /// # Errors
    ///
    /// - [`PagerError::Poisoned`] if a lock was poisoned.
    pub fn pool_stats(&self) -> Result<PoolStats, PagerError> {
        Ok(self.shared.pool()?.stats())
    }
}

/// A consistent, read-only view of the database as of one commit (ADR 0019).
///
/// Owns its pin: dropping it unregisters the snapshot (best-effort, never
/// panics). It reads through the pool, the WAL index and the database file, and
/// fills the pool only with the newest committed version of a page. It never sees
/// pages the writer has staged but not committed.
pub struct DbSnapshot {
    shared: Arc<Shared>,
    /// The pinned `S`: the WAL end when the snapshot was taken.
    lsn: u64,
    /// The committed file header as of `S` (`page_count`, `catalog_root`).
    header: FileHeader,
}

impl DbSnapshot {
    /// The pinned snapshot LSN `S`: the WAL end when the snapshot was taken.
    /// The snapshot sees the commits with `lsn < S`.
    #[must_use]
    pub const fn lsn(&self) -> u64 {
        self.lsn
    }
}

impl fmt::Debug for DbSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbSnapshot")
            .field("lsn", &self.lsn)
            .field("page_count", &self.header.page_count)
            .finish_non_exhaustive()
    }
}

impl Drop for DbSnapshot {
    fn drop(&mut self) {
        self.shared.unpin_snapshot(self.lsn);
    }
}

impl PageRead for DbSnapshot {
    /// Reads `page_id` as of the snapshot.
    ///
    /// # Errors
    ///
    /// - [`PagerError::PageOutOfBounds`] if `page_id` is not below the
    ///   `page_count` the snapshot saw.
    /// - [`PagerError::BufferSize`] if `buffer` is not one page long.
    /// - [`PagerError::Io`], [`PagerError::Wal`] or [`PagerError::Corrupted`]
    ///   if reading the page or verifying its checksum fails.
    /// - [`PagerError::Poisoned`] if the pager is poisoned.
    fn read_page(&self, page_id: PageId, buffer: &mut [u8]) -> Result<(), PagerError> {
        self.shared
            .read_at_snapshot(self.lsn, &self.header, page_id, buffer)
    }

    fn page_size(&self) -> PageSize {
        self.header.page_size
    }

    fn header(&self) -> FileHeader {
        self.header
    }
}
