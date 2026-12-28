//! Tests for `update_many` and `update_one` (phase 7, step 15; ADR 0013).
//! Page size is 512 bytes.

#[path = "support/db.rs"]
mod db;

use std::collections::BTreeMap;
use std::fs;
use std::ops::Bound;

use anyhow::{Context, Result, ensure};
use ceiba::catalog::{CatalogError, Database};
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid, Value, json};
use ceiba::query::exec::{UpdateResult, update_many, update_one};
use ceiba::query::filter::Filter;
use ceiba::query::update::Update;
use ceiba::query::{QueryError, parse_json};
use ceiba::storage::btree::BTree;
use ceiba::storage::engine::{Direction, EngineCursor};
use ceiba::storage::wal::format::LogReader;
use ceiba::storage::wal::log::wal_path;
use db::{new_pager, temp_db};
use proptest::prelude::*;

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

/// Document `n`: `n`, `x = n % 7`, and a 600-byte `pad` (overflow) when
/// `n % 5 == 0`.
fn make(n: u16) -> Result<Vec<u8>> {
    let pad = if n.is_multiple_of(5) {
        format!(r#","pad":"{}""#, "p".repeat(600))
    } else {
        String::new()
    };
    doc(id(n), &format!(r#"{{"n":{n},"x":{}{pad}}}"#, n % 7))
}

fn filled(path: &std::path::Path, ns: impl IntoIterator<Item = u16>) -> Result<Database> {
    let mut db = Database::from_pager(new_pager(path)?)?;
    db.create_model("m", None)?;
    for n in ns {
        db.insert("m", id(n), &make(n)?)?;
    }
    Ok(db)
}

type Op = fn(&mut Database, &str, &Filter<'_>, &Update<'_>) -> Result<UpdateResult, QueryError>;

fn run(db: &mut Database, op: Op, filter: &str, update: &str) -> Result<UpdateResult> {
    Ok(try_run(db, op, filter, update)?)
}

fn try_run(
    db: &mut Database,
    op: Op,
    filter: &str,
    update: &str,
) -> Result<UpdateResult, QueryError> {
    let (mut f, mut u) = (Vec::new(), Vec::new());
    parse_json(filter, &mut f)?;
    parse_json(update, &mut u)?;
    let f = DocumentRef::parse(&f)?;
    let u = DocumentRef::parse(&u)?;
    op(db, "m", &Filter::new(f.root())?, &Update::new(u.root())?)
}

/// `(n, pad length)` of the field `field` of every document, in `_id` order.
fn ints(db: &Database, field: &str) -> Result<Vec<(u16, Option<i64>)>> {
    let mut cursor = db.scan("m", Bound::Unbounded, Bound::Unbounded, Direction::Forward)?;
    let mut buf = Vec::new();
    let mut out = Vec::new();
    while let Some(key) = cursor.next_entry(Some(&mut buf))? {
        let hi = *key.first().context("short key")?;
        let lo = *key.get(1).context("short key")?;
        let d = DocumentRef::parse(&buf)?;
        let v = match d.root().get(field) {
            Some(Value::Int64(i)) => Some(i),
            _ => None,
        };
        out.push((u16::from_be_bytes([hi, lo]), v));
    }
    Ok(out)
}

fn pad_len(db: &Database, n: u16) -> Result<Option<usize>> {
    let mut buf = Vec::new();
    ensure!(db.find("m", id(n), &mut buf)?);
    let d = DocumentRef::parse(&buf)?;
    Ok(match d.root().get("pad") {
        Some(Value::String(s)) => Some(s.len()),
        _ => None,
    })
}

fn snapshot(db: &Database) -> Result<Vec<Vec<u8>>> {
    let mut cursor = db.scan("m", Bound::Unbounded, Bound::Unbounded, Direction::Forward)?;
    let mut buf = Vec::new();
    let mut out = Vec::new();
    while cursor.next_entry(Some(&mut buf))?.is_some() {
        out.push(buf.clone());
    }
    Ok(out)
}

type Case = (String, fn(u16) -> bool);

const fn res(matched: u64, modified: u64) -> UpdateResult {
    UpdateResult { matched, modified }
}

#[test]
fn visited_exactly_once_with_splits_and_overflow() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 1..=400)?;
    let pad = "z".repeat(300);
    let update = format!(r#"{{"$inc":{{"n":1}},"$set":{{"pad":"{pad}"}}}}"#);
    let got = run(&mut db, update_many, "{}", &update)?;
    ensure!(got == res(400, 400), "{got:?}");
    for (n, v) in ints(&db, "n")? {
        ensure!(v == Some(i64::from(n) + 1), "n={n} v={v:?}");
    }
    for n in [1, 5, 399, 400] {
        ensure!(pad_len(&db, n)? == Some(300));
    }
    db.verify()?;
    Ok(())
}

#[test]
fn filter_on_the_incremented_field() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 1..=30)?;
    let got = run(
        &mut db,
        update_many,
        r#"{"n":{"$lt":10}}"#,
        r#"{"$inc":{"n":1}}"#,
    )?;
    ensure!(got == res(9, 9), "{got:?}");
    for (n, v) in ints(&db, "n")? {
        let want = if n < 10 { n + 1 } else { n };
        ensure!(v == Some(i64::from(want)), "n={n}");
    }
    db.verify()?;
    Ok(())
}

#[test]
fn filter_variants_and_id_paths() -> Result<()> {
    let cases: Vec<Case> = vec![
        (r#"{"x":3}"#.into(), |n| n % 7 == 3),
        (r#"{"pad":{"$exists":true}}"#.into(), |n| n % 5 == 0),
        (format!(r#"{{"_id":{}}}"#, uj(7)), |n| n == 7),
        (format!(r#"{{"_id":{}}}"#, uj(999)), |_| false),
        (
            format!(r#"{{"_id":{{"$gte":{},"$lt":{}}}}}"#, uj(10), uj(20)),
            |n| (10..20).contains(&n),
        ),
        (
            format!(r#"{{"_id":{{"$gt":{},"$lt":{}}}}}"#, uj(20), uj(10)),
            |_| false,
        ),
    ];
    for (filter, keep) in &cases {
        let (_dir, path) = temp_db()?;
        let mut db = filled(&path, 1..=60)?;
        let got = run(&mut db, update_many, filter, r#"{"$set":{"t":1}}"#)?;
        let want = u64::try_from((1..=60u16).filter(|n| keep(*n)).count())?;
        ensure!(got == res(want, want), "{filter}: {got:?}");
        for (n, v) in ints(&db, "t")? {
            ensure!(v == keep(n).then_some(1), "{filter}: n={n}");
        }
        db.verify()?;
    }
    Ok(())
}

fn wal_records(path: &std::path::Path) -> Result<usize> {
    let wal = fs::read(wal_path(path))?;
    Ok(LogReader::new(&wal)?.count())
}

#[test]
fn no_op_and_mixed() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 1..=40)?;
    db.engine_mut()
        .pager_mut()
        .set_checkpoint_threshold(u64::MAX);
    let before = snapshot(&db)?;
    let start = wal_records(&path)?;
    let wal = db.engine().pager().wal().end();

    // `$unset` of a missing field and `$set` to the current value.
    let got = run(&mut db, update_many, "{}", r#"{"$unset":{"nope":1}}"#)?;
    ensure!(got == res(40, 0), "{got:?}");
    let got = run(&mut db, update_many, r#"{"x":2}"#, r#"{"$set":{"x":2}}"#)?;
    ensure!(got.modified == 0 && got.matched > 0, "{got:?}");
    let got = run(&mut db, update_many, "{}", r#"{"$inc":{"n":0}}"#)?;
    ensure!(got == res(40, 0), "{got:?}");
    ensure!(db.engine().pager().wal().end() == wal, "wal end");
    ensure!(wal_records(&path)? == start);
    ensure!(snapshot(&db)? == before);

    // Mixed: only documents with x != 2 change.
    let got = run(&mut db, update_many, "{}", r#"{"$set":{"x":2}}"#)?;
    let changed = u64::try_from((1..=40u16).filter(|n| n % 7 != 2).count())?;
    ensure!(got == res(40, changed), "{got:?}");
    ensure!(got.matched > got.modified);
    ensure!(wal_records(&path)? == start + 1, "one record");
    db.verify()?;
    Ok(())
}

#[test]
fn growing_and_shrinking_documents() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 1..=60)?;
    // Inline documents grow into overflow, overflow ones shrink inline.
    let big = "g".repeat(2000);
    let got = run(
        &mut db,
        update_many,
        r#"{"pad":{"$exists":false}}"#,
        &format!(r#"{{"$set":{{"pad":"{big}"}}}}"#),
    )?;
    ensure!(got == res(48, 48), "{got:?}");
    let got = run(&mut db, update_many, "{}", r#"{"$set":{"pad":"s"}}"#)?;
    ensure!(got == res(60, 60), "{got:?}");
    for n in 1..=60 {
        ensure!(pad_len(&db, n)? == Some(1), "n={n}");
    }
    let got = run(&mut db, update_many, "{}", r#"{"$unset":{"pad":1}}"#)?;
    ensure!(got == res(60, 60));
    db.verify()?;
    Ok(())
}

#[test]
fn update_one_takes_the_first_match() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 1..=40)?;
    // Smallest `_id` with x == 3 is n == 3.
    let got = run(&mut db, update_one, r#"{"x":3}"#, r#"{"$set":{"t":1}}"#)?;
    ensure!(got == res(1, 1), "{got:?}");
    for (n, v) in ints(&db, "t")? {
        ensure!(v == (n == 3).then_some(1), "n={n}");
    }
    // A no-op on the first match: 1/0, and the scan stops (the second match
    // would change).
    let got = run(&mut db, update_one, r#"{"x":3}"#, r#"{"$set":{"t":1}}"#)?;
    ensure!(got == res(1, 0), "{got:?}");
    for (n, v) in ints(&db, "t")? {
        ensure!(v == (n == 3).then_some(1), "n={n}");
    }
    // No match; missing id.
    ensure!(run(&mut db, update_one, r#"{"x":99}"#, r#"{"$set":{"t":1}}"#)? == res(0, 0));
    let f = format!(r#"{{"_id":{}}}"#, uj(999));
    ensure!(run(&mut db, update_one, &f, r#"{"$set":{"t":1}}"#)? == res(0, 0));
    ensure!(run(&mut db, update_many, &f, r#"{"$set":{"t":1}}"#)? == res(0, 0));
    // IdLookup that matches.
    let f = format!(r#"{{"_id":{}}}"#, uj(9));
    ensure!(run(&mut db, update_one, &f, r#"{"$inc":{"n":5}}"#)? == res(1, 1));
    ensure!(ints(&db, "n")?.contains(&(9, Some(14))));
    db.verify()?;
    Ok(())
}

#[test]
fn no_match_writes_no_record() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 1..=100)?;
    db.engine_mut()
        .pager_mut()
        .set_checkpoint_threshold(u64::MAX);
    let start = wal_records(&path)?;
    ensure!(run(&mut db, update_many, r#"{"x":99}"#, r#"{"$set":{"t":1}}"#)? == res(0, 0));
    ensure!(wal_records(&path)? == start);
    ensure!(run(&mut db, update_many, r#"{"x":1}"#, r#"{"$set":{"t":1}}"#)?.modified > 1);
    ensure!(wal_records(&path)? == start + 1, "one record per call");
    Ok(())
}

#[test]
fn model_not_found() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 1..=3)?;
    let (mut f, mut u) = (Vec::new(), Vec::new());
    parse_json("{}", &mut f)?;
    parse_json(r#"{"$set":{"t":1}}"#, &mut u)?;
    let f = DocumentRef::parse(&f)?;
    let u = DocumentRef::parse(&u)?;
    let ops: [Op; 2] = [update_many, update_one];
    for op in ops {
        let r = op(
            &mut db,
            "nope",
            &Filter::new(f.root())?,
            &Update::new(u.root())?,
        );
        ensure!(matches!(
            r,
            Err(QueryError::Catalog(CatalogError::ModelNotFound))
        ));
    }
    Ok(())
}

/// Page count and WAL end must not change after a failed call.
fn assert_rolled_back(db: &mut Database, op: impl FnOnce(&mut Database) -> bool) -> Result<()> {
    db.engine_mut()
        .pager_mut()
        .set_checkpoint_threshold(u64::MAX);
    let before = snapshot(db)?;
    let pages = db.engine().pager().page_count();
    let wal = db.engine().pager().wal().end();
    ensure!(op(db), "expected the update to fail");
    ensure!(snapshot(db)? == before, "documents changed");
    ensure!(db.engine().pager().page_count() == pages, "pages");
    ensure!(db.engine().pager().wal().end() == wal, "wal");
    db.verify()?;
    Ok(())
}

#[test]
fn late_overflow_rolls_back() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 1..=30)?;
    db.insert(
        "m",
        id(31),
        &doc(id(31), &format!(r#"{{"n":{}}}"#, i64::MAX))?,
    )?;
    assert_rolled_back(&mut db, |db| {
        matches!(
            try_run(
                db,
                update_many,
                "{}",
                r#"{"$inc":{"n":1},"$set":{"pad":"q"}}"#
            ),
            Err(QueryError::Overflow { .. })
        )
    })
}

#[test]
fn too_large_rolls_back() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 1..=20)?;
    let nine_mib = "a".repeat(9 * 1024 * 1024);
    db.insert(
        "m",
        id(21),
        &doc(id(21), &format!(r#"{{"big":"{nine_mib}"}}"#))?,
    )?;
    let update = format!(r#"{{"$set":{{"fat":"{nine_mib}"}}}}"#);
    assert_rolled_back(&mut db, |db| {
        // The first 20 documents grow by 9 MiB (allowed); the last one does not fit.
        matches!(
            try_run(db, update_many, "{}", &update),
            Err(QueryError::Document(_))
        )
    })
}

#[test]
fn schema_violation_rolls_back() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = Database::from_pager(new_pager(&path)?)?;
    db.create_model("m", Some(r#"{"properties":{"w":{"type":"string"}}}"#))?;
    for n in 1..=20 {
        db.insert("m", id(n), &doc(id(n), &format!(r#"{{"n":{n}}}"#))?)?;
    }
    // Corrupt the 10th document behind the schema's back.
    let mut root = None;
    db.models(|_, d| {
        root = Some(d.root);
        Ok(())
    })?;
    let raw = db.engine_mut().pager_mut();
    let tree = BTree::open(raw, root.context("no model")?)?;
    tree.put(raw, id(10).as_bytes(), &doc(id(10), r#"{"n":10,"w":5}"#)?)?;
    assert_rolled_back(&mut db, |db| {
        matches!(
            try_run(db, update_many, "{}", r#"{"$set":{"t":1}}"#),
            Err(QueryError::Catalog(CatalogError::Validation { .. }))
        )
    })?;
    // Schema is enforced on updates: a valid and an invalid `$set`.
    ensure!(try_run(&mut db, update_one, r#"{"n":1}"#, r#"{"$set":{"w":"ok"}}"#)? == res(1, 1));
    assert_rolled_back(&mut db, |db| {
        matches!(
            try_run(db, update_one, r#"{"n":2}"#, r#"{"$set":{"w":3}}"#),
            Err(QueryError::Catalog(CatalogError::Validation { .. }))
        )
    })
}

#[test]
fn corrupt_document_rolls_back() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 1..=40)?;
    let mut root = None;
    db.models(|_, d| {
        root = Some(d.root);
        Ok(())
    })?;
    let raw = db.engine_mut().pager_mut();
    let tree = BTree::open(raw, root.context("no model")?)?;
    tree.put(raw, id(25).as_bytes(), b"junk")?;
    assert_rolled_back(&mut db, |db| {
        matches!(
            try_run(db, update_many, "{}", r#"{"$inc":{"n":1}}"#),
            Err(QueryError::Document(_))
        )
    })
}

#[test]
fn id_is_immutable() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 1..=3)?;
    ensure!(matches!(
        try_run(&mut db, update_many, "{}", r#"{"$set":{"_id":1}}"#),
        Err(QueryError::ImmutableId)
    ));
    Ok(())
}

/// `(n, x, pad length)` of document `n` as `make` builds it.
fn model_value(n: u16) -> (i64, u16, Option<usize>) {
    (i64::from(n), n % 7, n.is_multiple_of(5).then_some(600))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn matches_a_model(
        ns in proptest::collection::btree_set(1u16..200, 0..80),
        ops in proptest::collection::vec((0u8..4, 1u16..200, 1u16..200, 0u16..7, 0usize..900), 1..5),
    ) {
        let (_dir, path) = temp_db().map_err(|e| TestCaseError::fail(e.to_string()))?;
        let body = || -> Result<()> {
            let mut db = filled(&path, ns.iter().copied())?;
            let mut model: BTreeMap<u16, (i64, u16, Option<usize>)> =
                ns.iter().map(|n| (*n, model_value(*n))).collect();
            for (kind, a, b, k, len) in &ops {
                let (a, b, k, len) = (*a, *b, *k, *len);
                let pad = "p".repeat(len);
                let (filter, update): (String, String) = match kind {
                    0 => (format!(r#"{{"x":{k}}}"#), r#"{"$inc":{"n":3}}"#.into()),
                    1 => (
                        format!(r#"{{"_id":{{"$gte":{},"$lte":{}}}}}"#, uj(a), uj(b)),
                        format!(r#"{{"$set":{{"pad":"{pad}"}}}}"#),
                    ),
                    2 => (format!(r#"{{"_id":{}}}"#, uj(a)), r#"{"$inc":{"n":-1}}"#.into()),
                    _ => ("{}".into(), format!(r#"{{"$set":{{"x":{k}}}}}"#)),
                };
                let one = *kind == 2;
                let op: Op = if one { update_one } else { update_many };
                let got = run(&mut db, op, &filter, &update)?;
                let (mut matched, mut modified) = (0u64, 0u64);
                for (n, (nv, xv, pv)) in &mut model {
                    let hit = match kind {
                        0 => *xv == k,
                        1 => a <= *n && *n <= b,
                        2 => *n == a,
                        _ => true,
                    };
                    if !hit { continue; }
                    matched = matched.saturating_add(1);
                    match kind {
                        0 => { *nv = nv.saturating_add(3); modified = modified.saturating_add(1); }
                        1 => {
                            if *pv != Some(len) { modified = modified.saturating_add(1); }
                            *pv = Some(len);
                        }
                        2 => { *nv = nv.saturating_sub(1); modified = modified.saturating_add(1); }
                        _ => {
                            if *xv != k { modified = modified.saturating_add(1); }
                            *xv = k;
                        }
                    }
                }
                ensure!(got == res(matched, modified), "{kind} {filter}: {got:?}");
            }
            let got_n = ints(&db, "n")?;
            let want_n: Vec<_> = model.iter().map(|(n, (v, _, _))| (*n, Some(*v))).collect();
            ensure!(got_n == want_n);
            for (n, (_, _, p)) in &model {
                ensure!(pad_len(&db, *n)? == *p, "pad {n}");
            }
            db.verify()?;
            Ok(())
        };
        body().map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
    }
}
