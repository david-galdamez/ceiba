//! Crash tests (Phase 3, step 7; ADR 0006, "Recovery" and "Torn writes").
//!
//! A fixture runs five logged operations on a 512-byte-page database and
//! snapshots the WAL and the logical state after each one (the pager is alive,
//! so no checkpoint runs; the database snapshots are rebuilt from the WAL
//! images, see `rebuild_databases`). Every test then builds the files a crash could
//! leave behind, opens them with `Pager::open`, and checks the result against
//! the snapshot it must be equal to.
//!
//! Notation: `W` is the full WAL, `Ek` the byte offset where record `k` ends,
//! `Dk` the database file after commit `k` was applied, and `n` = 5.
//!
//! A commit writes the record and fsyncs the WAL. It does not touch the
//! database file (ADR 0019). The file changes only at a checkpoint, which copies
//! the WAL images into it and fsyncs it before it resets the WAL, and at
//! recovery. The table below lists the files a crash can leave. Some of them
//! are reachable only during a checkpoint, and some came from the write order
//! before Phase 12 (ADR 0006, amendment 4). The tests build all of them by hand,
//! because recovery must accept any of them. So any page of the file may hold any
//! version from `D0` to the last applied commit, or a torn mix, but never pages
//! of a record whose WAL fsync did not finish.
//!
//! | State | Files left by the crash                                   | Recovers to                    |
//! |-------|-----------------------------------------------------------|--------------------------------|
//! | S1    | WAL cut anywhere, database `D0`                           | state `k` (records fully kept) |
//! | S2    | database `Dk`, WAL `W[..Ek]` plus a cut piece of record k+1 | state `k`                    |
//! | S3    | `Dk-1` plus any subset of record k's images, WAL `W[..Ek]`  | state `k`; full `W`: state n |
//! | S4    | `Dk-1` with one page of record k torn, WAL `W[..Ek]`       | state `k`                    |
//! | S5    | S3 or S4 database with the full WAL                       | state `n`                      |
//! | S6    | `Dn` with the full WAL (crash before the checkpoint)      | state `n`, `n` records         |
//! | S7    | `Dn`, new WAL header (base + `En`) over the old records   | state `n`, 0 records           |
//! | S8    | crash in the middle of the recovery replay                | state `n`                      |
//! | S9    | torn WAL header: out of scope (assumed atomic)            | see `tests/wal_recovery.rs`    |
//! | S10   | crash in `Pager::create`, WAL shorter than 32 bytes       | known limit (roadmap)          |
//! | S11   | crash in `create`: page 0 without `WAL_REQUIRED`, no WAL  | empty database, flag set       |
//! | S12   | crash in `create`: page 0 without the flag, empty WAL     | empty database, flag set       |
//! | S13   | `create` finished: page 0 with the flag, empty WAL        | empty database, unchanged      |
//! | S14   | WAL lost after `create`: `Dk` or a partial backfill alone | refused, see below             |
//!
//! S14 (ADR 0023): `open` fails, and creates and changes nothing. After
//! `recreate_wal`, `Dk` opens as state `k`. A partial backfill (the database of
//! S3 or S4) can hold a mix of old and new pages, so `recreate_wal` may refuse
//! it, and its contents are not checked when it does not.
//!
//! Also: a corrupt record drops itself and every later one, a database written
//! after recovering a torn tail survives a second crash, and a page torn
//! outside the WAL is found by `verify_file` (and not repaired).
//!
//! Explicit transactions (ADR 0015) are covered by these scenarios too: a
//! committed transaction is one record with the same format and the same write
//! order as an atomic operation, so `Ek`, `Dk` and every state above apply to it
//! unchanged. `tests/crash_model.rs` generates transactions as records.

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
#[path = "support/shape.rs"]
mod shape;

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail, ensure};
use ceiba::storage::btree::error::BTreeError;
use ceiba::storage::btree::overflow::overflow_capacity;
use ceiba::storage::btree::{BTree, verify_file};
use ceiba::storage::pager::disk::Pager;
use ceiba::storage::pager::error::{PageError, PagerError};
use ceiba::storage::pager::file_header::FileHeader;
use ceiba::storage::pager::page::{stamp_checksum, verify_checksum};
use ceiba::storage::pager::types::PageId;
use ceiba::storage::wal::error::WalError;
use ceiba::storage::wal::format::{LogReader, WalHeader};
use ceiba::storage::wal::log::{SyncMode, wal_path};
use ceiba::storage::wal::recovery::RecoveryReport;
use db::{PAGE_SIZE, new_pager, page_size, temp_db};
use image::image;
use lookup::{ensure_missing, ensure_value, get};
use lost_wal::ensure_refused_alone;
use pages::{overlay, page_at, torn};
use shape::{height, numbered_entries};

const WAL_HEADER: usize = 32;
const HALF: usize = PAGE_SIZE / 2;
/// Byte offsets where a page write can tear. Page 0 changes only near its
/// start, so a tear at the middle would leave it whole.
const TEAR_POINTS: [usize; 4] = [8, 40, 64, HALF];

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// Both files and the logical content right after one commit.
struct Snapshot {
    db: Vec<u8>,
    /// Trees of the file with their expected content. T1 first; T2 exists from
    /// the first record on.
    trees: Vec<(BTree, Model)>,
    page_count: u32,
    free_pages: u32,
    /// Records in the WAL since the last checkpoint.
    records: u64,
    /// Page images in those records.
    pages: u64,
}

struct Fixture {
    /// `snaps[k]` is the state after `k` records.
    snaps: Vec<Snapshot>,
    /// The full WAL after the last record.
    wal: Vec<u8>,
    /// `ends[k]` is where record `k` ends; `ends[0]` is the header size.
    ends: Vec<usize>,
    /// `images[k - 1]` holds the page images of record `k`.
    images: Vec<Vec<(PageId, Vec<u8>)>>,
    base_lsn: u64,
}

/// Result of an aborted probe operation.
#[derive(Debug)]
enum Probe {
    Splits,
    Fits,
}

impl fmt::Display for Probe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "probe: {self:?}")
    }
}

impl std::error::Error for Probe {}

/// Whether putting `key` into `tree` would split the root leaf. The put is
/// always aborted, so nothing changes.
fn probe_splits(pager: &mut Pager, tree: BTree, key: &[u8], value: &[u8]) -> Result<bool> {
    let outcome = pager.atomic(|p| -> Result<()> {
        tree.put(p, key, value)?;
        if height(p, tree.root())? > 1 {
            Err(Probe::Splits.into())
        } else {
            Err(Probe::Fits.into())
        }
    });
    match outcome {
        Err(e) => {
            let splits = e
                .downcast_ref::<Probe>()
                .map(|p| matches!(p, Probe::Splits));
            splits.ok_or(e)
        }
        Ok(()) => bail!("the probe must abort"),
    }
}

fn snapshot(pager: &Pager, db: &Path, trees: &[(BTree, &Model)]) -> Result<Snapshot> {
    Ok(Snapshot {
        db: image(pager, db)?,
        trees: trees.iter().map(|(t, m)| (*t, (*m).clone())).collect(),
        page_count: pager.page_count(),
        free_pages: pager.free_page_count(),
        records: 0,
        pages: 0,
    })
}

/// The database file changes only at checkpoint and recovery (ADR 0006
/// amendment 4): while the pager is alive the file still holds `D0`, so `Dk`
/// is rebuilt as `D(k-1)` with the images of record `k` written over it,
/// `page_count` pages long. A crash can leave this file when a checkpoint or a
/// recovery has copied the first `k` records and the WAL is not yet reset.
fn rebuild_databases(snaps: &mut [Snapshot], images: &[Vec<(PageId, Vec<u8>)>]) -> Result<()> {
    for (k, record) in images.iter().enumerate() {
        let mut db = snaps.get(k).context("snap")?.db.clone();
        for (id, image) in record {
            overlay(&mut db, *id, image)?;
        }
        let next = k.checked_add(1).context("overflow")?;
        let snap = snaps.get_mut(next).context("snap")?;
        let len = usize::try_from(snap.page_count)?
            .checked_mul(PAGE_SIZE)
            .context("overflow")?;
        db.resize(len, 0);
        snap.db = db;
    }
    Ok(())
}

impl Fixture {
    fn build() -> Result<Self> {
        let (_dir, db_path) = temp_db()?;
        let mut pager = new_pager(&db_path)?;
        pager.set_checkpoint_threshold(u64::MAX);
        let t1 = BTree::create(&mut pager)?;
        let big_len = overflow_capacity(page_size()?)
            .checked_add(1)
            .context("overflow")?;
        let big = vec![0xB1; big_len];

        // Base: fill the root leaf until a put with a big value would split it.
        let mut m1 = Model::new();
        let mut split_key = None;
        for (key, value) in numbered_entries(200) {
            if probe_splits(&mut pager, t1, &key, &big)? {
                split_key = Some(key);
                break;
            }
            t1.put(&mut pager, &key, &value)?;
            m1.insert(key, value);
        }
        let split_key = split_key.context("the root leaf never filled up")?;
        pager.checkpoint()?;
        let mut snaps = vec![snapshot(&pager, &db_path, &[(t1, &m1)])?];

        // R1: create T2.
        let t2 = BTree::create(&mut pager)?;
        let mut m2 = Model::new();
        snaps.push(snapshot(&pager, &db_path, &[(t1, &m1), (t2, &m2)])?);

        // R2: root split, a two-page overflow chain and the file header.
        t1.put(&mut pager, &split_key, &big)?;
        m1.insert(split_key.clone(), big.clone());
        ensure!(height(&pager, t1.root())? == 2, "R2 should split the root");
        snaps.push(snapshot(&pager, &db_path, &[(t1, &m1), (t2, &m2)])?);

        // R3: a write to the other tree.
        t2.put(&mut pager, b"x", b"1")?;
        m2.insert(b"x".to_vec(), b"1".to_vec());
        snaps.push(snapshot(&pager, &db_path, &[(t1, &m1), (t2, &m2)])?);

        // R4: delete frees the chain.
        ensure!(t1.delete(&mut pager, &split_key)?);
        m1.remove(&split_key);
        ensure!(pager.free_page_count() > 0, "R4 should free pages");
        let free_before = pager.free_page_count();
        snaps.push(snapshot(&pager, &db_path, &[(t1, &m1), (t2, &m2)])?);

        // R5: a new chain reuses the free pages.
        let big2 = vec![0xB2; big_len];
        t1.put(&mut pager, b"reuse", &big2)?;
        m1.insert(b"reuse".to_vec(), big2);
        ensure!(
            pager.free_page_count() < free_before,
            "R5 should reuse free pages"
        );
        let wal_end = pager.wal().end();
        snaps.push(snapshot(&pager, &db_path, &[(t1, &m1), (t2, &m2)])?);

        // The WAL, read while the pager is alive.
        let wal = fs::read(wal_path(&db_path))?;
        let reader = LogReader::new(&wal)?;
        let base_lsn = reader.header().base_lsn;
        let mut ends = vec![WAL_HEADER];
        let mut images = Vec::new();
        for record in reader {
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
            images.push(
                record
                    .pages()
                    .map(|(id, image)| (id, image.to_vec()))
                    .collect::<Vec<_>>(),
            );
        }
        ensure!(
            images.len() == 5,
            "expected 5 records, got {}",
            images.len()
        );
        ensure!(ends.last() == Some(&wal.len()), "the WAL has a stale tail");
        ensure!(u64::try_from(wal.len())? == wal_end);

        rebuild_databases(&mut snaps, &images)?;

        let mut total = 0u64;
        for (k, snap) in snaps.iter_mut().enumerate() {
            if let Some(index) = k.checked_sub(1) {
                let count = images.get(index).context("record")?.len();
                total = total
                    .checked_add(u64::try_from(count)?)
                    .context("overflow")?;
            }
            snap.records = u64::try_from(k)?;
            snap.pages = total;
        }

        Ok(Self {
            snaps,
            wal,
            ends,
            images,
            base_lsn,
        })
    }

    /// Number of records.
    const fn n(&self) -> usize {
        self.images.len()
    }

    fn snap(&self, state: usize) -> Result<&Snapshot> {
        self.snaps.get(state).context("no such state")
    }

    /// The database after `state` records were applied.
    fn db(&self, state: usize) -> Result<&[u8]> {
        Ok(self.snap(state)?.db.as_slice())
    }

    /// Where record `k` ends.
    fn end(&self, k: usize) -> Result<usize> {
        self.ends.get(k).copied().context("no such record")
    }

    /// The WAL up to the end of record `k`.
    fn wal_to(&self, k: usize) -> Result<&[u8]> {
        cut(&self.wal, self.end(k)?)
    }

    /// The images of record `k` (1-based).
    fn images_of(&self, k: usize) -> Result<&[(PageId, Vec<u8>)]> {
        let index = k.checked_sub(1).context("record 0 has no images")?;
        Ok(self.images.get(index).context("no such record")?.as_slice())
    }

    /// What recovery reports when it replays the first `state` records.
    fn report(&self, state: usize) -> Result<RecoveryReport> {
        let snap = self.snap(state)?;
        Ok(RecoveryReport {
            records: snap.records,
            pages: snap.pages,
        })
    }

    /// Number of records that fit completely in the first `len` bytes of the WAL.
    fn state_for_len(&self, len: usize) -> usize {
        self.ends.iter().skip(1).filter(|end| **end <= len).count()
    }

    /// Writes the two files to `dir`, opens them and checks everything about
    /// the result: report, counts, structure, content, WAL length and the
    /// bytes of the database file after the pager is dropped.
    fn check(
        &self,
        dir: &Path,
        db_bytes: &[u8],
        wal_bytes: &[u8],
        state: usize,
        report: RecoveryReport,
    ) -> Result<()> {
        let path = dir.join("r.db");
        fs::write(&path, db_bytes)?;
        fs::write(wal_path(&path), wal_bytes)?;
        self.check_open(&path, state, report)
    }

    /// `check` for the files already at `path`.
    fn check_open(&self, path: &Path, state: usize, report: RecoveryReport) -> Result<()> {
        {
            let pager = Pager::open(path).context("open failed")?;
            ensure!(
                pager.recovery_report() == report,
                "report {:?}, expected {report:?}",
                pager.recovery_report()
            );
            let expect = self.snap(state)?;
            ensure!(pager.page_count() == expect.page_count, "page count");
            ensure!(pager.free_page_count() == expect.free_pages, "free count");
            self.check_contents(&pager, state, &[])?;
            ensure!(
                fs::metadata(wal_path(path))?.len() == u64::try_from(WAL_HEADER)?,
                "the WAL was not reset"
            );
        }
        ensure!(
            fs::read(path)? == self.db(state)?,
            "database bytes differ from state {state}"
        );
        Ok(())
    }

    /// Page counts, `verify_file`, entry count and every key of state `state`
    /// (plus `extra` entries in T1); keys that other states hold and this one
    /// does not must be missing.
    fn check_contents(&self, pager: &Pager, state: usize, extra: &[(&[u8], &[u8])]) -> Result<()> {
        let expect = self.snap(state)?;
        let trees: Vec<BTree> = expect.trees.iter().map(|(t, _)| *t).collect();
        let found = verify_file(pager, &trees)?;
        let want = expect
            .trees
            .iter()
            .map(|(_, m)| m.len())
            .try_fold(extra.len(), usize::checked_add)
            .context("overflow")?;
        ensure!(
            found.entries == want,
            "{} entries, want {want}",
            found.entries
        );

        for (tree, model) in &expect.trees {
            for (key, value) in model {
                ensure_value(
                    get(*tree, pager, key)?.as_deref(),
                    value,
                    &format!("key {key:?}"),
                )?;
            }
        }
        if let Some((tree, _)) = expect.trees.first() {
            for (key, value) in extra {
                ensure_value(get(*tree, pager, key)?.as_deref(), value, "extra key")?;
            }
        }
        for other in &self.snaps {
            for (index, (_, other_model)) in other.trees.iter().enumerate() {
                let Some((tree, model)) = expect.trees.get(index) else {
                    continue;
                };
                for key in other_model.keys().filter(|k| !model.contains_key(*k)) {
                    ensure_missing(get(*tree, pager, key)?.as_deref(), &format!("{key:?}"))?;
                }
            }
        }
        Ok(())
    }

    /// `check` with the report of a clean replay of `state` records.
    fn check_state(
        &self,
        dir: &Path,
        db_bytes: &[u8],
        wal_bytes: &[u8],
        state: usize,
    ) -> Result<()> {
        self.check(dir, db_bytes, wal_bytes, state, self.report(state)?)
    }
}

fn cut(bytes: &[u8], len: usize) -> Result<&[u8]> {
    bytes.get(..len).context("cut past the end")
}

/// Every way a page write is torn in these tests: which half is new, and where.
fn tear_cases() -> impl Iterator<Item = (bool, usize)> {
    TEAR_POINTS
        .into_iter()
        .flat_map(|point| [(true, point), (false, point)])
}

/// Whether bit `i` of `mask` is set.
fn bit(mask: u32, i: usize) -> bool {
    u32::try_from(i)
        .ok()
        .and_then(|i| mask.checked_shr(i))
        .is_some_and(|m| m & 1 == 1)
}

/// `D(k-1)` with the images of record `k` selected by `mask` written over it.
fn partial_apply(fx: &Fixture, k: usize, mask: u32) -> Result<Vec<u8>> {
    let mut db = fx.db(k.checked_sub(1).context("k")?)?.to_vec();
    for (i, (id, image)) in fx.images_of(k)?.iter().enumerate() {
        if bit(mask, i) {
            overlay(&mut db, *id, image)?;
        }
    }
    Ok(db)
}

/// S1: one cut of the WAL over the database `D0`.
fn check_cut(fx: &Fixture, dir: &Path, len: usize) -> Result<()> {
    let d0 = fx.db(0)?;
    let wal = cut(&fx.wal, len)?;
    if len < WAL_HEADER {
        let path = dir.join("r.db");
        fs::write(&path, d0)?;
        fs::write(wal_path(&path), wal)?;
        match Pager::open(&path) {
            Err(PagerError::Wal(WalError::CorruptHeader)) => {}
            other => bail!("L={len}: expected CorruptHeader, got {other:?}"),
        }
        ensure!(fs::read(&path)? == d0, "L={len}: the database changed");
        return Ok(());
    }
    fx.check_state(dir, d0, wal, fx.state_for_len(len))
        .with_context(|| format!("WAL cut at {len}"))
}

#[test]
fn wal_cut_at_every_byte_recovers_the_committed_prefix() -> Result<()> {
    let fx = Fixture::build()?;
    // Every open fsyncs, so the cuts are spread over a few threads, each with
    // its own directory.
    let lens: Vec<usize> = (0..=fx.wal.len()).collect();
    let workers = std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(8);
    let chunk = lens.len().div_ceil(workers).max(1);
    std::thread::scope(|scope| -> Result<()> {
        let handles: Vec<_> = lens
            .chunks(chunk)
            .map(|part| {
                let fx = &fx;
                scope.spawn(move || -> Result<()> {
                    let dir = tempfile::tempdir()?;
                    for len in part {
                        check_cut(fx, dir.path(), *len)?;
                    }
                    Ok(())
                })
            })
            .collect();
        for handle in handles {
            handle.join().map_err(|_| anyhow!("worker panicked"))??;
        }
        Ok(())
    })
}

#[test]
fn wal_cut_with_applied_pages_recovers_the_same_prefix() -> Result<()> {
    let fx = Fixture::build()?;
    let dir = tempfile::tempdir()?;
    for k in 0..fx.n() {
        let start = fx.end(k)?;
        let len = fx
            .end(k.checked_add(1).context("overflow")?)?
            .checked_sub(start)
            .context("overflow")?;
        let half = len.checked_div(2).context("div")?;
        let last = len.checked_sub(1).context("underflow")?;
        // The database already has the pages of record k + 1 only if it was
        // applied; here it is `Dk`, as if the record were fully written but
        // the WAL tail lost.
        for d in [0, 1, 4, 8, 23, 24, 25, half, last] {
            let wal = cut(&fx.wal, start.checked_add(d).context("overflow")?)?;
            fx.check_state(dir.path(), fx.db(k)?, wal, k)
                .with_context(|| format!("state {k}, tail cut after {d} bytes"))?;
        }
    }
    Ok(())
}

#[test]
fn partial_apply_of_each_record_is_redone() -> Result<()> {
    let fx = Fixture::build()?;
    let dir = tempfile::tempdir()?;
    let n = fx.n();
    for k in 1..=n {
        let count = fx.images_of(k)?.len();
        ensure!(count <= 10, "record {k} has {count} images");
        let masks = 1u32.checked_shl(u32::try_from(count)?).context("shift")?;
        for mask in 0..masks {
            let db = partial_apply(&fx, k, mask)?;
            fx.check_state(dir.path(), &db, fx.wal_to(k)?, k)
                .with_context(|| format!("record {k}, mask {mask:#b}, WAL up to it"))?;
            fx.check_state(dir.path(), &db, &fx.wal, n)
                .with_context(|| format!("record {k}, mask {mask:#b}, full WAL"))?;
        }
    }
    Ok(())
}

#[test]
fn torn_page_in_each_record_is_repaired() -> Result<()> {
    let fx = Fixture::build()?;
    let dir = tempfile::tempdir()?;
    let mut tested = 0usize;
    let mut tested_page_zero = false;
    for k in 1..=fx.n() {
        let before = fx.db(k.checked_sub(1).context("k")?)?;
        for (id, new) in fx.images_of(k)? {
            let old = page_at(before, *id)?;
            for (new_first, point) in tear_cases() {
                let Some(tear) = torn(&old, new, new_first, point)? else {
                    continue;
                };
                ensure!(
                    verify_checksum(&tear).is_err(),
                    "a torn page must fail its checksum"
                );
                let mut db = before.to_vec();
                overlay(&mut db, *id, &tear)?;
                fx.check_state(dir.path(), &db, fx.wal_to(k)?, k)
                    .with_context(|| {
                        format!("record {k}, page {id}, new_first {new_first}, point {point}")
                    })?;
                tested = tested.checked_add(1).context("overflow")?;
                tested_page_zero |= id.get() == 0;
            }
        }
    }
    ensure!(tested > 0 && tested_page_zero, "no torn page 0 was tested");
    Ok(())
}

#[test]
fn crash_during_recovery_replay_is_redone() -> Result<()> {
    let fx = Fixture::build()?;
    let dir = tempfile::tempdir()?;
    let n = fx.n();
    let final_db = fx.db(n)?;
    let mut writes: Vec<(PageId, &Vec<u8>)> = Vec::new();
    for k in 1..=n {
        writes.extend(fx.images_of(k)?.iter().map(|(id, image)| (*id, image)));
    }

    let mut db = fx.db(0)?.to_vec();
    for (m, (id, image)) in writes.iter().enumerate() {
        // The first m writes are done, write m was torn (both ways) or not
        // started.
        let old = page_at(&db, *id)?;
        let mut variants = vec![db.clone()];
        for (new_first, point) in tear_cases() {
            if let Some(tear) = torn(&old, image, new_first, point)? {
                let mut with_tear = db.clone();
                overlay(&mut with_tear, *id, &tear)?;
                variants.push(with_tear);
            }
        }
        for variant in &variants {
            fx.check_state(dir.path(), variant, &fx.wal, n)
                .with_context(|| format!("after {m} replay writes"))?;
            // A second open has nothing to replay and leaves the bytes alone.
            let path = dir.path().join("r.db");
            let pager = Pager::open(&path)?;
            ensure!(pager.recovery_report() == RecoveryReport::default());
            drop(pager);
            ensure!(fs::read(&path)? == final_db, "second open changed the file");
        }
        overlay(&mut db, *id, image)?;
    }
    // Every write done, nothing synced or reset yet.
    fx.check_state(dir.path(), &db, &fx.wal, n)?;
    Ok(())
}

#[test]
fn crash_during_checkpoint_is_safe() -> Result<()> {
    let fx = Fixture::build()?;
    let dir = tempfile::tempdir()?;
    let n = fx.n();

    // S6: the database has everything, the WAL was not touched yet.
    fx.check_state(dir.path(), fx.db(n)?, &fx.wal, n)?;

    // S7: the new header (base + En) is on disk, the old records are not
    // truncated yet. Every one is stale by LSN.
    let mut wal = fx.wal.clone();
    let base_lsn = fx
        .base_lsn
        .checked_add(u64::try_from(wal.len())?)
        .context("overflow")?;
    WalHeader {
        page_size: page_size()?,
        base_lsn,
    }
    .encode(wal.get_mut(..WAL_HEADER).context("header")?)?;
    fx.check(
        dir.path(),
        fx.db(n)?,
        &wal,
        n,
        RecoveryReport {
            records: 0,
            pages: 0,
        },
    )
}

/// Flips every bit of the byte at `offset` of `wal`.
fn flipped(wal: &[u8], offset: usize) -> Result<Vec<u8>> {
    let mut out = wal.to_vec();
    let byte = out.get_mut(offset).context("offset")?;
    *byte = !*byte;
    Ok(out)
}

#[test]
fn corrupt_record_drops_it_and_every_later_one() -> Result<()> {
    let fx = Fixture::build()?;
    let dir = tempfile::tempdir()?;
    let n = fx.n();
    let last = n.checked_sub(1).context("n")?;
    let (start, end) = (fx.end(last)?, fx.end(n)?);
    let slot = PAGE_SIZE.checked_add(4).context("overflow")?;

    // Offsets worth flipping in the last record: its header, each page id,
    // the first and last byte of each image, then a stride over the rest.
    let mut offsets = Vec::new();
    for i in 0..24 {
        offsets.push(start.checked_add(i).context("overflow")?);
    }
    for index in 0..fx.images_of(n)?.len() {
        let slot_start = index
            .checked_mul(slot)
            .and_then(|o| o.checked_add(start))
            .and_then(|o| o.checked_add(24))
            .context("overflow")?;
        for i in 0..4 {
            offsets.push(slot_start.checked_add(i).context("overflow")?);
        }
        let image = slot_start.checked_add(4).context("overflow")?;
        offsets.push(image);
        offsets.push(
            image
                .checked_add(PAGE_SIZE)
                .and_then(|o| o.checked_sub(1))
                .context("overflow")?,
        );
    }
    let mut offset = start;
    while offset < end {
        offsets.push(offset);
        offset = offset.checked_add(97).context("overflow")?;
    }

    let before_last = fx.db(last)?;
    for offset in &offsets {
        let wal = flipped(&fx.wal, *offset)?;
        fx.check_state(dir.path(), before_last, &wal, last)
            .with_context(|| format!("flip at {offset}"))?;
    }

    // A zeroed 512-byte block that lies inside the last record.
    let mut blocks = 0usize;
    let mut block_start = start
        .checked_next_multiple_of(PAGE_SIZE)
        .context("overflow")?;
    while block_start.checked_add(PAGE_SIZE).context("overflow")? <= end {
        let block_end = block_start.checked_add(PAGE_SIZE).context("overflow")?;
        let mut wal = fx.wal.clone();
        let block = wal.get_mut(block_start..block_end).context("block")?;
        if block.iter().any(|b| *b != 0) {
            block.fill(0);
            fx.check_state(dir.path(), before_last, &wal, last)
                .with_context(|| format!("zeroed block at {block_start}"))?;
            blocks = blocks.checked_add(1).context("overflow")?;
        }
        block_start = block_end;
    }
    ensure!(blocks > 0, "no block was tested");

    // Known limit: a flip inside R2 drops R2 and every record after it
    // (ADR 0006, Consequences), without an error.
    let wal = flipped(&fx.wal, fx.end(1)?.checked_add(100).context("overflow")?)?;
    fx.check_state(dir.path(), fx.db(0)?, &wal, 1)
}

#[test]
fn writes_after_recovering_a_torn_tail_survive() -> Result<()> {
    let fx = Fixture::build()?;
    let dir = tempfile::tempdir()?;
    let copy_dir = tempfile::tempdir()?;
    for k in 0..fx.n() {
        let start = fx.end(k)?;
        let len = fx
            .end(k.checked_add(1).context("overflow")?)?
            .checked_sub(start)
            .context("overflow")?;
        let mid = start
            .checked_add(len.checked_div(2).context("div")?)
            .context("overflow")?;

        let path = dir.path().join("r.db");
        fs::write(&path, fx.db(k)?)?;
        fs::write(wal_path(&path), cut(&fx.wal, mid)?)?;
        let mut pager = Pager::open(&path)?;
        pager.set_checkpoint_threshold(u64::MAX);
        pager.set_sync_mode(SyncMode::Off);
        let snap = fx.snap(k)?;
        let (t1, _) = snap.trees.first().context("T1")?;
        t1.put(&mut pager, b"post-crash", b"v")?;

        // Crash again: copy the files while the pager is alive.
        let copy = copy_dir.path().join("c.db");
        fs::write(&copy, image(&pager, &path)?)?;
        fs::copy(wal_path(&path), wal_path(&copy))?;
        drop(pager);

        let reopened = Pager::open(&copy)?;
        ensure!(
            reopened.recovery_report().records == 1,
            "state {k}: the new record was not replayed"
        );
        fx.check_contents(&reopened, k, &[(b"post-crash", b"v")])
            .with_context(|| format!("state {k}"))?;
    }
    Ok(())
}

#[test]
fn torn_page_outside_the_wal_is_detected() -> Result<()> {
    // After a checkpoint no record covers any page, so nothing can repair a
    // page that tears later (for example during a background flush). The pager
    // opens, and `verify_file` reports the checksum.
    let fx = Fixture::build()?;
    let dir = tempfile::tempdir()?;
    let snap = fx.snap(0)?;
    let (t1, _) = snap.trees.first().context("T1")?;

    let mut db = snap.db.clone();
    let id = t1.root();
    let mut page = page_at(&db, id)?;
    page.get_mut(HALF..)
        .context("half")?
        .iter_mut()
        .for_each(|b| *b = !*b);
    overlay(&mut db, id, &page)?;

    let path = dir.path().join("r.db");
    fs::write(&path, &db)?;
    fs::write(wal_path(&path), cut(&fx.wal, WAL_HEADER)?)?;
    let pager = Pager::open(&path)?;
    ensure!(pager.recovery_report() == RecoveryReport::default());
    match verify_file(&pager, &[*t1]) {
        Err(BTreeError::Pager(PagerError::Corrupted {
            source: PageError::ChecksumMismatch { .. },
            ..
        })) => Ok(()),
        other => Err(anyhow!("expected a checksum error, got {other:?}")),
    }
}

/// Page 0 of a new database, as `create` writes it before and after the WAL.
fn new_page_zero(wal_required: bool) -> Result<Vec<u8>> {
    let mut header = FileHeader::new(page_size()?);
    header.wal_required = wal_required;
    let mut page = vec![0u8; PAGE_SIZE];
    header.encode(&mut page)?;
    stamp_checksum(&mut page)?;
    Ok(page)
}

/// A WAL without records.
fn empty_wal() -> Result<Vec<u8>> {
    let mut wal = vec![0u8; WAL_HEADER];
    WalHeader {
        page_size: page_size()?,
        base_lsn: 0,
    }
    .encode(wal.get_mut(..WAL_HEADER).context("header")?)?;
    Ok(wal)
}

/// Whether the `flags` field (offset 26) of this page 0 is `WAL_REQUIRED`.
fn flagged(page: &[u8]) -> bool {
    page.get(26..28) == Some(&[1, 0])
}

/// Checks the flag and the checksum of page 0 in the closed database at `path`.
fn ensure_flag_on_disk(path: &Path) -> Result<()> {
    let db = fs::read(path)?;
    let page = db.get(..PAGE_SIZE).context("short file")?;
    ensure!(flagged(page), "the flag is not on disk");
    verify_checksum(page)?;
    Ok(())
}

/// Allocates a page, fills it with `byte` and returns its id.
fn put_page(pager: &mut Pager, byte: u8) -> Result<PageId> {
    let id = pager.allocate_page()?;
    pager.write_page(id, &mut vec![byte; PAGE_SIZE])?;
    Ok(id)
}

#[test]
fn every_crash_state_of_create_opens_and_gets_the_flag() -> Result<()> {
    let states = [
        ("S11", false, None),
        ("S12", false, Some(empty_wal()?)),
        ("S13", true, Some(empty_wal()?)),
    ];
    for (name, wal_required, wal) in states {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("c.db");
        let db = new_page_zero(wal_required)?;
        fs::write(&path, &db)?;
        if let Some(wal) = &wal {
            fs::write(wal_path(&path), wal)?;
        }

        let pager = Pager::open(&path).with_context(|| format!("{name}: open"))?;
        ensure!(pager.horizon()?.header.wal_required, "{name}: horizon");
        drop(pager);
        ensure_flag_on_disk(&path).with_context(|| name)?;
        if wal_required {
            ensure!(fs::read(&path)? == db, "{name}: the file changed");
        }

        let mut pager = Pager::open(&path)?;
        let id = put_page(&mut pager, 7)?;
        drop(pager);
        ensure_flag_on_disk(&path).with_context(|| name)?;
        let pager = Pager::open(&path)?;
        let mut page = vec![0u8; PAGE_SIZE];
        pager.read_page(id, &mut page)?;
        ensure!(page.last() == Some(&7), "{name}: the commit was lost");
    }
    Ok(())
}

#[test]
fn an_unfinished_creation_requires_its_wal_once_opened() -> Result<()> {
    for wal in [None, Some(empty_wal()?)] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("c.db");
        fs::write(&path, new_page_zero(false)?)?;
        if let Some(wal) = &wal {
            fs::write(wal_path(&path), wal)?;
        }
        drop(Pager::open(&path)?);

        fs::remove_file(wal_path(&path))?;
        let db = fs::read(&path)?;
        let result = Pager::open(&path);
        ensure!(
            matches!(result, Err(PagerError::MissingWal { .. })),
            "got {:?}",
            result.err()
        );
        ensure!(fs::read(&path)? == db, "the database file changed");
        ensure!(!wal_path(&path).exists(), "a WAL was created");
    }
    Ok(())
}

/// Every kind of change to the file header, committed to `pager`.
fn change_header(pager: &mut Pager) -> Result<()> {
    let first = put_page(pager, 1)?;
    let second = put_page(pager, 2)?;
    pager.free_page(first)?;
    pager.set_catalog_root(Some(second))?;
    pager.atomic(|p| -> Result<()> {
        put_page(p, 3)?;
        put_page(p, 4)?;
        Ok(())
    })
}

#[test]
fn the_wal_required_flag_survives_changes_checkpoints_and_recovery() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = new_pager(&path)?;
    pager.set_checkpoint_threshold(u64::MAX);
    change_header(&mut pager)?;
    pager.checkpoint()?;
    drop(pager);
    ensure_flag_on_disk(&path).context("after the checkpoint")?;

    // A pinned snapshot defers the checkpoint of `drop`, so the commits stay
    // in the WAL, as after a crash.
    let mut pager = Pager::open(&path)?;
    pager.set_checkpoint_threshold(u64::MAX);
    let reader = pager.read_handle();
    let snapshot = reader.snapshot()?;
    change_header(&mut pager)?;
    drop(pager);
    drop((snapshot, reader));

    // Every page 0 that recovery replays carries the flag. Without this check,
    // `open` would set a lost flag again and hide it.
    let wal = fs::read(wal_path(&path))?;
    let mut headers = 0usize;
    for record in LogReader::new(&wal)? {
        for (_, image) in record.pages().filter(|(id, _)| *id == PageId::HEADER) {
            ensure!(flagged(image), "a page 0 image lost the flag");
            headers = headers.saturating_add(1);
        }
    }
    ensure!(headers > 0, "no page 0 image in the WAL");

    let pager = Pager::open(&path)?;
    ensure!(pager.recovery_report().records > 0, "nothing was recovered");
    ensure!(pager.horizon()?.header.wal_required);
    drop(pager);
    ensure_flag_on_disk(&path).context("after recovery")?;
    drop(Pager::open(&path)?);
    ensure_flag_on_disk(&path).context("after reopening")
}

#[test]
fn a_lost_wal_is_refused_until_it_is_recreated() -> Result<()> {
    let fx = Fixture::build()?;
    for k in 0..=fx.n() {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("r.db");
        ensure_refused_alone(&path, fx.db(k)?).with_context(|| format!("state {k}"))?;

        Pager::recreate_wal(&path).with_context(|| format!("state {k}: recreate"))?;
        ensure!(fs::read(&path)? == fx.db(k)?, "state {k}: recreate wrote");
        fx.check_open(&path, k, RecoveryReport::default())
            .with_context(|| format!("state {k}"))?;
    }
    Ok(())
}

/// The databases a checkpoint or a recovery can leave while it copies record
/// `k`: every subset of its images, and each of its pages torn.
fn partial_backfills(fx: &Fixture, k: usize) -> Result<Vec<Vec<u8>>> {
    let count = fx.images_of(k)?.len();
    ensure!(count <= 10, "record {k} has {count} images");
    let masks = 1u32.checked_shl(u32::try_from(count)?).context("shift")?;
    let mut out = (0..masks)
        .map(|mask| partial_apply(fx, k, mask))
        .collect::<Result<Vec<_>>>()?;
    let before = fx.db(k.checked_sub(1).context("k")?)?;
    for (id, new) in fx.images_of(k)? {
        let old = page_at(before, *id)?;
        for (new_first, point) in tear_cases() {
            if let Some(tear) = torn(&old, new, new_first, point)? {
                let mut db = before.to_vec();
                overlay(&mut db, *id, &tear)?;
                out.push(db);
            }
        }
    }
    Ok(out)
}

#[test]
fn a_lost_wal_during_a_backfill_is_refused() -> Result<()> {
    let fx = Fixture::build()?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("r.db");
    let (mut recreated, mut refused) = (0usize, 0usize);
    for k in 1..=fx.n() {
        for (case, db) in partial_backfills(&fx, k)?.iter().enumerate() {
            ensure_refused_alone(&path, db).with_context(|| format!("record {k}, case {case}"))?;

            // The contents of a recreated database are not defined here: it
            // can mix old and new pages (ADR 0023, "Consequences").
            match Pager::recreate_wal(&path) {
                Ok(()) => {
                    fs::remove_file(wal_path(&path))?;
                    recreated = recreated.saturating_add(1);
                }
                Err(
                    PagerError::FileSizeMismatch { .. }
                    | PagerError::Corrupted {
                        page: PageId::HEADER,
                        ..
                    },
                ) => {
                    ensure!(!wal_path(&path).exists(), "record {k}, case {case}: WAL");
                    refused = refused.saturating_add(1);
                }
                Err(e) => bail!("record {k}, case {case}: {e:?}"),
            }
            ensure!(fs::read(&path)? == *db, "record {k}, case {case}: changed");
        }
    }
    ensure!(
        recreated > 0 && refused > 0,
        "{recreated} recreated, {refused} refused"
    );
    Ok(())
}
