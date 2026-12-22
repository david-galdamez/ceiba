//! Buffer pool behaviour seen through the pager (ADR 0007, ADR 0019: the WAL is the write-back store).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use ceiba::storage::btree::{BTree, verify_tree};
use ceiba::storage::pager::{
    disk::{Pager, PagerOptions},
    error::PagerError,
    types::{PageId, PageSize},
};
use ceiba::storage::wal::log::{SyncMode, wal_path};

#[path = "support/patch.rs"]
mod patch;
use patch::patch;

const PS: usize = 512;

fn open_pager(dir: &Path) -> Result<(Pager, PathBuf)> {
    let path = dir.join("p.db");
    let mut pager = Pager::create(
        &path,
        PagerOptions {
            page_size: PageSize::new(u32::try_from(PS)?)?,
        },
    )?;
    pager.set_sync_mode(SyncMode::Off);
    Ok((pager, path))
}

/// Allocates a page and writes `fill` bytes into it.
fn new_page(pager: &mut Pager, fill: u8) -> Result<PageId> {
    let id = pager.allocate_page()?;
    pager.write_page(id, &mut vec![fill; PS])?;
    Ok(id)
}

fn read(pager: &Pager, id: PageId) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; PS];
    pager.read_page(id, &mut buf)?;
    Ok(buf)
}

fn flip_byte(path: &Path, offset: u64) -> Result<()> {
    let data = std::fs::read(path)?;
    let byte = data
        .get(usize::try_from(offset)?)
        .context("offset past the end")?;
    patch(path, offset, &[byte ^ 0xFF])
}

#[test]
fn a_cached_page_is_served_without_touching_the_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut pager, path) = open_pager(dir.path())?;
    let id = new_page(&mut pager, 7)?;
    let before = read(&pager, id)?;
    pager.checkpoint()?; // write-back: the file only has the page after this
    flip_byte(&path, id.offset(pager.page_size()) + 300)?;
    ensure!(read(&pager, id)? == before, "hit must not read the file");
    Ok(())
}

#[test]
fn capacity_zero_reads_the_file_every_time() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut pager, path) = open_pager(dir.path())?;
    pager.set_pool_capacity(0)?;
    let id = new_page(&mut pager, 7)?;
    read(&pager, id)?;
    pager.checkpoint()?; // reads prefer the WAL image (ADR 0019); make the file the source
    flip_byte(&path, id.offset(pager.page_size()) + 300)?;
    ensure!(matches!(
        read(&pager, id),
        Err(e) if e.downcast_ref::<PagerError>().is_some_and(|p| matches!(p, PagerError::Corrupted { .. }))
    ));
    Ok(())
}

#[test]
fn set_pool_capacity_empties_the_pool() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut pager, path) = open_pager(dir.path())?;
    let id = new_page(&mut pager, 7)?;
    read(&pager, id)?;
    pager.checkpoint()?; // write-back: the file only has the page after this
    flip_byte(&path, id.offset(pager.page_size()) + 300)?;
    pager.set_pool_capacity(8)?;
    ensure!(read(&pager, id).is_err(), "pool must be empty after resize");
    Ok(())
}

#[test]
fn a_read_after_commit_sees_the_new_bytes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut pager, _) = open_pager(dir.path())?;
    let id = new_page(&mut pager, 1)?;
    read(&pager, id)?; // cached
    pager.write_page(id, &mut vec![2; PS])?;
    ensure!(read(&pager, id)?.get(100) == Some(&2));
    // Inside an operation the dirty map wins over the pool.
    let inside = pager.atomic(|p| -> Result<u8, PagerError> {
        p.write_page(id, &mut vec![3; PS])?;
        let mut buf = vec![0u8; PS];
        p.read_page(id, &mut buf)?;
        Ok(buf.get(100).copied().unwrap_or(0))
    })?;
    ensure!(inside == 3);
    ensure!(read(&pager, id)?.get(100) == Some(&3));
    Ok(())
}

#[test]
fn abort_leaves_the_cached_version() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut pager, _) = open_pager(dir.path())?;
    let id = new_page(&mut pager, 1)?;
    read(&pager, id)?;
    let res: Result<(), PagerError> = pager.atomic(|p| {
        p.write_page(id, &mut vec![9; PS])?;
        Err(PagerError::NoActiveOperation)
    });
    ensure!(res.is_err());
    ensure!(read(&pager, id)?.get(100) == Some(&1));
    Ok(())
}

#[test]
fn a_tiny_pool_keeps_every_page_correct() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut pager, _) = open_pager(dir.path())?;
    pager.set_pool_capacity(2)?;
    let ids: Vec<(PageId, u8)> = (1..=10u8)
        .map(|n| new_page(&mut pager, n).map(|id| (id, n)))
        .collect::<Result<_>>()?;
    for _ in 0..2 {
        for (id, n) in &ids {
            ensure!(read(&pager, *id)?.get(100) == Some(n));
        }
    }
    Ok(())
}

/// Raw bytes of page `id` in the data file.
fn file_page(path: &Path, id: PageId) -> Result<Vec<u8>> {
    let data = std::fs::read(path)?;
    let start = usize::try_from(id.offset(PageSize::new(u32::try_from(PS)?)?))?;
    let page = data
        .get(start..)
        .and_then(|rest| rest.get(..PS))
        .context("page past the end of the file")?;
    Ok(page.to_vec())
}

#[test]
fn commit_leaves_the_data_file_alone_until_checkpoint() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut pager, path) = open_pager(dir.path())?;
    let id = pager.allocate_page()?;
    pager.checkpoint()?; // the file has no bytes for the page before this
    let before = file_page(&path, id)?;
    pager.write_page(id, &mut vec![7; PS])?;
    ensure!(file_page(&path, id)? == before, "commit must not pwrite");
    ensure!(
        read(&pager, id)?.get(100) == Some(&7),
        "reads see the commit"
    );
    pager.checkpoint()?;
    ensure!(file_page(&path, id)? == read(&pager, id)?);
    Ok(())
}

#[test]
fn eviction_never_writes_the_data_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut pager, path) = open_pager(dir.path())?;
    pager.set_pool_capacity(1)?;
    let ids: Vec<PageId> = (1..=8u8)
        .map(|fill| new_page(&mut pager, fill))
        .collect::<Result<_>>()?;
    ensure!(pager.pool_stats()?.evictions > 0, "the pool must evict");
    ensure!(pager.pool_stats()?.write_backs == 0, "eviction wrote");
    // The file is still the one `create` wrote: page 0 only.
    ensure!(std::fs::metadata(&path)?.len() == u64::try_from(PS)?);

    let mut want = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        ensure!(read(&pager, *id)?.get(100) == Some(&u8::try_from(i + 1)?));
    }
    for id in &ids {
        want.push(read(&pager, *id)?);
    }
    let header = read(&pager, PageId::HEADER)?;
    pager.checkpoint()?;
    ensure!(pager.pool_stats()?.write_backs == 9, "pages 0..=8");
    ensure!(file_page(&path, PageId::HEADER)? == header);
    for (id, image) in ids.iter().zip(&want) {
        ensure!(
            file_page(&path, *id)? == *image,
            "page {id} after checkpoint"
        );
    }
    Ok(())
}

#[test]
fn a_copy_taken_right_after_a_checkpoint_is_complete() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut pager, path) = open_pager(dir.path())?;
    let ids: Vec<PageId> = (1..=5u8)
        .map(|fill| new_page(&mut pager, fill))
        .collect::<Result<_>>()?;
    pager.checkpoint()?;

    let copy = dir.path().join("copy.db");
    std::fs::copy(&path, &copy)?;
    std::fs::copy(wal_path(&path), wal_path(&copy))?;
    let reopened = Pager::open(&copy)?;
    for id in ids {
        ensure!(read(&reopened, id)? == read(&pager, id)?);
    }
    Ok(())
}

#[test]
fn a_repeated_get_in_a_deep_tree_is_served_from_the_pool() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut pager, _path) = open_pager(dir.path())?;
    let tree = BTree::create(&mut pager)?;
    for i in 0..5000u32 {
        tree.put(&mut pager, format!("key-{i:05}").as_bytes(), b"value")?;
    }
    ensure!(verify_tree(&pager, tree)?.height >= 3, "tree is too short");

    let mut out = Vec::new();
    ensure!(tree.get(&pager, b"key-00250", &mut out)?);
    let first = pager.pool_stats()?;
    ensure!(tree.get(&pager, b"key-00250", &mut out)?);
    let second = pager.pool_stats()?;
    ensure!(second.misses == first.misses, "{first:?} -> {second:?}");
    ensure!(second.hits > first.hits, "{first:?} -> {second:?}");
    Ok(())
}
