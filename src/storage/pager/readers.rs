//! Registry of pinned reader snapshots (ADR 0019).
//!
//! A checkpoint may reset the WAL only when no reader is pinned below the WAL
//! end, so the registry answers one question: what is the smallest pinned
//! snapshot? It is a multiset of snapshot LSNs: several readers may pin the
//! same value.

use std::collections::BTreeMap;

/// Multiset of pinned snapshot LSNs.
#[derive(Debug, Default)]
pub struct ReaderRegistry {
    counts: BTreeMap<u64, usize>,
}

impl ReaderRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Pins one reader at `snapshot`. O(log n).
    pub fn register(&mut self, snapshot: u64) {
        let count = self.counts.entry(snapshot).or_insert(0);
        *count = count.saturating_add(1);
    }

    /// Releases one reader pinned at `snapshot`. O(log n).
    ///
    /// Returns `false`, and changes nothing, if no reader is pinned at
    /// `snapshot`.
    pub fn unregister(&mut self, snapshot: u64) -> bool {
        let Some(count) = self.counts.get_mut(&snapshot) else {
            return false;
        };
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.counts.remove(&snapshot);
        }
        true
    }

    /// Smallest pinned snapshot, or `None` if no reader is registered. O(log n).
    #[must_use]
    pub fn min(&self) -> Option<u64> {
        self.counts.keys().next().copied()
    }

    /// Number of registered readers, duplicates included.
    #[must_use]
    pub fn len(&self) -> usize {
        self.counts.values().fold(0, |a, c| a.saturating_add(*c))
    }

    /// Returns true if no reader is registered.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.counts.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Result, ensure};

    #[test]
    fn empty_registry() -> Result<()> {
        let mut r = ReaderRegistry::new();
        ensure!(r.is_empty() && r.min().is_none());
        ensure!(!r.unregister(5));
        Ok(())
    }

    #[test]
    fn min_follows_unregister() -> Result<()> {
        let mut r = ReaderRegistry::new();
        r.register(30);
        r.register(10);
        r.register(20);
        ensure!(r.min() == Some(10) && r.len() == 3);
        ensure!(r.unregister(10));
        ensure!(r.min() == Some(20));
        ensure!(r.unregister(30));
        ensure!(r.min() == Some(20));
        ensure!(r.unregister(20));
        ensure!(r.min().is_none() && r.is_empty());
        Ok(())
    }

    #[test]
    fn duplicates_are_counted() -> Result<()> {
        let mut r = ReaderRegistry::new();
        r.register(7);
        r.register(7);
        ensure!(r.len() == 2);
        ensure!(r.unregister(7));
        ensure!(r.min() == Some(7) && r.len() == 1);
        ensure!(r.unregister(7));
        ensure!(r.min().is_none());
        ensure!(!r.unregister(7));
        Ok(())
    }

    #[test]
    fn unknown_snapshot_changes_nothing() -> Result<()> {
        let mut r = ReaderRegistry::new();
        r.register(4);
        ensure!(!r.unregister(5));
        ensure!(r.min() == Some(4) && r.len() == 1);
        Ok(())
    }
}
