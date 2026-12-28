//! Tests for `query::filter::Filter::new` (phase 7, step 5): grammar
//! rejections, error paths, valid forms and no panics on random filters.

use anyhow::{Result, bail, ensure};
use ceiba::document::DocumentRef;
use ceiba::query::filter::Filter;
use ceiba::query::{MAX_FILTER_CLAUSES, MAX_IN_LEN, QueryError, parse_json};
use proptest::prelude::*;

/// Parses `json` as a filter and checks it.
fn check(json: &str) -> Result<Result<(), QueryError>> {
    let mut buf = Vec::new();
    parse_json(json, &mut buf)?;
    let doc = DocumentRef::parse(&buf)?;
    Ok(Filter::new(doc.root()).map(|_| ()))
}

fn ok(json: &str) -> Result<()> {
    match check(json)? {
        Ok(()) => Ok(()),
        Err(e) => bail!("{json} rejected: {e}"),
    }
}

/// The filter must be rejected at `path`.
fn rejected(json: &str, path: &str) -> Result<()> {
    match check(json)? {
        Err(QueryError::InvalidFilter { path: p, .. }) => {
            ensure!(p == path, "{json}: path {p:?}, wanted {path:?}");
            Ok(())
        }
        other => bail!("{json}: expected InvalidFilter, got {other:?}"),
    }
}

#[test]
fn valid_forms_are_accepted() -> Result<()> {
    for f in [
        "{}",
        r#"{"a": 1}"#,
        r#"{"a": null, "b.c.2": "x"}"#,
        r#"{"a": {}}"#,
        r#"{"a": {"b": 1}}"#,
        r#"{"a": [1, 2]}"#,
        r#"{"a": {"$eq": 1, "$ne": 2, "$gt": 3, "$gte": 4, "$lt": 5, "$lte": 6}}"#,
        r#"{"a": {"$in": [1, "x", null], "$nin": []}}"#,
        r#"{"a": {"$exists": false}}"#,
        r#"{"a": {"$type": "int64"}}"#,
        r#"{"a": {"$type": ["string", "null", "uuid"]}}"#,
        r#"{"a": {"$not": {"$gt": 1}}}"#,
        r#"{"a": {"$not": {"$not": {"$eq": 1}}}}"#,
        r#"{"$and": [{"a": 1}, {"b": {"$lt": 2}}]}"#,
        r#"{"$or": [{}], "$nor": [{"a": 1}]}"#,
        r#"{"$or": [{"$and": [{"a": 1}]}, {"b": 2}], "c": 3}"#,
    ] {
        ok(f)?;
    }
    Ok(())
}

#[test]
fn root_returns_the_document() -> Result<()> {
    let mut buf = Vec::new();
    parse_json(r#"{"a": 1}"#, &mut buf)?;
    let doc = DocumentRef::parse(&buf)?;
    let f = Filter::new(doc.root())?;
    ensure!(f.root().len() == 1);
    Ok(())
}

#[test]
fn unknown_operators() -> Result<()> {
    rejected(r#"{"a": {"$regex": "x"}}"#, "a.$regex")?;
    rejected(r#"{"$where": 1}"#, "$where")?;
    rejected(
        r#"{"$or": [{"b": 1}, {"age": {"$foo": 1}}]}"#,
        "$or.1.age.$foo",
    )
}

#[test]
fn logical_operators() -> Result<()> {
    for op in ["$and", "$or", "$nor"] {
        rejected(&format!(r#"{{"{op}": {{"a": 1}}}}"#), op)?;
        rejected(&format!(r#"{{"{op}": 1}}"#), op)?;
        rejected(&format!(r#"{{"{op}": []}}"#), op)?;
        rejected(
            &format!(r#"{{"{op}": [{{"a": 1}}, 5]}}"#),
            &format!("{op}.1"),
        )?;
        rejected(&format!(r#"{{"{op}": [[]]}}"#), &format!("{op}.0"))?;
    }
    Ok(())
}

#[test]
fn in_and_nin() -> Result<()> {
    rejected(r#"{"a": {"$in": 1}}"#, "a.$in")?;
    rejected(r#"{"a": {"$nin": {"x": 1}}}"#, "a.$nin")?;
    let list = |n: usize| format!(r#"{{"a": {{"$in": [{}]}}}}"#, vec!["0"; n].join(","));
    ok(&list(MAX_IN_LEN))?;
    rejected(&list(MAX_IN_LEN + 1), "a.$in")
}

#[test]
fn exists_and_type() -> Result<()> {
    rejected(r#"{"a": {"$exists": 1}}"#, "a.$exists")?;
    rejected(r#"{"a": {"$type": "number"}}"#, "a.$type")?;
    rejected(r#"{"a": {"$type": 3}}"#, "a.$type")?;
    rejected(r#"{"a": {"$type": []}}"#, "a.$type")?;
    rejected(r#"{"a": {"$type": ["string", "nope"]}}"#, "a.$type")?;
    rejected(r#"{"a": {"$type": ["string", 1]}}"#, "a.$type")
}

#[test]
fn not_needs_an_operator_object() -> Result<()> {
    rejected(r#"{"a": {"$not": 1}}"#, "a.$not")?;
    rejected(r#"{"a": {"$not": {"b": 1}}}"#, "a.$not")?;
    rejected(r#"{"a": {"$not": {}}}"#, "a.$not")?;
    rejected(r#"{"a": {"$not": {"$gt": 1, "b": 2}}}"#, "a.$not")?;
    rejected(r#"{"a": {"$not": {"$bad": 1}}}"#, "a.$not.$bad")
}

#[test]
fn mixed_keys() -> Result<()> {
    rejected(r#"{"a": {"$gt": 1, "b": 2}}"#, "a")?;
    rejected(r#"{"$or": [{"x": {"b": 1, "$eq": 2}}]}"#, "$or.0.x")
}

#[test]
fn bad_paths() -> Result<()> {
    rejected(r#"{"": 1}"#, "")?;
    rejected(r#"{"a..b": 1}"#, "a..b")?;
    rejected(r#"{"a.": 1}"#, "a.")?;
    rejected(r#"{"$or": [{"a.$b": 1}]}"#, "$or.0.a.$b")?;
    let long = vec!["a"; 101].join(".");
    rejected(&format!(r#"{{"{long}": 1}}"#), &long)
}

#[test]
fn clause_limit() -> Result<()> {
    // N independent operators across fields: N clauses.
    let ops = |n: usize| {
        let body: Vec<String> = (0..n).map(|i| format!(r#""f{i:04}": 1"#)).collect();
        format!("{{{}}}", body.join(","))
    };
    ok(&ops(MAX_FILTER_CLAUSES))?;
    rejected(
        &ops(MAX_FILTER_CLAUSES + 1),
        &format!("f{MAX_FILTER_CLAUSES:04}"),
    )?;
    // Logical branches count too: each `{}` branch is one clause.
    let branches = |n: usize| format!(r#"{{"$or": [{}]}}"#, vec!["{}"; n].join(","));
    ok(&branches(MAX_FILTER_CLAUSES))?;
    rejected(
        &branches(MAX_FILTER_CLAUSES + 1),
        &format!("$or.{MAX_FILTER_CLAUSES}"),
    )?;
    // Branch plus its content: 256 x (branch + one literal) = 512.
    let pairs = |n: usize| format!(r#"{{"$and": [{}]}}"#, vec![r#"{"a": 1}"#; n].join(","));
    ok(&pairs(MAX_FILTER_CLAUSES / 2))?;
    ensure!(check(&pairs(MAX_FILTER_CLAUSES / 2 + 1))?.is_err());
    Ok(())
}

/// A small JSON generator that leans on filter keywords so the checker sees
/// many shapes. Values are either leaves or nested objects and arrays.
fn json() -> impl Strategy<Value = String> {
    let leaf = prop_oneof![
        Just("null".to_owned()),
        Just("true".to_owned()),
        any::<i32>().prop_map(|n| n.to_string()),
        Just(r#""string""#.to_owned()),
        Just(r#""int64""#.to_owned()),
    ];
    let key = prop_oneof![
        Just("a"),
        Just("a.b"),
        Just("$and"),
        Just("$or"),
        Just("$nor"),
        Just("$not"),
        Just("$in"),
        Just("$type"),
        Just("$exists"),
        Just("$gt"),
        Just("$eq"),
        Just("$x"),
        Just(""),
        Just("a..b"),
    ];
    leaf.prop_recursive(5, 40, 4, move |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(|v| format!("[{}]", v.join(","))),
            prop::collection::btree_map(key.clone(), inner, 0..4).prop_map(|m| {
                let body: Vec<String> = m.iter().map(|(k, v)| format!("\"{k}\":{v}")).collect();
                format!("{{{}}}", body.join(","))
            }),
        ]
    })
}

proptest! {
    #[test]
    fn never_panics(text in json()) {
        let mut buf = Vec::new();
        if parse_json(&text, &mut buf).is_ok()
            && let Ok(doc) = DocumentRef::parse(&buf)
        {
            let _ = Filter::new(doc.root());
        }
    }
}
