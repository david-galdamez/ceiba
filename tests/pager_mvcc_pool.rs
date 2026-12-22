//! Readers fill the buffer pool (Phase 12, step 8, Q13): a snapshot read that
//! misses the pool adds a clean frame only when the version it read is the
//! newest committed one. The invariant checked everywhere here: the pool never
//! holds a frame for a page that is older than `latest(P)` in the WAL index,
//! once a commit is complete.

use std::sync::{
    Barrier,
    atomic::{AtomicBool, Ordering},
};
use std::thread;

use anyhow::{Result, anyhow, ensure};
use storage_engine_rs::storage::pager::disk::{Pager, PagerOptions};
use storage_engine_rs::storage::pager::error::PagerError;
use storage_engine_rs::storage::pager::read::PageRead;
use storage_engine_rs::storage::pager::types::{PageId, PageSize};
use storage_engine_rs::storage::wal::log::SyncMode;

const PS: usize = 512;

fn open(dir: &tempfile::TempDir, frames: usize) -> Result<Pager> {
    let mut pager = Pager::create(
        &dir.path().join("p.db"),
        PagerOptions {
            page_size: PageSize::new(u32::try_from(PS)?)?,
        },
    )?;
    pager.set_sync_mode(SyncMode::Off);
    pager.set_checkpoint_threshold(u64::MAX);
    pager.set_pool_capacity(frames)?;
    Ok(pager)
}

fn fill_of(view: &dyn PageRead, page: PageId) -> Result<u8> {
    let mut buf = vec![0u8; PS];
    view.read_page(page, &mut buf)?;
    buf.get(64).copied().ok_or_else(|| anyhow!("short page"))
}

fn rewrite(pager: &mut Pager, page: PageId, fill: u8) -> Result<(), PagerError> {
    pager.write_page(page, &mut vec![fill; PS])
}

/// No frame of `page` is older than the newest committed WAL image of `page`.
fn check_invariant(pager: &Pager, page: PageId) -> Result<()> {
    let latest = pager.wal_latest_lsn(page)?;
    let frame = pager.pool_frame_lsn(page)?;
    if let (Some(latest), Some(frame)) = (latest, frame) {
        ensure!(
            frame >= latest,
            "page {page}: frame {frame} < latest {latest}"
        );
    }
    Ok(())
}

fn new_page(pager: &mut Pager, fill: u8) -> Result<PageId> {
    Ok(pager.atomic(|p| {
        let id = p.allocate_page()?;
        p.write_page(id, &mut vec![fill; PS])?;
        Ok::<_, PagerError>(id)
    })?)
}

#[test]
fn a_snapshot_read_of_the_latest_page_fills_the_pool() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut pager = open(&dir, 8)?;
    let page = new_page(&mut pager, 1)?;
    // Empty the pool: the commit had installed the frame.
    pager.set_pool_capacity(8)?;
    ensure!(pager.pool_frame_lsn(page)?.is_none());
    let latest = pager.wal_latest_lsn(page)?;
    ensure!(latest.is_some());

    let snap = pager.read_handle().snapshot()?;
    let before = pager.pool_stats()?;
    ensure!(fill_of(&snap, page)? == 1);
    ensure!(
        pager.pool_frame_lsn(page)? == latest,
        "the read filled the pool"
    );
    ensure!(fill_of(&snap, page)? == 1);
    let after = pager.pool_stats()?;
    ensure!(after.misses == before.misses.saturating_add(1), "one miss");
    ensure!(after.hits > before.hits, "the second read hit");
    Ok(())
}

#[test]
fn a_snapshot_read_of_an_old_version_does_not_fill_the_pool() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut pager = open(&dir, 8)?;
    let page = new_page(&mut pager, 1)?;
    let old = pager.read_handle().snapshot()?;
    rewrite(&mut pager, page, 2)?;
    pager.set_pool_capacity(8)?;

    // The old snapshot reads the old WAL image; it is not the latest.
    ensure!(fill_of(&old, page)? == 1);
    ensure!(
        pager.pool_frame_lsn(page)?.is_none(),
        "old version stays out"
    );

    // A new snapshot reads the latest version and fills the pool with it.
    let new = pager.read_handle().snapshot()?;
    ensure!(fill_of(&new, page)? == 2);
    ensure!(pager.pool_frame_lsn(page)? == pager.wal_latest_lsn(page)?);
    // The frame is invisible to the old snapshot, which still sees its own.
    ensure!(fill_of(&old, page)? == 1);
    check_invariant(&pager, page)?;
    Ok(())
}

#[test]
fn a_file_read_fills_only_while_no_newer_image_exists() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut pager = open(&dir, 8)?;
    let page = new_page(&mut pager, 1)?;
    pager.checkpoint()?;
    pager.set_pool_capacity(8)?;
    ensure!(pager.wal_latest_lsn(page)?.is_none());

    // File version, no newer image: filled with lsn 0.
    let snap = pager.read_handle().snapshot()?;
    ensure!(fill_of(&snap, page)? == 1);
    ensure!(pager.pool_frame_lsn(page)? == Some(0));

    // A commit after the snapshot: the frame is replaced by the writer.
    rewrite(&mut pager, page, 2)?;
    ensure!(pager.pool_frame_lsn(page)? == pager.wal_latest_lsn(page)?);
    // Empty the pool; the old snapshot reads the file again (version 0) but
    // the latest is now the WAL image, so nothing is inserted.
    pager.set_pool_capacity(8)?;
    ensure!(fill_of(&snap, page)? == 1);
    ensure!(pager.pool_frame_lsn(page)?.is_none());
    Ok(())
}

#[test]
fn a_reader_never_replaces_a_frame_that_is_present() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut pager = open(&dir, 8)?;
    let page = new_page(&mut pager, 1)?;
    let old = pager.read_handle().snapshot()?;
    rewrite(&mut pager, page, 2)?;
    let frame = pager.pool_frame_lsn(page)?;
    ensure!(frame == pager.wal_latest_lsn(page)?);
    ensure!(fill_of(&old, page)? == 1);
    ensure!(
        pager.pool_frame_lsn(page)? == frame,
        "the frame is untouched"
    );
    ensure!(fill_of(&pager, page)? == 2);
    Ok(())
}

#[test]
fn step_by_step_interleaving_of_a_writer_and_readers() -> Result<()> {
    for frames in [0, 1, 2, 8] {
        let dir = tempfile::tempdir()?;
        let mut pager = open(&dir, frames)?;
        let handle = pager.read_handle();
        let page = new_page(&mut pager, 1)?;
        let other = new_page(&mut pager, 9)?;
        pager.set_pool_capacity(frames)?;

        let s1 = handle.snapshot()?;
        ensure!(fill_of(&s1, page)? == 1);
        check_invariant(&pager, page)?;
        rewrite(&mut pager, page, 2)?;
        check_invariant(&pager, page)?;
        let s2 = handle.snapshot()?;
        ensure!(fill_of(&s2, other)? == 9, "pressure on a small pool");
        ensure!(fill_of(&s1, page)? == 1);
        ensure!(fill_of(&s2, page)? == 2);
        rewrite(&mut pager, page, 3)?;
        check_invariant(&pager, page)?;
        ensure!(fill_of(&s1, page)? == 1);
        ensure!(fill_of(&s2, page)? == 2);
        ensure!(fill_of(&pager, page)? == 3);
        check_invariant(&pager, page)?;
        let s3 = handle.snapshot()?;
        ensure!(fill_of(&s3, page)? == 3);
        drop((s1, s2, s3));
        pager.checkpoint()?;
        check_invariant(&pager, page)?;
        ensure!(fill_of(&handle.snapshot()?, page)? == 3);
    }
    Ok(())
}

#[test]
fn threaded_writer_and_readers_keep_the_invariant() -> Result<()> {
    const ROUNDS: u8 = 200;
    let dir = tempfile::tempdir()?;
    let mut pager = open(&dir, 2)?;
    let ids: Vec<PageId> = (0..4)
        .map(|_| new_page(&mut pager, 0))
        .collect::<Result<_>>()?;
    pager.set_checkpoint_threshold(8 * 1024);
    let handle = pager.read_handle();
    let done = AtomicBool::new(false);
    let start = Barrier::new(4);

    thread::scope(|scope| -> Result<()> {
        let readers: Vec<_> = (0..3)
            .map(|_| {
                scope.spawn(|| -> Result<()> {
                    start.wait();
                    loop {
                        let finished = done.load(Ordering::SeqCst);
                        let snap = handle.snapshot()?;
                        // Every page is rewritten with the same fill in one
                        // commit, so a snapshot sees one fill on all pages.
                        let first = fill_of(&snap, *ids.first().ok_or_else(|| anyhow!("none"))?)?;
                        for page in &ids {
                            ensure!(fill_of(&snap, *page)? == first, "torn snapshot");
                        }
                        if finished {
                            return Ok(());
                        }
                    }
                })
            })
            .collect();
        let writer = scope.spawn(|| -> Result<()> {
            start.wait();
            let result = (|| -> Result<()> {
                for fill in 1..=ROUNDS {
                    pager.atomic(|p| {
                        for page in &ids {
                            p.write_page(*page, &mut vec![fill; PS])?;
                        }
                        Ok::<_, PagerError>(())
                    })?;
                    for page in &ids {
                        check_invariant(&pager, *page)?;
                    }
                }
                Ok(())
            })();
            done.store(true, Ordering::SeqCst);
            result
        });
        writer.join().map_err(|_| anyhow!("writer panicked"))??;
        for r in readers {
            r.join().map_err(|_| anyhow!("reader panicked"))??;
        }
        Ok(())
    })?;
    Ok(())
}
