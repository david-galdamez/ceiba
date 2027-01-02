//! Tests for `Database`, model creation and drop (Phase 6, steps 6–7;
//! ADR 0010).
//! Page size is 512 bytes.

#[path = "support/db.rs"]
mod db;

use anyhow::{Context, ensure};
use ceiba::catalog::{CatalogError, Database};
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid, Value, json};
use ceiba::storage::btree::BTree;
use ceiba::storage::pager::disk::PagerOptions;
use ceiba::storage::pager::types::PageId;
use ceiba::storage::wal::log::SyncMode;
use db::{PAGE_SIZE, new_pager, page_size, temp_db};

fn options() -> anyhow::Result<PagerOptions> {
    Ok(PagerOptions {
        page_size: page_size()?,
    })
}

fn new_db(path: &std::path::Path) -> anyhow::Result<Database> {
    let mut db = Database::create(path, options()?)?;
    db.engine_mut().pager_mut().set_sync_mode(SyncMode::Off);
    Ok(db)
}

/// (name, root, has schema) of every model, in listing order.
fn listing(db: &Database) -> anyhow::Result<Vec<(String, u32, bool)>> {
    let mut out = Vec::new();
    db.models(|name, d| {
        out.push((name.to_string(), d.root.get(), d.schema.is_some()));
        Ok(())
    })?;
    Ok(out)
}

#[test]
fn models_are_listed_in_name_order() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("users", Some(r#"{"required":["name"]}"#))?;
    db.create_model("Accounts", None)?;
    db.create_model("orders", None)?;

    let got = listing(&db)?;
    let names: Vec<&str> = got.iter().map(|(n, _, _)| n.as_str()).collect();
    ensure!(names == ["Accounts", "orders", "users"], "{names:?}");
    let schemas: Vec<bool> = got.iter().map(|(_, _, s)| *s).collect();
    ensure!(schemas == [false, false, true], "{schemas:?}");
    ensure!(got.iter().all(|(_, root, _)| *root > 1), "roots {got:?}");
    db.verify()?;
    Ok(())
}

#[test]
fn failed_creates_leave_no_trace() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("users", None)?;
    let pages = db.engine().pager().page_count();
    let wal = db.engine().pager().wal().end();

    let long = "a".repeat(65);
    let cases: [(&str, Option<&str>); 5] = [
        ("users", None),
        ("1bad", None),
        (&long, None),
        ("fresh", Some(r#"{"bogus":1}"#)),
        ("fresh", Some("{")),
    ];
    for (name, schema) in cases {
        ensure!(db.create_model(name, schema).is_err(), "{name} {schema:?}");
        ensure!(db.engine().pager().page_count() == pages, "pages, {name}");
        ensure!(db.engine().pager().wal().end() == wal, "wal, {name}");
    }
    ensure!(matches!(
        db.create_model("users", None),
        Err(CatalogError::ModelExists)
    ));
    ensure!(matches!(
        db.create_model("1bad", None),
        Err(CatalogError::InvalidName(_))
    ));
    ensure!(
        db.create_model("1bad", None)
            .err()
            .map(|e| e.to_string())
            .as_deref()
            == Some("Invalid name: name must start with an ASCII letter")
    );
    ensure!(matches!(
        db.create_model("fresh", Some(r#"{"bogus":1}"#)),
        Err(CatalogError::InvalidSchema { .. })
    ));
    ensure!(matches!(
        db.create_model("fresh", Some("{")),
        Err(CatalogError::Document(_))
    ));
    ensure!(listing(&db)?.len() == 1);
    db.verify()?;
    Ok(())
}

#[test]
fn models_persist_across_reopen() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let before = {
        let mut db = new_db(&path)?;
        db.create_model("b", Some(r#"{"type":"object"}"#))?;
        db.create_model("a", None)?;
        listing(&db)?
    };
    let db = Database::open(&path)?;
    ensure!(listing(&db)? == before);
    ensure!(before.len() == 2);
    db.verify()?;
    Ok(())
}

#[test]
fn a_file_with_only_the_header_gets_a_catalog_at_page_1() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    drop(new_pager(&path)?);

    let db = Database::open(&path)?;
    ensure!(db.engine().pager().catalog_root() == Some(PageId::new(1)));
    ensure!(db.engine().pager().page_count() == 2);
    ensure!(listing(&db)?.is_empty());
    db.verify()?;
    Ok(())
}

#[test]
fn a_phase_5_file_has_no_catalog() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    {
        let mut pager = new_pager(&path)?;
        let tree = BTree::create(&mut pager)?;
        tree.put(&mut pager, b"k", b"v")?;
    }
    ensure!(matches!(
        Database::open(&path),
        Err(CatalogError::NoCatalog)
    ));
    Ok(())
}

#[test]
fn verify_accounts_for_every_page_after_the_catalog_splits() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    for i in 0..60 {
        let schema = (i % 3 == 0).then_some(r#"{"required":["a","b","c"]}"#);
        db.create_model(&format!("model_{i:03}_{}", "x".repeat(40)), schema)?;
    }
    let stats = db.verify()?;
    ensure!(stats.height >= 2, "catalog did not split: {stats:?}");
    ensure!(listing(&db)?.len() == 60);

    // Grow one model tree through the engine until it splits too.
    let root = listing(&db)?.first().context("no models")?.1;
    let tree = db.engine().open_tree(PageId::new(root))?;
    for i in 0..200 {
        let key = format!("{i:05}").into_bytes();
        let value = vec![0u8; PAGE_SIZE / 8];
        tree.put(db.engine_mut().pager_mut(), &key, &value)?;
    }
    db.verify()?;
    Ok(())
}

/// Fills `root` with `count` entries; every 10th value spills into an
/// overflow chain.
fn fill(db: &mut Database, root: u32, count: usize) -> anyhow::Result<()> {
    let tree = db.engine().open_tree(PageId::new(root))?;
    for i in 0..count {
        let key = format!("{i:05}").into_bytes();
        let len = if i % 10 == 0 {
            PAGE_SIZE * 3
        } else {
            PAGE_SIZE / 8
        };
        tree.put(db.engine_mut().pager_mut(), &key, &vec![7u8; len])?;
    }
    Ok(())
}

fn root_of(db: &Database, name: &str) -> anyhow::Result<u32> {
    listing(db)?
        .into_iter()
        .find(|(n, _, _)| n == name)
        .map(|(_, root, _)| root)
        .context("model not listed")
}

#[test]
fn drop_frees_every_page_of_the_model() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("keep", None)?;
    db.create_model("gone", Some(r#"{"type":"object"}"#))?;
    let keep = root_of(&db, "keep")?;
    let gone = root_of(&db, "gone")?;
    fill(&mut db, keep, 20)?;
    fill(&mut db, gone, 200)?;
    let free_before = db.engine().pager().free_page_count();
    let gone_pages = {
        let tree = db.engine().open_tree(PageId::new(gone))?;
        let stats = ceiba::storage::btree::verify_tree(db.engine().pager(), tree)?;
        ensure!(stats.height >= 2 && stats.overflow_pages > 0, "{stats:?}");
        stats.node_pages + stats.overflow_pages
    };

    db.drop_model("gone")?;

    let freed = db.engine().pager().free_page_count() - free_before;
    ensure!(
        usize::try_from(freed)? == gone_pages,
        "{freed} != {gone_pages}"
    );
    ensure!(listing(&db)? == [("keep".to_string(), keep, false)]);
    db.verify()?;
    Ok(())
}

#[test]
fn failed_drops_leave_no_trace() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("users", None)?;
    let pages = db.engine().pager().page_count();
    let wal = db.engine().pager().wal().end();

    ensure!(matches!(
        db.drop_model("missing"),
        Err(CatalogError::ModelNotFound)
    ));
    ensure!(matches!(
        db.drop_model("1bad"),
        Err(CatalogError::InvalidName(_))
    ));
    ensure!(matches!(
        db.drop_model("Users"),
        Err(CatalogError::ModelNotFound)
    ));
    ensure!(db.engine().pager().page_count() == pages);
    ensure!(db.engine().pager().wal().end() == wal);
    ensure!(listing(&db)?.len() == 1);
    db.verify()?;
    Ok(())
}

#[test]
fn a_dropped_name_can_be_created_again_and_reuses_pages() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("users", None)?;
    let root = root_of(&db, "users")?;
    fill(&mut db, root, 50)?;
    let pages = db.engine().pager().page_count();

    db.drop_model("users")?;
    ensure!(matches!(
        db.drop_model("users"),
        Err(CatalogError::ModelNotFound)
    ));
    // Without a schema: at 512-byte pages a schema descriptor needs an
    // overflow page in the catalog, which would grow the file by itself.
    db.create_model("users", None)?;
    let root = root_of(&db, "users")?;
    fill(&mut db, root, 50)?;

    let now = db.engine().pager().page_count();
    ensure!(
        now == pages,
        "file grew: {pages} -> {now}, free {}",
        db.engine().pager().free_page_count()
    );
    let tree = db.engine().open_tree(PageId::new(root))?;
    let mut value = Vec::new();
    ensure!(tree.get(db.engine().pager(), b"00049", &mut value)?);
    db.verify()?;
    Ok(())
}

#[test]
fn a_drop_persists_across_reopen() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    {
        let mut db = new_db(&path)?;
        db.create_model("a", None)?;
        db.create_model("b", None)?;
        let root = root_of(&db, "a")?;
        fill(&mut db, root, 30)?;
        db.drop_model("a")?;
    }
    let db = Database::open(&path)?;
    let names: Vec<String> = listing(&db)?.into_iter().map(|(n, _, _)| n).collect();
    ensure!(names == ["b"], "{names:?}");
    db.verify()?;
    Ok(())
}

/// The schema of a model as the text of its stored object.
fn schema_text(db: &Database, name: &str) -> anyhow::Result<Option<String>> {
    let mut found = None;
    db.models(|n, d| {
        if n.to_string() == name {
            found = Some(d.schema.map(|s| Value::Object(s).to_string()));
        }
        Ok(())
    })?;
    found.with_context(|| format!("model {name} not listed"))
}

fn doc_bytes(text: &str) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    json::parse(text, &mut out)?;
    Ok(out)
}

#[test]
fn create_model_with_stores_the_same_schema_as_the_json_path() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    let text = r#"{"type":"object","required":["name"],"properties":{"name":{"type":"string"}}}"#;
    let bytes = doc_bytes(text)?;
    let schema = DocumentRef::parse(&bytes)?;

    db.create_model("viajson", Some(text))?;
    db.create_model_with("viadoc", Some(schema.root()))?;
    db.create_model_with("plain", None)?;

    let (a, b) = (schema_text(&db, "viajson")?, schema_text(&db, "viadoc")?);
    ensure!(a.is_some() && a == b, "{a:?} vs {b:?}");
    ensure!(schema_text(&db, "plain")?.is_none());
    db.verify()?;

    // The schema is enforced: a document without `name` is rejected.
    let id = Uuid::now_v7()?;
    let mut bad = Vec::new();
    let mut builder = DocumentBuilder::new(&mut bad);
    builder.key("_id")?;
    builder.uuid(id)?;
    builder.finish()?;
    ensure!(matches!(
        db.insert("viadoc", id, &bad),
        Err(CatalogError::Validation { .. })
    ));
    Ok(())
}

#[test]
fn create_model_with_failures_leave_no_trace() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("users", None)?;
    let pages = db.engine().pager().page_count();
    let wal = db.engine().pager().wal().end();

    let bogus = doc_bytes(r#"{"bogus":1}"#)?;
    let array_root = doc_bytes(r#"{"type":"array"}"#)?;
    let ok = doc_bytes(r#"{"type":"object"}"#)?;
    let long = "a".repeat(65);
    let bogus = DocumentRef::parse(&bogus)?.root();
    let array_root = DocumentRef::parse(&array_root)?.root();
    let ok = DocumentRef::parse(&ok)?.root();

    ensure!(matches!(
        db.create_model_with("fresh", Some(bogus)),
        Err(CatalogError::InvalidSchema { .. })
    ));
    ensure!(matches!(
        db.create_model_with("fresh", Some(array_root)),
        Err(CatalogError::InvalidSchema { .. })
    ));
    ensure!(matches!(
        db.create_model_with("users", Some(ok)),
        Err(CatalogError::ModelExists)
    ));
    ensure!(matches!(
        db.create_model_with("1bad", None),
        Err(CatalogError::InvalidName(_))
    ));
    ensure!(matches!(
        db.create_model_with(&long, None),
        Err(CatalogError::InvalidName(_))
    ));
    ensure!(db.engine().pager().page_count() == pages);
    ensure!(db.engine().pager().wal().end() == wal);
    ensure!(listing(&db)?.len() == 1);
    db.verify()?;
    Ok(())
}

#[test]
fn create_model_with_joins_a_transaction() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    let bytes = doc_bytes(r#"{"type":"object"}"#)?;
    let schema = DocumentRef::parse(&bytes)?.root();

    db.begin()?;
    db.create_model_with("gone", Some(schema))?;
    db.abort()?;
    ensure!(listing(&db)?.is_empty());

    db.begin()?;
    db.create_model_with("kept", Some(schema))?;
    db.commit()?;
    ensure!(listing(&db)?.len() == 1);
    db.verify()?;
    Ok(())
}
