//! Tests for index maintenance in `update_many`, `update_one` and
//! `delete_many` (Phase 8, step 6; ADR 0014, decisions 6 and 11). Page size
//! is 512 bytes, so small data splits trees.

#[path = "support/db.rs"]
mod db;

use std::collections::BTreeMap;
use std::ops::Bound;

use anyhow::{Context, Result, ensure};
use ceiba::catalog::{CatalogError, Database};
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid, Value, json};
use ceiba::query::exec::{UpdateResult, delete_many, update_many, update_one};
use ceiba::query::filter::Filter;
use ceiba::query::update::Update;
use ceiba::query::{QueryError, parse_json};
use ceiba::storage::engine::{Direction, EngineCursor};
use db::{new_pager, temp_db};
use proptest::prelude::*;

const fn id(n: u16) -> Uuid {
    let [hi, lo] = n.to_be_bytes();
    Uuid::from_bytes([hi, lo, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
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

fn user(n: u16) -> String {
    format!(
        r#"{{"email":"u{n}","age":{},"city":"c{}","n":{n}}}"#,
        n % 7,
        n % 3
    )
}

/// A `users` model with `count` documents and, when `indexed`, a single, a
/// compound and a unique index.
fn filled(path: &std::path::Path, count: u16, indexed: bool) -> Result<Database> {
    let mut db = Database::from_pager(new_pager(path)?)?;
    db.create_model("users", None)?;
    if indexed {
        db.create_index("users", "by_age", &["age"], false)?;
        db.create_index("users", "by_age_city", &["age", "city"], false)?;
        db.create_index("users", "by_email", &["email"], true)?;
    }
    for n in 0..count {
        db.insert("users", id(n), &doc(id(n), &user(n))?)?;
    }
    Ok(db)
}

fn run_update(
    db: &mut Database,
    one: bool,
    filter: &str,
    update: &str,
) -> Result<UpdateResult, QueryError> {
    let (mut f, mut u) = (Vec::new(), Vec::new());
    parse_json(filter, &mut f)?;
    parse_json(update, &mut u)?;
    let f = DocumentRef::parse(&f)?;
    let u = DocumentRef::parse(&u)?;
    let (f, u) = (Filter::new(f.root())?, Update::new(u.root())?);
    if one {
        update_one(db, "users", &f, &u)
    } else {
        update_many(db, "users", &f, &u)
    }
}

fn run_delete(db: &mut Database, filter: &str) -> Result<u64, QueryError> {
    let mut f = Vec::new();
    parse_json(filter, &mut f)?;
    let f = DocumentRef::parse(&f)?;
    delete_many(db, "users", &Filter::new(f.root())?)
}

fn snapshot(db: &Database) -> Result<Vec<Vec<u8>>> {
    let mut cursor = db.scan(
        "users",
        Bound::Unbounded,
        Bound::Unbounded,
        Direction::Forward,
    )?;
    let mut buf = Vec::new();
    let mut out = Vec::new();
    while cursor.next_entry(Some(&mut buf))?.is_some() {
        out.push(buf.clone());
    }
    Ok(out)
}

const fn state(db: &Database) -> (u32, u64) {
    (
        db.engine().pager().page_count(),
        db.engine().pager().wal().end(),
    )
}

fn int(d: &DocumentRef<'_>, field: &str) -> Result<i64> {
    match d.root().get(field) {
        Some(Value::Int64(i)) => Ok(i),
        _ => anyhow::bail!("{field} is not an int"),
    }
}

#[test]
fn update_many_moves_entries() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 120, true)?;
    let r = run_update(&mut db, false, "{}", r#"{"$inc":{"age":10}}"#)?;
    ensure!(r.matched == 120 && r.modified == 120);
    db.verify()?;
    let r = run_update(
        &mut db,
        false,
        r#"{"age":{"$gte":12}}"#,
        r#"{"$set":{"city":"moved"}}"#,
    )?;
    ensure!(r.modified > 0);
    db.verify()?;
    // The unique field changes for every document, one at a time.
    ensure!(run_update(&mut db, false, "{}", r#"{"$set":{"email":"same"}}"#).is_err());
    db.verify()?;
    run_update(&mut db, false, r#"{"n":5}"#, r#"{"$set":{"email":"new5"}}"#)?;
    db.verify()?;
    Ok(())
}

#[test]
fn update_of_unindexed_fields_leaves_index_trees_alone() -> Result<()> {
    let (_dir_a, path_a) = temp_db()?;
    let (_dir_b, path_b) = temp_db()?;
    let mut with = filled(&path_a, 120, true)?;
    let mut without = filled(&path_b, 120, false)?;
    for db in [&mut with, &mut without] {
        db.engine_mut()
            .pager_mut()
            .set_checkpoint_threshold(u64::MAX);
    }
    let (_, wal_with) = state(&with);
    let (_, wal_without) = state(&without);
    for db in [&mut with, &mut without] {
        let r = run_update(db, false, "{}", r#"{"$inc":{"n":1}}"#)?;
        ensure!(r.modified == 120);
    }
    // The same pages were logged, so no index page was written.
    ensure!(
        state(&with).1.saturating_sub(wal_with) == state(&without).1.saturating_sub(wal_without)
    );
    with.verify()?;
    Ok(())
}

#[test]
fn update_one_maintains_indexes() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 60, true)?;
    let r = run_update(
        &mut db,
        true,
        r#"{"age":3}"#,
        r#"{"$set":{"age":99,"email":"first3"}}"#,
    )?;
    ensure!(r.matched == 1 && r.modified == 1);
    db.verify()?;
    let r = run_update(&mut db, true, r#"{"age":99}"#, r#"{"$set":{"age":99}}"#)?;
    ensure!(r.matched == 1 && r.modified == 0);
    db.verify()?;
    Ok(())
}

#[test]
fn unique_violation_aborts_the_whole_update() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 80, true)?;
    db.engine_mut()
        .pager_mut()
        .set_checkpoint_threshold(u64::MAX);
    let before = snapshot(&db)?;
    let st = state(&db);
    // The first document changes fine, the second one repeats its email.
    let err = run_update(&mut db, false, "{}", r#"{"$set":{"email":"same"}}"#);
    ensure!(matches!(
        err,
        Err(QueryError::Catalog(CatalogError::DuplicateKey))
    ));
    ensure!(state(&db) == st, "page count or wal end changed");
    ensure!(snapshot(&db)? == before, "documents changed");
    db.verify()?;
    // A value already held by another document.
    let err = run_update(&mut db, true, r#"{"n":1}"#, r#"{"$set":{"email":"u2"}}"#);
    ensure!(matches!(
        err,
        Err(QueryError::Catalog(CatalogError::DuplicateKey))
    ));
    ensure!(state(&db) == st && snapshot(&db)? == before);
    db.verify()?;
    Ok(())
}

#[test]
fn delete_many_with_a_filter() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 120, true)?;
    let n = run_delete(&mut db, r#"{"age":{"$lt":3}}"#)?;
    ensure!(n > 0);
    db.verify()?;
    let n2 = run_delete(&mut db, r#"{"city":"c1","age":{"$gte":3}}"#)?;
    ensure!(n2 > 0);
    db.verify()?;
    ensure!(run_delete(&mut db, r#"{"age":1000}"#)? == 0);
    db.verify()?;
    Ok(())
}

#[test]
fn delete_many_with_an_empty_filter() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 120, true)?;
    ensure!(run_delete(&mut db, "{}")? == 120);
    let stats = db.verify()?;
    // Only the catalog entry remains: no documents, no index entries.
    ensure!(stats.entries == 1, "entries {}", stats.entries);
    Ok(())
}

// --- proptest against a model ---

/// `(email, age, city)`.
type Row = (u8, u8, u8);

fn row_json(r: Row) -> String {
    format!(r#"{{"email":"e{}","age":{},"city":"c{}"}}"#, r.0, r.1, r.2)
}

fn scan_rows(db: &Database) -> Result<BTreeMap<u16, Row>> {
    let mut cursor = db.scan(
        "users",
        Bound::Unbounded,
        Bound::Unbounded,
        Direction::Forward,
    )?;
    let mut buf = Vec::new();
    let mut out = BTreeMap::new();
    while let Some(key) = cursor.next_entry(Some(&mut buf))? {
        let hi = *key.first().context("short key")?;
        let lo = *key.get(1).context("short key")?;
        let d = DocumentRef::parse(&buf)?;
        let email = match d.root().get("email") {
            Some(Value::String(s)) => s.trim_start_matches('e').parse::<u8>()?,
            _ => anyhow::bail!("no email"),
        };
        let city = match d.root().get("city") {
            Some(Value::String(s)) => s.trim_start_matches('c').parse::<u8>()?,
            _ => anyhow::bail!("no city"),
        };
        out.insert(
            u16::from_be_bytes([hi, lo]),
            (email, u8::try_from(int(&d, "age")?)?, city),
        );
    }
    Ok(out)
}

fn holds_email(model: &BTreeMap<u16, Row>, email: u8, except: u16) -> bool {
    model.iter().any(|(n, r)| *n != except && r.0 == email)
}

#[derive(Debug, Clone)]
enum Op {
    Insert(u16, Row),
    Replace(u16, Row),
    Delete(u16),
    /// Filter `age == a`, `$inc` age by 1 (no unique effect).
    IncAge(u8),
    /// Filter `city == c`, `$set` age to `a`.
    SetAge(u8, u8),
    /// Filter `age == a`, `$set` email to `e` (may violate the unique index).
    SetEmail(u8, u8),
    /// `delete_many` with `age == a`.
    DeleteAge(u8),
    /// `delete_many` with an empty filter.
    DeleteAll,
}

fn op() -> impl Strategy<Value = Op> {
    let row = (0u8..10, 0u8..4, 0u8..3);
    prop_oneof![
        3 => (0u16..20, row.clone()).prop_map(|(n, r)| Op::Insert(n, r)),
        2 => (0u16..20, row).prop_map(|(n, r)| Op::Replace(n, r)),
        2 => (0u16..20).prop_map(Op::Delete),
        2 => (0u8..4).prop_map(Op::IncAge),
        2 => (0u8..3, 0u8..4).prop_map(|(c, a)| Op::SetAge(c, a)),
        2 => (0u8..4, 0u8..10).prop_map(|(a, e)| Op::SetEmail(a, e)),
        1 => (0u8..4).prop_map(Op::DeleteAge),
        1 => Just(Op::DeleteAll),
    ]
}

fn apply(db: &mut Database, model: &mut BTreeMap<u16, Row>, op: &Op) -> Result<()> {
    match op {
        Op::Insert(n, r) => {
            let got = db.insert("users", id(*n), &doc(id(*n), &row_json(*r))?);
            if model.contains_key(n) {
                ensure!(matches!(got, Err(CatalogError::DuplicateId)), "{got:?}");
            } else if holds_email(model, r.0, *n) {
                ensure!(matches!(got, Err(CatalogError::DuplicateKey)), "{got:?}");
            } else {
                got?;
                model.insert(*n, *r);
            }
        }
        Op::Replace(n, r) => {
            let got = db.replace("users", id(*n), &doc(id(*n), &row_json(*r))?);
            if !model.contains_key(n) {
                ensure!(matches!(got, Err(CatalogError::NotFound)), "{got:?}");
            } else if holds_email(model, r.0, *n) {
                ensure!(matches!(got, Err(CatalogError::DuplicateKey)), "{got:?}");
            } else {
                got?;
                model.insert(*n, *r);
            }
        }
        Op::Delete(n) => {
            ensure!(db.delete("users", id(*n))? == model.remove(n).is_some());
        }
        Op::IncAge(a) => {
            let r = run_update(
                db,
                false,
                &format!(r#"{{"age":{a}}}"#),
                r#"{"$inc":{"age":1}}"#,
            )?;
            let mut hits = 0u64;
            for row in model.values_mut().filter(|r| r.1 == *a) {
                row.1 = row.1.saturating_add(1);
                hits = hits.saturating_add(1);
            }
            ensure!(r.matched == hits && r.modified == hits);
        }
        Op::SetAge(c, a) => {
            let r = run_update(
                db,
                false,
                &format!(r#"{{"city":"c{c}"}}"#),
                &format!(r#"{{"$set":{{"age":{a}}}}}"#),
            )?;
            let (mut matched, mut modified) = (0u64, 0u64);
            for row in model.values_mut().filter(|r| r.2 == *c) {
                matched = matched.saturating_add(1);
                if row.1 != *a {
                    modified = modified.saturating_add(1);
                    row.1 = *a;
                }
            }
            ensure!(r.matched == matched && r.modified == modified);
        }
        Op::SetEmail(a, e) => {
            let got = run_update(
                db,
                false,
                &format!(r#"{{"age":{a}}}"#),
                &format!(r#"{{"$set":{{"email":"e{e}"}}}}"#),
            );
            let changed = model.values().filter(|r| r.1 == *a && r.0 != *e).count();
            let holders = model.values().filter(|r| r.0 == *e).count();
            // Unique is checked after each document: two changed documents
            // collide with each other, one collides with any holder.
            if changed >= 2 || (changed == 1 && holders > 0) {
                ensure!(
                    matches!(got, Err(QueryError::Catalog(CatalogError::DuplicateKey))),
                    "{got:?}"
                );
            } else {
                got?;
                for row in model.values_mut().filter(|r| r.1 == *a) {
                    row.0 = *e;
                }
            }
        }
        Op::DeleteAge(a) => {
            let n = run_delete(db, &format!(r#"{{"age":{a}}}"#))?;
            let before = model.len();
            model.retain(|_, r| r.1 != *a);
            ensure!(n == u64::try_from(before.saturating_sub(model.len()))?);
        }
        Op::DeleteAll => {
            let n = run_delete(db, "{}")?;
            ensure!(n == u64::try_from(model.len())?);
            model.clear();
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn indexes_match_a_model(ops in proptest::collection::vec(op(), 1..40)) {
        let (_dir, path) = temp_db().map_err(|e| TestCaseError::fail(e.to_string()))?;
        let body = || -> Result<()> {
            let mut db = filled(&path, 0, true)?;
            let mut model = BTreeMap::new();
            for op in &ops {
                apply(&mut db, &mut model, op)?;
                db.verify()?;
            }
            ensure!(scan_rows(&db)? == model, "contents differ");
            Ok(())
        };
        body().map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
    }
}
