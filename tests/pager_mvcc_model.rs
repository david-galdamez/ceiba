//! Model test for snapshots and deferred checkpoints (Phase 12, step 6).
//!
//! A random interleaving of commits (a new page, or a rewrite of one), snapshots,
//! reads from any live snapshot, snapshot drops and explicit checkpoints runs
//! against a real `Pager` and a model of versions: every snapshot is a copy of
//! the committed page map at the moment it was taken. The pool capacity is a
//! parameter (0, 1, 4 or 1024 frames), so reads reach the pool, the WAL and the
//! database file in every mix.
//!
//! The model also decides every explicit checkpoint: it must return
//! `CheckpointBusy` exactly when a live snapshot was taken before the last
//! commit and the WAL holds records; otherwise it must succeed. Expected values
//! come from the model, not from the code under test.

use anyhow::{Result, ensure};
use proptest::prelude::*;
use storage_engine_rs::storage::pager::disk::{Pager, PagerOptions};
use storage_engine_rs::storage::pager::error::PagerError;
use storage_engine_rs::storage::pager::read::PageRead;
use storage_engine_rs::storage::pager::snapshot::{DbSnapshot, ReadHandle};
use storage_engine_rs::storage::pager::types::{PageId, PageSize};
use storage_engine_rs::storage::wal::log::SyncMode;

const PS: usize = 512;

#[derive(Debug, Clone)]
enum Op {
    /// Allocate a page and fill it, as one commit.
    Alloc(u8),
    /// Rewrite an existing page, as one commit.
    Rewrite(usize, u8),
    /// Take a snapshot.
    Snapshot,
    /// Read a page through a live snapshot.
    ReadSnapshot(usize, usize),
    /// Read a page through the writer.
    ReadWriter(usize),
    /// Drop a live snapshot.
    DropSnapshot(usize),
    /// Explicit checkpoint.
    Checkpoint,
    /// `sync`: never busy.
    Sync,
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => any::<u8>().prop_map(Op::Alloc),
        4 => (any::<usize>(), any::<u8>()).prop_map(|(i, f)| Op::Rewrite(i, f)),
        3 => Just(Op::Snapshot),
        6 => (any::<usize>(), any::<usize>()).prop_map(|(s, p)| Op::ReadSnapshot(s, p)),
        2 => any::<usize>().prop_map(Op::ReadWriter),
        2 => any::<usize>().prop_map(Op::DropSnapshot),
        2 => Just(Op::Checkpoint),
        1 => Just(Op::Sync),
    ]
}

/// A snapshot and the committed state it must show.
struct Snap {
    snapshot: DbSnapshot,
    /// Number of commits when it was taken.
    seq: u64,
    /// Page `1..=pages.len()` and its fill byte, as of the snapshot.
    pages: Vec<u8>,
}

/// Resolves a random selector against `len` items: `None` when there are none.
fn pick(selector: usize, len: usize) -> Option<usize> {
    selector.checked_rem(len)
}

/// The page id of the page at position `at` (page ids start at 1).
fn page_id(at: usize) -> Result<u32> {
    u32::try_from(at)?
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("page id overflow"))
}

fn read_fill(view: &dyn PageRead, id: u32) -> Result<(u8, bool)> {
    let mut buf = vec![0u8; PS];
    view.read_page(PageId::new(id), &mut buf)?;
    let tail = buf.get(64..).unwrap_or_default();
    let fill = tail.first().copied().unwrap_or(0);
    Ok((fill, tail.iter().all(|&b| b == fill)))
}

/// The real pager and the model, side by side.
struct World {
    _dir: tempfile::TempDir,
    pager: Pager,
    handle: ReadHandle,
    /// Model: committed fill of page `i + 1`.
    committed: Vec<u8>,
    /// Model: number of commits so far.
    seq: u64,
    /// Model: whether the WAL holds records.
    wal_has_records: bool,
    snaps: Vec<Snap>,
}

impl World {
    fn new(frames: usize) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let mut pager = Pager::create(
            &dir.path().join("m.db"),
            PagerOptions {
                page_size: PageSize::new(u32::try_from(PS)?)?,
            },
        )?;
        pager.set_sync_mode(SyncMode::Off);
        pager.set_checkpoint_threshold(u64::MAX);
        pager.set_pool_capacity(frames)?;
        let handle = pager.read_handle();
        Ok(Self {
            _dir: dir,
            pager,
            handle,
            committed: Vec::new(),
            seq: 0,
            wal_has_records: false,
            snaps: Vec::new(),
        })
    }

    /// A live snapshot was taken before the last commit and the WAL has records.
    fn blocked(&self) -> bool {
        self.wal_has_records && self.snaps.iter().any(|s| s.seq < self.seq)
    }

    fn committed_one(&mut self) {
        self.seq = self.seq.saturating_add(1);
        self.wal_has_records = true;
    }

    fn apply(&mut self, op: &Op) -> Result<()> {
        match op {
            Op::Alloc(fill) => {
                let id = self.pager.atomic(|p| {
                    let id = p.allocate_page()?;
                    p.write_page(id, &mut vec![*fill; PS])?;
                    Ok::<_, PagerError>(id)
                })?;
                self.committed.push(*fill);
                self.committed_one();
                ensure!(
                    page_id(self.committed.len().saturating_sub(1))? == id.get(),
                    "page id"
                );
            }
            Op::Rewrite(page, fill) => {
                let Some(at) = pick(*page, self.committed.len()) else {
                    return Ok(());
                };
                self.pager
                    .write_page(PageId::new(page_id(at)?), &mut vec![*fill; PS])?;
                if let Some(slot) = self.committed.get_mut(at) {
                    *slot = *fill;
                }
                self.committed_one();
            }
            Op::Snapshot => self.snaps.push(Snap {
                snapshot: self.handle.snapshot()?,
                seq: self.seq,
                pages: self.committed.clone(),
            }),
            Op::ReadSnapshot(which, page) => {
                let Some(snap) = pick(*which, self.snaps.len()).and_then(|i| self.snaps.get(i))
                else {
                    return Ok(());
                };
                ensure!(snap.snapshot.header().page_count == page_id(snap.pages.len())?);
                let Some(at) = pick(*page, snap.pages.len()) else {
                    return Ok(());
                };
                let (fill, whole) = read_fill(&snap.snapshot, page_id(at)?)?;
                ensure!(whole, "torn page in a snapshot");
                ensure!(
                    snap.pages.get(at) == Some(&fill),
                    "snapshot read: page {at}"
                );
            }
            Op::ReadWriter(page) => {
                let Some(at) = pick(*page, self.committed.len()) else {
                    return Ok(());
                };
                let (fill, whole) = read_fill(&self.pager, page_id(at)?)?;
                ensure!(
                    whole && self.committed.get(at) == Some(&fill),
                    "writer read: page {at}"
                );
            }
            Op::DropSnapshot(which) => {
                if let Some(at) = pick(*which, self.snaps.len()) {
                    self.snaps.remove(at);
                }
            }
            Op::Checkpoint => {
                let blocked = self.blocked();
                match self.pager.checkpoint() {
                    Ok(()) => {
                        ensure!(!blocked, "checkpoint succeeded but a snapshot is behind");
                        self.wal_has_records = false;
                    }
                    Err(PagerError::CheckpointBusy) => {
                        ensure!(blocked, "checkpoint busy with no snapshot behind");
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            Op::Sync => {
                let blocked = self.blocked();
                self.pager.sync()?;
                if !blocked {
                    self.wal_has_records = false;
                }
            }
        }
        ensure!(
            self.pager.pinned_snapshots()? == self.snaps.len(),
            "pin count"
        );
        // The pool never holds a frame older than the newest WAL image.
        for at in 0..self.committed.len() {
            let page = PageId::new(page_id(at)?);
            if let (Some(latest), Some(frame)) = (
                self.pager.wal_latest_lsn(page)?,
                self.pager.pool_frame_lsn(page)?,
            ) {
                ensure!(frame >= latest, "stale frame for page {at}");
            }
        }
        Ok(())
    }

    /// Every live snapshot still shows its own version; then the pins go and
    /// the checkpoint runs.
    fn finish(mut self) -> Result<()> {
        for snap in &self.snaps {
            for (at, want) in snap.pages.iter().enumerate() {
                let (fill, whole) = read_fill(&snap.snapshot, page_id(at)?)?;
                ensure!(whole && fill == *want, "final snapshot read: page {at}");
            }
        }
        self.snaps.clear();
        ensure!(self.pager.pinned_snapshots()? == 0);
        self.pager.checkpoint()?;
        for (at, want) in self.committed.iter().enumerate() {
            let (fill, whole) = read_fill(&self.pager, page_id(at)?)?;
            ensure!(whole && fill == *want, "final writer read: page {at}");
        }
        Ok(())
    }
}

fn run(frames: usize, ops: &[Op]) -> Result<()> {
    let mut world = World::new(frames)?;
    for op in ops {
        world.apply(op)?;
    }
    world.finish()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn snapshots_match_the_model_of_versions(
        frames in prop::sample::select(vec![0usize, 1, 4, 1024]),
        ops in prop::collection::vec(op_strategy(), 1..60),
    ) {
        run(frames, &ops).map_err(|e| TestCaseError::fail(format!("{e:#}")))?;
    }
}

/// Every pool capacity with a fixed interleaving, as a plain regression test.
#[test]
fn a_fixed_interleaving_for_every_capacity() -> Result<()> {
    let ops = [
        Op::Alloc(1),
        Op::Snapshot,
        Op::Rewrite(0, 2),
        Op::Alloc(3),
        Op::Snapshot,
        Op::Rewrite(0, 4),
        Op::Checkpoint,
        Op::ReadSnapshot(0, 0),
        Op::ReadSnapshot(1, 1),
        Op::DropSnapshot(0),
        Op::Checkpoint,
        Op::DropSnapshot(0),
        Op::Checkpoint,
        Op::ReadWriter(0),
    ];
    for frames in [0, 1, 4, 1024] {
        run(frames, &ops)?;
    }
    Ok(())
}
