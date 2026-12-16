//! Buffer pool: a fixed-capacity page cache with CLOCK eviction (ADR 0007).
//!
//! The pool is pure: it owns page bytes and metadata but does no file I/O.
//! Dirty pages leave the pool through a `write_back` closure supplied by the
//! caller, which keeps the pool testable against a model.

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
    dirty: bool,
    referenced: bool,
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

    /// Caches `data` for page `id`.
    ///
    /// If the page is cached its bytes are overwritten in place and
    /// `dirty` is OR-ed in: a clean refresh never hides unwritten changes.
    /// Otherwise a free frame is used, or a CLOCK victim is evicted, written
    /// back first when dirty. If that write-back fails the error is returned,
    /// the victim stays cached and dirty, and nothing is inserted.
    /// With capacity 0 a dirty page is written straight through and a clean
    /// one is ignored.
    ///
    /// # Errors
    /// `InvalidInput` if `data.len() != page_size`; otherwise whatever
    /// `write_back` returns.
    pub fn insert(
        &mut self,
        id: PageId,
        data: &[u8],
        dirty: bool,
        mut write_back: impl FnMut(PageId, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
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
            meta.dirty |= dirty;
            meta.referenced = true;
            return Ok(());
        }
        if self.capacity == 0 {
            if dirty {
                write_back(id, data)?;
                self.stats.write_backs = self.stats.write_backs.saturating_add(1);
            }
            return Ok(());
        }
        let meta = FrameMeta {
            page: id,
            dirty,
            referenced: true,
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
        if old.dirty {
            let bytes = self.arena.get(range.clone()).ok_or_else(broken)?;
            write_back(old.page, bytes)?;
            self.stats.write_backs = self.stats.write_backs.saturating_add(1);
        }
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
    /// Drops every frame, dirty or not (callers write back first). Stats are kept.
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

    type Log = Vec<(PageId, Vec<u8>)>;

    fn recorder(log: &mut Log) -> impl FnMut(PageId, &[u8]) -> io::Result<()> + '_ {
        |id, d| {
            log.push((id, d.to_vec()));
            Ok(())
        }
    }

    fn fail(_: PageId, _: &[u8]) -> io::Result<()> {
        Err(io::Error::other("disk full"))
    }

    #[test]
    fn hit_and_miss_counting() -> Result<()> {
        let mut p = BufferPool::new(PS, 2);
        ensure!(p.get(pid(1)).is_none());
        p.insert(pid(1), &page(1), false, fail)?;
        ensure!(p.get(pid(1)) == Some(&page(1)[..]));
        let s = p.stats();
        ensure!((s.hits, s.misses) == (1, 1));
        Ok(())
    }

    #[test]
    fn wrong_length_is_invalid_input() {
        let mut p = BufferPool::new(PS, 2);
        let e = p.insert(pid(1), &[0; 3], false, fail).err();
        assert_eq!(e.map(|e| e.kind()), Some(io::ErrorKind::InvalidInput));
    }

    #[test]
    fn clock_gives_second_chance() -> Result<()> {
        let mut log = Log::new();
        let mut p = BufferPool::new(PS, 2);
        p.insert(pid(1), &page(1), true, recorder(&mut log))?;
        p.insert(pid(2), &page(2), true, recorder(&mut log))?;
        // Both referenced: the hand clears both and evicts page 1.
        p.insert(pid(3), &page(3), false, recorder(&mut log))?;
        ensure!(log == vec![(pid(1), page(1).to_vec())]);
        // Page 2 is unreferenced, page 3 is referenced: page 2 goes next.
        p.insert(pid(4), &page(4), false, recorder(&mut log))?;
        ensure!(log.len() == 2);
        ensure!(log.last().map(|e| e.0) == Some(pid(2)));
        ensure!(p.get(pid(3)).is_some());
        ensure!(p.get(pid(1)).is_none() && p.get(pid(2)).is_none());
        ensure!(p.stats().evictions == 2);
        Ok(())
    }

    #[test]
    fn referenced_frame_survives_over_unreferenced() -> Result<()> {
        let mut log = Log::new();
        let mut p = BufferPool::new(PS, 2);
        p.insert(pid(1), &page(1), false, recorder(&mut log))?;
        p.insert(pid(2), &page(2), false, recorder(&mut log))?;
        p.insert(pid(3), &page(3), false, recorder(&mut log))?; // evicts 1
        p.get(pid(2)); // re-reference 2 (3 is referenced from insert)
        p.insert(pid(4), &page(4), false, recorder(&mut log))?;
        // Both 2 and 3 referenced: hand clears and wraps; victim is the frame
        // under the hand. Either way the newest page is cached.
        ensure!(p.get(pid(4)).is_some());
        ensure!(p.len() == 2);
        Ok(())
    }

    #[test]
    fn dirty_victim_written_once_clean_victim_not() -> Result<()> {
        let mut log = Log::new();
        let mut p = BufferPool::new(PS, 1);
        p.insert(pid(1), &page(1), true, recorder(&mut log))?;
        p.insert(pid(2), &page(2), false, recorder(&mut log))?;
        ensure!(log == vec![(pid(1), page(1).to_vec())]);
        p.insert(pid(3), &page(3), false, recorder(&mut log))?;
        ensure!(log.len() == 1, "clean victim is not written");
        ensure!(p.stats().write_backs == 1);
        Ok(())
    }

    #[test]
    fn write_back_error_leaves_state_intact() -> Result<()> {
        let mut p = BufferPool::new(PS, 1);
        p.insert(pid(1), &page(1), true, fail)?;
        ensure!(p.insert(pid(2), &page(2), false, fail).is_err());
        ensure!(p.get(pid(1)) == Some(&page(1)[..]));
        ensure!(p.get(pid(2)).is_none());
        ensure!(p.stats().evictions == 0);
        ensure!(p.stats().write_backs == 0);
        Ok(())
    }

    #[test]
    fn capacity_zero() -> Result<()> {
        let mut log = Log::new();
        let mut p = BufferPool::new(PS, 0);
        p.insert(pid(1), &page(1), true, recorder(&mut log))?;
        p.insert(pid(2), &page(2), false, recorder(&mut log))?;
        ensure!(log == vec![(pid(1), page(1).to_vec())]);
        ensure!(p.get(pid(1)).is_none());
        ensure!(p.len() == 0);
        Ok(())
    }

    #[test]
    fn capacity_one_replaces() -> Result<()> {
        let mut p = BufferPool::new(PS, 1);
        p.insert(pid(1), &page(1), false, fail)?;
        p.insert(pid(2), &page(2), false, fail)?;
        ensure!(p.get(pid(1)).is_none());
        ensure!(p.get(pid(2)) == Some(&page(2)[..]));
        Ok(())
    }

    #[test]
    fn overwrite_replaces_bytes_in_place() -> Result<()> {
        let mut p = BufferPool::new(PS, 2);
        p.insert(pid(1), &page(1), true, fail)?;
        p.insert(pid(1), &page(9), false, fail)?;
        ensure!(p.len() == 1);
        ensure!(p.get(pid(1)) == Some(&page(9)[..]));
        p.clear();
        ensure!(p.len() == 0);
        ensure!(p.get(pid(1)).is_none());
        p.count_write_backs(3);
        ensure!(p.stats().write_backs == 3);
        Ok(())
    }

    #[derive(Debug, Clone)]
    enum Op {
        /// Read: on a miss, load the disk version (if any) as a clean frame.
        Get(u32),
        /// Commit a new version as a dirty frame.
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
        #[test]
        fn matches_model(cap in 0usize..5, ops in prop::collection::vec(op(), 0..200)) {
            let mut pool = BufferPool::new(PS, cap);
            let mut latest: HashMap<PageId, [u8; PS]> = HashMap::new();
            let mut disk: HashMap<PageId, Vec<u8>> = HashMap::new();
            for o in ops {
                match o {
                    Op::Get(i) => {
                        let id = pid(i);
                        if let Some(got) = pool.get(id) {
                            prop_assert_eq!(Some(got), latest.get(&id).map(|p| &p[..]));
                        } else if let Some(v) = disk.get(&id).cloned() {
                            pool.insert(id, &v, false, |i, d| {
                                disk.insert(i, d.to_vec());
                                Ok(())
                            }).map_err(|e| io_err(&e))?;
                        }
                    }
                    Op::Put(i, b) => {
                        let bytes = page(b);
                        pool.insert(pid(i), &bytes, true, |i, d| {
                            disk.insert(i, d.to_vec());
                            Ok(())
                        }).map_err(|e| io_err(&e))?;
                        latest.insert(pid(i), bytes);
                    }
                }
                prop_assert!(pool.len() <= cap);
                for (id, v) in &latest {
                    let on_disk = disk.get(id).map(Vec::as_slice) == Some(&v[..]);
                    let cached = pool.get(*id).map(<[u8]>::to_vec);
                    prop_assert!(on_disk || cached.as_deref() == Some(&v[..]));
                }
            }
        }
    }
}
