//! Write order of the WAL as write-back store (Phase 12, step 4; ADR 0019).
//!
//! After a commit every page lives in the WAL and its index; the database file
//! changes only at a checkpoint and in recovery, whatever the pool capacity.
//! These tests check that, and that a crash anywhere inside the checkpoint
//! backfill recovers to the committed state, because the WAL is reset only
//! after the database fsync.

#[path = "support/image.rs"]
mod image;

use std::fs;
use std::path::Path;

use anyhow::{Result, ensure};
use ceiba::storage::pager::disk::{Pager, PagerOptions};
use ceiba::storage::pager::types::{PageId, PageSize};
use ceiba::storage::wal::format::HEADER_SIZE;
use ceiba::storage::wal::log::{SyncMode, wal_path};
use image::image;

const PS: usize = 512;

fn new_pager(path: &Path, frames: usize) -> Result<Pager> {
    let mut pager = Pager::create(
        path,
        PagerOptions {
            page_size: PageSize::new(u32::try_from(PS)?)?,
        },
    )?;
    pager.set_sync_mode(SyncMode::Off);
    pager.set_checkpoint_threshold(u64::MAX);
    pager.set_pool_capacity(frames)?;
    Ok(pager)
}

fn read(pager: &Pager, id: u32) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; PS];
    pager.read_page(PageId::new(id), &mut buf)?;
    Ok(buf)
}

/// Commits `count` new pages (one commit per page), then rewrites every page
/// once more, so the WAL holds two versions of each. Returns the page count.
fn commit_pages(pager: &mut Pager, count: u8) -> Result<u32> {
    for fill in 1..=count {
        let id = pager.allocate_page()?;
        pager.write_page(id, &mut vec![fill; PS])?;
    }
    for fill in 1..=count {
        let id = PageId::new(u32::from(fill));
        pager.write_page(id, &mut vec![fill.wrapping_add(100); PS])?;
    }
    Ok(pager.page_count())
}

/// Copies the database and its WAL while the pager is alive (a crash image).
/// The database bytes are read through the pager's own handle.
fn copy_files(pager: &Pager, from: &Path, to: &Path) -> Result<()> {
    fs::write(to, image(pager, from)?)?;
    fs::copy(wal_path(from), wal_path(to))?;
    Ok(())
}

#[test]
fn commits_leave_the_database_file_untouched_for_every_capacity() -> Result<()> {
    for frames in [0, 1, 3, 1024] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("w.db");
        let mut pager = new_pager(&path, frames)?;
        let before = image(&pager, &path)?;
        commit_pages(&mut pager, 6)?;
        ensure!(
            image(&pager, &path)? == before,
            "frames {frames}: the file changed before a checkpoint"
        );
        ensure!(pager.pool_stats()?.write_backs == 0, "frames {frames}");
        // Reads still see every commit, through the WAL.
        for id in 1..=6u32 {
            let want = u8::try_from(id)?.wrapping_add(100);
            ensure!(read(&pager, id)?.get(100) == Some(&want), "frames {frames}");
        }
    }
    Ok(())
}

#[test]
fn a_crash_after_commits_without_a_checkpoint_recovers_from_the_wal() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("w.db");
    let mut pager = new_pager(&path, 1)?;
    let page_count = commit_pages(&mut pager, 5)?;
    let want: Vec<Vec<u8>> = (0..page_count)
        .map(|id| read(&pager, id))
        .collect::<Result<_>>()?;

    let copy = dir.path().join("crash.db");
    copy_files(&pager, &path, &copy)?;
    ensure!(
        fs::metadata(&copy)?.len() == u64::try_from(PS)?,
        "the crashed database is still page 0 only"
    );

    let recovered = Pager::open(&copy)?;
    ensure!(
        recovered.recovery_report().records == 15,
        "5 allocations, 5 writes, 5 rewrites"
    );
    ensure!(recovered.page_count() == page_count);
    for (id, image) in (0u32..).zip(&want) {
        ensure!(read(&recovered, id)? == *image, "page {id}");
    }
    ensure!(fs::metadata(wal_path(&copy))?.len() == u64::try_from(HEADER_SIZE)?);
    Ok(())
}

/// With a pool of one frame the file equals the checkpoint state byte for byte
/// while the pager is alive: unchanged before it, equal to the pages after it.
#[test]
fn the_file_equals_the_checkpoint_state_with_a_pool_of_one_frame() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("w.db");
    let mut pager = new_pager(&path, 1)?;
    let before = image(&pager, &path)?;
    let page_count = commit_pages(&mut pager, 20)?;
    ensure!(pager.pool_stats()?.evictions > 0, "the pool must evict");
    ensure!(image(&pager, &path)? == before, "eviction wrote the file");

    let mut want = Vec::new();
    for id in 0..page_count {
        want.extend_from_slice(&read(&pager, id)?);
    }
    pager.checkpoint()?;
    ensure!(
        image(&pager, &path)? == want,
        "the file is not the committed pages"
    );
    ensure!(pager.pool_stats()?.write_backs == u64::from(page_count));
    ensure!(fs::metadata(wal_path(&path))?.len() == u64::try_from(HEADER_SIZE)?);
    ensure!(pager.wal_index_len()? == 0);
    Ok(())
}

/// A checkpoint that crashes after writing the first `k` pages (in page order,
/// the file already at its full length), with page `k` torn, then recovery:
/// every committed page is back, for every `k`. `k == page_count` is a crash
/// after the database fsync and before the WAL reset.
#[test]
fn a_crash_in_the_middle_of_the_backfill_recovers_the_committed_state() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("w.db");
    let mut pager = new_pager(&path, 2)?;
    let page_count = commit_pages(&mut pager, 6)?;
    let want: Vec<Vec<u8>> = (0..page_count)
        .map(|id| read(&pager, id))
        .collect::<Result<_>>()?;

    let crash = dir.path().join("crash.db");
    let total = usize::try_from(page_count)?;
    for k in 0..=total {
        for torn in [false, true] {
            copy_files(&pager, &path, &crash)?;
            let mut bytes = fs::read(&crash)?;
            bytes.resize(total * PS, 0);
            for (i, image) in want.iter().enumerate().take(k) {
                bytes
                    .get_mut(i * PS..(i + 1) * PS)
                    .ok_or_else(|| anyhow::anyhow!("page range"))?
                    .copy_from_slice(image);
            }
            if torn && let Some(image) = want.get(k) {
                // Half of the newest image over zeros.
                let start = k * PS;
                bytes
                    .get_mut(start..start + PS / 2)
                    .ok_or_else(|| anyhow::anyhow!("page range"))?
                    .copy_from_slice(image.get(..PS / 2).unwrap_or_default());
            }
            fs::write(&crash, &bytes)?;

            let recovered = Pager::open(&crash)?;
            ensure!(recovered.page_count() == page_count, "k {k} torn {torn}");
            for (id, image) in (0u32..).zip(&want) {
                ensure!(
                    read(&recovered, id)? == *image,
                    "k {k} torn {torn}: page {id}"
                );
            }
            drop(recovered);
            ensure!(fs::read(&crash)? == want.concat(), "k {k} torn {torn}");
        }
    }
    Ok(())
}

#[test]
fn dropping_the_pager_checkpoints_the_wal_into_the_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("w.db");
    let mut pager = new_pager(&path, 0)?;
    let page_count = commit_pages(&mut pager, 4)?;
    let want: Vec<Vec<u8>> = (0..page_count)
        .map(|id| read(&pager, id))
        .collect::<Result<_>>()?;
    drop(pager);
    ensure!(fs::read(&path)? == want.concat());
    ensure!(fs::metadata(wal_path(&path))?.len() == u64::try_from(HEADER_SIZE)?);
    Ok(())
}

/// A crash while a snapshot is open and the checkpoint is deferred: the
/// database file is untouched, the WAL holds every commit, and recovery gives
/// the last commit (not the snapshot's older state).
#[test]
fn a_crash_with_a_snapshot_open_and_a_checkpoint_deferred_recovers_the_last_commit() -> Result<()> {
    for frames in [0, 1, 1024] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("w.db");
        let mut pager = new_pager(&path, frames)?;
        let id = pager.allocate_page()?;
        pager.write_page(id, &mut vec![1u8; PS])?;
        let snapshot = pager.read_handle().snapshot()?;
        pager.write_page(id, &mut vec![2u8; PS])?;
        pager.write_page(id, &mut vec![3u8; PS])?;
        // The deferred checkpoint: explicit says busy, `sync` says nothing.
        ensure!(matches!(
            pager.checkpoint(),
            Err(ceiba::storage::pager::error::PagerError::CheckpointBusy)
        ));
        pager.sync()?;
        ensure!(
            fs::metadata(&path)?.len() == u64::try_from(PS)?,
            "frames {frames}: the file must still be page 0 only"
        );

        let crash = dir.path().join("crash.db");
        copy_files(&pager, &path, &crash)?;
        let recovered = Pager::open(&crash)?;
        ensure!(recovered.page_count() == 2, "frames {frames}");
        ensure!(
            read(&recovered, 1)?.get(100) == Some(&3),
            "frames {frames}: the last commit, not the snapshot's state"
        );
        ensure!(recovered.recovery_report().records == 4, "frames {frames}");

        // The live snapshot is unaffected.
        let mut buf = vec![0u8; PS];
        ceiba::storage::pager::read::PageRead::read_page(&snapshot, id, &mut buf)?;
        ensure!(buf.get(100) == Some(&1), "frames {frames}");
    }
    Ok(())
}
