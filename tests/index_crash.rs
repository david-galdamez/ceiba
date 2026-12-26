//! Crash test for index maintenance (Phase 8, step 7; ADR 0006, ADR 0014
//! decision 6).
//!
//! One database runs logged operations with the checkpoint off, on 512-byte
//! pages: create a model, create two indexes (`by_a`, non-unique, and `by_bc`,
//! unique and compound), 24 inserts, `replace`, `delete`, `update_many`,
//! `delete_many` (all of them touch indexed fields), `create_index` with a
//! backfill over existing documents, `drop_index` and `drop_model` with
//! indexes. Every operation must be exactly one WAL record, so a document
//! write and all its index writes are all or nothing.
//!
//! After each record the state is saved as a snapshot: the `scan` lines, the
//! index list and the `verify` `TreeStats` (so tree shapes and page counts
//! must match too). The database file is read after the bootstrap (`D0`), and
//! every cut of the WAL is restored with `D0` in a fresh directory, where
//! `Database::open` must recover to the snapshot of the last complete record,
//! `verify` must pass (index trees agree with the documents, no leaked page)
//! and writes must keep working, including the unique check.
//!
//! Cuts: for each record `k` (`Ek` is where record `k` ends, `E0` the WAL
//! header): at `Ek`, at `Ek + 1`, inside record `k + 1` (sampled, not every
//! byte, to keep the run short) and one byte short of `E(k + 1)`. The last
//! ones leave a torn record, which recovery drops.
//!
//! Also covered: a crash during a checkpoint (the full WAL, with only some
//! pages of the final file written, or a page written by half), a crash during
//! recovery (the recovered files are opened again) and a failed unique write,
//! which must log nothing.
//!
//! Not covered: a crash in the middle of recovery's own page writes beyond
//! the checkpoint cases above (the redo is idempotent, ADR 0006), and every
//! single byte offset.

#[path = "support/db.rs"]
mod db;
#[path = "support/image.rs"]
mod image;

use std::fs;
use std::ops::Bound;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use ceiba::catalog::{CatalogError, Database};
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid, json};
use ceiba::query::exec::{UpdateResult, delete_many, update_many};
use ceiba::query::filter::Filter;
use ceiba::query::update::Update;
use ceiba::query::{QueryError, parse_json};
use ceiba::storage::btree::TreeStats;
use ceiba::storage::engine::{Direction, EngineCursor};
use ceiba::storage::wal::format::LogReader;
use ceiba::storage::wal::log::wal_path;
use db::{PAGE_SIZE, new_pager, temp_db};
use image::image;

const MODEL: &str = "m";
const DOCS: u16 = 24;
/// Create, two indexes, 24 inserts, `replace`, `delete`, `update_many`,
/// `delete_many`, `create_index`, `drop_index`, `drop_model`.
const RECORDS: usize = 34;
/// Interior cut points sampled in each record.
const SAMPLES: usize = 5;

const fn id(n: u16) -> Uuid {
    let [hi, lo] = n.to_be_bytes();
    Uuid::from_bytes([hi, lo, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
}

fn doc(n: u16, a: u16, b: u16, c: u16) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut builder = DocumentBuilder::new(&mut buf);
    builder.key("_id")?;
    builder.uuid(id(n))?;
    json::parse_into(&format!(r#"{{"a":{a},"b":{b},"c":{c}}}"#), &mut builder)?;
    builder.finish()?;
    Ok(buf)
}

/// What a recovered database must match: documents, indexes and tree counts.
#[derive(Debug, Clone, PartialEq, Eq)]
struct State {
    /// The `scan` lines (`<id> : <document>`), `None` without the model.
    lines: Option<Vec<String>>,
    /// `name(field,field)` plus `!` for unique, `None` without the model.
    indexes: Option<Vec<String>>,
    stats: TreeStats,
}

fn state(db: &Database) -> Result<State> {
    let stats = db.verify().context("verify failed")?;
    let mut cursor = match db.scan(
        MODEL,
        Bound::Unbounded,
        Bound::Unbounded,
        Direction::Forward,
    ) {
        Ok(cursor) => cursor,
        Err(CatalogError::ModelNotFound) => {
            return Ok(State {
                lines: None,
                indexes: None,
                stats,
            });
        }
        Err(e) => return Err(e.into()),
    };
    let mut value = Vec::new();
    let mut lines = Vec::new();
    while let Some(key) = cursor.next_entry(Some(&mut value))? {
        let key = Uuid::from_bytes(<[u8; 16]>::try_from(key).context("key is not 16 bytes")?);
        lines.push(format!("{key} : {}", DocumentRef::parse(&value)?));
    }
    let mut indexes = Vec::new();
    db.indexes(MODEL, |ix| {
        let fields: Vec<&str> = ix.fields().collect();
        let bang = if ix.unique() { "!" } else { "" };
        indexes.push(format!("{}({}){bang}", ix.name(), fields.join(",")));
        Ok(())
    })?;
    Ok(State {
        lines: Some(lines),
        indexes: Some(indexes),
        stats,
    })
}

type UpdateOp =
    fn(&mut Database, &str, &Filter<'_>, &Update<'_>) -> Result<UpdateResult, QueryError>;

fn run_update(db: &mut Database, op: UpdateOp, filter: &str, update: &str) -> Result<(u64, u64)> {
    let (mut f, mut u) = (Vec::new(), Vec::new());
    parse_json(filter, &mut f)?;
    parse_json(update, &mut u)?;
    let f = DocumentRef::parse(&f)?;
    let u = DocumentRef::parse(&u)?;
    let r = op(db, MODEL, &Filter::new(f.root())?, &Update::new(u.root())?)?;
    Ok((r.matched, r.modified))
}

/// The database file after the bootstrap, the full WAL, the file after a final
/// checkpoint, where each record ends (`ends[0]` is the header size) and
/// `snapshots[k]`, the state after `k` records.
struct Fixture {
    base: Vec<u8>,
    wal: Vec<u8>,
    last: Vec<u8>,
    ends: Vec<usize>,
    snapshots: Vec<State>,
}

fn fixture(path: &Path) -> Result<Fixture> {
    let mut db = Database::from_pager(new_pager(path)?)?;
    db.engine_mut()
        .pager_mut()
        .set_checkpoint_threshold(u64::MAX);
    let base = image(db.engine().pager(), path)?;

    let mut snapshots = vec![state(&db)?];
    db.create_model(MODEL, None)?;
    snapshots.push(state(&db)?);
    db.create_index(MODEL, "by_a", &["a"], false)?;
    snapshots.push(state(&db)?);
    db.create_index(MODEL, "by_bc", &["b", "c"], true)?;
    snapshots.push(state(&db)?);
    for n in 0..DOCS {
        db.insert(MODEL, id(n), &doc(n, n % 5, n, n % 3)?)?;
        snapshots.push(state(&db)?);
    }

    // A failed unique write logs nothing and changes nothing.
    let before = fs::metadata(wal_path(path))?.len();
    let dup = db.insert(MODEL, id(500), &doc(500, 0, 3, 0)?);
    ensure!(matches!(dup, Err(CatalogError::DuplicateKey)), "{dup:?}");
    ensure!(fs::metadata(wal_path(path))?.len() == before, "WAL grew");
    ensure!(state(&db)? == *snapshots.last().context("empty")?);

    // Moves both indexes' entries for document 5.
    db.replace(MODEL, id(5), &doc(5, 4, 905, 1)?)?;
    snapshots.push(state(&db)?);
    ensure!(db.delete(MODEL, id(7))?);
    snapshots.push(state(&db)?);
    // Changes `a` of 12 documents (an indexed field).
    let r = run_update(
        &mut db,
        update_many,
        r#"{"a":{"$gte":3}}"#,
        r#"{"$inc":{"a":10}}"#,
    )?;
    ensure!(r.0 == r.1 && r.0 > 0, "{r:?}");
    snapshots.push(state(&db)?);
    let mut f = Vec::new();
    parse_json(r#"{"b":{"$gte":16,"$lt":900}}"#, &mut f)?;
    let f = DocumentRef::parse(&f)?;
    ensure!(delete_many(&mut db, MODEL, &Filter::new(f.root())?)? == 8);
    snapshots.push(state(&db)?);

    db.create_index(MODEL, "by_c", &["c"], false)?;
    snapshots.push(state(&db)?);
    db.drop_index(MODEL, "by_c")?;
    snapshots.push(state(&db)?);
    db.drop_model(MODEL)?;
    snapshots.push(state(&db)?);

    let wal = fs::read(wal_path(path))?;
    drop(db);
    let last = fs::read(path)?;

    let mut ends = vec![32];
    for record in LogReader::new(&wal)? {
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
    ensure!(
        ends.len() == RECORDS.checked_add(1).context("overflow")?,
        "expected {RECORDS} records, got {}",
        ends.len().saturating_sub(1)
    );
    ensure!(ends.last() == Some(&wal.len()), "the WAL has a stale tail");
    ensure!(snapshots.len() == ends.len(), "one snapshot per record");
    Ok(Fixture {
        base,
        wal,
        last,
        ends,
        snapshots,
    })
}

/// After recovery the database must accept writes: the unique index rejects a
/// duplicate `(b, c)` when document 0 exists, and a fresh document goes in.
fn writes_work(db: &mut Database, want: &State) -> Result<()> {
    let Some(lines) = &want.lines else {
        return Ok(());
    };
    let unique = want
        .indexes
        .iter()
        .flatten()
        .any(|i| i.starts_with("by_bc"));
    let has_zero = lines.iter().any(|l| l.starts_with(&id(0).to_string()));
    let dup = db.insert(MODEL, id(800), &doc(800, 0, 0, 0)?);
    if unique && has_zero {
        ensure!(matches!(dup, Err(CatalogError::DuplicateKey)), "{dup:?}");
    } else {
        dup?;
    }
    db.insert(MODEL, id(801), &doc(801, 1, 801, 1)?)?;
    db.verify().context("verify after writes failed")?;
    ensure!(db.delete(MODEL, id(801))?);
    db.verify().context("verify after delete failed")?;
    Ok(())
}

/// Restores the files, opens the database (twice: the second open replays
/// nothing and must agree) and checks it against `want`.
fn check(base: &[u8], wal: &[u8], len: usize, want: &State) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("r.db");
    fs::write(&path, base)?;
    fs::write(wal_path(&path), wal.get(..len).context("cut past the end")?)?;
    verify_recovered(&path, want)
}

fn verify_recovered(path: &Path, want: &State) -> Result<()> {
    let mut db = Database::open(path).context("open failed")?;
    ensure!(&state(&db)? == want, "state differs from the snapshot");
    writes_work(&mut db, want)?;
    drop(db);

    // Crash during recovery: the files left by the first open are opened again.
    let db = Database::open(path).context("second open failed")?;
    // The writes above changed the state, so only the invariants are checked.
    db.verify().context("second verify failed")?;
    Ok(())
}

#[test]
fn recovers_to_the_last_complete_record_at_every_cut() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let fx = fixture(&path)?;
    for (k, end) in fx.ends.iter().copied().enumerate() {
        let want = fx.snapshots.get(k).context("no snapshot")?;
        check(&fx.base, &fx.wal, end, want).with_context(|| format!("cut at E{k}"))?;
        let Some(next) = fx.ends.get(k.checked_add(1).context("overflow")?).copied() else {
            continue;
        };
        let len = next.checked_sub(end).context("order")?;
        let step = (len / SAMPLES.checked_add(1).context("overflow")?).max(1);
        let mut cut = end.checked_add(1).context("overflow")?;
        while cut < next {
            check(&fx.base, &fx.wal, cut, want)
                .with_context(|| format!("cut {cut} in record {}", k + 1))?;
            cut = cut.checked_add(step).context("overflow")?;
        }
        let short = next.checked_sub(1).context("underflow")?;
        check(&fx.base, &fx.wal, short, want)
            .with_context(|| format!("cut one byte short of E{}", k + 1))?;
    }
    Ok(())
}

/// Crash during a checkpoint: the whole WAL is intact, but the database file
/// holds the pages of the final state only in part. Replaying the records over
/// any such mix must reach the final state.
#[test]
fn recovers_from_a_partial_checkpoint() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let fx = fixture(&path)?;
    let want = fx.snapshots.last().context("no snapshot")?;
    let len = fx.base.len().max(fx.last.len());
    let pages = len / PAGE_SIZE;
    ensure!(pages > 8, "file too small: {pages} pages");

    for take in (0..=pages).step_by(3) {
        // The first `take` pages are written, the rest are still at `D0`.
        let mix = mix_pages(&fx, len, |page| page < take)?;
        restore_and_check(&fx, &mix, want).with_context(|| format!("first {take} pages"))?;
    }
    // Every other page written.
    let mix = mix_pages(&fx, len, |page| page % 2 == 1)?;
    restore_and_check(&fx, &mix, want).context("odd pages")?;
    // A torn page: the first half of each page written, the second not.
    for torn in 0..pages {
        let mut mix = mix_pages(&fx, len, |_| false)?;
        let at = torn.checked_mul(PAGE_SIZE).context("overflow")?;
        let half = at.checked_add(PAGE_SIZE / 2).context("overflow")?;
        let src = fx.last.get(at..half.min(fx.last.len()));
        if let (Some(src), Some(dst)) = (
            src,
            mix.get_mut(at..at.saturating_add(src.map_or(0, <[u8]>::len))),
        ) {
            dst.copy_from_slice(src);
        }
        restore_and_check(&fx, &mix, want).with_context(|| format!("torn page {torn}"))?;
    }
    Ok(())
}

/// A file of `len` bytes where page `p` comes from the final file when
/// `from_last(p)` and from `D0` (zeros past its end) otherwise.
fn mix_pages(fx: &Fixture, len: usize, from_last: impl Fn(usize) -> bool) -> Result<Vec<u8>> {
    let mut out = vec![0_u8; len];
    for (page, dst) in out.chunks_mut(PAGE_SIZE).enumerate() {
        let source = if from_last(page) { &fx.last } else { &fx.base };
        let at = page.checked_mul(PAGE_SIZE).context("overflow")?;
        if let Some(src) = source.get(at..) {
            let n = src.len().min(dst.len());
            if let (Some(s), Some(d)) = (src.get(..n), dst.get_mut(..n)) {
                d.copy_from_slice(s);
            }
        }
    }
    Ok(out)
}

fn restore_and_check(fx: &Fixture, file: &[u8], want: &State) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("r.db");
    fs::write(&path, file)?;
    fs::write(wal_path(&path), &fx.wal)?;
    verify_recovered(&path, want)
}
