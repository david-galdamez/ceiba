//! Tests for `delete_many` (phase 7, step 14; ADR 0013). Page size is 512
//! bytes.

#[path = "support/db.rs"]
mod db;

use std::collections::BTreeSet;
use std::fs;
use std::ops::Bound;

use anyhow::{Context, Result, ensure};
use ceiba::catalog::{CatalogError, Database};
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid, json};
use ceiba::query::exec::delete_many;
use ceiba::query::filter::Filter;
use ceiba::query::{QueryError, parse_json};
use ceiba::storage::btree::BTree;
use ceiba::storage::engine::{Direction, EngineCursor};
use ceiba::storage::wal::format::LogReader;
use ceiba::storage::wal::log::wal_path;
use db::{new_pager, temp_db};
use proptest::prelude::*;

type Keep = Box<dyn Fn(u16) -> bool>;

const fn id(n: u16) -> Uuid {
    let [hi, lo] = n.to_be_bytes();
    Uuid::from_bytes([hi, lo, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
}

fn uj(n: u16) -> String {
    format!(r#"{{"$uuid":"{}"}}"#, id(n))
}

fn doc(id: Uuid, json_text: &str) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut b = DocumentBuilder::new(&mut buf);
    b.key("_id")?;
    b.uuid(id)?;
    json::parse_into(json_text, &mut b)?;
    b.finish()?;
    Ok(buf)
}

/// Document `n`: `x = n % 7`, and a 600-byte `pad` (overflow) when `n % 5 == 0`.
fn make(n: u16) -> Result<Vec<u8>> {
    let pad = if n.is_multiple_of(5) {
        format!(r#","pad":"{}""#, "p".repeat(600))
    } else {
        String::new()
    };
    doc(id(n), &format!(r#"{{"x":{}{pad}}}"#, n % 7))
}

fn filled(path: &std::path::Path, ns: impl IntoIterator<Item = u16>) -> Result<Database> {
    let mut db = Database::from_pager(new_pager(path)?)?;
    db.create_model("m", None)?;
    for n in ns {
        db.insert("m", id(n), &make(n)?)?;
    }
    Ok(db)
}

fn delete(db: &mut Database, model: &str, filter: &str) -> Result<u64> {
    let mut b = Vec::new();
    parse_json(filter, &mut b)?;
    let d = DocumentRef::parse(&b)?;
    Ok(delete_many(db, model, &Filter::new(d.root())?)?)
}

/// The `n` of every document left in `m`, in `_id` order.
fn left(db: &Database) -> Result<Vec<u16>> {
    let mut cursor = db.scan("m", Bound::Unbounded, Bound::Unbounded, Direction::Forward)?;
    let mut out = Vec::new();
    while let Some(key) = cursor.next_entry(None)? {
        let hi = *key.first().context("short key")?;
        let lo = *key.get(1).context("short key")?;
        out.push(u16::from_be_bytes([hi, lo]));
    }
    Ok(out)
}

fn expected(all: &BTreeSet<u16>, keep: impl Fn(u16) -> bool) -> Vec<u16> {
    all.iter().copied().filter(|n| keep(*n)).collect()
}

#[test]
fn filter_variants() -> Result<()> {
    let all: BTreeSet<u16> = (1..=60).collect();
    let cases: Vec<(String, Keep)> = vec![
        (r#"{"x":3}"#.into(), Box::new(|n| n % 7 == 3)),
        (r#"{"x":{"$gte":4}}"#.into(), Box::new(|n| n % 7 >= 4)),
        (
            r#"{"$or":[{"x":0},{"x":6}]}"#.into(),
            Box::new(|n| n % 7 == 0 || n % 7 == 6),
        ),
        (
            r#"{"pad":{"$exists":true}}"#.into(),
            Box::new(|n| n % 5 == 0),
        ),
        // `_id` planner paths.
        (format!(r#"{{"_id":{}}}"#, uj(7)), Box::new(|n| n == 7)),
        (
            format!(r#"{{"_id":{{"$gte":{},"$lt":{}}}}}"#, uj(10), uj(20)),
            Box::new(|n| (10..20).contains(&n)),
        ),
        (
            format!(r#"{{"_id":{{"$gt":{}}},"x":1}}"#, uj(30)),
            Box::new(|n| n > 30 && n % 7 == 1),
        ),
        (
            format!(r#"{{"_id":{{"$gt":{},"$lt":{}}}}}"#, uj(20), uj(10)),
            Box::new(|_| false),
        ),
        (format!(r#"{{"_id":{}}}"#, uj(999)), Box::new(|_| false)),
        // Matches nothing.
        (r#"{"x":99}"#.into(), Box::new(|_| false)),
        ("{}".into(), Box::new(|_| true)),
    ];
    for (filter, keep) in &cases {
        let (_dir, path) = temp_db()?;
        let mut db = filled(&path, all.iter().copied())?;
        let want_deleted = all.iter().filter(|n| keep(**n)).count();
        let got = delete(&mut db, "m", filter)?;
        ensure!(got == u64::try_from(want_deleted)?, "count for {filter}");
        ensure!(
            left(&db)? == expected(&all, |n| !keep(n)),
            "left for {filter}"
        );
        db.verify()?;
    }
    Ok(())
}

#[test]
fn every_other_of_many_reopens_the_cursor() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let all: BTreeSet<u16> = (1..=300).collect();
    let mut db = filled(&path, all.iter().copied())?;
    let got = delete(&mut db, "m", r#"{"pad":{"$exists":true}}"#)?;
    ensure!(got == 60);
    // Every other document, overflow-sized and inline ones.
    let got = delete(&mut db, "m", r#"{"x":{"$in":[0,2,4,6]}}"#)?;
    let want = expected(&all, |n| n % 5 != 0 && n % 7 % 2 != 0);
    ensure!(left(&db)? == want, "left");
    ensure!(got == u64::try_from(all.len() - 60 - want.len())?);
    db.verify()?;
    Ok(())
}

#[test]
fn empty_filter_deletes_all() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 1..=300)?;
    ensure!(delete(&mut db, "m", "{}")? == 300);
    ensure!(left(&db)?.is_empty());
    db.verify()?;
    // Empty model: nothing to do.
    ensure!(delete(&mut db, "m", "{}")? == 0);
    ensure!(delete(&mut db, "m", r#"{"x":1}"#)? == 0);
    db.verify()?;
    Ok(())
}

#[test]
fn model_with_schema() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = Database::from_pager(new_pager(&path)?)?;
    db.create_model("s", Some(r#"{"properties":{"x":{"type":"int64"}}}"#))?;
    for n in 1..=20 {
        db.insert("s", id(n), &make(n)?)?;
    }
    ensure!(delete(&mut db, "s", r#"{"x":{"$lt":3}}"#)? == 8);
    db.verify()?;
    Ok(())
}

#[test]
fn model_not_found() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 1..=3)?;
    for f in ["{}", r#"{"x":1}"#] {
        ensure!(matches!(
            delete(&mut db, "nope", f)
                .err()
                .and_then(|e| e.downcast::<QueryError>().ok()),
            Some(QueryError::Catalog(CatalogError::ModelNotFound))
        ));
    }
    Ok(())
}

#[test]
fn error_rolls_everything_back() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 1..=40)?;
    // A corrupt value in the middle of the scan.
    let mut root = None;
    db.models(|_, d| {
        root = Some(d.root);
        Ok(())
    })?;
    let raw = db.engine_mut().pager_mut();
    let tree = BTree::open(raw, root.context("no model")?)?;
    tree.put(raw, id(25).as_bytes(), b"junk")?;
    db.engine_mut()
        .pager_mut()
        .set_checkpoint_threshold(u64::MAX);
    let before = left(&db)?;
    let page_count = db.engine().pager().page_count();
    let wal = db.engine().pager().wal().end();

    let mut b = Vec::new();
    parse_json(r#"{"x":{"$gte":0}}"#, &mut b)?;
    let d = DocumentRef::parse(&b)?;
    let result = delete_many(&mut db, "m", &Filter::new(d.root())?);
    ensure!(matches!(result, Err(QueryError::Document(_))), "{result:?}");

    ensure!(left(&db)? == before, "documents changed");
    ensure!(db.engine().pager().page_count() == page_count, "pages");
    ensure!(db.engine().pager().wal().end() == wal, "wal");
    Ok(())
}

fn wal_records(path: &std::path::Path) -> Result<usize> {
    let wal = fs::read(wal_path(path))?;
    Ok(LogReader::new(&wal)?.count())
}

#[test]
fn one_wal_record_per_call() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 1..=100)?;
    db.engine_mut()
        .pager_mut()
        .set_checkpoint_threshold(u64::MAX);
    let start = wal_records(&path)?;
    ensure!(delete(&mut db, "m", r#"{"x":99}"#)? == 0);
    ensure!(
        delete(
            &mut db,
            "m",
            r#"{"_id":{"$gt":{"$uuid":"ffffffff-ffff-ffff-ffff-ffffffffffff"}}}"#
        )? == 0
    );
    ensure!(wal_records(&path)? == start, "no match writes a record");
    ensure!(delete(&mut db, "m", r#"{"x":{"$lt":4}}"#)? > 1);
    ensure!(wal_records(&path)? == start + 1, "one record");
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn matches_a_model(
        ns in proptest::collection::btree_set(1u16..200, 0..80),
        kind in 0u8..5,
        a in 1u16..200,
        b in 1u16..200,
        k in 0u16..7,
    ) {
        let (_dir, path) = temp_db().map_err(|e| TestCaseError::fail(e.to_string()))?;
        let run = || -> Result<()> {
            let mut db = filled(&path, ns.iter().copied())?;
            let (filter, keep): (String, Keep) = match kind {
                0 => ("{}".into(), Box::new(|_| true)),
                1 => (format!(r#"{{"x":{k}}}"#), Box::new(move |n| n % 7 == k)),
                2 => (format!(r#"{{"_id":{}}}"#, uj(a)), Box::new(move |n| n == a)),
                3 => (
                    format!(r#"{{"_id":{{"$gte":{},"$lte":{}}}}}"#, uj(a), uj(b)),
                    Box::new(move |n| a <= n && n <= b),
                ),
                _ => (
                    format!(r#"{{"_id":{{"$gt":{}}},"x":{{"$lte":{k}}}}}"#, uj(a)),
                    Box::new(move |n| n > a && n % 7 <= k),
                ),
            };
            let want_deleted = ns.iter().filter(|n| keep(**n)).count();
            ensure!(delete(&mut db, "m", &filter)? == u64::try_from(want_deleted)?);
            ensure!(left(&db)? == expected(&ns, |n| !keep(n)));
            db.verify()?;
            Ok(())
        };
        run().map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
    }
}
