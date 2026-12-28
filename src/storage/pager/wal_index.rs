//! In-memory WAL index: which WAL image holds each page at each commit (ADR 0019).
//!
//! The index maps a [`PageId`] to the list of `(lsn, image offset)` entries of
//! its committed images, ordered by LSN. A reader pinned at snapshot `S` reads
//! the newest entry with `lsn < S`. Memory use is one entry per committed page
//! image since the last checkpoint; a checkpoint calls [`WalIndex::clear`].
//!
//! The index is plain data and does no I/O. Locking belongs to the caller.

use std::collections::HashMap;

use crate::storage::pager::types::PageId;

/// One committed page image in the WAL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexEntry {
    /// LSN of the record that holds the image.
    pub lsn: u64,
    /// Byte offset of the image (after its page id) in the WAL file.
    pub offset: u64,
}

/// Errors from [`WalIndex`].
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WalIndexError {
    /// An entry's LSN is not greater than the newest LSN already indexed for the page.
    #[error("non-increasing LSN for page {page}: newest is {newest}, got {found}")]
    NonIncreasingLsn {
        /// The page being indexed.
        page: PageId,
        /// The newest LSN already in the index for this page.
        newest: u64,
        /// The LSN that was rejected.
        found: u64,
    },
}

/// Map from page to its committed WAL images, ordered by LSN.
#[derive(Debug, Default)]
pub struct WalIndex {
    pages: HashMap<PageId, Vec<IndexEntry>>,
    entries: usize,
}

impl WalIndex {
    /// Creates an empty index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records that `page` has an image at `offset` in the record with `lsn`.
    ///
    /// # Errors
    ///
    /// [`WalIndexError::NonIncreasingLsn`] if `lsn` is not greater than the
    /// newest LSN already indexed for `page`. The index is not modified.
    pub fn insert(&mut self, page: PageId, lsn: u64, offset: u64) -> Result<(), WalIndexError> {
        let list = self.pages.entry(page).or_default();
        if let Some(last) = list.last()
            && lsn <= last.lsn
        {
            return Err(WalIndexError::NonIncreasingLsn {
                page,
                newest: last.lsn,
                found: lsn,
            });
        }
        list.push(IndexEntry { lsn, offset });
        self.entries = self.entries.saturating_add(1);
        Ok(())
    }

    /// Returns the newest entry for `page` with `lsn < snapshot`, if any.
    ///
    /// Binary search over the page's list: O(log k) for k versions.
    #[must_use]
    pub fn lookup(&self, page: PageId, snapshot: u64) -> Option<IndexEntry> {
        let list = self.pages.get(&page)?;
        let visible = list.partition_point(|e| e.lsn < snapshot);
        visible.checked_sub(1).and_then(|i| list.get(i)).copied()
    }

    /// Returns the newest entry for `page`, whatever its LSN.
    #[must_use]
    pub fn latest(&self, page: PageId) -> Option<IndexEntry> {
        self.pages.get(&page)?.last().copied()
    }

    /// Iterates the newest entry of every indexed page, in no particular order.
    /// A checkpoint copies exactly these images into the database file.
    pub fn latest_entries(&self) -> impl Iterator<Item = (PageId, IndexEntry)> + '_ {
        self.pages
            .iter()
            .filter_map(|(page, list)| list.last().map(|e| (*page, *e)))
    }

    /// Removes every entry. Called when a checkpoint resets the WAL.
    pub fn clear(&mut self) {
        self.pages.clear();
        self.entries = 0;
    }

    /// Total number of entries (page images) in the index.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.entries
    }

    /// Returns true if the index has no entries.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries == 0
    }

    /// Number of distinct pages with at least one entry.
    #[must_use]
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Result, ensure};
    use proptest::prelude::*;

    #[derive(Debug, Clone)]
    enum Op {
        Insert { page: u32, gap: u64, offset: u64 },
        Lookup { page: u32, snapshot: u64 },
        Latest { page: u32 },
        Clear,
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            6 => (0u32..6, 1u64..50, any::<u64>())
                .prop_map(|(page, gap, offset)| Op::Insert { page, gap, offset }),
            4 => (0u32..6, 0u64..600).prop_map(|(page, snapshot)| Op::Lookup { page, snapshot }),
            2 => (0u32..6).prop_map(|page| Op::Latest { page }),
            1 => Just(Op::Clear),
        ]
    }

    /// Naive model: a flat list scanned linearly.
    fn model_lookup(model: &[(u32, u64, u64)], page: u32, snapshot: u64) -> Option<IndexEntry> {
        model
            .iter()
            .filter(|(p, lsn, _)| *p == page && *lsn < snapshot)
            .max_by_key(|(_, lsn, _)| *lsn)
            .map(|&(_, lsn, offset)| IndexEntry { lsn, offset })
    }

    proptest! {
        #[test]
        fn matches_naive_model(ops in proptest::collection::vec(op(), 0..120)) {
            let mut index = WalIndex::new();
            let mut model: Vec<(u32, u64, u64)> = Vec::new();
            let mut next_lsn = 0u64;
            for op in ops {
                match op {
                    Op::Insert { page, gap, offset } => {
                        next_lsn = next_lsn.saturating_add(gap);
                        index.insert(PageId::new(page), next_lsn, offset)?;
                        model.push((page, next_lsn, offset));
                    }
                    Op::Lookup { page, snapshot } => {
                        let got = index.lookup(PageId::new(page), snapshot);
                        prop_assert_eq!(got, model_lookup(&model, page, snapshot));
                    }
                    Op::Latest { page } => {
                        let got = index.latest(PageId::new(page));
                        prop_assert_eq!(got, model_lookup(&model, page, u64::MAX));
                    }
                    Op::Clear => {
                        index.clear();
                        model.clear();
                    }
                }
                prop_assert_eq!(index.len(), model.len());
                prop_assert_eq!(index.is_empty(), model.is_empty());
            }
            let mut newest: Vec<(u32, IndexEntry)> = index
                .latest_entries()
                .map(|(p, e)| (p.get(), e))
                .collect();
            newest.sort_by_key(|(p, _)| *p);
            let mut expected = Vec::new();
            for page in 0..6 {
                if let Some(e) = model_lookup(&model, page, u64::MAX) {
                    expected.push((page, e));
                }
            }
            prop_assert_eq!(newest, expected);
        }
    }

    #[test]
    fn rejects_non_increasing_lsn() -> Result<()> {
        let mut index = WalIndex::new();
        let page = PageId::new(3);
        index.insert(page, 10, 100)?;
        ensure!(
            index.insert(page, 10, 200)
                == Err(WalIndexError::NonIncreasingLsn {
                    page,
                    newest: 10,
                    found: 10
                })
        );
        ensure!(index.insert(page, 9, 200).is_err());
        ensure!(index.len() == 1);
        // Another page may reuse the same LSN (one record holds many pages).
        index.insert(PageId::new(4), 10, 300)?;
        ensure!(index.len() == 2 && index.page_count() == 2);
        Ok(())
    }

    #[test]
    fn lookup_is_strictly_below_snapshot() -> Result<()> {
        let mut index = WalIndex::new();
        let page = PageId::new(1);
        index.insert(page, 10, 1)?;
        index.insert(page, 20, 2)?;
        ensure!(index.lookup(page, 10).is_none());
        ensure!(index.lookup(page, 11).map(|e| e.offset) == Some(1));
        ensure!(index.lookup(page, 20).map(|e| e.offset) == Some(1));
        ensure!(index.lookup(page, 21).map(|e| e.offset) == Some(2));
        ensure!(index.lookup(PageId::new(2), 99).is_none());
        Ok(())
    }
}
