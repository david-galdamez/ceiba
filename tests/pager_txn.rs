//! Explicit pager transactions (ADR 0015, step 1): `begin_transaction`,
//! `commit_transaction`, `abort_transaction`. One transaction is one WAL
//! record, written at commit; an abort leaves no trace (no-steal).

#[path = "support/db.rs"]
mod db;
#[path = "support/image.rs"]
mod image;

use std::{fs, path::Path};

use anyhow::{Result, ensure};
use ceiba::storage::{
    btree::BTree,
    pager::{disk::Pager, error::PagerError},
    wal::{
        format::{HEADER_SIZE, LogReader},
        log::wal_path,
    },
};
use db::{new_pager, temp_db};
use image::image;

/// Number of valid records in the WAL file of the database at `db`.
fn wal_records(db: &Path) -> Result<usize> {
    let bytes = fs::read(wal_path(db))?;
    Ok(LogReader::new(&bytes)?.count())
}

fn get(tree: BTree, pager: &Pager, key: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    Ok(tree.get(pager, key, &mut out)?.then_some(out))
}

/// Puts 60 numbered keys (enough to split 512-byte pages) and deletes a few.
fn work(tree: BTree, pager: &mut Pager) -> Result<()> {
    for i in 0..60u32 {
        tree.put(pager, &i.to_be_bytes(), &[7u8; 40])?;
    }
    for i in 0..10u32 {
        tree.delete(pager, &i.to_be_bytes())?;
    }
    Ok(())
}

#[test]
fn many_operations_make_one_wal_record_and_read_their_writes() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = new_pager(&path)?;
    let tree = BTree::create(&mut pager)?;
    let before = wal_records(&path)?;

    pager.begin_transaction()?;
    ensure!(pager.in_transaction());
    work(tree, &mut pager)?;
    ensure!(get(tree, &pager, &30u32.to_be_bytes())?.is_some());
    ensure!(get(tree, &pager, &3u32.to_be_bytes())?.is_none());
    ensure!(
        wal_records(&path)? == before,
        "nothing logged before commit"
    );
    pager.commit_transaction()?;

    ensure!(!pager.in_transaction());
    ensure!(wal_records(&path)? == before + 1);
    ensure!(get(tree, &pager, &30u32.to_be_bytes())?.is_some());
    Ok(())
}

#[test]
fn abort_leaves_everything_unchanged() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = new_pager(&path)?;
    let tree = BTree::create(&mut pager)?;
    tree.put(&mut pager, b"keep", b"v")?;
    pager.checkpoint()?;
    let bytes = image(&pager, &path)?;
    let wal_end = pager.wal().end();
    let (count, free) = (pager.page_count(), pager.free_page_count());
    let stats = pager.pool_stats()?;

    pager.begin_transaction()?;
    work(tree, &mut pager)?;
    ensure!(pager.page_count() > count, "the transaction grew the file");
    pager.abort_transaction()?;

    ensure!(!pager.in_transaction());
    ensure!(pager.wal().end() == wal_end);
    ensure!(pager.page_count() == count);
    ensure!(pager.free_page_count() == free);
    ensure!(
        image(&pager, &path)? == bytes,
        "file length and bytes unchanged"
    );
    ensure!(pager.pool_stats()?.write_backs == stats.write_backs);
    ensure!(get(tree, &pager, b"keep")?.as_deref() == Some(b"v".as_slice()));
    ensure!(get(tree, &pager, &30u32.to_be_bytes())?.is_none());
    Ok(())
}

#[test]
fn state_errors() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = new_pager(&path)?;
    ensure!(matches!(
        pager.commit_transaction(),
        Err(PagerError::NoTransaction)
    ));
    ensure!(matches!(
        pager.abort_transaction(),
        Err(PagerError::NoTransaction)
    ));
    pager.begin_transaction()?;
    ensure!(matches!(
        pager.begin_transaction(),
        Err(PagerError::TransactionInProgress)
    ));
    ensure!(matches!(
        pager.checkpoint(),
        Err(PagerError::OperationInProgress)
    ));
    ensure!(matches!(
        pager.set_pool_capacity(8),
        Err(PagerError::OperationInProgress)
    ));
    pager.abort_transaction()?;
    pager.checkpoint()?;
    Ok(())
}

#[test]
fn drop_with_open_transaction_recovers_the_old_state() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let tree = {
        let mut pager = new_pager(&path)?;
        let tree = BTree::create(&mut pager)?;
        tree.put(&mut pager, b"keep", b"v")?;
        pager.begin_transaction()?;
        work(tree, &mut pager)?;
        tree
    };
    ensure!(
        fs::metadata(wal_path(&path))?.len() == u64::try_from(HEADER_SIZE)?,
        "only the WAL header is left after drop"
    );
    ensure!(wal_records(&path)? == 0);
    let pager = Pager::open(&path)?;
    ensure!(get(tree, &pager, b"keep")?.as_deref() == Some(b"v".as_slice()));
    ensure!(get(tree, &pager, &30u32.to_be_bytes())?.is_none());
    Ok(())
}

#[test]
fn aborted_growth_keeps_the_file_length() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = new_pager(&path)?;
    let len = fs::metadata(&path)?.len();
    pager.begin_transaction()?;
    for _ in 0..5 {
        pager.allocate_page()?;
    }
    pager.abort_transaction()?;
    ensure!(fs::metadata(&path)?.len() == len);
    Ok(())
}

/// A statement that stages a page and then fails.
fn failing_write(pager: &mut Pager) -> Result<(), PagerError> {
    pager.atomic(|p| {
        p.allocate_page()?;
        Err(PagerError::NoTransaction)
    })
}

#[test]
fn statement_failing_before_staging_keeps_the_transaction_usable() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = new_pager(&path)?;
    let tree = BTree::create(&mut pager)?;
    pager.begin_transaction()?;
    let r: Result<(), PagerError> = pager.atomic(|_| Err(PagerError::NoTransaction));
    ensure!(matches!(r, Err(PagerError::NoTransaction)));
    tree.put(&mut pager, b"k", b"v")?;
    pager.commit_transaction()?;
    ensure!(get(tree, &pager, b"k")?.is_some());
    Ok(())
}

#[test]
fn statement_failing_after_staging_dooms_the_transaction() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = new_pager(&path)?;
    let tree = BTree::create(&mut pager)?;
    pager.checkpoint()?;
    let bytes = image(&pager, &path)?;
    let wal_end = pager.wal().end();
    let (count, free) = (pager.page_count(), pager.free_page_count());
    let records = wal_records(&path)?;

    pager.begin_transaction()?;
    tree.put(&mut pager, b"early", b"v")?;
    ensure!(matches!(
        failing_write(&mut pager),
        Err(PagerError::NoTransaction)
    ));
    ensure!(pager.in_transaction(), "stays open while doomed");

    let mut buf = vec![0u8; pager.page_size().as_usize()];
    ensure!(matches!(
        pager.read_page(tree.root(), &mut buf),
        Err(PagerError::TransactionAborted)
    ));
    ensure!(tree.put(&mut pager, b"k", b"v").is_err());
    ensure!(matches!(
        pager.atomic(|_| Ok::<(), PagerError>(())),
        Err(PagerError::TransactionAborted)
    ));
    ensure!(matches!(
        pager.commit_transaction(),
        Err(PagerError::TransactionAborted)
    ));
    ensure!(!pager.in_transaction());
    ensure!(wal_records(&path)? == records);
    ensure!(pager.wal().end() == wal_end);
    ensure!(image(&pager, &path)? == bytes);
    ensure!((pager.page_count(), pager.free_page_count()) == (count, free));
    ensure!(get(tree, &pager, b"early")?.is_none());
    Ok(())
}

#[test]
fn abort_works_on_a_doomed_transaction() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = new_pager(&path)?;
    let tree = BTree::create(&mut pager)?;
    let records = wal_records(&path)?;
    pager.begin_transaction()?;
    ensure!(failing_write(&mut pager).is_err());
    pager.abort_transaction()?;
    ensure!(!pager.in_transaction());
    ensure!(wal_records(&path)? == records);
    tree.put(&mut pager, b"k", b"v")?;
    ensure!(get(tree, &pager, b"k")?.is_some());
    Ok(())
}

#[test]
fn nested_error_swallowed_by_the_statement_does_not_doom() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = new_pager(&path)?;
    let tree = BTree::create(&mut pager)?;
    pager.begin_transaction()?;
    pager.atomic(|p| {
        if failing_write(p).is_ok() {
            return Err(PagerError::NoTransaction);
        }
        Ok::<(), PagerError>(())
    })?;
    tree.put(&mut pager, b"k", b"v")?;
    pager.commit_transaction()?;
    ensure!(get(tree, &pager, b"k")?.is_some());
    Ok(())
}
