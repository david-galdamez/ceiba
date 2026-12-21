//! Tests for the catalog and query read paths over a snapshot (phase 12, step
//! 7; ADR 0019). A snapshot sees the database as of its LSN: models, indexes
//! and documents committed later are not seen, and what the writer drops or
//! changes later is still seen. Page size is 512 bytes.

#[path = "support/db.rs"]
mod db;

use std::ops::ControlFlow;

use anyhow::{Result, ensure};
use db::{new_pager, temp_db};
use storage_engine_rs::catalog::{CatalogError, Database, ReadSource};
use storage_engine_rs::document::{DocumentBuilder, DocumentRef, Uuid, Value, json};
use storage_engine_rs::query::exec::{FindOptions, count, explain, find};
use storage_engine_rs::query::filter::Filter;
use storage_engine_rs::query::pipeline::Pipeline;
use storage_engine_rs::query::{aggregate, explain_aggregate, parse_json, parse_pipeline};

const fn id(n: u8) -> Uuid {
    Uuid::from_bytes([n; 16])
}

fn doc_json(n: u8, x: i64) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut b = DocumentBuilder::new(&mut buf);
    b.key("_id")?;
    b.uuid(id(n))?;
    json::parse_into(&format!(r#"{{"x":{x}}}"#), &mut b)?;
    b.finish()?;
    Ok(buf)
}

/// A database with model `m` holding documents 1..=3, with `x` = `n`.
fn filled(path: &std::path::Path) -> Result<Database> {
    let mut db = Database::from_pager(new_pager(path)?)?;
    db.create_model("m", None)?;
    for n in 1..=3 {
        db.insert("m", id(n), &doc_json(n, i64::from(n))?)?;
    }
    Ok(db)
}

/// The first byte of the `_id` of each document of `model` matching `filter`.
fn find_ids(src: &impl ReadSource, model: &str, filter: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    parse_json(filter, &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let f = Filter::new(d.root())?;
    let mut out = Vec::new();
    find(src, model, &f, FindOptions::default(), |doc| {
        out.push(doc.id().map_or(0, |u| u.as_bytes()[0]));
        Ok(ControlFlow::Continue(()))
    })?;
    out.sort_unstable();
    Ok(out)
}

fn count_where(src: &impl ReadSource, model: &str, filter: &str) -> Result<u64> {
    let mut bytes = Vec::new();
    parse_json(filter, &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    Ok(count(src, model, &Filter::new(d.root())?)?)
}

fn explain_text(src: &impl ReadSource, model: &str, filter: &str) -> Result<String> {
    let mut bytes = Vec::new();
    parse_json(filter, &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    Ok(explain(src, model, &Filter::new(d.root())?, |p| {
        p.to_string()
    })?)
}

/// Runs `text` on `model` and returns the `x` or `n` int fields of the output
/// documents, as `(x, n)` pairs (0 when absent), sorted.
fn aggregate_rows(src: &impl ReadSource, model: &str, text: &str) -> Result<Vec<(i64, i64)>> {
    let mut bytes = Vec::new();
    parse_pipeline(text, &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    let mut out = Vec::new();
    aggregate(src, model, &p, |doc| {
        let get = |k: &str| match doc.root().get(k) {
            Some(Value::Int64(n)) => n,
            _ => 0,
        };
        out.push((get("x"), get("n")));
        Ok(ControlFlow::Continue(()))
    })?;
    out.sort_unstable();
    Ok(out)
}

fn model_names(src: &impl ReadSource) -> Result<Vec<String>> {
    let mut names = Vec::new();
    src.read_view()?.models(|name, _| {
        names.push(name.as_str().to_owned());
        Ok(())
    })?;
    Ok(names)
}

fn index_names(src: &impl ReadSource, model: &str) -> Result<Vec<String>> {
    let mut names = Vec::new();
    src.read_view()?.indexes(model, |ix| {
        names.push(ix.name().to_owned());
        Ok(())
    })?;
    Ok(names)
}

#[test]
fn model_created_after_a_snapshot_is_not_seen() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = filled(&path)?;
    let snap = db.read_handle().snapshot()?;

    db.create_model("later", None)?;
    db.insert("later", id(9), &doc_json(9, 9)?)?;

    ensure!(model_names(&snap)? == ["m"]);
    ensure!(model_names(&db)? == ["later", "m"]);
    let mut out = Vec::new();
    let view = snap.read_view()?;
    ensure!(matches!(
        view.find("later", id(9), &mut out),
        Err(CatalogError::ModelNotFound)
    ));
    ensure!(find_ids(&snap, "later", "{}").is_err());
    ensure!(count_where(&snap, "later", "{}").is_err());
    ensure!(view.find("m", id(1), &mut out)?);
    Ok(())
}

#[test]
fn model_dropped_after_a_snapshot_is_still_seen() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = filled(&path)?;
    let snap = db.read_handle().snapshot()?;

    db.drop_model("m")?;
    // The freed pages are reused by a new model.
    db.create_model("other", None)?;
    for n in 10..40 {
        db.insert("other", id(n), &doc_json(n, 0)?)?;
    }

    ensure!(model_names(&snap)? == ["m"]);
    ensure!(model_names(&db)? == ["other"]);
    ensure!(find_ids(&snap, "m", "{}")? == [1, 2, 3]);
    ensure!(count_where(&snap, "m", "{}")? == 3);
    let mut out = Vec::new();
    ensure!(snap.read_view()?.find("m", id(2), &mut out)?);
    ensure!(DocumentRef::parse(&out)?.id() == Some(id(2)));
    ensure!(find_ids(&db, "m", "{}").is_err());
    Ok(())
}

#[test]
fn later_writes_are_not_seen_by_find_count_or_aggregate() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = filled(&path)?;
    let snap = db.read_handle().snapshot()?;

    db.insert("m", id(4), &doc_json(4, 4)?)?;
    db.replace("m", id(1), &doc_json(1, 100)?)?;
    ensure!(db.delete("m", id(2))?);

    let mut out = Vec::new();
    let view = snap.read_view()?;
    ensure!(view.find("m", id(2), &mut out)?);
    ensure!(!view.find("m", id(4), &mut out)?);
    ensure!(view.find("m", id(1), &mut out)?);
    let parsed = DocumentRef::parse(&out)?;
    ensure!(matches!(parsed.root().get("x"), Some(Value::Int64(1))));

    ensure!(find_ids(&snap, "m", "{}")? == [1, 2, 3]);
    ensure!(find_ids(&snap, "m", r#"{"x": 1}"#)? == [1]);
    ensure!(find_ids(&snap, "m", r#"{"x": 100}"#)?.is_empty());
    ensure!(count_where(&snap, "m", "{}")? == 3);
    ensure!(count_where(&snap, "m", r#"{"x": {"$gte": 2}}"#)? == 2);
    let sum = r#"[{"$group": {"_id": null, "n": {"$sum": "$x"}}}]"#;
    ensure!(aggregate_rows(&snap, "m", sum)? == [(0, 6)]);

    ensure!(find_ids(&db, "m", "{}")? == [1, 3, 4]);
    ensure!(count_where(&db, "m", "{}")? == 3);
    ensure!(aggregate_rows(&db, "m", sum)? == [(0, 107)]);
    Ok(())
}

#[test]
fn index_created_after_a_snapshot_is_not_listed_or_planned() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = filled(&path)?;
    let snap = db.read_handle().snapshot()?;

    db.create_index("m", "by_x", &["x"], false)?;
    db.insert("m", id(4), &doc_json(4, 3)?)?;

    ensure!(index_names(&snap, "m")?.is_empty());
    ensure!(index_names(&db, "m")? == ["by_x"]);

    let filter = r#"{"x": 3}"#;
    ensure!(explain_text(&snap, "m", filter)? == "CollectionScan");
    ensure!(explain_text(&db, "m", filter)?.starts_with("IndexScan by_x"));
    ensure!(find_ids(&snap, "m", filter)? == [3]);
    ensure!(find_ids(&db, "m", filter)? == [3, 4]);
    ensure!(count_where(&snap, "m", filter)? == 1);

    let mut bytes = Vec::new();
    parse_pipeline(r#"[{"$match": {"x": 3}}]"#, &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    ensure!(explain_aggregate(&snap, "m", &p, |plan| plan.to_string())? == "CollectionScan");
    ensure!(
        explain_aggregate(&db, "m", &p, |plan| plan.to_string())?.starts_with("IndexScan by_x")
    );
    Ok(())
}

#[test]
fn index_dropped_after_a_snapshot_is_still_used_by_it() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = filled(&path)?;
    db.create_index("m", "by_x", &["x"], false)?;
    let snap = db.read_handle().snapshot()?;

    db.drop_index("m", "by_x")?;
    db.insert("m", id(4), &doc_json(4, 3)?)?;

    ensure!(index_names(&snap, "m")? == ["by_x"]);
    ensure!(explain_text(&snap, "m", r#"{"x": 3}"#)?.starts_with("IndexScan by_x"));
    ensure!(find_ids(&snap, "m", r#"{"x": 3}"#)? == [3]);
    ensure!(explain_text(&db, "m", r#"{"x": 3}"#)? == "CollectionScan");
    Ok(())
}

#[test]
fn verify_on_a_snapshot_passes_while_the_writer_commits() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = filled(&path)?;
    db.create_index("m", "by_x", &["x"], false)?;
    let snap = db.read_handle().snapshot()?;
    let before = db.verify()?;

    for n in 10..60 {
        db.insert("m", id(n), &doc_json(n, i64::from(n))?)?;
    }
    db.drop_model("m")?;
    db.create_model("n", None)?;
    db.insert("n", id(1), &doc_json(1, 1)?)?;

    // The snapshot checks the file as it was, free list included.
    ensure!(snap.read_view()?.verify()? == before);
    db.verify()?;
    Ok(())
}

#[test]
fn a_snapshot_taken_after_the_writes_sees_them() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = filled(&path)?;
    let old = db.read_handle().snapshot()?;

    db.create_model("later", None)?;
    db.create_index("m", "by_x", &["x"], false)?;
    db.insert("m", id(4), &doc_json(4, 3)?)?;
    db.replace("m", id(1), &doc_json(1, 100)?)?;
    db.delete("m", id(2))?;

    let new = db.read_handle().snapshot()?;
    ensure!(new.lsn() > old.lsn());
    ensure!(model_names(&new)? == ["later", "m"]);
    ensure!(index_names(&new, "m")? == ["by_x"]);
    ensure!(find_ids(&new, "m", "{}")? == [1, 3, 4]);
    ensure!(find_ids(&new, "m", r#"{"x": 3}"#)? == [3, 4]);
    ensure!(explain_text(&new, "m", r#"{"x": 3}"#)?.starts_with("IndexScan by_x"));
    ensure!(count_where(&new, "m", "{}")? == 3);
    new.read_view()?.verify()?;
    // The old snapshot is unchanged.
    ensure!(find_ids(&old, "m", "{}")? == [1, 2, 3]);
    Ok(())
}
