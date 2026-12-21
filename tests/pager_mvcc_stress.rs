//! Stress test for snapshots (Phase 12, step 6): one writer commits transfers
//! between pages that hold counters, so the sum of all counters never changes,
//! while several reader threads take snapshots and check the sum. A snapshot
//! that saw half a commit would see a wrong total. A small checkpoint threshold
//! makes checkpoints run (and defer) all through the test.
//!
//! Termination is deterministic: the writer does a fixed number of commits and
//! then raises a flag; readers stop when they see it.

use std::sync::{
    Barrier,
    atomic::{AtomicBool, Ordering},
};
use std::thread;

use anyhow::{Result, anyhow, ensure};
use storage_engine_rs::storage::pager::disk::{Pager, PagerOptions};
use storage_engine_rs::storage::pager::error::PagerError;
use storage_engine_rs::storage::pager::read::PageRead;
use storage_engine_rs::storage::pager::snapshot::ReadHandle;
use storage_engine_rs::storage::pager::types::{PageId, PageSize};
use storage_engine_rs::storage::wal::log::SyncMode;

const PS: usize = 512;
const PAGES: u32 = 8;
const INITIAL: u64 = 1000;
const COMMITS: u32 = 8000;
const READERS: usize = 4;
/// Counter position inside a page (after the page header).
const AT: usize = 64;

fn counter(view: &dyn PageRead, id: u32) -> Result<u64> {
    let mut buf = vec![0u8; PS];
    view.read_page(PageId::new(id), &mut buf)?;
    let bytes: [u8; 8] = buf
        .get(AT..AT.saturating_add(8))
        .ok_or_else(|| anyhow!("short page"))?
        .try_into()?;
    Ok(u64::from_le_bytes(bytes))
}

fn store(pager: &mut Pager, id: u32, value: u64) -> Result<(), PagerError> {
    let mut page = vec![0u8; PS];
    if let Some(slot) = page.get_mut(AT..AT.saturating_add(8)) {
        slot.copy_from_slice(&value.to_le_bytes());
    }
    pager.write_page(PageId::new(id), &mut page)
}

fn total(view: &dyn PageRead) -> Result<u64> {
    let mut sum = 0u64;
    for id in 1..=PAGES {
        sum = sum
            .checked_add(counter(view, id)?)
            .ok_or_else(|| anyhow!("sum overflow"))?;
    }
    Ok(sum)
}

fn reader(handle: &ReadHandle, done: &AtomicBool, start: &Barrier) -> Result<u64> {
    start.wait();
    let expected = INITIAL * u64::from(PAGES);
    let mut snapshots = 0u64;
    loop {
        let finished = done.load(Ordering::SeqCst);
        let snapshot = handle.snapshot()?;
        let sum = total(&snapshot)?;
        ensure!(sum == expected, "a snapshot saw a total of {sum}");
        // A second pass over the same snapshot sees the same total even while
        // the writer commits.
        ensure!(total(&snapshot)? == expected, "the snapshot changed");
        snapshots = snapshots.saturating_add(1);
        if finished {
            return Ok(snapshots);
        }
    }
}

fn writer(mut pager: Pager, done: &AtomicBool, start: &Barrier) -> Result<Pager> {
    start.wait();
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        // xorshift64
        state ^= state.wrapping_shl(13);
        state ^= state.wrapping_shr(7);
        state ^= state.wrapping_shl(17);
        state
    };
    let result = (|| -> Result<()> {
        for round in 0..COMMITS {
            // Try an explicit checkpoint now and then: busy while a reader
            // holds an older snapshot, done otherwise.
            if round.checked_rem(100) == Some(0) {
                match pager.checkpoint() {
                    Ok(()) | Err(PagerError::CheckpointBusy) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            let from =
                u32::try_from(next().checked_rem(u64::from(PAGES)).unwrap_or(0))?.saturating_add(1);
            let to =
                u32::try_from(next().checked_rem(u64::from(PAGES)).unwrap_or(0))?.saturating_add(1);
            if from == to {
                continue;
            }
            let amount = next().checked_rem(50).unwrap_or(0).saturating_add(1);
            pager.atomic(|p| {
                let a = counter(p, from).map_err(|_| PagerError::Poisoned)?;
                let b = counter(p, to).map_err(|_| PagerError::Poisoned)?;
                let moved = amount.min(a);
                store(p, from, a.saturating_sub(moved))?;
                store(p, to, b.saturating_add(moved))?;
                Ok::<_, PagerError>(())
            })?;
        }
        Ok(())
    })();
    done.store(true, Ordering::SeqCst);
    result?;
    Ok(pager)
}

#[test]
fn readers_always_see_a_whole_total_while_the_writer_commits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut pager = Pager::create(
        &dir.path().join("s.db"),
        PagerOptions {
            page_size: PageSize::new(u32::try_from(PS)?)?,
        },
    )?;
    pager.set_sync_mode(SyncMode::Off);
    pager.set_pool_capacity(4)?;
    for _ in 0..PAGES {
        let id = pager.allocate_page()?;
        store(&mut pager, id.get(), INITIAL)?;
    }
    // A small threshold: checkpoints run whenever no snapshot is behind, and
    // defer silently when one is.
    pager.set_checkpoint_threshold(16 * 1024);
    let handle = pager.read_handle();
    let done = AtomicBool::new(false);
    let start = Barrier::new(READERS.saturating_add(1));

    let (pager, counts) = thread::scope(|scope| -> Result<(Pager, Vec<u64>)> {
        let readers: Vec<_> = (0..READERS)
            .map(|_| scope.spawn(|| reader(&handle, &done, &start)))
            .collect();
        let writer = scope.spawn(|| writer(pager, &done, &start));
        let pager = writer.join().map_err(|_| anyhow!("writer panicked"))??;
        let mut counts = Vec::new();
        for r in readers {
            counts.push(r.join().map_err(|_| anyhow!("reader panicked"))??);
        }
        Ok((pager, counts))
    })?;

    ensure!(counts.iter().all(|&n| n > 0), "every reader took snapshots");
    ensure!(pager.pinned_snapshots()? == 0, "every pin was released");
    ensure!(total(&pager)? == INITIAL * u64::from(PAGES));
    let mut pager = pager;
    // With no snapshot left the checkpoint runs (readers can starve it while
    // they run, which is expected).
    pager.checkpoint()?;
    ensure!(pager.pool_stats()?.write_backs > 0, "the checkpoint ran");
    ensure!(total(&pager)? == INITIAL * u64::from(PAGES));
    Ok(())
}
