//! Tests for multi-document transactions on `Database` (Phase 9, step 4;
//! ADR 0015). Page size is 512 bytes.

#[path = "support/db.rs"]
mod db;

use std::ops::Bound;
use std::path::Path;

use anyhow::{Result, ensure};
use ceiba::catalog::{CatalogError, Database};
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid, json};
use ceiba::query::exec::{delete_many, update_many};
use ceiba::query::filter::Filter;
use ceiba::query::update::Update;
use ceiba::query::{QueryError, parse_json};
use ceiba::storage::btree::error::BTreeError;
use ceiba::storage::engine::{Direction, EngineCursor};
use ceiba::storage::pager::error::PagerError;
use db::{new_pager, temp_db};

const fn id(n: u8) -> Uuid {
    Uuid::from_bytes([n; 16])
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

fn new_db(path: &Path) -> Result<Database> {
    Ok(Database::from_pager(new_pager(path)?)?)
}

/// Every `(key, document)` of `model`, in `_id` order.
fn dump(db: &Database, model: &str) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut cursor = db.scan(
        model,
        Bound::Unbounded,
        Bound::Unbounded,
        Direction::Forward,
    )?;
    let mut buf = Vec::new();
    let mut out = Vec::new();
    while let Some(key) = cursor.next_entry(Some(&mut buf))? {
        out.push((key.to_vec(), buf.clone()));
    }
    Ok(out)
}

fn model_names(db: &Database) -> Result<Vec<String>> {
    let mut names = Vec::new();
    db.models(|name, _| {
        names.push(name.to_string());
        Ok(())
    })?;
    Ok(names)
}

/// Model names, page count and verify stats: the state an abort must restore.
fn fingerprint(db: &Database) -> Result<String> {
    Ok(format!(
        "{:?} pages={} free={} {:?}",
        model_names(db)?,
        db.engine().pager().page_count(),
        db.engine().pager().free_page_count(),
        db.verify()?
    ))
}

fn with_json<R>(
    filter: &str,
    update: Option<&str>,
    f: impl FnOnce(&Filter<'_>, Option<&Update<'_>>) -> Result<R, QueryError>,
) -> Result<R, QueryError> {
    let (mut fb, mut ub) = (Vec::new(), Vec::new());
    parse_json(filter, &mut fb)?;
    let fd = DocumentRef::parse(&fb)?;
    let filter = Filter::new(fd.root())?;
    match update {
        Some(text) => {
            parse_json(text, &mut ub)?;
            let ud = DocumentRef::parse(&ub)?;
            f(&filter, Some(&Update::new(ud.root())?))
        }
        None => f(&filter, None),
    }
}

fn seed(db: &mut Database) -> Result<()> {
    db.create_model("a", None)?;
    db.create_model("b", None)?;
    for n in 1..=20 {
        db.insert("a", id(n), &doc(id(n), &format!(r#"{{"n":{n}}}"#))?)?;
    }
    Ok(())
}

/// Inserts into two models, `update_many`, then `delete_many`.
fn workload(db: &mut Database) -> Result<(), QueryError> {
    for n in 30..=60 {
        let d = doc(
            id(n),
            &format!(r#"{{"n":{n},"pad":"{}"}}"#, "p".repeat(200)),
        )
        .map_err(|_| QueryError::Catalog(CatalogError::NotFound))?;
        db.insert("a", id(n), &d)?;
        db.insert("b", id(n), &d)?;
    }
    with_json(
        r#"{"n":{"$lt":10}}"#,
        Some(r#"{"$set":{"seen":true}}"#),
        |f, u| {
            let u = u.ok_or(QueryError::Catalog(CatalogError::NotFound))?;
            update_many(db, "a", f, u)
        },
    )?;
    with_json(r#"{"n":{"$gte":50}}"#, None, |f, _| delete_many(db, "b", f))?;
    Ok(())
}

#[test]
fn committed_transaction_survives_reopen() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    seed(&mut db)?;
    db.begin()?;
    ensure!(db.in_transaction());
    workload(&mut db)?;
    db.commit()?;
    ensure!(!db.in_transaction());
    let (a, b) = (dump(&db, "a")?, dump(&db, "b")?);
    ensure!(a.len() == 51 && b.len() == 20, "{} {}", a.len(), b.len());
    db.verify()?;
    drop(db);

    let db = Database::open(&path)?;
    ensure!(dump(&db, "a")? == a && dump(&db, "b")? == b);
    db.verify()?;
    Ok(())
}

#[test]
fn aborted_transaction_restores_everything() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    seed(&mut db)?;
    let (a, b, fp) = (dump(&db, "a")?, dump(&db, "b")?, fingerprint(&db)?);

    db.begin()?;
    workload(&mut db)?;
    ensure!(dump(&db, "a")? != a, "the transaction sees its own writes");
    db.abort()?;

    ensure!(!db.in_transaction());
    ensure!(dump(&db, "a")? == a && dump(&db, "b")? == b);
    ensure!(fingerprint(&db)? == fp);
    Ok(())
}

fn unique_db(path: &Path) -> Result<Database> {
    let mut db = new_db(path)?;
    db.create_model("u", None)?;
    db.create_index("u", "by_email", &["email"], true)?;
    db.insert("u", id(1), &doc(id(1), r#"{"email":"a"}"#)?)?;
    Ok(db)
}

#[test]
fn duplicate_key_dooms_the_transaction() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = unique_db(&path)?;
    let (before, fp) = (dump(&db, "u")?, fingerprint(&db)?);

    db.begin()?;
    db.insert("u", id(2), &doc(id(2), r#"{"email":"b"}"#)?)?;
    ensure!(matches!(
        db.insert("u", id(3), &doc(id(3), r#"{"email":"a"}"#)?),
        Err(CatalogError::DuplicateKey)
    ));
    // The catalog read fails inside the tree, so the pager error arrives
    // wrapped as `Engine(BTreeError::Pager(..))`.
    let mut out = Vec::new();
    ensure!(matches!(
        db.find("u", id(2), &mut out),
        Err(CatalogError::Engine(BTreeError::Pager(
            PagerError::TransactionAborted
        )))
    ));
    db.abort()?;

    ensure!(dump(&db, "u")? == before);
    ensure!(fingerprint(&db)? == fp);
    Ok(())
}

#[test]
fn doomed_commit_closes_as_abort() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = unique_db(&path)?;
    let before = dump(&db, "u")?;
    db.begin()?;
    db.insert("u", id(2), &doc(id(2), r#"{"email":"b"}"#)?)?;
    ensure!(
        db.insert("u", id(3), &doc(id(3), r#"{"email":"a"}"#)?)
            .is_err()
    );
    ensure!(matches!(
        db.commit(),
        Err(CatalogError::Pager(PagerError::TransactionAborted))
    ));
    ensure!(!db.in_transaction());
    ensure!(dump(&db, "u")? == before);
    db.verify()?;
    Ok(())
}

#[test]
fn validation_error_keeps_the_transaction_usable() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model(
        "v",
        Some(r#"{"required":["name"],"properties":{"name":{"type":"string"}}}"#),
    )?;
    db.begin()?;
    db.insert("v", id(1), &doc(id(1), r#"{"name":"ann"}"#)?)?;
    ensure!(matches!(
        db.insert("v", id(2), &doc(id(2), r#"{"name":5}"#)?),
        Err(CatalogError::Validation { .. })
    ));
    ensure!(db.in_transaction());
    db.insert("v", id(3), &doc(id(3), r#"{"name":"bob"}"#)?)?;
    db.commit()?;
    ensure!(dump(&db, "v")?.len() == 2);
    db.verify()?;
    Ok(())
}

#[test]
fn unique_check_sees_an_earlier_statement_of_the_same_transaction() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("u", None)?;
    db.create_index("u", "by_email", &["email"], true)?;
    db.begin()?;
    db.insert("u", id(1), &doc(id(1), r#"{"email":"a"}"#)?)?;
    ensure!(matches!(
        db.insert("u", id(2), &doc(id(2), r#"{"email":"a"}"#)?),
        Err(CatalogError::DuplicateKey)
    ));
    db.abort()?;
    ensure!(dump(&db, "u")?.is_empty());
    Ok(())
}

#[test]
fn aborted_ddl_leaves_no_model_and_no_leaked_pages() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    seed(&mut db)?;
    let fp = fingerprint(&db)?;

    db.begin()?;
    db.create_model("tmp", None)?;
    for n in 1..=40 {
        let d = doc(
            id(n),
            &format!(r#"{{"k":{n},"pad":"{}"}}"#, "x".repeat(150)),
        )?;
        db.insert("tmp", id(n), &d)?;
    }
    db.create_index("tmp", "by_k", &["k"], false)?;
    db.drop_model("b")?;
    db.abort()?;

    ensure!(model_names(&db)? == ["a", "b"]);
    ensure!(fingerprint(&db)? == fp);
    ensure!(matches!(
        db.find("tmp", id(1), &mut Vec::new()),
        Err(CatalogError::ModelNotFound)
    ));
    Ok(())
}

#[test]
fn transaction_closure_commits_on_ok_and_aborts_on_err() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    seed(&mut db)?;

    let n = db.transaction(|db| -> Result<usize, CatalogError> {
        db.insert(
            "b",
            id(1),
            &doc(id(1), r#"{"x":1}"#).map_err(|_| CatalogError::NotFound)?,
        )?;
        Ok(7)
    })?;
    ensure!(n == 7 && !db.in_transaction());
    ensure!(dump(&db, "b")?.len() == 1);
    let fp = fingerprint(&db)?;

    let err = db.transaction(|db| -> Result<(), CatalogError> {
        db.insert(
            "b",
            id(2),
            &doc(id(2), r#"{"x":2}"#).map_err(|_| CatalogError::NotFound)?,
        )?;
        Err(CatalogError::IdMismatch)
    });
    ensure!(matches!(err, Err(CatalogError::IdMismatch)));
    ensure!(!db.in_transaction());
    ensure!(dump(&db, "b")?.len() == 1);
    ensure!(fingerprint(&db)? == fp);
    Ok(())
}

#[test]
fn database_is_send() {
    fn assert_send<T: Send>() {}
    assert_send::<Database>();
}
