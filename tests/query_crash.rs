//! Crash test for multi-document writes (Phase 7b, step 16; ADR 0006, ADR 0013).
//!
//! One database runs logged operations with the checkpoint off: create a model,
//! insert 30 documents (one record each), then `update_many` (a big `$set`
//! pad that splits leaves and goes to overflow, plus `$inc`), `delete_many`
//! (leaves merge) and `update_one`. Each multi-document operation must be
//! exactly one WAL record. After each operation the `scan` lines are saved as
//! a snapshot. The database file is read after the bootstrap (`D0`), and every
//! cut of the WAL is restored with `D0` in a fresh directory, where
//! `Database::open` must recover to the snapshot of the last complete record
//! (all or none of a multi-document operation) and `verify` must pass.
//!
//! Cuts for each record `k` (`Ek` is where record `k` ends and `E0` is the WAL
//! header): at `Ek`, at `Ek + 1` and in the middle of record `k + 1`. The last
//! two leave a torn record, which recovery drops.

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
use ceiba::query::exec::{UpdateResult, delete_many, update_many, update_one};
use ceiba::query::filter::Filter;
use ceiba::query::update::Update;
use ceiba::query::{QueryError, parse_json};
use ceiba::storage::engine::{Direction, EngineCursor};
use ceiba::storage::wal::format::LogReader;
use ceiba::storage::wal::log::wal_path;
use db::{new_pager, temp_db};
use image::image;

const MODEL: &str = "m";
const DOCS: u16 = 30;
/// Create, 30 inserts, `update_many`, `delete_many`, `update_one`.
const RECORDS: usize = 34;

const fn id(n: u16) -> Uuid {
    let [hi, lo] = n.to_be_bytes();
    Uuid::from_bytes([hi, lo, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
}

fn document(n: u16) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut b = DocumentBuilder::new(&mut buf);
    b.key("_id")?;
    b.uuid(id(n))?;
    json::parse_into(&format!(r#"{{"n":{n},"x":{}}}"#, n % 7), &mut b)?;
    b.finish()?;
    Ok(buf)
}

/// The `scan` lines of the model (`<id> : <document>`), or `None` when the
/// model does not exist.
fn lines(db: &Database) -> Result<Option<Vec<String>>> {
    let mut cursor = match db.scan(
        MODEL,
        Bound::Unbounded,
        Bound::Unbounded,
        Direction::Forward,
    ) {
        Ok(cursor) => cursor,
        Err(CatalogError::ModelNotFound) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut value = Vec::new();
    let mut out = Vec::new();
    while let Some(key) = cursor.next_entry(Some(&mut value))? {
        let key = Uuid::from_bytes(<[u8; 16]>::try_from(key).context("key is not 16 bytes")?);
        out.push(format!("{key} : {}", DocumentRef::parse(&value)?));
    }
    Ok(Some(out))
}

/// Parses `filter` and `update` and returns `(matched, modified)` of `op`.
fn update(
    db: &mut Database,
    op: fn(&mut Database, &str, &Filter<'_>, &Update<'_>) -> Result<UpdateResult, QueryError>,
    filter: &str,
    update: &str,
) -> Result<(u64, u64)> {
    let (mut f, mut u) = (Vec::new(), Vec::new());
    parse_json(filter, &mut f)?;
    parse_json(update, &mut u)?;
    let f = DocumentRef::parse(&f)?;
    let u = DocumentRef::parse(&u)?;
    let r = op(db, MODEL, &Filter::new(f.root())?, &Update::new(u.root())?)?;
    Ok((r.matched, r.modified))
}

/// The database file after the bootstrap, the full WAL, where each record ends
/// (`ends[0]` is the header size) and `snapshots[k]`, the state after `k`
/// records.
type Fixture = (Vec<u8>, Vec<u8>, Vec<usize>, Vec<Option<Vec<String>>>);

fn fixture(path: &Path) -> Result<Fixture> {
    let mut db = Database::from_pager(new_pager(path)?)?;
    db.engine_mut()
        .pager_mut()
        .set_checkpoint_threshold(u64::MAX);
    let base = image(db.engine().pager(), path)?;

    let mut snapshots = vec![lines(&db)?];
    db.create_model(MODEL, None)?;
    snapshots.push(lines(&db)?);
    for n in 0..DOCS {
        db.insert(MODEL, id(n), &document(n)?)?;
        snapshots.push(lines(&db)?);
    }

    let pad = format!(
        r#"{{"$set":{{"pad":"{}"}},"$inc":{{"n":100}}}}"#,
        "p".repeat(700)
    );
    ensure!(update(&mut db, update_many, "{}", &pad)? == (30, 30));
    snapshots.push(lines(&db)?);

    let mut f = Vec::new();
    parse_json(r#"{"n":{"$gte":110}}"#, &mut f)?;
    let f = DocumentRef::parse(&f)?;
    ensure!(delete_many(&mut db, MODEL, &Filter::new(f.root())?)? == 20);
    snapshots.push(lines(&db)?);

    ensure!(update(&mut db, update_one, "{}", r#"{"$inc":{"x":10}}"#)? == (1, 1));
    snapshots.push(lines(&db)?);

    let wal = fs::read(wal_path(path))?;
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
    Ok((base, wal, ends, snapshots))
}

/// Restores the files, opens the database and checks it against `want`.
fn check(base: &[u8], wal: &[u8], len: usize, want: Option<&Vec<String>>) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("r.db");
    fs::write(&path, base)?;
    fs::write(wal_path(&path), wal.get(..len).context("cut past the end")?)?;

    let db = Database::open(&path).context("open failed")?;
    ensure!(
        lines(&db)?.as_ref() == want,
        "state differs from the snapshot"
    );
    // Full accounting: every page is in a tree or on the free list.
    db.verify().context("verify failed")?;
    Ok(())
}

#[test]
fn recovers_to_the_last_complete_record_at_every_cut() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let (base, wal, ends, snapshots) = fixture(&path)?;
    for (k, end) in ends.iter().copied().enumerate() {
        let want = snapshots.get(k).context("no snapshot")?.as_ref();
        check(&base, &wal, end, want).with_context(|| format!("cut at E{k}"))?;
        let Some(next) = ends.get(k.checked_add(1).context("overflow")?).copied() else {
            continue;
        };
        let plus_one = end.checked_add(1).context("overflow")?;
        let mid = end
            .checked_add(next.checked_sub(end).context("order")? / 2)
            .context("overflow")?;
        ensure!(plus_one < next && mid < next, "record {} too short", k + 1);
        check(&base, &wal, plus_one, want).with_context(|| format!("cut at E{k} + 1"))?;
        check(&base, &wal, mid, want).with_context(|| format!("cut in record {}", k + 1))?;
    }
    Ok(())
}
