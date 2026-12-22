//! Tests for `BTree::destroy` (Phase 6, step 1). Page size is 512 bytes.
//!
//! - an empty tree frees its root;
//! - a tree of three or more levels with overflow values frees exactly its
//!   node pages and overflow pages;
//! - destroying one of two trees in a file leaves the other intact and the
//!   page accounting exact (`verify_file`);
//! - a corrupt page makes `destroy` fail and free nothing (one atomic
//!   operation, so the abort undoes the frees made before the error);
//! - a property test against `BTreeMap` models.

#[path = "support/db.rs"]
mod db;

use std::collections::BTreeMap;

use anyhow::{Context, ensure};
use ceiba::storage::btree::internal::InternalNode;
use ceiba::storage::btree::{BTree, verify_file, verify_tree};
use ceiba::storage::pager::disk::Pager;
use ceiba::storage::pager::types::PageId;
use db::{PAGE_SIZE, new_pager, temp_db};
use proptest::prelude::*;

fn blank() -> Vec<u8> {
    vec![0u8; PAGE_SIZE]
}

/// A key that depends on `i`; 100 bytes, so leaves hold few cells and the
/// tree gets tall with few entries.
fn key(i: usize) -> Vec<u8> {
    let mut key = format!("k{i:05}").into_bytes();
    key.resize(100, b'.');
    key
}

/// A value of `len` bytes that depends on `seed`.
fn value(len: usize, seed: usize) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from(i.wrapping_add(seed) % 251).unwrap_or(0))
        .collect()
}

/// Puts `count` entries; every third value is large enough for overflow.
fn fill(pager: &mut Pager, tree: BTree, count: usize) -> anyhow::Result<()> {
    for i in 0..count {
        let len = if i % 3 == 0 { 1200 } else { 20 };
        tree.put(pager, &key(i), &value(len, i))?;
    }
    Ok(())
}

#[test]
fn destroy_empty_tree_frees_its_root() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = new_pager(&path)?;
    let tree = BTree::create(&mut pager)?;
    let before = pager.free_page_count();

    tree.destroy(&mut pager)?;

    ensure!(pager.free_page_count() == before + 1, "root not freed");
    verify_file(&pager, &[])?;
    Ok(())
}

#[test]
fn destroy_frees_every_node_and_overflow_page() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = new_pager(&path)?;
    let tree = BTree::create(&mut pager)?;
    fill(&mut pager, tree, 300)?;
    let stats = verify_tree(&pager, tree)?;
    ensure!(stats.height >= 3, "height {}", stats.height);
    ensure!(stats.overflow_pages > 0, "no overflow pages");
    let before = pager.free_page_count();

    tree.destroy(&mut pager)?;

    let freed = usize::try_from(pager.free_page_count() - before)?;
    ensure!(
        freed == stats.node_pages + stats.overflow_pages,
        "freed {freed}, expected {} + {}",
        stats.node_pages,
        stats.overflow_pages
    );
    verify_file(&pager, &[])?;
    Ok(())
}

#[test]
fn destroy_one_of_two_trees_keeps_the_other() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = new_pager(&path)?;
    let a = BTree::create(&mut pager)?;
    let b = BTree::create(&mut pager)?;
    for i in 0..150 {
        let len = if i % 3 == 0 { 900 } else { 20 };
        a.put(&mut pager, &key(i), &value(len, i))?;
        b.put(&mut pager, &key(i), &value(len, i + 7))?;
    }

    a.destroy(&mut pager)?;

    verify_file(&pager, &[b])?;
    let mut out = Vec::new();
    for i in 0..150 {
        let len = if i % 3 == 0 { 900 } else { 20 };
        ensure!(b.get(&pager, &key(i), &mut out)?, "key {i} missing");
        ensure!(out == value(len, i + 7), "key {i} changed");
    }
    Ok(())
}

/// Page ids of the rightmost path, root first, ending at the rightmost leaf.
fn rightmost_path(pager: &Pager, tree: BTree) -> anyhow::Result<Vec<PageId>> {
    let mut ids = vec![tree.root()];
    loop {
        let mut buf = blank();
        pager.read_page(*ids.last().context("empty")?, &mut buf)?;
        let Ok(node) = InternalNode::new(&buf) else {
            return Ok(ids);
        };
        ids.push(node.child_at(node.cell_count())?);
    }
}

#[test]
fn destroy_with_a_corrupt_page_frees_nothing() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = new_pager(&path)?;
    let tree = BTree::create(&mut pager)?;
    fill(&mut pager, tree, 300)?;
    // The last leaf is visited last, after many pages were already freed.
    let leaf = *rightmost_path(&pager, tree)?.last().context("empty")?;
    let mut good = blank();
    pager.read_page(leaf, &mut good)?;
    let mut bad = vec![0u8; PAGE_SIZE];
    pager.write_page(leaf, &mut bad)?;
    let free = pager.free_page_count();
    let wal_end = pager.wal().end();

    ensure!(tree.destroy(&mut pager).is_err(), "destroy should fail");

    ensure!(pager.free_page_count() == free, "free count changed");
    ensure!(pager.wal().end() == wal_end, "WAL grew");
    pager.write_page(leaf, &mut good)?;
    verify_file(&pager, &[tree])?;
    Ok(())
}

type Op = (bool, usize, usize, u8);

/// Puts `ops` into two trees, destroys the first and checks the second.
fn destroy_one_of_two(ops: &[Op]) -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = new_pager(&path)?;
    let a = BTree::create(&mut pager)?;
    let b = BTree::create(&mut pager)?;
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    for &(to_a, k, len, seed) in ops {
        let v = value(len, usize::from(seed));
        if to_a {
            a.put(&mut pager, &key(k), &v)?;
        } else {
            b.put(&mut pager, &key(k), &v)?;
            model.insert(key(k), v);
        }
    }

    a.destroy(&mut pager)?;

    verify_file(&pager, &[b])?;
    let mut out = Vec::new();
    for (k, v) in &model {
        ensure!(b.get(&pager, k, &mut out)?, "key missing");
        ensure!(&out == v, "value changed");
    }
    ensure!(
        verify_tree(&pager, b)?.entries == model.len(),
        "entry count"
    );
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn prop_destroy_keeps_the_other_tree(
        ops in prop::collection::vec(
            (
                any::<bool>(),
                0usize..120,
                prop_oneof![0usize..30, 130usize..700, 1500usize..3000],
                any::<u8>(),
            ),
            0..250,
        )
    ) {
        destroy_one_of_two(&ops).map_err(|e| TestCaseError::fail(format!("{e:#}")))?;
    }
}
