//! Tests for `aggregate` and `explain_aggregate`, streaming stages (phase 10,
//! step 3; ADR 0016). Page size is 512 bytes.

#[path = "support/db.rs"]
mod db;

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use anyhow::{Result, ensure};
use ceiba::catalog::{CatalogError, Database};
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid, Value, json};
use ceiba::query::pipeline::Pipeline;
use ceiba::query::{QueryError, aggregate, explain_aggregate, parse_pipeline};
use db::{new_pager, temp_db};

const fn id(n: u8) -> Uuid {
    Uuid::from_bytes([n; 16])
}

fn doc(n: u8) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut b = DocumentBuilder::new(&mut buf);
    b.key("_id")?;
    b.uuid(id(n))?;
    json::parse_into(&format!(r#"{{"x":{},"y":{}}}"#, n % 5, n), &mut b)?;
    b.finish()?;
    Ok(buf)
}

/// A database with model `m` holding documents 1..=`n`.
fn filled(path: &std::path::Path, n: u8) -> Result<Database> {
    let mut db = Database::from_pager(new_pager(path)?)?;
    db.create_model("m", None)?;
    for k in 1..=n {
        db.insert("m", id(k), &doc(k)?)?;
    }
    Ok(db)
}

/// An output document: its `_id` byte (0 if absent) and its int64 fields.
struct Row {
    id: u8,
    ints: BTreeMap<String, i64>,
}

/// Runs `text` on `model` and returns the output documents.
fn run_on(db: &Database, model: &str, text: &str) -> Result<Vec<Row>> {
    let mut bytes = Vec::new();
    parse_pipeline(text, &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    let mut out = Vec::new();
    let n = aggregate(db, model, &p, |doc| {
        out.push(Row {
            id: doc.id().map_or(0, |u| u.as_bytes()[0]),
            ints: doc
                .root()
                .iter()
                .filter_map(|(k, v)| match v {
                    Value::Int64(n) => Some((k.to_owned(), n)),
                    _ => None,
                })
                .collect(),
        });
        Ok(ControlFlow::Continue(()))
    })?;
    ensure!(n == u64::try_from(out.len())?, "return value != callbacks");
    Ok(out)
}

fn run(db: &Database, text: &str) -> Result<Vec<Row>> {
    run_on(db, "m", text)
}

/// The first byte of each `_id` (the `n` of `doc(n)`).
fn ids(docs: &[Row]) -> Vec<u8> {
    docs.iter().map(|r| r.id).collect()
}

/// The int64 field `name` of each document.
fn field(docs: &[Row], name: &str) -> Result<Vec<i64>> {
    docs.iter()
        .map(|r| {
            r.ints
                .get(name)
                .copied()
                .ok_or_else(|| anyhow::anyhow!("missing {name}"))
        })
        .collect()
}

fn plan_text(db: &Database, text: &str) -> Result<String> {
    let mut bytes = Vec::new();
    parse_pipeline(text, &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    Ok(explain_aggregate(db, "m", &p, |plan| plan.to_string())?)
}

#[test]
fn empty_pipeline_returns_all_in_id_order() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    ensure!(ids(&run(&db, "[]")?) == (1..=12).collect::<Vec<u8>>());
    Ok(())
}

#[test]
fn match_filters() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    ensure!(ids(&run(&db, r#"[{"$match": {"x": 0}}]"#)?) == [5, 10]);
    ensure!(
        ids(&run(
            &db,
            r#"[{"$match": {"x": 0}}, {"$match": {"y": {"$gt": 5}}}]"#
        )?) == [10]
    );
    ensure!(run(&db, r#"[{"$match": {"x": 9}}]"#)?.is_empty());
    Ok(())
}

#[test]
fn project_skip_limit() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    let out = run(&db, r#"[{"$project": {"y": 1}}]"#)?;
    ensure!(out.len() == 12);
    for r in &out {
        ensure!(!r.ints.contains_key("x"));
    }
    ensure!(field(&out, "y")? == (1..=12).collect::<Vec<i64>>());
    ensure!(ids(&run(&db, r#"[{"$skip": 10}]"#)?) == [11, 12]);
    ensure!(run(&db, r#"[{"$skip": 12}]"#)?.is_empty());
    ensure!(ids(&run(&db, r#"[{"$limit": 3}]"#)?) == [1, 2, 3]);
    ensure!(ids(&run(&db, r#"[{"$skip": 2}, {"$limit": 3}]"#)?) == [3, 4, 5]);
    ensure!(ids(&run(&db, r#"[{"$limit": 3}, {"$skip": 2}]"#)?) == [3]);
    ensure!(
        ids(&run(
            &db,
            r#"[{"$match": {"x": {"$gt": 0}}}, {"$skip": 1}, {"$limit": 2}]"#
        )?) == [2, 3]
    );
    Ok(())
}

#[test]
fn count_stage() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    ensure!(field(&run(&db, r#"[{"$count": "n"}]"#)?, "n")? == [12]);
    ensure!(
        field(
            &run(&db, r#"[{"$match": {"x": 0}}, {"$count": "total"}]"#)?,
            "total"
        )? == [2]
    );
    // Nothing in, nothing out.
    ensure!(run(&db, r#"[{"$match": {"x": 9}}, {"$count": "n"}]"#)?.is_empty());
    ensure!(run(&db, r#"[{"$skip": 99}, {"$count": "n"}]"#)?.is_empty());
    Ok(())
}

#[test]
fn blocking_stage_after_a_break() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    // The $limit breaks the scan after 2 documents; $count still flushes.
    ensure!(field(&run(&db, r#"[{"$limit": 2}, {"$count": "n"}]"#)?, "n")? == [2]);
    // $count flushes one document into a $limit of 1.
    ensure!(field(&run(&db, r#"[{"$count": "n"}, {"$limit": 1}]"#)?, "n")? == [12]);
    // Two counts: the second counts the output of the first.
    ensure!(field(&run(&db, r#"[{"$count": "a"}, {"$count": "b"}]"#)?, "b")? == [1]);
    Ok(())
}

#[test]
fn callback_break_stops_and_is_not_called_again() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    let mut bytes = Vec::new();
    parse_pipeline(r#"[{"$count": "a"}, {"$count": "b"}]"#, &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    let mut calls = 0;
    let n = aggregate(&db, "m", &p, |_| {
        calls += 1;
        Ok(ControlFlow::Break(()))
    })?;
    ensure!(n == 1 && calls == 1);

    // Break from the callback on a streaming pipeline stops after one call.
    parse_pipeline("[]", &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    let mut calls = 0;
    let n = aggregate(&db, "m", &p, |_| {
        calls += 1;
        Ok(ControlFlow::Break(()))
    })?;
    ensure!(n == 1 && calls == 1);
    Ok(())
}

#[test]
fn callback_error_is_returned() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 3)?;
    let mut bytes = Vec::new();
    parse_pipeline("[]", &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    let r = aggregate(&db, "m", &p, |_| Err(QueryError::ImmutableId));
    ensure!(matches!(r, Err(QueryError::ImmutableId)));
    Ok(())
}

/// A database with model `m` holding `{"_id": id(n), ...}` for each
/// `(n, json)` pair, in the given insert order.
fn with_docs(path: &std::path::Path, docs: &[(u8, &str)]) -> Result<Database> {
    let mut db = Database::from_pager(new_pager(path)?)?;
    db.create_model("m", None)?;
    for (n, text) in docs {
        let mut buf = Vec::new();
        let mut b = DocumentBuilder::new(&mut buf);
        b.key("_id")?;
        b.uuid(id(*n))?;
        json::parse_into(text, &mut b)?;
        b.finish()?;
        db.insert("m", id(*n), &buf)?;
    }
    Ok(db)
}

#[test]
fn sort_both_directions_is_stable() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    // x = n % 5; ties keep scan (_id) order in both directions.
    ensure!(ids(&run(&db, r#"[{"$sort": {"x": 1}}]"#)?) == [5, 10, 1, 6, 11, 2, 7, 12, 3, 8, 4, 9]);
    ensure!(
        ids(&run(&db, r#"[{"$sort": {"x": -1}}]"#)?) == [4, 9, 3, 8, 2, 7, 12, 1, 6, 11, 5, 10]
    );
    // All keys equal: the output is the scan order.
    ensure!(ids(&run(&db, r#"[{"$sort": {"nope": 1}}]"#)?) == (1..=12).collect::<Vec<u8>>());
    ensure!(ids(&run(&db, r#"[{"$sort": {"nope": -1}}]"#)?) == (1..=12).collect::<Vec<u8>>());
    Ok(())
}

#[test]
fn sort_several_keys_object_and_array_form() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    ensure!(
        ids(&run(&db, r#"[{"$sort": [{"x": 1}, {"y": -1}]}]"#)?)
            == [10, 5, 11, 6, 1, 12, 7, 2, 8, 3, 9, 4]
    );
    ensure!(
        ids(&run(&db, r#"[{"$sort": [{"x": -1}, {"y": 1}]}]"#)?)
            == [4, 9, 3, 8, 2, 7, 12, 1, 6, 11, 5, 10]
    );
    // The first key has priority over the second.
    ensure!(
        ids(&run(&db, r#"[{"$sort": [{"y": -1}, {"x": 1}]}]"#)?)
            == (1..=12).rev().collect::<Vec<u8>>()
    );
    // A one-key array equals the object form.
    ensure!(
        ids(&run(&db, r#"[{"$sort": [{"x": -1}]}]"#)?)
            == ids(&run(&db, r#"[{"$sort": {"x": -1}}]"#)?)
    );
    Ok(())
}

#[test]
fn sort_mixed_types_follow_the_type_order() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = with_docs(
        &path,
        &[
            (1, r#"{"v": "b"}"#),
            (2, r#"{"v": 3}"#),
            (3, r#"{"v": null}"#),
            (4, r"{}"),
            (5, r#"{"v": [1, 2]}"#),
            (6, r#"{"v": 1.5}"#),
            (7, r#"{"v": true}"#),
            (8, r#"{"v": {"a": 1}}"#),
            (9, r#"{"v": "a"}"#),
            (10, r#"{"v": [0]}"#),
        ],
    )?;
    // Null and missing are equal (scan order 3, 4), then numbers, strings,
    // objects, arrays (as whole values), bool.
    let want = [3, 4, 6, 2, 9, 1, 8, 10, 5, 7];
    ensure!(ids(&run(&db, r#"[{"$sort": {"v": 1}}]"#)?) == want);
    // Descending reverses the order, but equal keys keep scan order.
    let want_desc = [7, 5, 10, 8, 1, 9, 2, 6, 3, 4];
    ensure!(ids(&run(&db, r#"[{"$sort": {"v": -1}}]"#)?) == want_desc);
    Ok(())
}

#[test]
fn sort_matches_order_compare() -> Result<()> {
    use ceiba::document::order::compare;
    use std::cmp::Ordering;
    ensure!(compare(Value::Null, Value::Int64(0)) == Ordering::Less);
    ensure!(compare(Value::Int64(3), Value::Float64(1.5)) == Ordering::Greater);
    ensure!(compare(Value::Float64(1.5), Value::String("a")) == Ordering::Less);
    ensure!(compare(Value::Bool(true), Value::Null) == Ordering::Greater);
    Ok(())
}

#[test]
fn sort_nested_path() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = with_docs(
        &path,
        &[
            (1, r#"{"a": {"b": 5}}"#),
            (2, r#"{"a": {"b": 1}}"#),
            (3, r#"{"a": 7}"#),
            (4, r#"{"a": {"b": 3}}"#),
            (5, r#"{"a": {"b": 1}}"#),
        ],
    )?;
    ensure!(ids(&run(&db, r#"[{"$sort": {"a.b": 1}}]"#)?) == [3, 2, 5, 4, 1]);
    ensure!(ids(&run(&db, r#"[{"$sort": {"a.b": -1}}]"#)?) == [1, 4, 2, 5, 3]);
    Ok(())
}

#[test]
fn sort_with_limit_skip_count_and_project() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    // $limit after $sort cuts the sorted output.
    ensure!(ids(&run(&db, r#"[{"$sort": {"y": -1}}, {"$limit": 3}]"#)?) == [12, 11, 10]);
    ensure!(
        ids(&run(
            &db,
            r#"[{"$sort": {"y": -1}}, {"$skip": 2}, {"$limit": 2}]"#
        )?) == [10, 9]
    );
    // $limit before $sort cuts the input first.
    ensure!(ids(&run(&db, r#"[{"$limit": 3}, {"$sort": {"y": -1}}]"#)?) == [3, 2, 1]);
    ensure!(field(&run(&db, r#"[{"$sort": {"y": 1}}, {"$count": "n"}]"#)?, "n")? == [12]);
    // The $limit breaks downstream of the sort; $count still flushes.
    ensure!(
        field(
            &run(
                &db,
                r#"[{"$sort": {"y": 1}}, {"$limit": 2}, {"$count": "n"}]"#
            )?,
            "n"
        )? == [2]
    );
    // $project before and after $sort.
    let out = run(&db, r#"[{"$project": {"y": 1}}, {"$sort": {"y": -1}}]"#)?;
    ensure!(field(&out, "y")? == (1..=12).rev().collect::<Vec<i64>>());
    // Two sorts: the last one decides, and it is stable over the first.
    ensure!(
        ids(&run(&db, r#"[{"$sort": {"y": -1}}, {"$sort": {"x": 1}}]"#)?)
            == [10, 5, 11, 6, 1, 12, 7, 2, 8, 3, 9, 4]
    );
    // Empty input, empty output.
    ensure!(run(&db, r#"[{"$match": {"x": 9}}, {"$sort": {"y": 1}}]"#)?.is_empty());
    Ok(())
}

#[test]
fn sort_callback_break_stops_emitting() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    let mut bytes = Vec::new();
    parse_pipeline(r#"[{"$sort": {"y": -1}}]"#, &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    let mut calls = 0;
    let n = aggregate(&db, "m", &p, |_| {
        calls += 1;
        Ok(ControlFlow::Break(()))
    })?;
    ensure!(n == 1 && calls == 1);
    Ok(())
}

#[test]
fn sort_sees_open_transaction() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = filled(&path, 3)?;
    db.begin()?;
    db.insert("m", id(9), &doc(9)?)?;
    ensure!(ids(&run(&db, r#"[{"$sort": {"y": -1}}]"#)?) == [9, 3, 2, 1]);
    db.abort()?;
    ensure!(ids(&run(&db, r#"[{"$sort": {"y": -1}}]"#)?) == [3, 2, 1]);
    Ok(())
}

#[test]
fn missing_model() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 3)?;
    let r = run_on(&db, "nope", "[]");
    match r {
        Err(e) => ensure!(matches!(
            e.downcast::<QueryError>()?,
            QueryError::Catalog(CatalogError::ModelNotFound)
        )),
        Ok(_) => anyhow::bail!("expected ModelNotFound"),
    }
    Ok(())
}

#[test]
fn sees_open_transaction_and_not_an_aborted_one() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = filled(&path, 3)?;
    db.begin()?;
    db.insert("m", id(9), &doc(9)?)?;
    ensure!(ids(&run(&db, "[]")?) == [1, 2, 3, 9]);
    ensure!(field(&run(&db, r#"[{"$count": "n"}]"#)?, "n")? == [4]);
    db.abort()?;
    ensure!(ids(&run(&db, "[]")?) == [1, 2, 3]);
    Ok(())
}

#[test]
fn doomed_transaction_fails() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = filled(&path, 1)?;
    db.create_index("m", "by_y", &["y"], true)?;
    db.begin()?;
    // Same `y` as document 1: a duplicate key dooms the transaction.
    let mut dup = Vec::new();
    let mut b = DocumentBuilder::new(&mut dup);
    b.key("_id")?;
    b.uuid(id(2))?;
    json::parse_into(r#"{"x":1,"y":1}"#, &mut b)?;
    b.finish()?;
    ensure!(matches!(
        db.insert("m", id(2), &dup),
        Err(CatalogError::DuplicateKey)
    ));
    let r = run(&db, "[]");
    let Err(e) = r else {
        anyhow::bail!("expected an error");
    };
    ensure!(format!("{e}").contains("Transaction aborted"), "{e:?}");
    db.abort()?;
    ensure!(ids(&run(&db, "[]")?) == [1]);
    Ok(())
}

#[test]
fn head_match_uses_an_index() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = filled(&path, 12)?;
    let scan = plan_text(&db, r#"[{"$match": {"y": 7}}]"#)?;
    ensure!(scan == "CollectionScan", "{scan}");
    db.create_index("m", "by_y", &["y"], false)?;
    let text = plan_text(&db, r#"[{"$match": {"y": 7}}]"#)?;
    ensure!(text.starts_with("IndexScan by_y"), "{text}");
    ensure!(ids(&run(&db, r#"[{"$match": {"y": 7}}]"#)?) == [7]);
    // Only the head $match is planned.
    let later = plan_text(&db, r#"[{"$skip": 0}, {"$match": {"y": 7}}]"#)?;
    ensure!(later == "CollectionScan", "{later}");
    ensure!(ids(&run(&db, r#"[{"$skip": 0}, {"$match": {"y": 7}}]"#)?) == [7]);
    // The head $match runs on every candidate: an index range is not enough.
    let out = run(&db, r#"[{"$match": {"y": {"$gt": 5}, "x": 0}}]"#)?;
    ensure!(ids(&out) == [10]);
    // `_id` plans.
    let by_id = plan_text(
        &db,
        &format!(r#"[{{"$match": {{"_id": {{"$uuid": "{}"}}}}}}]"#, id(3)),
    )?;
    ensure!(by_id.starts_with("IdLookup"), "{by_id}");
    Ok(())
}

// ---- $group (phase 10, step 6) ----

/// Runs `text` on `m` and returns each output document as compact JSON.
fn texts(db: &Database, text: &str) -> Result<Vec<String>> {
    let mut bytes = Vec::new();
    parse_pipeline(text, &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    let mut out = Vec::new();
    aggregate(db, "m", &p, |doc| {
        let mut s = String::new();
        let written = json::write_object(&mut s, doc.root());
        if written.is_err() {
            return Err(QueryError::InvalidPipeline {
                path: String::new(),
                reason: "render failed",
            });
        }
        out.push(s);
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(out)
}

/// Like `texts`, but the pipeline must fail.
fn fails(db: &Database, text: &str) -> Result<QueryError> {
    let mut bytes = Vec::new();
    parse_pipeline(text, &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    match aggregate(db, "m", &p, |_| Ok(ControlFlow::Continue(()))) {
        Err(e) => Ok(e),
        Ok(_) => anyhow::bail!("expected an error"),
    }
}

fn sales(path: &std::path::Path) -> Result<Database> {
    with_docs(
        path,
        &[
            (1, r#"{"city":"b","year":1,"n":10}"#),
            (2, r#"{"city":"a","year":1,"n":20}"#),
            (3, r#"{"city":"b","year":2,"n":30}"#),
            (4, r#"{"city":"a","year":1,"n":40}"#),
            (5, r#"{"year":2,"n":50}"#),
        ],
    )
}

#[test]
fn group_scalar_id_with_every_accumulator() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = sales(&path)?;
    let got = texts(
        &db,
        r#"[{"$group": {"_id": "$city", "s": {"$sum": "$n"}, "a": {"$avg": "$n"},
            "lo": {"$min": "$n"}, "hi": {"$max": "$n"}, "c": {"$count": {}}}}]"#,
    )?;
    // Ascending by `_id`: null (the document without a city) first.
    ensure!(
        got == [
            r#"{"_id":null,"a":50.0,"c":1,"hi":50,"lo":50,"s":50}"#,
            r#"{"_id":"a","a":30.0,"c":2,"hi":40,"lo":20,"s":60}"#,
            r#"{"_id":"b","a":20.0,"c":2,"hi":30,"lo":10,"s":40}"#,
        ],
        "{got:?}"
    );
    Ok(())
}

#[test]
fn group_composite_id_omits_missing_fields() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = sales(&path)?;
    let got = texts(
        &db,
        r#"[{"$group": {"_id": {"c": "$city", "y": "$year"}, "k": {"$sum": 1}}}]"#,
    )?;
    // Document 5 has no city: its `_id` is `{"y": 2}`. Objects compare by
    // their sorted entries, so `{"c":..}` sorts before `{"y":..}`.
    ensure!(
        got == [
            r#"{"_id":{"c":"a","y":1},"k":2}"#,
            r#"{"_id":{"c":"b","y":1},"k":1}"#,
            r#"{"_id":{"c":"b","y":2},"k":1}"#,
            r#"{"_id":{"y":2},"k":1}"#,
        ],
        "{got:?}"
    );
    // Writing the fields in another order gives the same groups.
    let swapped = texts(
        &db,
        r#"[{"$group": {"_id": {"y": "$year", "c": "$city"}, "k": {"$sum": 1}}}]"#,
    )?;
    ensure!(swapped == got, "{swapped:?}");
    Ok(())
}

#[test]
fn group_null_and_missing_id() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = sales(&path)?;
    let all = texts(&db, r#"[{"$group": {"_id": null, "s": {"$sum": "$n"}}}]"#)?;
    ensure!(all == [r#"{"_id":null,"s":150}"#], "{all:?}");
    let missing = texts(&db, r#"[{"$group": {"_id": "$nope", "k": {"$sum": 1}}}]"#)?;
    ensure!(missing == [r#"{"_id":null,"k":5}"#], "{missing:?}");
    let constant = texts(&db, r#"[{"$group": {"_id": 7, "k": {"$count": {}}}}]"#)?;
    ensure!(constant == [r#"{"_id":7,"k":5}"#], "{constant:?}");
    Ok(())
}

#[test]
fn group_equal_numbers_share_a_group_and_keep_the_first_id() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = with_docs(
        &path,
        &[
            (1, r#"{"k":1}"#),
            (2, r#"{"k":1.0}"#),
            (3, r#"{"k":0.0}"#),
            (4, r#"{"k":-0.0}"#),
            (5, r#"{"k":0}"#),
            (6, r#"{"k":2}"#),
        ],
    )?;
    let got = texts(&db, r#"[{"$group": {"_id": "$k", "c": {"$count": {}}}}]"#)?;
    // 1 and 1.0 together (first seen: 1); -0.0, 0.0 and 0 together (first
    // seen in scan order: 0.0, by `_id` order of the documents).
    ensure!(got.len() == 3, "{got:?}");
    ensure!(
        got.first().is_some_and(|s| s.ends_with(r#""c":3}"#)),
        "{got:?}"
    );
    ensure!(
        got.get(1) == Some(&r#"{"_id":1,"c":2}"#.to_owned()),
        "{got:?}"
    );
    ensure!(
        got.get(2) == Some(&r#"{"_id":2,"c":1}"#.to_owned()),
        "{got:?}"
    );
    Ok(())
}

/// Inserts `{"_id": id(n), "k": <value written by f>}`.
fn insert_k(
    db: &mut Database,
    n: u8,
    f: impl FnOnce(&mut DocumentBuilder<'_>) -> Result<(), ceiba::document::DocumentError>,
) -> Result<()> {
    let mut buf = Vec::new();
    let mut b = DocumentBuilder::new(&mut buf);
    b.key("_id")?;
    b.uuid(id(n))?;
    b.key("k")?;
    f(&mut b)?;
    b.finish()?;
    db.insert("m", id(n), &buf)?;
    Ok(())
}

#[test]
fn group_key_facts_about_nan_and_large_integers() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = Database::from_pager(new_pager(&path)?)?;
    db.create_model("m", None)?;
    // Two NaNs (different payload bits), then ints that a plain f64 cast would
    // merge with their neighbours.
    insert_k(&mut db, 1, |b| b.float64(f64::NAN))?;
    insert_k(&mut db, 2, |b| {
        b.float64(f64::from_bits(0x7ff8_0000_0000_0001))
    })?;
    insert_k(&mut db, 3, |b| b.int64(i64::MAX))?;
    insert_k(&mut db, 4, |b| b.float64(9.223_372_036_854_776e18))?;
    insert_k(&mut db, 5, |b| b.int64(i64::MIN))?;
    insert_k(&mut db, 6, |b| b.float64(-9.223_372_036_854_776e18))?;
    insert_k(&mut db, 7, |b| b.int64((1 << 53) + 1))?;
    insert_k(&mut db, 8, |b| b.float64(9_007_199_254_740_992.0))?;
    insert_k(&mut db, 9, |b| b.int64(1 << 53))?;
    let got = texts(&db, r#"[{"$group": {"_id": "$k", "c": {"$count": {}}}}]"#)?;
    // NaN sorts below every number and equals itself in `order::compare`, and
    // `encode_value` writes every NaN as one byte, so all NaNs group together.
    // i64::MIN equals -2^63 (float) and groups with it; i64::MAX is below 2^63
    // (float), so it stays apart; 2^53 + 1 is not 2^53; 2^53 (int) equals the
    // float 2^53. Groups: NaN(2), MIN(2), 2^53(2), 2^53+1(1), MAX(1), 2^63(1).
    ensure!(got.len() == 6, "{got:?}");
    let counts: Vec<&str> = got
        .iter()
        .filter_map(|s| s.rsplit(r#""c":"#).next())
        .collect();
    ensure!(counts == ["2}", "2}", "2}", "1}", "1}", "1}"], "{got:?}");
    Ok(())
}

#[test]
fn group_by_arrays_and_objects() -> Result<()> {
    // Objects sort before arrays in the total order (`order::compare`).
    let (_d, path) = temp_db()?;
    let mut db = Database::from_pager(new_pager(&path)?)?;
    db.create_model("m", None)?;
    insert_k(&mut db, 1, |b| {
        b.begin_array()?;
        b.int64(1)?;
        b.int64(2)?;
        b.end()
    })?;
    insert_k(&mut db, 2, |b| {
        b.begin_array()?;
        b.float64(1.0)?;
        b.int64(2)?;
        b.end()
    })?;
    insert_k(&mut db, 3, |b| {
        b.begin_array()?;
        b.int64(2)?;
        b.int64(1)?;
        b.end()
    })?;
    insert_k(&mut db, 4, |b| {
        b.begin_object()?;
        b.key("a")?;
        b.int64(1)?;
        b.end()
    })?;
    insert_k(&mut db, 5, |b| {
        b.begin_object()?;
        b.key("a")?;
        b.float64(1.0)?;
        b.end()
    })?;
    let got = texts(&db, r#"[{"$group": {"_id": "$k", "c": {"$count": {}}}}]"#)?;
    ensure!(
        got == [
            r#"{"_id":{"a":1},"c":2}"#,
            r#"{"_id":[1,2],"c":2}"#,
            r#"{"_id":[2,1],"c":1}"#,
        ],
        "{got:?}"
    );
    Ok(())
}

#[test]
fn group_sum_counts_and_overflows() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = sales(&path)?;
    let got = texts(&db, r#"[{"$group": {"_id": "$year", "k": {"$sum": 1}}}]"#)?;
    ensure!(
        got == [r#"{"_id":1,"k":3}"#, r#"{"_id":2,"k":2}"#],
        "{got:?}"
    );
    let (_d2, path2) = temp_db()?;
    let big = with_docs(
        &path2,
        &[(1, r#"{"n":9223372036854775807}"#), (2, r#"{"n":1}"#)],
    )?;
    match fails(
        &big,
        r#"[{"$group": {"_id": null, "total": {"$sum": "$n"}}}]"#,
    )? {
        QueryError::Overflow { path } => ensure!(path == "total"),
        other => anyhow::bail!("{other:?}"),
    }
    Ok(())
}

#[test]
fn group_finishes_after_a_limit_and_feeds_later_stages() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = sales(&path)?;
    let first = texts(
        &db,
        r#"[{"$group": {"_id": "$year", "k": {"$sum": 1}}}, {"$limit": 1}]"#,
    )?;
    ensure!(first == [r#"{"_id":1,"k":3}"#], "{first:?}");
    let after_sort = texts(
        &db,
        r#"[{"$sort": {"n": 1}}, {"$limit": 2}, {"$group": {"_id": null, "s": {"$sum": "$n"}}}]"#,
    )?;
    ensure!(after_sort == [r#"{"_id":null,"s":30}"#], "{after_sort:?}");
    let sorted = texts(
        &db,
        r#"[{"$match": {"n": {"$gte": 20}}},
            {"$group": {"_id": "$city", "s": {"$sum": "$n"}}},
            {"$sort": {"s": -1}}]"#,
    )?;
    ensure!(
        sorted
            == [
                r#"{"_id":"a","s":60}"#,
                r#"{"_id":null,"s":50}"#,
                r#"{"_id":"b","s":30}"#,
            ],
        "{sorted:?}"
    );
    Ok(())
}

#[test]
fn group_empty_input_emits_nothing() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = sales(&path)?;
    let none = texts(
        &db,
        r#"[{"$match": {"n": {"$gt": 1000}}}, {"$group": {"_id": null, "k": {"$sum": 1}}}]"#,
    )?;
    ensure!(none.is_empty(), "{none:?}");
    Ok(())
}

#[test]
fn group_sees_open_transaction() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = sales(&path)?;
    let q = r#"[{"$group": {"_id": null, "k": {"$sum": 1}}}]"#;
    db.begin()?;
    db.insert("m", id(9), &doc(9)?)?;
    ensure!(texts(&db, q)? == [r#"{"_id":null,"k":6}"#]);
    db.abort()?;
    ensure!(texts(&db, q)? == [r#"{"_id":null,"k":5}"#]);
    Ok(())
}
