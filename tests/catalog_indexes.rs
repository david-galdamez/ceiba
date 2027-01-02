//! Tests for creating, dropping and verifying indexes (Phase 8, step 4;
//! ADR 0014). Page size is 512 bytes, so small data splits trees.
//!
//! These tests insert every document before creating the index, so the
//! backfill is what fills it. Maintenance on insert, replace and delete is in
//! `catalog_index_maintenance.rs`.

#[path = "support/db.rs"]
mod db;

use std::ops::Bound;

use anyhow::{Context, ensure};
use ceiba::catalog::{CatalogError, Database};
use ceiba::document::{DocumentBuilder, Uuid, json};
use ceiba::storage::engine::{Direction, EngineCursor, StorageEngine};
use db::{new_pager, temp_db};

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

fn insert(db: &mut Database, n: u32, json_text: &str) -> anyhow::Result<()> {
    let key = id(n);
    db.insert("users", key, &doc(key, json_text)?)?;
    Ok(())
}

/// A database with `count` users, ages cycling over 7 values.
fn filled(path: &std::path::Path, count: u32) -> anyhow::Result<Database> {
    let mut db = new_db(path)?;
    db.create_model("users", None)?;
    for n in 0..count {
        let age = n % 7;
        insert(
            &mut db,
            n,
            &format!(
                r#"{{"email":"user{n}@example.com","age":{age},"city":"c{}"}}"#,
                n % 3
            ),
        )?;
    }
    Ok(db)
}

/// (name, unique, fields joined by ',', root) of each index of `users`.
fn listing(db: &Database) -> anyhow::Result<Vec<(String, bool, String, u32)>> {
    let mut out = Vec::new();
    db.indexes("users", |ix| {
        let fields: Vec<&str> = ix.fields().collect();
        out.push((
            ix.name().to_owned(),
            ix.unique(),
            fields.join(","),
            ix.root().get(),
        ));
        Ok(())
    })?;
    Ok(out)
}

const fn pages(db: &Database) -> (u32, u64) {
    (
        db.engine().pager().page_count(),
        db.engine().pager().wal().end(),
    )
}

#[test]
fn backfill_over_many_documents_verifies() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 150)?;
    db.create_index("users", "by_email", &["email"], true)?;
    db.create_index("users", "by_age_city", &["age", "city"], false)?;

    let got = listing(&db)?;
    ensure!(got.len() == 2, "{got:?}");
    ensure!(
        got.first().map(|g| (g.0.as_str(), g.1, g.2.as_str())) == Some(("by_email", true, "email"))
    );
    ensure!(
        got.get(1).map(|g| (g.0.as_str(), g.1, g.2.as_str()))
            == Some(("by_age_city", false, "age,city"))
    );
    let stats = db.verify()?;
    ensure!(stats.height >= 2, "{stats:?}");
    // 1 catalog entry + 150 documents + 2 * 150 index entries.
    ensure!(stats.entries == 1 + 150 * 3, "{stats:?}");
    Ok(())
}

#[test]
fn missing_fields_are_indexed_as_null_and_nested_paths_work() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("users", None)?;
    insert(&mut db, 1, r#"{"a":{"b":1}}"#)?;
    insert(&mut db, 2, r#"{"a":5}"#)?;
    insert(&mut db, 3, r"{}")?;
    db.create_index("users", "by_ab", &["a.b"], false)?;
    db.verify()?;
    // Unique: two documents without the field both count as null.
    ensure!(matches!(
        db.create_index("users", "u_ab", &["a.b"], true),
        Err(CatalogError::DuplicateKey)
    ));
    Ok(())
}

#[test]
fn duplicate_during_backfill_aborts_everything() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 100)?;
    insert(
        &mut db,
        1000,
        r#"{"email":"user5@example.com","age":1,"city":"x"}"#,
    )?;
    db.create_index("users", "keep", &["city"], false)?;
    let before = pages(&db);
    let listed = listing(&db)?;

    ensure!(matches!(
        db.create_index("users", "by_email", &["email"], true),
        Err(CatalogError::DuplicateKey)
    ));
    ensure!(pages(&db) == before, "page count or WAL end changed");
    ensure!(listing(&db)? == listed);
    db.verify()?;

    // The same name is free to use again.
    db.create_index("users", "by_email", &["email"], false)?;
    db.verify()?;
    Ok(())
}

#[test]
fn array_during_backfill_aborts_everything() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 100)?;
    insert(&mut db, 1000, r#"{"email":"x","age":[1,2],"city":"x"}"#)?;
    let before = pages(&db);

    ensure!(matches!(
        db.create_index("users", "by_age", &["age"], false),
        Err(CatalogError::IndexedArray)
    ));
    ensure!(pages(&db) == before, "page count or WAL end changed");
    ensure!(listing(&db)?.is_empty());
    db.verify()?;
    Ok(())
}

#[test]
fn key_too_large_aborts_everything() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 20)?;
    insert(
        &mut db,
        1000,
        &format!(r#"{{"email":"{}"}}"#, "x".repeat(300)),
    )?;
    let before = pages(&db);
    ensure!(matches!(
        db.create_index("users", "by_email", &["email"], false),
        Err(CatalogError::IndexKeyTooLarge)
    ));
    ensure!(pages(&db) == before);
    db.verify()?;
    Ok(())
}

#[test]
fn rejected_requests_leave_no_trace() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 30)?;
    db.create_index("users", "by_age", &["age"], false)?;
    let before = pages(&db);

    ensure!(matches!(
        db.create_index("users", "by_age", &["city"], false),
        Err(CatalogError::IndexExists)
    ));
    ensure!(matches!(
        db.create_index("nope", "i", &["city"], false),
        Err(CatalogError::ModelNotFound)
    ));
    ensure!(matches!(
        db.create_index("users", "i", &["_id"], false),
        Err(CatalogError::InvalidIndex(_))
    ));
    ensure!(matches!(
        db.create_index("users", "1bad", &["city"], false),
        Err(CatalogError::InvalidName(_))
    ));
    ensure!(
        db.create_index("users", "1bad", &["city"], false)
            .err()
            .map(|e| e.to_string())
            .as_deref()
            == Some("Invalid name: name must start with an ASCII letter")
    );
    ensure!(matches!(
        db.drop_index("users", "nope"),
        Err(CatalogError::IndexNotFound)
    ));
    ensure!(matches!(
        db.drop_index("nope", "by_age"),
        Err(CatalogError::ModelNotFound)
    ));
    ensure!(pages(&db) == before);
    db.verify()?;
    Ok(())
}

#[test]
fn at_most_sixteen_indexes() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 5)?;
    for i in 0..16 {
        db.create_index("users", &format!("i{i}"), &["age"], false)?;
    }
    let before = pages(&db);
    ensure!(matches!(
        db.create_index("users", "i16", &["age"], false),
        Err(CatalogError::InvalidIndex(_))
    ));
    ensure!(pages(&db) == before);
    db.verify()?;
    Ok(())
}

#[test]
fn drop_index_frees_all_its_pages() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 150)?;
    db.create_index("users", "keep", &["city"], false)?;
    let pages_before = db.engine().pager().page_count();
    let free_before = db.engine().pager().free_page_count();

    db.create_index("users", "gone", &["email"], true)?;
    let grown = db.engine().pager().page_count() - pages_before;
    ensure!(grown > 3, "index too small to split: {grown}");
    db.drop_index("users", "gone")?;

    ensure!(db.engine().pager().free_page_count() == free_before + grown);
    let got = listing(&db)?;
    ensure!(got.len() == 1 && got.first().map(|g| g.0.as_str()) == Some("keep"));
    db.verify()?;

    db.drop_index("users", "keep")?;
    ensure!(listing(&db)?.is_empty());
    db.verify()?;
    Ok(())
}

#[test]
fn drop_model_frees_its_index_trees() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("other", None)?;
    let base_pages = db.engine().pager().page_count();
    let mut db = {
        db.create_model("users", None)?;
        for n in 0..150 {
            insert(
                &mut db,
                n,
                &format!(r#"{{"email":"user{n}@x.com","age":{}}}"#, n % 7),
            )?;
        }
        db.create_index("users", "by_email", &["email"], true)?;
        db.create_index("users", "by_age", &["age"], false)?;
        db
    };
    let total = db.engine().pager().page_count();
    ensure!(total > base_pages + 5);

    db.drop_model("users")?;
    let free = db.engine().pager().free_page_count();
    ensure!(
        free + base_pages == total,
        "free {free}, base {base_pages}, total {total}"
    );
    db.verify()?;
    Ok(())
}

#[test]
fn indexes_persist_across_reopen() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let before = {
        let mut db = filled(&path, 80)?;
        db.create_index("users", "by_email", &["email"], true)?;
        db.create_index("users", "by_age_city", &["age", "city"], false)?;
        listing(&db)?
    };
    let db = Database::open(&path)?;
    ensure!(listing(&db)? == before);
    ensure!(before.len() == 2);
    db.verify()?;
    Ok(())
}

#[test]
fn verify_detects_a_missing_index_entry() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 60)?;
    db.create_index("users", "by_age", &["age"], false)?;
    db.verify()?;

    let root = listing(&db)?.first().context("no index")?.3;
    let tree = db
        .engine()
        .open_tree(ceiba::storage::pager::types::PageId::new(root))?;
    let key = {
        let mut cursor =
            db.engine()
                .scan(tree, Bound::Unbounded, Bound::Unbounded, Direction::Forward)?;
        cursor.next_entry(None)?.context("empty index")?.to_vec()
    };
    ensure!(tree.delete(db.engine_mut().pager_mut(), &key)?);

    ensure!(matches!(db.verify(), Err(CatalogError::CorruptCatalog(_))));
    Ok(())
}

#[test]
fn verify_detects_an_extra_index_entry() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = filled(&path, 60)?;
    db.create_index("users", "by_age", &["age"], false)?;
    let root = listing(&db)?.first().context("no index")?.3;
    let tree = db
        .engine()
        .open_tree(ceiba::storage::pager::types::PageId::new(root))?;
    tree.put(db.engine_mut().pager_mut(), &[0xFF; 20], &[])?;
    ensure!(matches!(db.verify(), Err(CatalogError::CorruptCatalog(_))));
    Ok(())
}
