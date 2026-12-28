//! Atomic B+Tree operations (Phase 3, step 6).
//!
//! `BTree::create`, `put` and `delete` each run as one `Pager::atomic`
//! operation (ADR 0006, ADR 0005 amendment 5). Page size is 512 bytes, so a
//! few hundred keys give a tree of three levels. The tests check:
//!
//! - each writing operation (create, put, delete, at every tree height and
//!   with overflow values) appends exactly one WAL record, and an operation
//!   that writes nothing (a missing key, a key that is too long) appends none;
//! - a mix of operations is recovered from the WAL alone, with the database
//!   file cut back to its first page, and `verify_file` is clean afterwards;
//! - B+Tree operations inside an outer `Pager::atomic` join it: one record for
//!   all of them, and an error in the outer closure rolls every one back.

#[path = "support/db.rs"]
mod db;
#[path = "support/image.rs"]
mod image;
#[path = "support/shape.rs"]
mod shape;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail, ensure};
use ceiba::storage::btree::error::BTreeError;
use ceiba::storage::btree::node::max_key_len;
use ceiba::storage::btree::overflow::overflow_capacity;
use ceiba::storage::btree::{BTree, verify_file};
use ceiba::storage::pager::disk::Pager;
use ceiba::storage::wal::{format::LogReader, log::wal_path};
use db::{new_pager, page_size, temp_db};
use image::image;
use shape::{blank, height, numbered_entries};
use tempfile::TempDir;

/// Number of valid records in the WAL file of the database at `db`.
fn wal_records(db: &Path) -> anyhow::Result<usize> {
    let bytes = fs::read(wal_path(db))?;
    Ok(LogReader::new(&bytes)?.count())
}

fn big_value(seed: u8) -> anyhow::Result<Vec<u8>> {
    let len = overflow_capacity(page_size()?)
        .checked_mul(3)
        .context("overflow")?;
    Ok(vec![seed; len])
}

fn get(tree: BTree, pager: &Pager, key: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    Ok(tree.get(pager, key, &mut out)?.then_some(out))
}

/// A database whose WAL is never checkpointed, with a model of its content
/// and a count of the operations that wrote something.
struct Run {
    _dir: TempDir,
    db: PathBuf,
    pager: Pager,
    tree: BTree,
    model: BTreeMap<Vec<u8>, Vec<u8>>,
    /// Records in the WAL right after `Pager::create`.
    base_records: usize,
    /// Writing operations since then (the tree creation included).
    writes: usize,
}

impl Run {
    fn new() -> anyhow::Result<Self> {
        let (dir, db) = temp_db()?;
        let mut pager = new_pager(&db)?;
        pager.set_checkpoint_threshold(u64::MAX);
        let base_records = wal_records(&db)?;
        let tree = BTree::create(&mut pager)?;
        ensure!(
            wal_records(&db)? == base_records.checked_add(1).context("overflow")?,
            "create should write one record"
        );
        Ok(Self {
            _dir: dir,
            db,
            pager,
            tree,
            model: BTreeMap::new(),
            base_records,
            writes: 1,
        })
    }

    /// Records the WAL should hold now.
    fn expected_records(&self) -> anyhow::Result<usize> {
        self.base_records
            .checked_add(self.writes)
            .context("overflow")
    }

    fn put(&mut self, key: &[u8], value: &[u8]) -> anyhow::Result<()> {
        let before = wal_records(&self.db)?;
        let replaced = self.tree.put(&mut self.pager, key, value)?;
        ensure!(
            replaced == self.model.contains_key(key),
            "wrong replaced flag"
        );
        ensure!(
            wal_records(&self.db)? == before.checked_add(1).context("overflow")?,
            "put should write exactly one record"
        );
        self.model.insert(key.to_vec(), value.to_vec());
        self.writes = self.writes.checked_add(1).context("overflow")?;
        Ok(())
    }

    fn delete(&mut self, key: &[u8]) -> anyhow::Result<()> {
        let before = wal_records(&self.db)?;
        let removed = self.tree.delete(&mut self.pager, key)?;
        let existed = self.model.remove(key).is_some();
        ensure!(removed == existed, "wrong removed flag");
        let want = if existed {
            self.writes = self.writes.checked_add(1).context("overflow")?;
            before.checked_add(1).context("overflow")?
        } else {
            before
        };
        ensure!(wal_records(&self.db)? == want, "wrong record count");
        Ok(())
    }

    /// Runs the operation mix. With `keep_every` set, the keys at positions
    /// that are multiples of it stay in the tree; otherwise every key goes.
    fn workload(&mut self, keep_every: Option<usize>) -> anyhow::Result<()> {
        self.put(b"a", b"first")?;

        // Grow the tree until it has three levels, one record per put.
        let entries = numbered_entries(2000);
        let mut keys = Vec::new();
        for (key, value) in &entries {
            self.put(key, value)?;
            keys.push(key.clone());
            if height(&self.pager, self.tree.root())? >= 3 {
                break;
            }
        }
        ensure!(
            height(&self.pager, self.tree.root())? >= 3,
            "the tree should have three levels"
        );
        let mut buf = blank();
        self.pager.read_page(self.tree.root(), &mut buf)?;

        // Overflow values: new, replaced by an inline value, and deleted.
        self.put(b"overflow", &big_value(1)?)?;
        self.put(b"overflow", b"small")?;
        self.put(b"big", &big_value(2)?)?;
        self.put(b"big", &big_value(3)?)?;
        self.delete(b"big")?;

        for (index, key) in keys.iter().enumerate() {
            let keep = keep_every.is_some_and(|n| index.checked_rem(n) == Some(0));
            if !keep {
                self.delete(key)?;
            }
        }
        if keep_every.is_none() {
            self.delete(b"a")?;
            self.delete(b"overflow")?;
        }
        Ok(())
    }
}

#[test]
fn create_put_delete_each_write_one_wal_record() -> anyhow::Result<()> {
    let mut run = Run::new()?;
    run.workload(None)?;
    ensure!(run.model.is_empty(), "every key should be deleted");

    // Operations that write nothing append nothing and leave the WAL alone.
    let records = wal_records(&run.db)?;
    let end = run.pager.wal().end();
    ensure!(!run.tree.delete(&mut run.pager, b"missing")?);
    let too_long = vec![
        b'k';
        max_key_len(page_size()?)
            .checked_add(1)
            .context("overflow")?
    ];
    ensure!(!run.tree.delete(&mut run.pager, &too_long)?);
    match run.tree.put(&mut run.pager, &too_long, b"v") {
        Err(BTreeError::KeyTooLarge { .. }) => {}
        other => bail!("expected KeyTooLarge, got {other:?}"),
    }
    ensure!(wal_records(&run.db)? == records, "a no-op wrote a record");
    ensure!(run.pager.wal().end() == end, "a no-op grew the WAL");

    ensure!(run.expected_records()? == records, "record count");
    verify_file(&run.pager, &[run.tree])?;
    Ok(())
}

#[test]
fn operations_are_recovered_from_the_wal_alone() -> anyhow::Result<()> {
    let mut run = Run::new()?;
    run.workload(Some(3))?;
    ensure!(!run.model.is_empty(), "some keys should be kept");

    // Copy the files while the pager is alive: no checkpoint has run. Then
    // lose everything the database file got after its first page.
    let copy_dir = tempfile::tempdir()?;
    let copy = copy_dir.path().join("copy.db");
    fs::write(&copy, image(&run.pager, &run.db)?)?;
    fs::copy(wal_path(&run.db), wal_path(&copy))?;
    let mut bytes = fs::read(&copy)?;
    bytes.truncate(db::PAGE_SIZE);
    fs::write(&copy, &bytes)?;

    let reopened = Pager::open(&copy)?;
    ensure!(
        usize::try_from(reopened.recovery_report().records)? == run.expected_records()?,
        "every record should be replayed"
    );
    verify_file(&reopened, &[run.tree])?;
    for (key, value) in &run.model {
        ensure!(
            get(run.tree, &reopened, key)?.as_deref() == Some(value.as_slice()),
            "key {key:?} differs after recovery"
        );
    }
    Ok(())
}

#[test]
fn btree_ops_inside_an_outer_atomic_join_one_record() -> anyhow::Result<()> {
    let mut run = Run::new()?;
    let before = wal_records(&run.db)?;
    let tree = run.tree;

    run.pager.atomic(|p| -> anyhow::Result<()> {
        tree.put(p, b"a", b"1")?;
        tree.put(p, b"b", b"2")?;
        ensure!(tree.delete(p, b"a")?);
        Ok(())
    })?;

    ensure!(
        wal_records(&run.db)? == before.checked_add(1).context("overflow")?,
        "the whole closure should be one record"
    );
    ensure!(get(tree, &run.pager, b"a")?.is_none());
    ensure!(get(tree, &run.pager, b"b")?.as_deref() == Some(b"2".as_slice()));
    verify_file(&run.pager, &[tree])?;
    Ok(())
}

#[test]
fn error_in_an_outer_atomic_rolls_back_every_btree_op() -> anyhow::Result<()> {
    let mut run = Run::new()?;
    run.put(b"keep", b"me")?;

    let bytes = image(&run.pager, &run.db)?;
    let (wal_end, count, free) = (
        run.pager.wal().end(),
        run.pager.page_count(),
        run.pager.free_page_count(),
    );
    let tree = run.tree;
    let big = big_value(7)?;

    let result = run.pager.atomic(|p| -> anyhow::Result<()> {
        // Enough keys to split leaves, then an overflow value, then fail.
        for (key, value) in numbered_entries(200) {
            tree.put(p, &key, &value)?;
        }
        tree.put(p, b"overflow", &big)?;
        Err(anyhow!("boom"))
    });
    ensure!(result.is_err(), "the outer closure should fail");

    ensure!(image(&run.pager, &run.db)? == bytes, "the file changed");
    ensure!(run.pager.page_count() == count, "page count changed");
    ensure!(run.pager.free_page_count() == free, "free list changed");
    ensure!(run.pager.wal().end() == wal_end, "the WAL grew");
    ensure!(get(tree, &run.pager, b"overflow")?.is_none());
    for (key, _) in numbered_entries(200) {
        ensure!(get(tree, &run.pager, &key)?.is_none(), "{key:?} is there");
    }
    ensure!(get(tree, &run.pager, b"keep")?.as_deref() == Some(b"me".as_slice()));
    verify_file(&run.pager, &[tree])?;
    Ok(())
}
