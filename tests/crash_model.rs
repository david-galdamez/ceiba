//! Crash property test (Phase 3, step 8; ADR 0006, "Commit protocol" and
//! "Recovery").
//!
//! `tests/crash.rs` checks hand-picked crash states of five operations. This
//! binary generates both sides: a random sequence of `create`, `put`, `delete`,
//! `checkpoint` and explicit transactions, and random crash states the commit
//! order can leave.
//!
//! # Transactions
//!
//! `Txn { ops, commit }` runs `begin_transaction`, its operations, then
//! `commit_transaction` or `abort_transaction` on the raw pager. A committed
//! transaction is ONE WAL record (ADR 0015) and the model applies all its
//! operations, in order, as one step. An aborted transaction adds no record and
//! changes nothing: the run checks that the WAL end, the page count, the free
//! page count and the pool `write_backs` are the same after the abort (the
//! WAL is the write-back store, so with every pool capacity only a checkpoint
//! writes pages, ADR 0019).
//! Operations inside a transaction are resolved against the transaction's own
//! view, so a delete can target a tree created earlier in the same transaction.
//! Records, `R` and every crash state below are per record, so a record that is
//! a whole transaction is cut, torn and replayed like any other.
//!
//! # Property
//!
//! For any crash state reachable under ADR 0006's commit order, `Pager::open`
//! on the two crashed files:
//!
//! - succeeds, and reports `R` records and the page images of those records,
//!   where `R` is the number of records of the epoch that end at or before the
//!   WAL cut;
//! - resets the WAL to its 32-byte header;
//! - gives a file that `verify_file` accepts, with the page count, the free
//!   page count and the trees of state `R`;
//! - holds exactly the model of state `R`: every model key returns its value,
//!   every other key is missing, and the entry total matches;
//! - leaves, after the pager is dropped, a database file byte-equal to `D_R`
//!   (the epoch base with the images of records `1..=R` written over it).
//!
//! The crashed database file alone, without its WAL, does not open (ADR 0023):
//! `Pager::open` fails with `MissingWal`, creates no WAL and leaves the bytes
//! unchanged. A page 0 torn inside its header fields fails as a corrupted page
//! 0 instead, since the flag cannot be read.
//!
//! # Reachable states
//!
//! An epoch runs from one checkpoint to the next. A commit appends the record
//! and fsyncs the WAL, and nothing else touches the files: the WAL is the
//! write-back store (ADR 0019), so whatever the pool capacity (0, 1, 3 or the
//! default; the capacity is generated), the database file stays at the epoch
//! base until the checkpoint backfills it. The states below are a superset of
//! what that leaves: every state the checkpoint backfill can leave when it
//! crashes (sets the length, writes the newest images in no fixed order),
//! plus the older write orders. The database is fsynced only at a checkpoint (the tests run with
//! `SyncMode::Off` and a threshold of `u64::MAX`, which keeps the write order
//! but not the fsyncs). So a crash inside epoch `e` leaves:
//!
//! - The WAL as a prefix `W[..C]` of the epoch's WAL, `C >= 32`. The cut is
//!   either a record end or any byte.
//! - The images of record `k` only if `C >= E_k` (its end): the record is
//!   fsynced before the first image is written.
//! - Each page touched by records `1..=R` independently at its base version or
//!   at any version those records wrote (nothing forces the writes out in
//!   order). Untouched pages are at base. Nothing older than the epoch base
//!   appears, because the checkpoint fsynced the database.
//! - At most one torn page: a mix of two of its versions, either half new.
//! - A file length of the base length, grown only by writes past the end (zero
//!   holes), or (`grow`) padded with zeros up to the length of `D_R` (the
//!   `set_len` of a commit). It never shrinks.
//! - Optionally (`stale_tail`) the bytes of the previous epoch's WAL after
//!   `C`: the checkpoint rewrote the header and the new records, but the
//!   truncate of the old ones was not durable. The LSN check rejects them.
//!
//! Whatever the state, recovery must give `D_R`.
//!
//! `R` is the number of records that lie whole, byte for byte, in the WAL that
//! the crash left (found by comparing bytes, not with `LogReader`). Usually
//! that is the records ending at or before the cut. But a WAL record is valid
//! when its bytes are, not when its fsync finished: a record cut in the middle
//! whose missing tail is supplied by an identical stale tail is whole on disk,
//! so recovery replays it. That is correct, it keeps atomicity (the record is
//! all or nothing), and the expectation follows it. The database never holds
//! images of such a record, since it is only written after the fsync.
//!
//! # Tests
//!
//! - `prop_crash_recovers_the_model`: random operations and 1 to 3 random
//!   crashes of random epochs per case.
//! - `fixed_sequence_crashes_at_every_record`: one fixed sequence with trees
//!   of three levels, overflow chains, freed pages and three epochs; for every
//!   record, a crash with the cut at its end (database not yet written) and
//!   one with the cut in its middle.
//!
//! Choices are `proptest::sample::Index` values, resolved after the run, so
//! shrinking an operation list never invalidates the crashes.

#[path = "support/db.rs"]
mod db;
#[path = "support/image.rs"]
mod image;
#[path = "support/lookup.rs"]
mod lookup;
#[path = "support/lost_wal.rs"]
mod lost_wal;
#[path = "support/pages.rs"]
mod pages;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use ceiba::storage::btree::{BTree, verify_file, verify_tree};
use ceiba::storage::pager::disk::Pager;
use ceiba::storage::pager::types::PageId;
use ceiba::storage::wal::format::{HEADER_SIZE, LogReader, RecordRef};
use ceiba::storage::wal::log::wal_path;
use ceiba::storage::wal::recovery::RecoveryReport;
use db::{PAGE_SIZE, new_pager, temp_db};
use image::image;
use lookup::{ensure_missing, ensure_value, get};
use lost_wal::ensure_refused_alone;
use pages::{overlay, page_at, torn};
use proptest::prelude::*;
use proptest::sample::Index;

/// Number of distinct keys.
const KEYS: usize = 120;
/// Most trees in the file.
const MAX_TREES: usize = 4;

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

// ------------------------------------------------------------ generation

/// An operation as generated: choices are indices, resolved later.
#[derive(Debug, Clone)]
enum Op {
    Put {
        tree: Index,
        key: usize,
        len: usize,
        seed: u8,
    },
    Delete {
        tree: Index,
        key: usize,
    },
    Create,
    /// Destroys a tree (never the last one, see `resolve_ops`).
    Destroy {
        tree: Index,
    },
    Checkpoint,
    /// An explicit transaction. Its operations are never `Checkpoint` or
    /// `Txn` (dropped when resolved).
    Txn {
        ops: Vec<Self>,
        commit: bool,
    },
}

/// Where the WAL is cut.
#[derive(Debug, Clone)]
enum Cut {
    /// At the end of a record (or right after the header).
    Boundary(Index),
    /// At any byte from the header to the end of the WAL.
    Byte(Index),
}

/// Which version of each touched page the database file holds.
#[derive(Debug, Clone)]
enum Mix {
    /// `D_j`: the first `j` records applied.
    Prefix(Index),
    /// Page `i` (in id order) holds version `v[i]`; 0 is the base.
    Pages(Vec<Index>),
}

#[derive(Debug, Clone)]
struct Crash {
    epoch: Index,
    cut: Cut,
    mix: Mix,
    /// Page, other version, tear point in `1..PAGE_SIZE`, and whether the
    /// other version is the first half.
    tear: Option<(Index, Index, Index, bool)>,
    grow: bool,
    stale_tail: bool,
}

/// An operation with every choice resolved: trees are positions.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Act {
    Put {
        tree: usize,
        key: usize,
        len: usize,
        seed: u8,
    },
    Delete {
        tree: usize,
        key: usize,
    },
    Create,
    /// Destroys the tree at this position; the later trees shift down.
    Destroy {
        tree: usize,
    },
    Checkpoint,
    /// A transaction of simple acts; applied to the model only if `commit`.
    Txn {
        acts: Vec<Self>,
        commit: bool,
    },
}

/// Every operation except a transaction.
fn simple_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        50 => (
            any::<Index>(),
            0..KEYS,
            prop_oneof![0usize..30, 60usize..110, 130usize..700, 1500usize..3000],
            any::<u8>(),
        )
            .prop_map(|(tree, key, len, seed)| Op::Put { tree, key, len, seed }),
        30 => (any::<Index>(), 0..KEYS).prop_map(|(tree, key)| Op::Delete { tree, key }),
        2 => Just(Op::Create),
        1 => any::<Index>().prop_map(|tree| Op::Destroy { tree }),
        3 => Just(Op::Checkpoint),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        85 => simple_op(),
        15 => (prop::collection::vec(simple_op(), 0..8), any::<bool>())
            .prop_map(|(ops, commit)| Op::Txn { ops, commit }),
    ]
}

fn crash() -> impl Strategy<Value = Crash> {
    let cut = prop_oneof![
        any::<Index>().prop_map(Cut::Boundary),
        any::<Index>().prop_map(Cut::Byte),
    ];
    let mix = prop_oneof![
        any::<Index>().prop_map(Mix::Prefix),
        prop::collection::vec(any::<Index>(), 0..128).prop_map(Mix::Pages),
    ];
    let tear = prop::option::of((
        any::<Index>(),
        any::<Index>(),
        any::<Index>(),
        any::<bool>(),
    ));
    (any::<Index>(), cut, mix, tear, any::<bool>(), any::<bool>()).prop_map(
        |(epoch, cut, mix, tear, grow, stale_tail)| Crash {
            epoch,
            cut,
            mix,
            tear,
            grow,
            stale_tail,
        },
    )
}

/// `index` resolved against `len` choices, or `None` when there are none.
fn pick(index: Index, len: usize) -> Option<usize> {
    if len == 0 {
        None
    } else {
        Some(index.index(len))
    }
}

/// Resolves one operation against the number of trees, which it updates.
/// `Create` at the limit and `Destroy` of the last tree are dropped, and so
/// is a `Txn` (the caller handles it).
fn resolve_one(op: &Op, trees: &mut usize) -> Option<Act> {
    match op {
        Op::Put {
            tree,
            key,
            len,
            seed,
        } => Some(Act::Put {
            tree: pick(*tree, *trees)?,
            key: *key,
            len: *len,
            seed: *seed,
        }),
        Op::Delete { tree, key } => Some(Act::Delete {
            tree: pick(*tree, *trees)?,
            key: *key,
        }),
        Op::Create => {
            if *trees < MAX_TREES {
                *trees = trees.saturating_add(1);
                Some(Act::Create)
            } else {
                None
            }
        }
        Op::Destroy { tree } => {
            if *trees > 1 {
                let tree = pick(*tree, *trees)?;
                *trees = trees.saturating_sub(1);
                Some(Act::Destroy { tree })
            } else {
                None
            }
        }
        Op::Checkpoint => Some(Act::Checkpoint),
        Op::Txn { .. } => None,
    }
}

/// Resolves the tree choices against the number of trees at each step. A
/// transaction sees its own evolving tree count (read-your-writes), and only a
/// committed one changes the count that follows it.
fn resolve_ops(ops: &[Op]) -> Vec<Act> {
    let mut trees = 1usize;
    let mut acts = Vec::new();
    for op in ops {
        if let Op::Txn { ops: inner, commit } = op {
            let mut view = trees;
            let inner_acts: Vec<Act> = inner
                .iter()
                .filter(|op| !matches!(op, Op::Checkpoint))
                .filter_map(|op| resolve_one(op, &mut view))
                .collect();
            if *commit {
                trees = view;
            }
            acts.push(Act::Txn {
                acts: inner_acts,
                commit: *commit,
            });
        } else if let Some(act) = resolve_one(op, &mut trees) {
            acts.push(act);
        }
    }
    acts
}

fn model_key(i: usize) -> Vec<u8> {
    let mut key = format!("k{i:04}").into_bytes();
    if i.is_multiple_of(4) {
        key.resize(100, b'.');
    }
    key
}

/// `len` bytes that depend on the position and on `seed`.
fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| {
            u8::try_from(i.wrapping_mul(31).wrapping_add(usize::from(seed)) % 251).unwrap_or(0)
        })
        .collect()
}

/// Applies one act to the models. A transaction applies all its acts in
/// order if it commits, and nothing if it aborts.
fn apply_model(models: &mut Vec<Model>, act: &Act) -> Result<()> {
    match act {
        Act::Put {
            tree,
            key,
            len,
            seed,
        } => {
            models
                .get_mut(*tree)
                .context("no such model")?
                .insert(model_key(*key), pattern(*len, *seed));
        }
        Act::Delete { tree, key } => {
            models
                .get_mut(*tree)
                .context("no such model")?
                .remove(&model_key(*key));
        }
        Act::Create => models.push(Model::new()),
        Act::Destroy { tree } => {
            ensure!(*tree < models.len(), "no such model");
            models.remove(*tree);
        }
        Act::Checkpoint => {}
        Act::Txn { acts, commit } => {
            if *commit {
                for act in acts {
                    apply_model(models, act)?;
                }
            }
        }
    }
    Ok(())
}

/// The models after the first `acts_done` acts, one per tree.
fn model_at(acts: &[Act], acts_done: usize) -> Result<Vec<Model>> {
    let mut models = vec![Model::new()];
    for act in acts.iter().take(acts_done) {
        apply_model(&mut models, act)?;
    }
    Ok(models)
}

// ------------------------------------------------------------------- run

/// The pager state right after one commit (or at the start of an epoch).
struct State {
    /// Acts done when this state was taken.
    acts_done: usize,
    page_count: u32,
    free_pages: u32,
    /// Roots of the trees, in creation order.
    roots: Vec<PageId>,
    /// `wal().end()`.
    wal_end: u64,
    /// The database file as it lies on disk at this moment. It is the epoch
    /// base: only a checkpoint writes the file, whatever the pool capacity.
    db: Vec<u8>,
}

/// What the files hold at one checkpoint and until the next.
struct Epoch {
    /// The database right after the checkpoint (fsynced).
    base: Vec<u8>,
    /// The WAL right before the next checkpoint (or the end of the run).
    wal: Vec<u8>,
    /// The database at that same moment.
    end_db: Vec<u8>,
    /// `states[k]` is the state after `k` records of this epoch.
    states: Vec<State>,
}

struct Run {
    epochs: Vec<Epoch>,
    /// Greatest tree height seen after a mutation.
    max_height: usize,
    /// Whether some epoch ended with overflow pages in the file.
    saw_overflow: bool,
    /// Committed transactions that wrote a record.
    txn_records: usize,
    /// Aborted transactions.
    aborts: usize,
}

fn state(pager: &Pager, trees: &[BTree], acts_done: usize, path: &Path) -> Result<State> {
    Ok(State {
        acts_done,
        page_count: pager.page_count(),
        free_pages: pager.free_page_count(),
        roots: trees.iter().map(|t| t.root()).collect(),
        wal_end: pager.wal().end(),
        db: image(pager, path)?,
    })
}

/// Runs one act. Returns the tree it changed, if any (a destroyed tree is gone).
fn apply(pager: &mut Pager, trees: &mut Vec<BTree>, act: &Act) -> Result<Option<BTree>> {
    match act {
        Act::Put {
            tree,
            key,
            len,
            seed,
        } => {
            let tree = trees.get(*tree).copied().context("no such tree")?;
            tree.put(pager, &model_key(*key), &pattern(*len, *seed))?;
            Ok(Some(tree))
        }
        Act::Delete { tree, key } => {
            let tree = trees.get(*tree).copied().context("no such tree")?;
            tree.delete(pager, &model_key(*key))?;
            Ok(Some(tree))
        }
        Act::Create => {
            let tree = BTree::create(pager)?;
            trees.push(tree);
            Ok(Some(tree))
        }
        Act::Destroy { tree } => {
            ensure!(*tree < trees.len(), "no such tree");
            trees.remove(*tree).destroy(pager)?;
            Ok(None)
        }
        Act::Checkpoint => Ok(None),
        Act::Txn { .. } => anyhow::bail!("a transaction cannot be applied as one operation"),
    }
}

/// What an abort must leave as it was.
#[derive(Debug, PartialEq, Eq)]
struct Mark {
    wal_end: u64,
    page_count: u32,
    free_pages: u32,
    write_backs: u64,
}

fn mark(pager: &Pager) -> Result<Mark> {
    Ok(Mark {
        wal_end: pager.wal().end(),
        page_count: pager.page_count(),
        free_pages: pager.free_page_count(),
        write_backs: pager.pool_stats()?.write_backs,
    })
}

/// Runs a transaction on the raw pager. On abort the trees are restored and
/// the pager must look as before the `begin`.
fn run_txn(
    run: &mut Run,
    pager: &mut Pager,
    trees: &mut Vec<BTree>,
    acts: &[Act],
    commit: bool,
) -> Result<()> {
    let before = mark(pager)?;
    let saved = trees.clone();
    pager.begin_transaction()?;
    for act in acts {
        if let Some(tree) = apply(pager, trees, act)? {
            run.max_height = run.max_height.max(verify_tree(pager, tree)?.height);
        }
    }
    if commit {
        pager.commit_transaction()?;
        if pager.wal().end() != before.wal_end {
            run.txn_records = run.txn_records.saturating_add(1);
        }
    } else {
        pager.abort_transaction()?;
        *trees = saved;
        run.aborts = run.aborts.saturating_add(1);
        let after = mark(pager)?;
        ensure!(after.wal_end == before.wal_end, "abort moved the WAL end");
        ensure!(
            after.page_count == before.page_count,
            "abort changed the page count"
        );
        ensure!(
            after.free_pages == before.free_pages,
            "abort changed the free count"
        );
        ensure!(
            after.write_backs == before.write_backs,
            "abort wrote pages back"
        );
        verify_file(pager, trees)?;
    }
    Ok(())
}

/// Reads the WAL while the pager is alive, checkpoints, then reads the
/// database and stores the epoch. The WAL is the write-back store, so the database only
/// holds `D_n` once the checkpoint copied the WAL images into it.
fn close_epoch(
    run: &mut Run,
    pager: &mut Pager,
    trees: &[BTree],
    path: &Path,
    base: Vec<u8>,
    states: Vec<State>,
) -> Result<()> {
    run.saw_overflow |= verify_file(pager, trees)?.overflow_pages > 0;
    let wal = fs::read(wal_path(path))?;
    pager.checkpoint()?;
    run.epochs.push(Epoch {
        base,
        wal,
        end_db: image(pager, path)?,
        states,
    });
    Ok(())
}

/// Buffer pool frames of the default pager.
const DEFAULT_FRAMES: usize = 1024;
/// Frames of the small pool: committed frames are evicted mid-epoch.
const SMALL_FRAMES: usize = 3;
/// Pool capacities the tests run with: no cache, one frame, a small pool and
/// the default.
const CAPACITIES: [usize; 4] = [0, 1, SMALL_FRAMES, DEFAULT_FRAMES];

/// Runs the acts on a fresh database (T1 created and checkpointed first) with
/// a pool of `frames` frames, and keeps the files of every epoch.
fn run(acts: &[Act], frames: usize) -> Result<Run> {
    let (_dir, path) = temp_db()?;
    let mut pager = new_pager(&path)?;
    pager.set_pool_capacity(frames)?;
    pager.set_checkpoint_threshold(u64::MAX);
    let mut trees = vec![BTree::create(&mut pager)?];
    pager.checkpoint()?;

    let mut run = Run {
        epochs: Vec::new(),
        max_height: 0,
        saw_overflow: false,
        txn_records: 0,
        aborts: 0,
    };
    let mut base = image(&pager, &path)?;
    let mut states = vec![state(&pager, &trees, 0, &path)?];
    let header = u64::try_from(HEADER_SIZE)?;
    for (i, act) in acts.iter().enumerate() {
        let done = i.checked_add(1).context("overflow")?;
        if matches!(act, Act::Checkpoint) {
            if pager.wal().end() > header {
                close_epoch(
                    &mut run,
                    &mut pager,
                    &trees,
                    &path,
                    std::mem::take(&mut base),
                    std::mem::take(&mut states),
                )?;
                base = image(&pager, &path)?;
                states = vec![state(&pager, &trees, done, &path)?];
            }
            continue;
        }
        let before = pager.wal().end();
        if let Act::Txn { acts, commit } = act {
            run_txn(&mut run, &mut pager, &mut trees, acts, *commit)?;
        } else if let Some(tree) = apply(&mut pager, &mut trees, act)? {
            let height = verify_tree(&pager, tree)?.height;
            run.max_height = run.max_height.max(height);
        }
        if pager.wal().end() != before {
            states.push(state(&pager, &trees, done, &path)?);
        }
    }
    close_epoch(&mut run, &mut pager, &trees, &path, base, states)?;
    Ok(run)
}

// ------------------------------------------------------------------ view

/// One epoch with its records parsed (borrowing the WAL bytes).
struct View<'a> {
    epoch: &'a Epoch,
    /// The epoch before it, whose WAL can be the stale tail.
    prev: Option<&'a Epoch>,
    records: Vec<RecordRef<'a>>,
    /// `ends[k]` is where record `k` ends; `ends[0]` is the header size.
    ends: Vec<usize>,
}

impl View<'_> {
    /// Number of records that end at or before `cut`.
    fn records_before(&self, cut: usize) -> usize {
        self.ends.iter().skip(1).filter(|end| **end <= cut).count()
    }

    fn state(&self, k: usize) -> Result<&State> {
        self.epoch.states.get(k).context("no such state")
    }

    /// Number of records.
    const fn n(&self) -> usize {
        self.records.len()
    }

    fn end(&self, k: usize) -> Result<usize> {
        self.ends.get(k).copied().context("no such record")
    }
}

fn file_len(page_count: u32) -> Result<usize> {
    usize::try_from(page_count)?
        .checked_mul(PAGE_SIZE)
        .context("overflow")
}

fn grow_to(db: &mut Vec<u8>, len: usize) {
    if db.len() < len {
        db.resize(len, 0);
    }
}

/// `D_upto`: `base` with the images of the first `upto` records written over
/// it, `page_count` pages long.
fn db_at(base: &[u8], records: &[RecordRef<'_>], upto: usize, page_count: u32) -> Result<Vec<u8>> {
    let mut db = base.to_vec();
    for record in records.iter().take(upto) {
        for (id, image) in record.pages() {
            overlay(&mut db, id, image)?;
        }
    }
    let len = file_len(page_count)?;
    ensure!(db.len() <= len, "the images reach past page_count");
    grow_to(&mut db, len);
    Ok(db)
}

/// Parses every epoch and checks the harness: record count and ends match
/// what the run saw, and the base plus the records is the file at the end.
fn views(run: &Run) -> Result<Vec<View<'_>>> {
    let mut out = Vec::new();
    let mut prev = None;
    for (e, epoch) in run.epochs.iter().enumerate() {
        let mut reader = LogReader::new(&epoch.wal)?;
        let records: Vec<RecordRef<'_>> = reader.by_ref().collect();
        ensure!(
            reader.valid_end() == epoch.wal.len(),
            "epoch {e}: the WAL has a stale tail"
        );
        ensure!(
            records.len().checked_add(1) == Some(epoch.states.len()),
            "epoch {e}: {} records, {} states",
            records.len(),
            epoch.states.len()
        );
        let mut ends = vec![HEADER_SIZE];
        for record in &records {
            ensure!(
                Some(&record.offset()) == ends.last(),
                "records not adjacent"
            );
            ends.push(
                record
                    .offset()
                    .checked_add(record.byte_len())
                    .context("overflow")?,
            );
        }
        let view = View {
            epoch,
            prev,
            records,
            ends,
        };
        for (k, end) in view.ends.iter().enumerate() {
            ensure!(
                u64::try_from(*end)? == view.state(k)?.wal_end,
                "epoch {e}: record {k} ends at {end}, the pager said {}",
                view.state(k)?.wal_end
            );
        }
        let last = view.state(view.n())?;
        ensure!(
            db_at(&epoch.base, &view.records, view.n(), last.page_count)? == epoch.end_db,
            "epoch {e}: base plus records is not the database"
        );
        out.push(view);
        prev = Some(epoch);
    }
    Ok(out)
}

// ----------------------------------------------------------- crash state

/// Which version each touched page holds.
#[derive(Debug, Clone)]
enum Fill {
    /// The first `j` records applied.
    Prefix(usize),
    /// Per page in id order: 0 is the base, `v` is the `v`-th image written.
    Pages(Vec<usize>),
    /// The file the live pager had after `k` records (real evictions).
    Snapshot(usize),
}

#[derive(Debug, Clone)]
struct TearSpec {
    /// Position of the page among the touched pages.
    page: usize,
    /// The other version, in the same numbering as `Fill::Pages`.
    other: usize,
    point: usize,
    new_first: bool,
}

/// A crash state with every choice resolved.
#[derive(Debug, Clone)]
struct Spec {
    cut: usize,
    fill: Fill,
    tear: Option<TearSpec>,
    grow: bool,
    stale: bool,
}

/// `(record number, image)` per version of each page touched by a prefix of
/// records.
type Versions<'a> = BTreeMap<PageId, Vec<(usize, &'a [u8])>>;

fn versions<'a>(view: &View<'a>, r: usize) -> Result<Versions<'a>> {
    let mut map = Versions::new();
    for (i, record) in view.records.iter().take(r).enumerate() {
        let k = i.checked_add(1).context("overflow")?;
        for (id, image) in record.pages() {
            map.entry(id).or_default().push((k, image));
        }
    }
    Ok(map)
}

fn resolve_tear(versions: &Versions<'_>, tear: (Index, Index, Index, bool)) -> Option<TearSpec> {
    let (page, other, point, new_first) = tear;
    let page = pick(page, versions.len())?;
    let count = versions.values().nth(page)?.len();
    Some(TearSpec {
        page,
        other: pick(other, count.checked_add(1)?)?,
        point: pick(point, PAGE_SIZE.checked_sub(1)?)?.checked_add(1)?,
        new_first,
    })
}

fn resolve_crash(view: &View<'_>, crash: &Crash) -> Result<Spec> {
    let cut = match &crash.cut {
        Cut::Boundary(i) => pick(*i, view.ends.len()).and_then(|k| view.ends.get(k).copied()),
        Cut::Byte(i) => {
            let span = view.epoch.wal.len().checked_sub(HEADER_SIZE);
            span.and_then(|s| s.checked_add(1))
                .and_then(|s| pick(*i, s))
                .and_then(|offset| offset.checked_add(HEADER_SIZE))
        }
    }
    .context("no cut")?;
    let r = view.records_before(cut);
    let vers = versions(view, r)?;
    let fill = match &crash.mix {
        Mix::Prefix(i) => {
            Fill::Prefix(pick(*i, r.checked_add(1).context("overflow")?).context("j")?)
        }
        Mix::Pages(choices) => Fill::Pages(
            vers.values()
                .enumerate()
                .map(|(pos, v)| {
                    choices
                        .get(pos)
                        .and_then(|i| pick(*i, v.len().saturating_add(1)))
                        .unwrap_or(0)
                })
                .collect(),
        ),
    };
    Ok(Spec {
        cut,
        fill,
        tear: crash.tear.and_then(|t| resolve_tear(&vers, t)),
        grow: crash.grow,
        stale: crash.stale_tail && view.prev.is_some(),
    })
}

/// The bytes of version `v` of page `id` (0 is the base).
fn version_bytes(
    base: &[u8],
    id: PageId,
    versions: &[(usize, &[u8])],
    v: usize,
) -> Result<Vec<u8>> {
    match v.checked_sub(1) {
        None => page_at(base, id),
        Some(i) => Ok(versions.get(i).context("no such version")?.1.to_vec()),
    }
}

/// The files a crash with this spec leaves: the database and the WAL. Only the
/// images of records that end at or before the cut can be in the database.
fn build(view: &View<'_>, spec: &Spec) -> Result<(Vec<u8>, Vec<u8>)> {
    let r = view.records_before(spec.cut);
    let vers = versions(view, r)?;
    let chosen: Vec<usize> = match &spec.fill {
        Fill::Prefix(j) => vers
            .values()
            .map(|v| v.iter().filter(|(k, _)| k <= j).count())
            .collect(),
        Fill::Pages(choices) => choices.clone(),
        Fill::Snapshot(_) => vec![0; vers.len()],
    };
    let base = view.epoch.base.as_slice();
    let mut db = base.to_vec();
    for ((id, v), c) in vers.iter().zip(&chosen) {
        if *c > 0 {
            overlay(&mut db, *id, &version_bytes(base, *id, v, *c)?)?;
        }
    }
    if let Some(tear) = &spec.tear {
        let (id, v) = vers.iter().nth(tear.page).context("tear page")?;
        let current = version_bytes(base, *id, v, *chosen.get(tear.page).context("chosen")?)?;
        let other = version_bytes(base, *id, v, tear.other)?;
        if let Some(bytes) = torn(&current, &other, tear.new_first, tear.point)? {
            overlay(&mut db, *id, &bytes)?;
        }
    }
    if let Fill::Prefix(j) = &spec.fill {
        grow_to(&mut db, file_len(view.state(*j)?.page_count)?);
    }
    if let Fill::Snapshot(k) = &spec.fill {
        db.clone_from(&view.state(*k)?.db);
    }
    if spec.grow {
        grow_to(&mut db, file_len(view.state(r)?.page_count)?);
    }

    let mut wal = view
        .epoch
        .wal
        .get(..spec.cut)
        .context("cut past the end")?
        .to_vec();
    if spec.stale
        && let Some(tail) = view.prev.and_then(|p| p.wal.get(spec.cut..))
    {
        wal.extend_from_slice(tail);
    }
    Ok((db, wal))
}

/// `R`: how many records, from the first, lie whole in `wal` with exactly the
/// bytes the epoch wrote. A record is valid when its bytes are, not when its
/// fsync finished, so this can exceed the records before the cut (see the
/// module doc). Compares bytes; it does not use `LogReader`, which is what the
/// test checks.
fn recovered_records(view: &View<'_>, wal: &[u8]) -> Result<usize> {
    let mut r = 0usize;
    for (k, pair) in view.ends.windows(2).enumerate() {
        let (start, end) = match pair {
            [start, end] => (*start, *end),
            _ => break,
        };
        let range = start..end;
        if wal.get(range.clone()).is_none() || wal.get(range.clone()) != view.epoch.wal.get(range) {
            break;
        }
        r = k.checked_add(1).context("overflow")?;
    }
    Ok(r)
}

// ----------------------------------------------------------------- check

/// Builds the crash files in `dir`, opens them and checks the property.
fn check_crash(dir: &Path, acts: &[Act], view: &View<'_>, spec: &Spec) -> Result<()> {
    let (db_bytes, wal_bytes) = build(view, spec)?;
    let r = recovered_records(view, &wal_bytes)?;
    ensure!(r >= view.records_before(spec.cut), "R below the cut");
    let state = view.state(r)?;
    let expect_db = db_at(&view.epoch.base, &view.records, r, state.page_count)?;
    let images = view
        .records
        .iter()
        .take(r)
        .try_fold(0u64, |sum, rec| {
            sum.checked_add(u64::from(rec.page_count()))
        })
        .context("overflow")?;
    let expect_report = RecoveryReport {
        records: u64::try_from(r)?,
        pages: images,
    };

    ensure_refused_alone(&dir.join("alone.db"), &db_bytes)?;

    let path = dir.join("r.db");
    fs::write(&path, &db_bytes)?;
    fs::write(wal_path(&path), &wal_bytes)?;
    {
        let pager = Pager::open(&path).context("open failed")?;
        ensure!(
            pager.recovery_report() == expect_report,
            "report {:?}, expected {expect_report:?}",
            pager.recovery_report()
        );
        ensure!(
            fs::metadata(wal_path(&path))?.len() == u64::try_from(HEADER_SIZE)?,
            "the WAL was not reset"
        );
        ensure!(pager.page_count() == state.page_count, "page count");
        ensure!(pager.free_page_count() == state.free_pages, "free count");
        check_contents(&pager, state, &model_at(acts, state.acts_done)?)?;
    }
    ensure!(
        fs::read(&path)? == expect_db,
        "database bytes differ from D_{r}"
    );
    Ok(())
}

/// Structure, entry total, every model key, and every other key missing.
fn check_contents(pager: &Pager, state: &State, models: &[Model]) -> Result<()> {
    ensure!(models.len() == state.roots.len(), "tree count");
    let trees = state
        .roots
        .iter()
        .map(|root| BTree::open(pager, *root))
        .collect::<Result<Vec<_>, _>>()?;
    let found = verify_file(pager, &trees)?;
    let want = models
        .iter()
        .map(Model::len)
        .try_fold(0usize, usize::checked_add)
        .context("overflow")?;
    ensure!(
        found.entries == want,
        "{} entries, want {want}",
        found.entries
    );
    for (tree, model) in trees.iter().zip(models) {
        for (key, value) in model {
            ensure_value(
                get(*tree, pager, key)?.as_deref(),
                value,
                &format!("key {key:?}"),
            )?;
        }
        for i in 0..KEYS {
            let key = model_key(i);
            if !model.contains_key(&key) {
                ensure_missing(get(*tree, pager, &key)?.as_deref(), &format!("{key:?}"))?;
            }
        }
    }
    Ok(())
}

fn run_case(ops: &[Op], crashes: &[Crash], frames: usize) -> Result<()> {
    let acts = resolve_ops(ops);
    let run = run(&acts, frames)?;
    let views = views(&run)?;
    let dir = tempfile::tempdir()?;
    for crash in crashes {
        let e = pick(crash.epoch, views.len()).context("no epochs")?;
        let view = views.get(e).context("no such epoch")?;
        let spec = resolve_crash(view, crash)?;
        check_crash(dir.path(), &acts, view, &spec)
            .with_context(|| format!("epoch {e} of {}, {spec:?}", views.len()))?;
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        max_shrink_time: 60_000,
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_crash_recovers_the_model(
        ops in prop::collection::vec(op(), 1..150),
        crashes in prop::collection::vec(crash(), 1..=3),
        frames in prop::sample::select(CAPACITIES.to_vec()),
    ) {
        run_case(&ops, &crashes, frames)
            .map_err(|e| TestCaseError::fail(format!("{e:#}")))?;
    }
}

/// Crashes with a small or absent pool: the database is the real file the live
/// pager had after `k` records (the epoch base: eviction never writes), with the WAL cut at the end of record `k` or inside
/// record `k + 1`. `picks` are (epoch, k, optional byte inside the next record).
fn run_snapshot_case(
    ops: &[Op],
    picks: &[(Index, Index, Option<Index>)],
    frames: usize,
) -> Result<()> {
    let acts = resolve_ops(ops);
    let run = run(&acts, frames)?;
    let views = views(&run)?;
    let dir = tempfile::tempdir()?;
    for (epoch, k, byte) in picks {
        let e = pick(*epoch, views.len()).context("no epochs")?;
        let view = views.get(e).context("no such epoch")?;
        let k = pick(*k, view.n().saturating_add(1)).context("k")?;
        let mut cut = view.end(k)?;
        if k < view.n()
            && let Some(byte) = byte
        {
            let span = view.end(k.saturating_add(1))?.saturating_sub(cut);
            cut = cut.saturating_add(pick(*byte, span).unwrap_or(0));
        }
        let spec = Spec {
            cut,
            fill: Fill::Snapshot(k),
            tear: None,
            grow: false,
            stale: false,
        };
        check_crash(dir.path(), &acts, view, &spec)
            .with_context(|| format!("epoch {e} of {}, {spec:?}", views.len()))?;
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        max_shrink_time: 60_000,
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_crash_recovers_the_model_with_eviction(
        ops in prop::collection::vec(op(), 1..150),
        picks in prop::collection::vec(
            (any::<Index>(), any::<Index>(), prop::option::of(any::<Index>())),
            1..=4,
        ),
        frames in prop::sample::select(vec![0, 1, SMALL_FRAMES]),
    ) {
        run_snapshot_case(&ops, &picks, frames)
            .map_err(|e| TestCaseError::fail(format!("{e:#}")))?;
    }
}

// ----------------------------------------------------------------- fixed

/// About 120 acts on two trees with two checkpoints. The keys are the long
/// ones (a multiple of 4), so few of them fill a tree to three levels.
fn fixed_acts() -> Result<Vec<Act>> {
    let mut state = 424_242usize;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        state >> 33
    };
    let mut acts = vec![Act::Create];
    for i in 0..117usize {
        let tree = i % 2;
        let key = (next() % 30).saturating_mul(4);
        if i % 7 == 6 {
            acts.push(Act::Delete { tree, key });
        } else {
            let len = match next() % 4 {
                0 => next() % 30,
                1 => 60usize.saturating_add(next() % 50),
                2 => 130usize.saturating_add(next() % 570),
                _ => 1500usize.saturating_add(next() % 1500),
            };
            let seed = u8::try_from(next() % 256)?;
            acts.push(Act::Put {
                tree,
                key,
                len,
                seed,
            });
        }
        if i % 10 == 9 {
            // Commits: puts on both trees, a delete of a key put earlier in the
            // same transaction, and a tree created and destroyed inside it.
            let key = (next() % 30).saturating_mul(4);
            let put = |tree, key, len| Act::Put {
                tree,
                key,
                len,
                seed: 7,
            };
            acts.push(Act::Txn {
                acts: vec![
                    put(0, key, 2000),
                    put(1, key, 900),
                    Act::Delete { tree: 0, key },
                    Act::Create,
                    put(2, key, 100),
                    Act::Destroy { tree: 2 },
                ],
                commit: true,
            });
        }
        if i % 10 == 4 {
            // Aborts: writes, a new tree, and a destroyed one; nothing stays.
            let key = (next() % 30).saturating_mul(4);
            acts.push(Act::Txn {
                acts: vec![
                    Act::Put {
                        tree: 0,
                        key,
                        len: 2500,
                        seed: 9,
                    },
                    Act::Create,
                    Act::Destroy { tree: 0 },
                    Act::Delete { tree: 1, key },
                ],
                commit: false,
            });
        }
        if i == 39 || i == 79 {
            acts.push(Act::Checkpoint);
        }
    }
    Ok(acts)
}

#[test]
fn fixed_sequence_crashes_at_every_record() -> Result<()> {
    let acts = fixed_acts()?;
    let run = run(&acts, DEFAULT_FRAMES)?;
    ensure!(run.max_height >= 3, "tallest tree: {}", run.max_height);
    ensure!(run.saw_overflow, "no epoch ended with overflow pages");
    ensure!(run.epochs.len() >= 3, "{} epochs", run.epochs.len());
    let freed = run.epochs.iter().any(|epoch| {
        epoch
            .states
            .iter()
            .zip(epoch.states.iter().skip(1))
            .any(|(a, b)| b.free_pages < a.free_pages)
    });
    ensure!(freed, "no commit took a page from the free list");
    ensure!(
        run.txn_records >= 8,
        "{} transaction records",
        run.txn_records
    );
    ensure!(run.aborts >= 8, "{} aborted transactions", run.aborts);

    let views = views(&run)?;
    let dir = tempfile::tempdir()?;
    for (e, view) in views.iter().enumerate() {
        for k in 1..=view.n() {
            let before = k.checked_sub(1).context("k")?;
            let (start, end) = (view.end(before)?, view.end(k)?);
            let mid = end
                .checked_sub(start)
                .and_then(|len| len.checked_div(2))
                .and_then(|half| start.checked_add(half))
                .context("overflow")?;
            // The record is whole in the WAL and the database lacks it, then
            // the WAL is cut in the middle of the record.
            for (cut, r) in [(end, k), (mid, before)] {
                let spec = Spec {
                    cut,
                    fill: Fill::Prefix(before),
                    tear: None,
                    grow: false,
                    stale: cut == mid && e > 0,
                };
                ensure!(view.records_before(cut) == r, "R for cut {cut}");
                check_crash(dir.path(), &acts, view, &spec)
                    .with_context(|| format!("epoch {e}, record {k}, {spec:?}"))?;
            }
        }
    }
    Ok(())
}

/// Same fixed sequence with pools of 0, 1 and 3 frames: crash at every record
/// boundary with the real file, and check that the file the live pager had is
/// the epoch base every time (eviction and capacity 0 never write the
/// database, ADR 0019), so the test cannot be vacuous.
#[test]
fn fixed_sequence_small_pool_crashes_on_real_files() -> Result<()> {
    let acts = fixed_acts()?;
    let dir = tempfile::tempdir()?;
    for frames in [0, 1, SMALL_FRAMES] {
        let run = run(&acts, frames)?;
        let views = views(&run)?;
        let mut records = 0usize;
        for (e, view) in views.iter().enumerate() {
            for k in 0..=view.n() {
                let snap = &view.state(k)?.db;
                ensure!(
                    *snap == view.epoch.base,
                    "frames {frames}, epoch {e}, record {k}: the file changed before the checkpoint"
                );
                records = records.saturating_add(k.min(1));
                let spec = Spec {
                    cut: view.end(k)?,
                    fill: Fill::Snapshot(k),
                    tear: None,
                    grow: false,
                    stale: false,
                };
                check_crash(dir.path(), &acts, view, &spec)
                    .with_context(|| format!("frames {frames}, epoch {e}, record {k}, {spec:?}"))?;
            }
        }
        ensure!(records > 0, "frames {frames}: no records were committed");
    }
    Ok(())
}
