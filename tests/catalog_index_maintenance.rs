//! Tests for index maintenance on insert, replace and delete (Phase 8, step
//! 5; ADR 0014, decision 6). Page size is 512 bytes, so small data splits
//! trees.
//!
//! The query write paths (`update_many`, `delete_many`) are covered in
//! `query_index_maintenance.rs`.

#[path = "support/db.rs"]
mod db;

use std::collections::BTreeMap;

use anyhow::ensure;
use ceiba::catalog::{CatalogError, Database};
use ceiba::document::{DocumentBuilder, Uuid, json};
use db::{new_pager, temp_db};
use proptest::prelude::*;

fn new_db(path: &std::path::Path) -> anyhow::Result<Database> {
    Ok(Database::from_pager(new_pager(path)?)?)
}

fn id(n: u32) -> Uuid {
    let mut bytes = [0u8; 16];
    bytes[..4].copy_from_slice(&n.to_be_bytes());
    Uuid::from_bytes(bytes)
}

fn doc(id: Uuid, json_text: &str) -> anyhow::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut b = DocumentBuilder::new(&mut buf);
    b.key("_id")?;
    b.uuid(id)?;
    json::parse_into(json_text, &mut b)?;
    b.finish()?;
    Ok(buf)
}

fn insert(db: &mut Database, n: u32, json_text: &str) -> Result<(), CatalogError> {
    let key = id(n);
    let bytes = doc(key, json_text).map_err(|_| CatalogError::IdMismatch)?;
    db.insert("users", key, &bytes)
}

fn replace(db: &mut Database, n: u32, json_text: &str) -> Result<(), CatalogError> {
    let key = id(n);
    let bytes = doc(key, json_text).map_err(|_| CatalogError::IdMismatch)?;
    db.replace("users", key, &bytes)
}

/// A database with `users` and three indexes: single, compound, unique.
fn with_indexes(path: &std::path::Path) -> anyhow::Result<Database> {
    let mut db = new_db(path)?;
    db.create_model("users", None)?;
    db.create_index("users", "by_age", &["age"], false)?;
    db.create_index("users", "by_age_city", &["age", "city"], false)?;
    db.create_index("users", "by_email", &["email"], true)?;
    Ok(db)
}

fn user(email: &str, age: u32, city: &str) -> String {
    format!(r#"{{"email":"{email}","age":{age},"city":"{city}"}}"#)
}

const fn state(db: &Database) -> (u32, u64) {
    (
        db.engine().pager().page_count(),
        db.engine().pager().wal().end(),
    )
}

#[test]
fn insert_replace_delete_keep_indexes_equal_to_the_model() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = with_indexes(&path)?;
    for n in 0..120 {
        insert(
            &mut db,
            n,
            &user(&format!("u{n}"), n % 7, &format!("c{}", n % 3)),
        )?;
    }
    db.verify()?;
    for n in (0..120).step_by(2) {
        replace(&mut db, n, &user(&format!("r{n}"), (n + 1) % 7, "x"))?;
    }
    db.verify()?;
    for n in (0..120).step_by(3) {
        ensure!(db.delete("users", id(n))?);
    }
    ensure!(!db.delete("users", id(0))?);
    db.verify()?;
    for n in 0..120 {
        if n % 3 == 0 {
            continue;
        }
        db.delete("users", id(n))?;
    }
    let stats = db.verify()?;
    // Only the catalog entry remains: no documents, no index entries.
    ensure!(stats.entries == 1, "entries {}", stats.entries);
    Ok(())
}

#[test]
fn each_call_is_one_wal_record_and_reopen_persists() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    {
        let mut db = with_indexes(&path)?;
        let (_, wal) = state(&db);
        insert(&mut db, 1, &user("a", 1, "x"))?;
        let (_, after_insert) = state(&db);
        ensure!(after_insert > wal);
        replace(&mut db, 1, &user("b", 2, "y"))?;
        insert(&mut db, 2, &user("c", 3, "z"))?;
        ensure!(db.delete("users", id(2))?);
        db.engine_mut().pager_mut().sync()?;
    }
    let db = Database::open(&path)?;
    db.verify()?;
    let mut out = Vec::new();
    ensure!(db.find("users", id(1), &mut out)?);
    ensure!(!db.find("users", id(2), &mut out)?);
    Ok(())
}

#[test]
fn duplicate_on_insert_keeps_old_state() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = with_indexes(&path)?;
    insert(&mut db, 1, &user("a", 1, "x"))?;
    let before = state(&db);
    ensure!(matches!(
        insert(&mut db, 2, &user("a", 5, "y")),
        Err(CatalogError::DuplicateKey)
    ));
    ensure!(state(&db) == before);
    let mut out = Vec::new();
    ensure!(!db.find("users", id(2), &mut out)?);
    db.verify()?;
    Ok(())
}

#[test]
fn duplicate_on_replace_keeps_old_state() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = with_indexes(&path)?;
    insert(&mut db, 1, &user("a", 1, "x"))?;
    insert(&mut db, 2, &user("b", 2, "y"))?;
    let before = state(&db);
    ensure!(matches!(
        replace(&mut db, 2, &user("a", 9, "z")),
        Err(CatalogError::DuplicateKey)
    ));
    ensure!(state(&db) == before);
    let mut out = Vec::new();
    ensure!(db.find("users", id(2), &mut out)?);
    ensure!(out == doc(id(2), &user("b", 2, "y"))?);
    db.verify()?;
    Ok(())
}

#[test]
fn other_errors_abort_without_trace() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = with_indexes(&path)?;
    insert(&mut db, 1, &user("a", 1, "x"))?;
    let before = state(&db);
    ensure!(matches!(
        insert(&mut db, 1, &user("z", 1, "x")),
        Err(CatalogError::DuplicateId)
    ));
    ensure!(matches!(
        replace(&mut db, 9, &user("z", 1, "x")),
        Err(CatalogError::NotFound)
    ));
    ensure!(matches!(
        insert(&mut db, 2, r#"{"email":"q","age":[1],"city":"x"}"#),
        Err(CatalogError::IndexedArray)
    ));
    ensure!(matches!(
        replace(&mut db, 1, r#"{"email":"q","age":[1],"city":"x"}"#),
        Err(CatalogError::IndexedArray)
    ));
    let big = "k".repeat(600);
    ensure!(matches!(
        insert(&mut db, 3, &user(&big, 1, "x")),
        Err(CatalogError::IndexKeyTooLarge)
    ));
    ensure!(state(&db) == before);
    let mut out = Vec::new();
    ensure!(!db.find("users", id(2), &mut out)?);
    ensure!(!db.find("users", id(3), &mut out)?);
    db.verify()?;
    Ok(())
}

#[test]
fn replace_that_keeps_indexed_fields_does_not_write_index_trees() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = with_indexes(&path)?;
    insert(&mut db, 1, &user("a", 1, "x"))?;

    // Same size document each time; only the extra field or an indexed field
    // changes, so the WAL record size shows how many pages were written.
    let wal = state(&db).1;
    replace(&mut db, 1, r#"{"email":"a","age":1,"city":"x","n":1}"#)?;
    let same_keys = state(&db).1 - wal;

    let wal = state(&db).1;
    replace(&mut db, 1, r#"{"email":"b","age":2,"city":"y","n":1}"#)?;
    let new_keys = state(&db).1 - wal;

    ensure!(
        same_keys < new_keys,
        "unchanged keys wrote {same_keys}, changed keys wrote {new_keys}"
    );
    db.verify()?;
    Ok(())
}

#[test]
fn delete_removes_index_entries() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = with_indexes(&path)?;
    insert(&mut db, 1, &user("a", 1, "x"))?;
    ensure!(db.delete("users", id(1))?);
    // The unique value is free again, so no index entry was left behind.
    insert(&mut db, 2, &user("a", 1, "x"))?;
    db.verify()?;
    Ok(())
}

#[test]
fn models_without_indexes_write_as_before() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("users", None)?;
    insert(&mut db, 1, &user("a", 1, "x"))?;
    replace(&mut db, 1, &user("b", 2, "y"))?;
    ensure!(db.delete("users", id(1))?);
    ensure!(!db.delete("users", id(1))?);
    ensure!(matches!(
        replace(&mut db, 1, &user("b", 2, "y")),
        Err(CatalogError::NotFound)
    ));
    db.verify()?;
    Ok(())
}

#[derive(Debug, Clone)]
enum Op {
    Insert(u32, u32, u32, u32),
    Replace(u32, u32, u32, u32),
    Delete(u32),
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0u32..10, 0u32..6, 0u32..3, 0u32..3).prop_map(|(i, e, a, c)| Op::Insert(i, e, a, c)),
        (0u32..10, 0u32..6, 0u32..3, 0u32..3).prop_map(|(i, e, a, c)| Op::Replace(i, e, a, c)),
        (0u32..10).prop_map(Op::Delete),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn matches_a_btreemap_model(ops in proptest::collection::vec(op_strategy(), 1..60)) {
        let run = || -> anyhow::Result<()> {
            let (_dir, path) = temp_db()?;
            let mut db = with_indexes(&path)?;
            // id -> (email, age, city)
            let mut model: BTreeMap<u32, (u32, u32, u32)> = BTreeMap::new();
            for op in ops {
                match op {
                    Op::Insert(i, e, a, c) | Op::Replace(i, e, a, c) => {
                        let is_insert = matches!(op, Op::Insert(..));
                        let text = user(&format!("e{e}"), a, &format!("c{c}"));
                        let taken = model.iter().any(|(k, v)| v.0 == e && *k != i);
                        let exists = model.contains_key(&i);
                        let got = if is_insert {
                            insert(&mut db, i, &text)
                        } else {
                            replace(&mut db, i, &text)
                        };
                        match (is_insert, exists, taken) {
                            (true, true, _) => ensure!(matches!(got, Err(CatalogError::DuplicateId))),
                            (false, false, _) => ensure!(matches!(got, Err(CatalogError::NotFound))),
                            (_, _, true) => ensure!(matches!(got, Err(CatalogError::DuplicateKey))),
                            _ => {
                                got?;
                                model.insert(i, (e, a, c));
                            }
                        }
                    }
                    Op::Delete(i) => {
                        ensure!(db.delete("users", id(i))? == model.remove(&i).is_some());
                    }
                }
            }
            db.verify()?;
            let mut out = Vec::new();
            for i in 0..10 {
                ensure!(db.find("users", id(i), &mut out)? == model.contains_key(&i));
            }
            Ok(())
        };
        let result = run();
        prop_assert!(result.is_ok(), "{:?}", result.err());
    }
}
