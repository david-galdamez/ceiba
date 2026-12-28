//! Tests for documents in models (Phase 6, step 8; ADR 0010, ADR 0011).
//! Page size is 512 bytes.

#[path = "support/db.rs"]
mod db;

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::ops::Bound;

use anyhow::{Context, ensure};
use ceiba::catalog::{CatalogError, Database};
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid, Value, json};
use ceiba::storage::engine::{Direction, EngineCursor};
use db::{new_pager, temp_db};
use proptest::prelude::*;

fn new_db(path: &std::path::Path) -> anyhow::Result<Database> {
    Ok(Database::from_pager(new_pager(path)?)?)
}

const fn id(n: u8) -> Uuid {
    Uuid::from_bytes([n; 16])
}

/// A document `{"_id": id, ...fields of json}` as bytes.
fn doc(id: Uuid, json_text: &str) -> anyhow::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut b = DocumentBuilder::new(&mut buf);
    b.key("_id")?;
    b.uuid(id)?;
    json::parse_into(json_text, &mut b)?;
    b.finish()?;
    Ok(buf)
}

fn found(db: &Database, model: &str, id: Uuid) -> anyhow::Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    Ok(db.find(model, id, &mut out)?.then_some(out))
}

fn root_of(db: &Database, model: &str) -> anyhow::Result<u32> {
    let mut root = None;
    db.models(|name, d| {
        if name.to_string() == model {
            root = Some(d.root.get());
        }
        Ok(())
    })?;
    root.context("model not listed")
}

const SCHEMA: &str = r#"{
    "required": ["name"],
    "properties": {
        "name": {"type": "string"},
        "address": {
            "type": "object",
            "required": ["city"],
            "properties": {"city": {"type": "string"}},
            "additionalProperties": false
        },
        "tags": {"type": "array", "items": {"type": "int64"}}
    }
}"#;

#[test]
fn rejected_document_leaves_no_trace() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("users", Some(SCHEMA))?;
    db.insert("users", id(1), &doc(id(1), r#"{"name":"ann"}"#)?)?;
    let pages = db.engine().pager().page_count();
    let wal = db.engine().pager().wal().end();

    let bad = doc(id(2), r#"{"name":5}"#)?;
    ensure!(matches!(
        db.insert("users", id(2), &bad),
        Err(CatalogError::Validation { .. })
    ));
    // A rejected replace keeps the old value.
    ensure!(matches!(
        db.replace("users", id(1), &doc(id(1), r#"{"name":5}"#)?),
        Err(CatalogError::Validation { .. })
    ));
    ensure!(matches!(
        db.insert("nope", id(2), &bad),
        Err(CatalogError::ModelNotFound)
    ));
    ensure!(matches!(
        db.insert("users", id(2), b"junk"),
        Err(CatalogError::Document(_))
    ));
    ensure!(db.engine().pager().page_count() == pages, "pages");
    ensure!(db.engine().pager().wal().end() == wal, "wal");
    ensure!(found(&db, "users", id(2))?.is_none());
    let old = found(&db, "users", id(1))?.context("lost")?;
    ensure!(old == doc(id(1), r#"{"name":"ann"}"#)?);
    db.verify()?;
    Ok(())
}

#[test]
fn nested_schema_rules() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("users", Some(SCHEMA))?;
    let good = doc(
        id(1),
        r#"{"name":"a","address":{"city":"x"},"tags":[1,2,3]}"#,
    )?;
    db.insert("users", id(1), &good)?;

    let cases = [
        (r#"{"name":"a","address":{}}"#, "address.city"),
        (
            r#"{"name":"a","address":{"city":"x","zip":1}}"#,
            "address.zip",
        ),
        (r#"{"name":"a","address":{"city":3}}"#, "address.city"),
        (r#"{"name":"a","tags":[1,"two"]}"#, "tags.1"),
        (r#"{"tags":[]}"#, "name"),
    ];
    for (text, want) in cases {
        match db.insert("users", id(9), &doc(id(9), text)?) {
            Err(CatalogError::Validation { path, .. }) => {
                ensure!(path == want, "{text}: path '{path}'");
            }
            other => anyhow::bail!("{text}: {other:?}"),
        }
    }
    Ok(())
}

#[test]
fn replace_keeps_id_and_missing_is_not_found() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("users", None)?;
    db.insert("users", id(1), &doc(id(1), r#"{"v":1}"#)?)?;
    db.replace("users", id(1), &doc(id(1), r#"{"v":2}"#)?)?;

    let bytes = found(&db, "users", id(1))?.context("missing")?;
    let parsed = DocumentRef::parse(&bytes)?;
    ensure!(parsed.id() == Some(id(1)));
    ensure!(matches!(parsed.root().get("v"), Some(Value::Int64(2))));

    let pages = db.engine().pager().page_count();
    let wal = db.engine().pager().wal().end();
    ensure!(matches!(
        db.replace("users", id(2), &doc(id(2), r#"{"v":1}"#)?),
        Err(CatalogError::NotFound)
    ));
    ensure!(db.engine().pager().page_count() == pages);
    ensure!(db.engine().pager().wal().end() == wal);
    ensure!(found(&db, "users", id(2))?.is_none());

    ensure!(db.delete("users", id(1))?);
    ensure!(!db.delete("users", id(1))?);
    ensure!(found(&db, "users", id(1))?.is_none());
    Ok(())
}

#[test]
fn id_mismatch_is_rejected() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("users", None)?;
    let wal = db.engine().pager().wal().end();

    // The document says id 1, the key says id 2.
    let crafted = doc(id(1), r#"{"v":1}"#)?;
    ensure!(matches!(
        db.insert("users", id(2), &crafted),
        Err(CatalogError::IdMismatch)
    ));
    ensure!(matches!(
        db.replace("users", id(2), &crafted),
        Err(CatalogError::IdMismatch)
    ));
    // No `_id`, and a `_id` that is not a uuid.
    let mut no_id = Vec::new();
    let mut b = DocumentBuilder::new(&mut no_id);
    json::parse_into(r#"{"v":1}"#, &mut b)?;
    b.finish()?;
    ensure!(matches!(
        db.insert("users", id(1), &no_id),
        Err(CatalogError::IdMismatch)
    ));
    let mut str_id = Vec::new();
    let mut b = DocumentBuilder::new(&mut str_id);
    json::parse_into(r#"{"_id":"x"}"#, &mut b)?;
    b.finish()?;
    ensure!(matches!(
        db.insert("users", id(1), &str_id),
        Err(CatalogError::IdMismatch)
    ));
    ensure!(db.engine().pager().wal().end() == wal);
    Ok(())
}

#[test]
fn duplicate_id_aborts_and_restores_the_old_value() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("users", None)?;
    let first = doc(id(1), r#"{"v":1}"#)?;
    db.insert("users", id(1), &first)?;
    let pages = db.engine().pager().page_count();
    let wal = db.engine().pager().wal().end();

    ensure!(matches!(
        db.insert("users", id(1), &doc(id(1), r#"{"v":2}"#)?),
        Err(CatalogError::DuplicateId)
    ));
    ensure!(found(&db, "users", id(1))?.as_deref() == Some(first.as_slice()));
    ensure!(db.engine().pager().page_count() == pages);
    ensure!(db.engine().pager().wal().end() == wal);
    db.verify()?;
    Ok(())
}

#[test]
fn models_are_isolated() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("a", None)?;
    db.create_model("b", Some(r#"{"required":["x"]}"#))?;
    db.insert("a", id(1), &doc(id(1), r#"{"v":1}"#)?)?;
    ensure!(found(&db, "b", id(1))?.is_none());
    // The same id lives in both; `b` has a schema, `a` does not.
    db.insert("b", id(1), &doc(id(1), r#"{"x":1}"#)?)?;
    ensure!(db.insert("b", id(2), &doc(id(2), r#"{"v":1}"#)?).is_err());
    db.insert("a", id(2), &doc(id(2), r#"{"v":1}"#)?)?;
    ensure!(db.delete("a", id(1))?);
    ensure!(found(&db, "b", id(1))?.is_some());

    let mut count = 0;
    let mut cursor = db.scan("a", Bound::Unbounded, Bound::Unbounded, Direction::Forward)?;
    while cursor.next_entry(None)?.is_some() {
        count += 1;
    }
    ensure!(count == 1, "count {count}");
    db.verify()?;
    Ok(())
}

#[test]
fn root_is_stable_across_splits_and_reopen() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("a", None)?;
    db.create_model("b", None)?;
    let root_a = root_of(&db, "a")?;
    let root_b = root_of(&db, "b")?;
    let pad = "x".repeat(60);
    for n in 0..=255u8 {
        db.insert("a", id(n), &doc(id(n), &format!(r#"{{"pad":"{pad}"}}"#))?)?;
    }
    ensure!(db.engine().pager().page_count() > 10, "no split happened");
    ensure!(root_of(&db, "a")? == root_a);
    ensure!(root_of(&db, "b")? == root_b);
    db.verify()?;
    drop(db);

    let db = Database::open(&path)?;
    ensure!(root_of(&db, "a")? == root_a);
    for n in 0..=255u8 {
        ensure!(found(&db, "a", id(n))?.is_some(), "doc {n}");
    }
    db.verify()?;
    Ok(())
}

#[derive(Debug, Clone)]
enum Op {
    Insert(usize, u8, i64),
    Replace(usize, u8, i64),
    Delete(usize, u8),
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    let op = prop_oneof![
        (0..2usize, 0..12u8, any::<i64>()).prop_map(|(m, i, v)| Op::Insert(m, i, v)),
        (0..2usize, 0..12u8, any::<i64>()).prop_map(|(m, i, v)| Op::Replace(m, i, v)),
        (0..2usize, 0..12u8).prop_map(|(m, i)| Op::Delete(m, i)),
    ];
    prop::collection::vec(op, 0..60)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn matches_a_btreemap(ops in ops()) {
        let run = || -> anyhow::Result<()> {
            let (_dir, path) = temp_db()?;
            let mut db = new_db(&path)?;
            let names = ["a", "b"];
            let name_of = |m: usize| names.get(m).copied().context("model index");
            for name in names {
                db.create_model(name, None)?;
            }
            let mut model: BTreeMap<(usize, u8), i64> = BTreeMap::new();
            for op in ops {
                match op {
                    Op::Insert(m, i, v) => {
                        let d = doc(id(i), &format!(r#"{{"v":{v}}}"#))?;
                        let got = db.insert(name_of(m)?, id(i), &d);
                        if let Entry::Vacant(e) = model.entry((m, i)) {
                            got?;
                            e.insert(v);
                        } else {
                            ensure!(matches!(got, Err(CatalogError::DuplicateId)));
                        }
                    }
                    Op::Replace(m, i, v) => {
                        let d = doc(id(i), &format!(r#"{{"v":{v}}}"#))?;
                        let got = db.replace(name_of(m)?, id(i), &d);
                        if let Entry::Occupied(mut e) = model.entry((m, i)) {
                            got?;
                            e.insert(v);
                        } else {
                            ensure!(matches!(got, Err(CatalogError::NotFound)));
                        }
                    }
                    Op::Delete(m, i) => {
                        ensure!(db.delete(name_of(m)?, id(i))? == model.remove(&(m, i)).is_some());
                    }
                }
            }
            for (m, name) in names.iter().enumerate() {
                for i in 0..12u8 {
                    let got = found(&db, name, id(i))?;
                    match (model.get(&(m, i)), got) {
                        (None, None) => {}
                        (Some(v), Some(bytes)) => {
                            let parsed = DocumentRef::parse(&bytes)?;
                            ensure!(matches!(parsed.root().get("v"), Some(Value::Int64(x)) if x == *v));
                        }
                        (want, got) => anyhow::bail!("{m}/{i}: {want:?} vs {got:?}"),
                    }
                }
            }
            db.verify()?;
            Ok(())
        };
        run().map_err(|e| TestCaseError::fail(format!("{e:#}")))?;
    }
}
