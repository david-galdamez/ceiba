//! Reads through the WAL index (ADR 0019, phase 12 step 3).
//!
//! A proptest runs random operations against a real `Pager` and a model (a
//! map from page id to the bytes last written), with the buffer pool capacity
//! drawn from `{0, 1, 4, 1024}`. Every read must equal the model, whether the
//! page comes from the pool, from the WAL through the index, or from the file.
//! Two plain tests check that the WAL is really the source of a read and that
//! a checkpoint empties the index.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use ceiba::storage::pager::disk::{Pager, PagerOptions};
use ceiba::storage::pager::types::{PageId, PageSize};
use proptest::prelude::*;
use proptest::sample::Index;

const PS: usize = 512;

fn open_new(path: &Path, capacity: usize) -> Result<Pager> {
    let mut pager = Pager::create(
        path,
        PagerOptions {
            page_size: PageSize::new(512)?,
        },
    )?;
    pager.set_checkpoint_threshold(u64::MAX);
    pager.set_pool_capacity(capacity)?;
    Ok(pager)
}

#[derive(Debug, Clone)]
enum Op {
    /// Allocate a page and write it in one operation.
    Alloc(u8),
    /// Overwrite an existing page in its own operation.
    Overwrite(Index, u8),
    /// A transaction with several allocations and overwrites; commit or abort.
    Txn {
        fills: Vec<(Option<Index>, u8)>,
        commit: bool,
    },
    Read(Index),
    Checkpoint,
    Reopen,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => any::<u8>().prop_map(Op::Alloc),
        4 => (any::<Index>(), any::<u8>()).prop_map(|(i, f)| Op::Overwrite(i, f)),
        2 => (
            proptest::collection::vec((proptest::option::of(any::<Index>()), any::<u8>()), 1..5),
            any::<bool>(),
        )
            .prop_map(|(fills, commit)| Op::Txn { fills, commit }),
        6 => any::<Index>().prop_map(Op::Read),
        1 => Just(Op::Checkpoint),
        1 => Just(Op::Reopen),
    ]
}

/// Pages of the model in a stable order, so a selector resolves the same way.
fn sorted_ids(model: &HashMap<PageId, Vec<u8>>) -> Vec<PageId> {
    let mut ids: Vec<PageId> = model.keys().copied().collect();
    ids.sort_by_key(|id| id.get());
    ids
}

fn check_all(pager: &Pager, model: &HashMap<PageId, Vec<u8>>) -> Result<()> {
    let mut buf = vec![0u8; PS];
    for (id, want) in model {
        pager.read_page(*id, &mut buf)?;
        ensure!(&buf == want, "page {} differs from the model", id.get());
    }
    Ok(())
}

fn run(capacity: usize, ops: &[Op]) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("m.db");
    let mut pager = open_new(&path, capacity)?;
    let mut model: HashMap<PageId, Vec<u8>> = HashMap::new();
    let mut buf = vec![0u8; PS];

    for op in ops {
        match op {
            Op::Alloc(fill) => {
                let mut page = vec![*fill; PS];
                let id = pager.atomic(|p| {
                    let id = p.allocate_page()?;
                    p.write_page(id, &mut page)?;
                    Ok::<_, ceiba::storage::pager::error::PagerError>(id)
                })?;
                model.insert(id, page);
            }
            Op::Overwrite(sel, fill) => {
                let ids = sorted_ids(&model);
                if ids.is_empty() {
                    continue;
                }
                let id = *ids.get(sel.index(ids.len())).context("selector")?;
                let mut page = vec![*fill; PS];
                pager.write_page(id, &mut page)?;
                model.insert(id, page);
            }
            Op::Txn { fills, commit } => {
                let ids = sorted_ids(&model);
                let mut staged: Vec<(PageId, Vec<u8>)> = Vec::new();
                pager.begin_transaction()?;
                for (sel, fill) in fills {
                    let mut page = vec![*fill; PS];
                    let id = match sel {
                        Some(sel) if !ids.is_empty() => {
                            *ids.get(sel.index(ids.len())).context("selector")?
                        }
                        _ => pager.allocate_page()?,
                    };
                    pager.write_page(id, &mut page)?;
                    staged.push((id, page));
                }
                if *commit {
                    pager.commit_transaction()?;
                    model.extend(staged);
                } else {
                    pager.abort_transaction()?;
                }
            }
            Op::Read(sel) => {
                let ids = sorted_ids(&model);
                if ids.is_empty() {
                    continue;
                }
                let id = *ids.get(sel.index(ids.len())).context("selector")?;
                pager.read_page(id, &mut buf)?;
                ensure!(model.get(&id) == Some(&buf), "page {} differs", id.get());
            }
            Op::Checkpoint => {
                pager.checkpoint()?;
                ensure!(pager.wal_index_len()? == 0, "index not cleared");
            }
            Op::Reopen => {
                drop(pager);
                pager = Pager::open(&path)?;
                pager.set_checkpoint_threshold(u64::MAX);
                pager.set_pool_capacity(capacity)?;
                ensure!(pager.wal_index_len()? == 0, "index not empty after open");
                check_all(&pager, &model)?;
            }
        }
    }
    check_all(&pager, &model)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn reads_equal_the_model(
        capacity in prop::sample::select(vec![0usize, 1, 4, 1024]),
        ops in proptest::collection::vec(op(), 1..40),
    ) {
        run(capacity, &ops).map_err(|e| TestCaseError::fail(format!("{e:#}")))?;
    }
}

#[test]
fn read_after_commit_with_no_pool_comes_from_the_wal() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("w.db");
    let mut pager = open_new(&path, 0)?;
    let id = pager.allocate_page()?;
    let offset = id.offset(PageSize::new(512)?);

    // Version A goes to the file through a checkpoint.
    let mut a = vec![7u8; PS];
    pager.write_page(id, &mut a)?;
    pager.checkpoint()?;

    // Version B is only in the WAL.
    let mut b = vec![9u8; PS];
    pager.write_page(id, &mut b)?;
    ensure!(pager.wal_index_len()? >= 1);
    ensure!(a != b, "the two versions must differ");

    // The file still holds A, so a read that returns B came from the WAL.
    let mut in_file = vec![0u8; PS];
    pager.read_file_at(&mut in_file, offset)?;
    ensure!(in_file == a, "the file must still hold version A");

    let mut buf = vec![0u8; PS];
    pager.read_page(id, &mut buf)?;
    ensure!(buf == b, "the read did not come from the WAL");
    Ok(())
}

#[test]
fn checkpoint_empties_the_index_and_reads_still_work() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("c.db");
    let mut pager = open_new(&path, 4)?;
    let id = pager.allocate_page()?;
    let mut page = vec![3u8; PS];
    pager.write_page(id, &mut page)?;
    ensure!(pager.wal_index_len()? >= 1);
    pager.checkpoint()?;
    ensure!(pager.wal_index_len()? == 0);
    let mut buf = vec![0u8; PS];
    pager.read_page(id, &mut buf)?;
    ensure!(buf == page);
    Ok(())
}
