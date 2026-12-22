//! Buffer pool: a fixed-capacity page cache with CLOCK eviction (ADR 0007).
//!
//! The pool is pure: it owns page bytes and metadata but does no file I/O.
//! Every frame is clean (ADR 0019): the WAL and the database file hold the
//! committed bytes, so a victim is dropped without a write.

use std::{collections::HashMap, io};

use crate::storage::pager::types::PageId;

/// Counters of pool activity. They saturate instead of wrapping.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoolStats {
    /// `get` calls that found the page.
    pub hits: u64,
    /// `get` calls that did not find the page.
    pub misses: u64,
    /// Frames reused for another page by CLOCK.
    pub evictions: u64,
    /// Page writes made by checkpoints (ADR 0019). The pager adds them with
    /// [`BufferPool::count_write_backs`]; eviction never writes.
    pub write_backs: u64,
}

/// Metadata of one frame. The bytes live in the arena at the same index.
#[derive(Debug, Clone, Copy)]
struct FrameMeta {
    page: PageId,
    referenced: bool,
    /// LSN of the WAL record that holds the image in this frame, or 0 for an
    /// image read from the database file (older than every WAL record). A
    /// snapshot at `S` may use the frame only if `lsn < S` (ADR 0019).
    lsn: u64,
}

/// Fixed-capacity page cache: one arena, per-frame metadata, a page table.
#[derive(Debug)]
pub struct BufferPool {
    page_size: usize,
    capacity: usize,
    /// `metas.len() * page_size` bytes; grows lazily up to `capacity` frames.
    arena: Vec<u8>,
    metas: Vec<FrameMeta>,
    table: HashMap<PageId, usize>,
    /// CLOCK hand: next frame to examine.
    hand: usize,
    stats: PoolStats,
}

fn broken() -> io::Error {
    io::Error::other("buffer pool invariant broken")
}

impl BufferPool {
    /// Creates an empty pool of at most `capacity` frames of `page_size` bytes.
    /// Nothing is allocated until pages are inserted.
    #[must_use]
    pub fn new(page_size: usize, capacity: usize) -> Self {
        Self {
            page_size,
            capacity,
            arena: Vec::new(),
            metas: Vec::new(),
            table: HashMap::new(),
            hand: 0,
            stats: PoolStats::default(),
        }
    }

    fn range(&self, idx: usize) -> Option<std::ops::Range<usize>> {
        let start = idx.checked_mul(self.page_size)?;
        Some(start..start.checked_add(self.page_size)?)
    }

    /// Returns the cached page and sets its `referenced` bit, or `None` on a miss.
    pub fn get(&mut self, id: PageId) -> Option<&[u8]> {
        let Some(&idx) = self.table.get(&id) else {
            self.stats.misses = self.stats.misses.saturating_add(1);
            return None;
        };
        let range = self.range(idx)?;
        self.metas.get_mut(idx)?.referenced = true;
        self.stats.hits = self.stats.hits.saturating_add(1);
        self.arena.get(range)
    }

    /// Like [`BufferPool::get`], but returns the frame only if its image is
    /// visible at `snapshot` (`lsn < snapshot`). A frame holds one version, so
    /// a newer frame is a miss for an older snapshot, which then reads the WAL.
    pub fn get_visible(&mut self, id: PageId, snapshot: u64) -> Option<&[u8]> {
        let visible = self
            .table
            .get(&id)
            .and_then(|&idx| self.metas.get(idx))
            .is_some_and(|meta| meta.lsn < snapshot);
        if visible {
            self.get(id)
        } else {
            self.stats.misses = self.stats.misses.saturating_add(1);
            None
        }
    }

    /// Caches `data` for page `id`, as the image of the record with `lsn`
    /// (0 for an image read from the database file).
    ///
    /// If the page is cached its bytes are overwritten in place. Otherwise a
    /// free frame is used, or a CLOCK victim is evicted (dropped, never
    /// written). With capacity 0 nothing is cached.
    ///
    /// # Errors
    /// `InvalidInput` if `data.len() != page_size`.
    pub fn insert(&mut self, id: PageId, data: &[u8], lsn: u64) -> io::Result<()> {
        if data.len() != self.page_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "page data length differs from the pool page size",
            ));
        }
        if let Some(&idx) = self.table.get(&id) {
            let range = self.range(idx).ok_or_else(broken)?;
            self.arena
                .get_mut(range)
                .ok_or_else(broken)?
                .copy_from_slice(data);
            let meta = self.metas.get_mut(idx).ok_or_else(broken)?;
            meta.referenced = true;
            meta.lsn = lsn;
            return Ok(());
        }
        if self.capacity == 0 {
            return Ok(());
        }
        let meta = FrameMeta {
            page: id,
            referenced: true,
            lsn,
        };
        if self.metas.len() < self.capacity {
            self.arena.extend_from_slice(data);
            self.table.insert(id, self.metas.len());
            self.metas.push(meta);
            return Ok(());
        }
        let victim = self.pick_victim()?;
        let range = self.range(victim).ok_or_else(broken)?;
        let old = *self.metas.get(victim).ok_or_else(broken)?;
        self.arena
            .get_mut(range)
            .ok_or_else(broken)?
            .copy_from_slice(data);
        self.table.remove(&old.page);
        self.table.insert(id, victim);
        *self.metas.get_mut(victim).ok_or_else(broken)? = meta;
        self.stats.evictions = self.stats.evictions.saturating_add(1);
        self.advance_hand(victim);
        Ok(())
    }

    /// Caches `data` for page `id` only if no frame holds the page: a present
    /// frame is left untouched, whatever its LSN, and its `referenced` bit and
    /// the stats do not change. Returns whether the frame was added. A reader
    /// uses this to fill the pool without ever replacing a version the writer
    /// installed (ADR 0019, Q13).
    ///
    /// # Errors
    /// `InvalidInput` if `data.len() != page_size`.
    pub fn insert_if_absent(&mut self, id: PageId, data: &[u8], lsn: u64) -> io::Result<bool> {
        if self.table.contains_key(&id) {
            return Ok(false);
        }
        let before = self.metas.len();
        let evictions = self.stats.evictions;
        self.insert(id, data, lsn)?;
        Ok(self.metas.len() != before || self.stats.evictions != evictions)
    }

    /// The LSN of the frame that holds `id`, without touching the `referenced`
    /// bit or the stats. `None` if the page is not cached.
    #[must_use]
    pub fn frame_lsn(&self, id: PageId) -> Option<u64> {
        let &idx = self.table.get(&id)?;
        self.metas.get(idx).map(|meta| meta.lsn)
    }

    const fn advance_hand(&mut self, from: usize) {
        self.hand = from.saturating_add(1);
        if self.hand >= self.metas.len() {
            self.hand = 0;
        }
    }

    /// CLOCK: clears `referenced` bits under the hand until a frame without
    /// one is found. Finishes within two turns. The hand stays on the victim.
    fn pick_victim(&mut self) -> io::Result<usize> {
        let len = self.metas.len();
        for _ in 0..len.saturating_mul(2).saturating_add(1) {
            let idx = self.hand;
            let meta = self.metas.get_mut(idx).ok_or_else(broken)?;
            if !meta.referenced {
                return Ok(idx);
            }
            meta.referenced = false;
            self.advance_hand(idx);
        }
        Err(broken())
    }

    /// Adds `n` to the `write_backs` counter (saturating): the pager reports the
    /// pages a checkpoint copied into the database file.
    pub const fn count_write_backs(&mut self, n: u64) {
        self.stats.write_backs = self.stats.write_backs.saturating_add(n);
    }

    #[cfg(test)]
    /// Drops every frame. Stats are kept.
    pub fn clear(&mut self) {
        self.arena.clear();
        self.metas.clear();
        self.table.clear();
        self.hand = 0;
    }

    /// Returns a copy of the activity counters.
    #[must_use]
    pub const fn stats(&self) -> PoolStats {
        self.stats
    }

    /// Number of cached frames.
    #[cfg(test)]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.metas.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Result, ensure};
    use proptest::prelude::*;

    const PS: usize = 4;

    fn pid(n: u32) -> PageId {
        PageId::new(n)
    }

    fn page(b: u8) -> [u8; PS] {
        [b; PS]
    }

    #[test]
    fn hit_and_miss_counting() -> Result<()> {
        let mut p = BufferPool::new(PS, 2);
        ensure!(p.get(pid(1)).is_none());
        p.insert(pid(1), &page(1), 0)?;
        ensure!(p.get(pid(1)) == Some(&page(1)[..]));
        let s = p.stats();
        ensure!((s.hits, s.misses) == (1, 1));
        Ok(())
    }

    #[test]
    fn insert_if_absent_never_replaces_a_frame() -> Result<()> {
        let mut p = BufferPool::new(PS, 2);
        ensure!(p.insert_if_absent(pid(1), &page(1), 5)?);
        ensure!(!p.insert_if_absent(pid(1), &page(2), 9)?);
        ensure!(p.frame_lsn(pid(1)) == Some(5));
        ensure!(p.get(pid(1)) == Some(&page(1)[..]));
        Ok(())
    }

    #[test]
    fn wrong_length_is_invalid_input() {
        let mut p = BufferPool::new(PS, 2);
        let e = p.insert(pid(1), &[0; 3], 0).err();
        assert_eq!(e.map(|e| e.kind()), Some(io::ErrorKind::InvalidInput));
    }

    #[test]
    fn clock_gives_second_chance() -> Result<()> {
        let mut p = BufferPool::new(PS, 2);
        p.insert(pid(1), &page(1), 0)?;
        p.insert(pid(2), &page(2), 0)?;
        // Both referenced: the hand clears both and evicts page 1.
        p.insert(pid(3), &page(3), 0)?;
        // Page 2 is unreferenced, page 3 is referenced: page 2 goes next.
        p.insert(pid(4), &page(4), 0)?;
        ensure!(p.get(pid(3)).is_some());
        ensure!(p.get(pid(4)).is_some());
        ensure!(p.get(pid(1)).is_none() && p.get(pid(2)).is_none());
        ensure!(p.stats().evictions == 2);
        Ok(())
    }

    #[test]
    fn referenced_frame_survives_over_unreferenced() -> Result<()> {
        let mut p = BufferPool::new(PS, 2);
        p.insert(pid(1), &page(1), 0)?;
        p.insert(pid(2), &page(2), 0)?;
        p.insert(pid(3), &page(3), 0)?; // evicts 1
        p.get(pid(2)); // re-reference 2 (3 is referenced from insert)
        p.insert(pid(4), &page(4), 0)?;
        // Both 2 and 3 referenced: hand clears and wraps; victim is the frame
        // under the hand. Either way the newest page is cached.
        ensure!(p.get(pid(4)).is_some());
        ensure!(p.len() == 2);
        Ok(())
    }

    #[test]
    fn capacity_zero() -> Result<()> {
        let mut p = BufferPool::new(PS, 0);
        p.insert(pid(1), &page(1), 0)?;
        ensure!(p.get(pid(1)).is_none());
        ensure!(p.len() == 0);
        Ok(())
    }

    #[test]
    fn capacity_one_replaces() -> Result<()> {
        let mut p = BufferPool::new(PS, 1);
        p.insert(pid(1), &page(1), 0)?;
        p.insert(pid(2), &page(2), 0)?;
        ensure!(p.get(pid(1)).is_none());
        ensure!(p.get(pid(2)) == Some(&page(2)[..]));
        Ok(())
    }

    #[test]
    fn a_frame_is_visible_only_to_snapshots_after_its_lsn() -> Result<()> {
        let mut p = BufferPool::new(PS, 2);
        p.insert(pid(1), &page(1), 0)?;
        p.insert(pid(2), &page(2), 50)?;
        // Frame lsn 0 (from the file) is visible to every snapshot above 0.
        ensure!(p.get_visible(pid(1), 1) == Some(&page(1)[..]));
        // Visible iff lsn < snapshot.
        ensure!(p.get_visible(pid(2), 50).is_none());
        ensure!(p.get_visible(pid(2), 51) == Some(&page(2)[..]));
        ensure!(p.get_visible(pid(3), 99).is_none());
        // Overwriting moves the version forward.
        p.insert(pid(1), &page(7), 80)?;
        ensure!(p.get_visible(pid(1), 80).is_none());
        ensure!(p.get_visible(pid(1), 81) == Some(&page(7)[..]));
        Ok(())
    }

    #[test]
    fn overwrite_replaces_bytes_in_place() -> Result<()> {
        let mut p = BufferPool::new(PS, 2);
        p.insert(pid(1), &page(1), 0)?;
        p.insert(pid(1), &page(9), 0)?;
        ensure!(p.len() == 1);
        ensure!(p.get(pid(1)) == Some(&page(9)[..]));
        p.clear();
        ensure!(p.len() == 0);
        ensure!(p.get(pid(1)).is_none());
        p.count_write_backs(3);
        ensure!(p.stats().write_backs == 3);
        Ok(())
    }

    #[test]
    fn eviction_never_counts_a_write_back() -> Result<()> {
        let mut p = BufferPool::new(PS, 1);
        for i in 0..5 {
            p.insert(pid(i), &page(1), 0)?;
        }
        ensure!(p.stats().evictions == 4);
        ensure!(p.stats().write_backs == 0);
        Ok(())
    }

    #[derive(Debug, Clone)]
    enum Op {
        /// Read a page; a hit must return the latest bytes.
        Get(u32),
        /// Commit a new version: the pool caches it as a clean frame.
        Put(u32, u8),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            (0u32..8).prop_map(Op::Get),
            (0u32..8, any::<u8>()).prop_map(|(i, b)| Op::Put(i, b)),
        ]
    }

    fn io_err(e: &io::Error) -> TestCaseError {
        TestCaseError::fail(e.to_string())
    }

    proptest! {
        /// A cached page always holds its latest version, and the pool never
        /// exceeds its capacity.
        #[test]
        fn matches_model(cap in 0usize..5, ops in prop::collection::vec(op(), 0..200)) {
            let mut pool = BufferPool::new(PS, cap);
            let mut latest: HashMap<PageId, [u8; PS]> = HashMap::new();
            for o in ops {
                match o {
                    Op::Get(i) => {
                        let id = pid(i);
                        if let Some(got) = pool.get(id) {
                            prop_assert_eq!(Some(got), latest.get(&id).map(|p| &p[..]));
                        }
                    }
                    Op::Put(i, b) => {
                        let bytes = page(b);
                        pool.insert(pid(i), &bytes, 0).map_err(|e| io_err(&e))?;
                        latest.insert(pid(i), bytes);
                    }
                }
                prop_assert!(pool.len() <= cap);
                for (id, v) in &latest {
                    if let Some(got) = pool.get(*id) {
                        prop_assert_eq!(got, &v[..]);
                    }
                }
            }
            prop_assert_eq!(pool.stats().write_backs, 0);
        }
    }
}
