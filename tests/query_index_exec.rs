//! Tests for executing index scans in `find`, `count`, `delete_many` and the
//! update paths (Phase 8, step 9; ADR 0014, decisions 8 to 10). Index order
//! of the results proves that an index was used. Page size is 512 bytes.

#[path = "support/db.rs"]
mod db;

use std::ops::ControlFlow;

use anyhow::{Result, ensure};
use ceiba::catalog::{CatalogError, Database};
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid, Value, json};
use ceiba::query::exec::{FindOptions, count, delete_many, find, update_many};
use ceiba::query::filter::Filter;
use ceiba::query::parse_json;
use ceiba::query::update::Update;
use ceiba::storage::engine::Direction;
use db::{new_pager, temp_db};

const fn id(n: u16) -> Uuid {
    let [hi, lo] = n.to_be_bytes();
    Uuid::from_bytes([hi, lo, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
}

fn insert(db: &mut Database, n: u16, json_text: &str) -> Result<()> {
    let mut buf = Vec::new();
    let mut b = DocumentBuilder::new(&mut buf);
    b.key("_id")?;
    b.uuid(id(n))?;
    json::parse_into(json_text, &mut b)?;
    b.finish()?;
    db.insert("m", id(n), &buf)?;
    Ok(())
}

/// 60 documents: `n` 0..60, `age` is `(59 - n) % 6` (so index order differs
/// from `_id` order), every 10th has `age: null`, every 15th (other than the
/// 10th) has no `age`, and `email` is unique.
fn filled(indexed: bool) -> Result<(tempfile::TempDir, Database)> {
    let (dir, path) = temp_db()?;
    let mut db = Database::from_pager(new_pager(&path)?)?;
    db.create_model("m", None)?;
    if indexed {
        db.create_index("m", "by_age", &["age"], false)?;
        db.create_index("m", "by_email", &["email"], true)?;
    }
    for n in 0_u16..60 {
        let age = if n % 10 == 0 {
            r#""age":null,"#.to_owned()
        } else if n % 15 == 0 {
            String::new()
        } else {
            format!(r#""age":{},"#, age_of(i64::from(n)))
        };
        insert(&mut db, n, &format!(r#"{{{age}"email":"e{n}","n":{n}}}"#))?;
    }
    Ok((dir, db))
}

const fn age_of(n: i64) -> i64 {
    59_i64.saturating_sub(n).rem_euclid(6)
}

fn with_filter<R>(text: &str, f: impl FnOnce(&Filter<'_>) -> Result<R>) -> Result<R> {
    let mut buf = Vec::new();
    parse_json(text, &mut buf)?;
    let d = DocumentRef::parse(&buf)?;
    f(&Filter::new(d.root())?)
}

fn found(db: &Database, filter: &str, direction: Direction) -> Result<Vec<i64>> {
    with_filter(filter, |f| {
        let mut out = Vec::new();
        find(
            db,
            "m",
            f,
            FindOptions {
                direction,
                ..FindOptions::default()
            },
            |d| {
                if let Some(Value::Int64(n)) = d.root().get("n") {
                    out.push(n);
                }
                Ok(ControlFlow::Continue(()))
            },
        )?;
        Ok(out)
    })
}

fn sorted(mut v: Vec<i64>) -> Vec<i64> {
    v.sort_unstable();
    v
}

#[test]
fn find_and_count_agree_with_an_unindexed_model() -> Result<()> {
    let (_d1, plain) = filled(false)?;
    let (_d2, indexed) = filled(true)?;
    for filter in [
        r#"{"age":3}"#,
        r#"{"age":null}"#,
        r#"{"age":{"$gt":2}}"#,
        r#"{"age":{"$gte":1,"$lt":4}}"#,
        r#"{"age":{"$lte":0}}"#,
        r#"{"age":{"$gt":9}}"#,
        r#"{"age":{"$gt":3,"$lt":3}}"#,
        r#"{"age":2,"n":{"$gt":30}}"#,
        r#"{"email":"e7"}"#,
        r#"{"email":"nobody"}"#,
        r#"{"email":{"$gte":"e5"}}"#,
    ] {
        let want = sorted(found(&plain, filter, Direction::Forward)?);
        let got = found(&indexed, filter, Direction::Forward)?;
        ensure!(sorted(got) == want, "find differs for {filter}");
        let n = with_filter(filter, |f| Ok(count(&indexed, "m", f)?))?;
        ensure!(
            n == u64::try_from(want.len())?,
            "count differs for {filter}"
        );
    }
    Ok(())
}

#[test]
fn results_come_in_index_order_and_reverse_flips_it() -> Result<()> {
    let (_d, db) = filled(true)?;
    let filter = r#"{"age":{"$gte":0}}"#;
    let forward = found(&db, filter, Direction::Forward)?;
    ensure!(!forward.is_empty());
    let ages: Vec<i64> = forward.iter().map(|n| age_of(*n)).collect();
    ensure!(ages.is_sorted(), "not in index order");
    ensure!(forward != sorted(forward.clone()), "looks like _id order");
    let mut reverse = found(&db, filter, Direction::Reverse)?;
    reverse.reverse();
    ensure!(reverse == forward);
    Ok(())
}

#[test]
fn null_and_missing_fields() -> Result<()> {
    let (_d, db) = filled(true)?;
    // `age: null` matches null and missing (ADR 0012): 0, 10, ..., 50 and 15,
    // 45 (30 is a multiple of 10 and already counted).
    let got = sorted(found(&db, r#"{"age":null}"#, Direction::Forward)?);
    ensure!(got == vec![0, 10, 15, 20, 30, 40, 45, 50]);
    Ok(())
}

#[test]
fn skip_limit_and_early_break_on_an_index_plan() -> Result<()> {
    let (_d, db) = filled(true)?;
    let all = found(&db, r#"{"age":{"$gte":0}}"#, Direction::Forward)?;
    let got = with_filter(r#"{"age":{"$gte":0}}"#, |f| {
        let mut out = Vec::new();
        find(
            &db,
            "m",
            f,
            FindOptions {
                skip: 3,
                limit: Some(4),
                ..FindOptions::default()
            },
            |d| {
                if let Some(Value::Int64(n)) = d.root().get("n") {
                    out.push(n);
                }
                Ok(ControlFlow::Continue(()))
            },
        )?;
        Ok(out)
    })?;
    ensure!(got == all.get(3..7).unwrap_or_default());
    Ok(())
}

#[test]
fn delete_many_by_index_matches_unindexed() -> Result<()> {
    for filter in [
        r#"{"age":3}"#,
        r#"{"age":null}"#,
        r#"{"age":{"$gte":1,"$lt":4}}"#,
        r#"{"age":{"$gt":1},"n":{"$lt":30}}"#,
        r#"{"email":"e7"}"#,
        r#"{"email":{"$gt":"e3"}}"#,
        r#"{"age":{"$gt":99}}"#,
    ] {
        let (_d1, mut plain) = filled(false)?;
        let (_d2, mut indexed) = filled(true)?;
        let want = with_filter(filter, |f| Ok(delete_many(&mut plain, "m", f)?))?;
        let got = with_filter(filter, |f| Ok(delete_many(&mut indexed, "m", f)?))?;
        ensure!(got == want, "deleted count differs for {filter}");
        indexed.verify()?;
        ensure!(
            sorted(found(&indexed, "{}", Direction::Forward)?)
                == sorted(found(&plain, "{}", Direction::Forward)?),
            "remaining documents differ for {filter}"
        );
    }
    Ok(())
}

#[test]
fn update_through_an_index_it_does_not_change() -> Result<()> {
    let (_d, mut db) = filled(true)?;
    let (mut f, mut u) = (Vec::new(), Vec::new());
    parse_json(r#"{"age":{"$gte":4}}"#, &mut f)?;
    parse_json(r#"{"$set":{"flag":true}}"#, &mut u)?;
    let (f, u) = (DocumentRef::parse(&f)?, DocumentRef::parse(&u)?);
    let r = update_many(
        &mut db,
        "m",
        &Filter::new(f.root())?,
        &Update::new(u.root())?,
    )?;
    ensure!(r.matched == r.modified && r.matched > 0);
    db.verify()?;
    ensure!(
        found(&db, r#"{"flag":true}"#, Direction::Forward)?.len() == usize::try_from(r.modified)?
    );
    Ok(())
}

#[test]
fn update_of_the_scanned_field_visits_each_document_once() -> Result<()> {
    // `$inc` on the indexed field moves entries forward in `by_age`. If the
    // update scanned that index it would revisit them (the Halloween problem).
    let (_d, mut db) = filled(true)?;
    let before = found(&db, r#"{"age":{"$gte":0}}"#, Direction::Forward)?.len();
    let (mut f, mut u) = (Vec::new(), Vec::new());
    parse_json(r#"{"age":{"$gte":0}}"#, &mut f)?;
    parse_json(r#"{"$inc":{"age":10}}"#, &mut u)?;
    let (f, u) = (DocumentRef::parse(&f)?, DocumentRef::parse(&u)?);
    let r = update_many(
        &mut db,
        "m",
        &Filter::new(f.root())?,
        &Update::new(u.root())?,
    )?;
    ensure!(r.matched == u64::try_from(before)?);
    ensure!(found(&db, r#"{"age":{"$gte":10}}"#, Direction::Forward)?.len() == before);
    db.verify()?;
    Ok(())
}

#[test]
fn unique_index_plan_and_duplicate_still_rejected() -> Result<()> {
    let (_d, mut db) = filled(true)?;
    ensure!(found(&db, r#"{"email":"e42"}"#, Direction::Forward)? == vec![42]);
    let err = insert(&mut db, 100, r#"{"email":"e42","n":100}"#);
    let is_dup = err.is_err_and(|e| {
        matches!(
            e.downcast_ref::<CatalogError>(),
            Some(CatalogError::DuplicateKey)
        )
    });
    ensure!(is_dup);
    Ok(())
}
