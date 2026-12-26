//! Crash tests for explicit transactions (Phase 9, step 5; ADR 0015, ADR 0006).
//!
//! One database runs logged operations with the checkpoint off: DDL and seed
//! inserts (one record each), a committed transaction over two models
//! (inserts, `update_many`, `delete_many`: exactly one record), an aborted
//! transaction and doomed transactions (no record: the WAL is byte-equal
//! before and after), and a committed transaction with DDL (one record).
//! After each durable step the `scan` lines of every model are saved as a
//! snapshot. The database file is read after the bootstrap (`D0`), and every
//! cut of the WAL is restored with `D0` in a fresh directory, where
//! `Database::open` must recover to the snapshot of the last complete record
//! (all or none of a transaction) and `verify` must pass.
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
use ceiba::query::exec::{delete_many, update_many};
use ceiba::query::filter::Filter;
use ceiba::query::parse_json;
use ceiba::query::update::Update;
use ceiba::storage::engine::{Direction, EngineCursor};
use ceiba::storage::pager::error::PagerError;
use ceiba::storage::wal::format::LogReader;
use ceiba::storage::wal::log::wal_path;
use db::{new_pager, temp_db};
use image::image;

/// Create `a`, `b`, `u`, create the unique index, 5 seed inserts into `u`,
/// the committed transaction, and the committed DDL transaction.
const RECORDS: usize = 11;

const fn id(n: u8) -> Uuid {
    Uuid::from_bytes([n; 16])
}

fn doc(n: u8, json_text: &str) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut b = DocumentBuilder::new(&mut buf);
    b.key("_id")?;
    b.uuid(id(n))?;
    json::parse_into(json_text, &mut b)?;
    b.finish()?;
    Ok(buf)
}

/// The state of the whole database: for each model, its name and its `scan`
/// lines (`<id> : <document>`).
fn snapshot(db: &Database) -> Result<Vec<String>> {
    let mut names = Vec::new();
    db.models(|name, _| {
        names.push(name.to_string());
        Ok(())
    })?;
    let mut out = Vec::new();
    let mut value = Vec::new();
    for name in &names {
        out.push(format!("model {name}"));
        let mut cursor = db.scan(name, Bound::Unbounded, Bound::Unbounded, Direction::Forward)?;
        while let Some(key) = cursor.next_entry(Some(&mut value))? {
            let key = Uuid::from_bytes(<[u8; 16]>::try_from(key).context("key is not 16 bytes")?);
            out.push(format!("{key} : {}", DocumentRef::parse(&value)?));
        }
    }
    Ok(out)
}

fn wal_bytes(path: &Path) -> Result<Vec<u8>> {
    Ok(fs::read(wal_path(path))?)
}

fn filter_of(text: &str, buf: &mut Vec<u8>) -> Result<()> {
    parse_json(text, buf)?;
    Ok(())
}

/// Inserts into two models, `update_many` and `delete_many`.
fn workload(db: &mut Database) -> Result<()> {
    for n in 10..=30 {
        let d = doc(n, &format!(r#"{{"n":{n},"pad":"{}"}}"#, "p".repeat(150)))?;
        db.insert("a", id(n), &d)?;
        db.insert("b", id(n), &d)?;
    }
    let (mut f, mut u) = (Vec::new(), Vec::new());
    filter_of(r#"{"n":{"$lt":20}}"#, &mut f)?;
    filter_of(r#"{"$set":{"seen":true},"$inc":{"n":100}}"#, &mut u)?;
    let (f, u) = (DocumentRef::parse(&f)?, DocumentRef::parse(&u)?);
    update_many(db, "a", &Filter::new(f.root())?, &Update::new(u.root())?)?;

    let mut f = Vec::new();
    filter_of(r#"{"n":{"$gte":25}}"#, &mut f)?;
    let f = DocumentRef::parse(&f)?;
    delete_many(db, "b", &Filter::new(f.root())?)?;
    Ok(())
}

/// The database file after the bootstrap, the full WAL, where each record ends
/// (`ends[0]` is the header size) and `snapshots[k]`, the state after `k`
/// records.
type Fixture = (Vec<u8>, Vec<u8>, Vec<usize>, Vec<Vec<String>>);

/// A doomed transaction: a good insert, then a duplicate key on the unique
/// index, which dooms it. Returns with the transaction still open.
fn doom(db: &mut Database) -> Result<()> {
    db.begin()?;
    db.insert("u", id(50), &doc(50, r#"{"email":"fresh"}"#)?)?;
    ensure!(matches!(
        db.insert("u", id(51), &doc(51, r#"{"email":"e1"}"#)?),
        Err(CatalogError::DuplicateKey)
    ));
    Ok(())
}

fn fixture(path: &Path) -> Result<Fixture> {
    let mut db = Database::from_pager(new_pager(path)?)?;
    db.engine_mut()
        .pager_mut()
        .set_checkpoint_threshold(u64::MAX);
    let base = image(db.engine().pager(), path)?;
    let mut snapshots = vec![snapshot(&db)?];

    // 1. Autocommit DDL and seed: a model with a unique index.
    db.create_model("a", None)?;
    snapshots.push(snapshot(&db)?);
    db.create_model("b", None)?;
    snapshots.push(snapshot(&db)?);
    db.create_model("u", None)?;
    snapshots.push(snapshot(&db)?);
    db.create_index("u", "by_email", &["email"], true)?;
    snapshots.push(snapshot(&db)?);
    for n in 1..=5 {
        db.insert("u", id(n), &doc(n, &format!(r#"{{"email":"e{n}"}}"#))?)?;
        snapshots.push(snapshot(&db)?);
    }

    // 2. A committed transaction: exactly one record.
    let wal_before = wal_bytes(path)?;
    db.begin()?;
    for n in 1..=9 {
        db.insert("a", id(n), &doc(n, &format!(r#"{{"n":{n}}}"#))?)?;
    }
    workload(&mut db)?;
    ensure!(
        wal_bytes(path)? == wal_before,
        "nothing is logged before the commit"
    );
    db.commit()?;
    ensure!(!db.in_transaction());
    snapshots.push(snapshot(&db)?);
    ensure!(
        snapshots.last() != snapshots.get(snapshots.len().saturating_sub(2)),
        "the transaction changed the state"
    );

    // 3. An aborted transaction: the WAL is byte-equal.
    let wal_before = wal_bytes(path)?;
    let state = snapshot(&db)?;
    db.begin()?;
    db.insert("b", id(99), &doc(99, r#"{"n":99}"#)?)?;
    db.create_model("tmp", None)?;
    db.abort()?;
    ensure!(wal_bytes(path)? == wal_before, "abort wrote to the WAL");
    ensure!(snapshot(&db)? == state);

    // 4. Doomed transactions: ended by abort, and by commit.
    doom(&mut db)?;
    db.abort()?;
    ensure!(
        wal_bytes(path)? == wal_before,
        "doomed abort wrote to the WAL"
    );
    ensure!(snapshot(&db)? == state);
    doom(&mut db)?;
    ensure!(matches!(
        db.commit(),
        Err(CatalogError::Pager(PagerError::TransactionAborted))
    ));
    ensure!(!db.in_transaction());
    ensure!(
        wal_bytes(path)? == wal_before,
        "doomed commit wrote to the WAL"
    );
    ensure!(snapshot(&db)? == state);

    // 5. A committed transaction with DDL: one record.
    db.begin()?;
    db.create_model("c", None)?;
    for n in 1..=12 {
        let d = doc(n, &format!(r#"{{"k":{n},"pad":"{}"}}"#, "x".repeat(100)))?;
        db.insert("c", id(n), &d)?;
    }
    db.create_index("c", "by_k", &["k"], false)?;
    db.create_index("b", "by_n", &["n"], false)?;
    db.commit()?;
    snapshots.push(snapshot(&db)?);
    db.verify()?;

    let wal = wal_bytes(path)?;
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
        snapshot(&db)?.as_slice() == want.context("no snapshot")?.as_slice(),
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
        let want = snapshots.get(k);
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
