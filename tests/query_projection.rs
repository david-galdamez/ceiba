//! Tests for `Projection` (phase 7, step 7): a table of corner cases from
//! ADR 0012 and property tests of exclusion and key subsets.

use anyhow::{Result, ensure};
use ceiba::document::json::write_value;
use ceiba::document::{DocumentBuilder, DocumentRef, ObjectRef, Value};
use ceiba::query::projection::Projection;
use ceiba::query::{MAX_PROJECTION_PATHS, QueryError, parse_json};
use proptest::prelude::*;

#[path = "support/doc_model.rs"]
mod doc_model;

use doc_model::{Model, feed, feed_members, model, same, same_members};

const ID: &str = r#"{"$uuid":"018f0000-0000-7000-8000-000000000001"}"#;

/// Projects the JSON `doc` and returns the result as JSON text.
fn project(doc: &str, proj: &str) -> Result<String> {
    let (mut d, mut p, mut out) = (Vec::new(), Vec::new(), Vec::new());
    parse_json(doc, &mut d)?;
    parse_json(proj, &mut p)?;
    let doc = DocumentRef::parse(&d)?;
    let pdoc = DocumentRef::parse(&p)?;
    let projection = Projection::new(pdoc.root())?;
    projection.apply(doc.root(), &mut out)?;
    let res = DocumentRef::parse(&out)?;
    let mut s = String::new();
    write_value(&mut s, Value::Object(res.root()))?;
    Ok(s)
}

/// The JSON text of `doc` itself, to compare against `project`.
fn json(doc: &str) -> Result<String> {
    let mut d = Vec::new();
    parse_json(doc, &mut d)?;
    let doc = DocumentRef::parse(&d)?;
    let mut s = String::new();
    write_value(&mut s, Value::Object(doc.root()))?;
    Ok(s)
}

/// Checks that each row projects to the expected document.
fn run(rows: &[(&str, &str, &str)]) -> Result<()> {
    for (i, (doc, proj, want)) in rows.iter().enumerate() {
        let (got, want) = (project(doc, proj)?, json(want)?);
        ensure!(
            got == want,
            "row {i}: {doc} {proj}: got {got}, wanted {want}"
        );
    }
    Ok(())
}

fn rejected(proj: &str) -> Result<bool> {
    let mut p = Vec::new();
    parse_json(proj, &mut p)?;
    let pdoc = DocumentRef::parse(&p)?;
    Ok(matches!(
        Projection::new(pdoc.root()),
        Err(QueryError::InvalidProjection { .. })
    ))
}

#[test]
fn inclusion_and_exclusion() -> Result<()> {
    let d = format!(r#"{{"_id":{ID},"a":1,"b":"x","c":[1,2]}}"#);
    run(&[
        (&d, r#"{"a":1}"#, &format!(r#"{{"_id":{ID},"a":1}}"#)),
        (
            &d,
            r#"{"a":true,"c":1}"#,
            &format!(r#"{{"_id":{ID},"a":1,"c":[1,2]}}"#),
        ),
        (
            &d,
            r#"{"a":0}"#,
            &format!(r#"{{"_id":{ID},"b":"x","c":[1,2]}}"#),
        ),
        (
            &d,
            r#"{"a":false,"b":false}"#,
            &format!(r#"{{"_id":{ID},"c":[1,2]}}"#),
        ),
        (&d, r#"{"a":1,"_id":0}"#, r#"{"a":1}"#),
        (&d, r#"{"_id":0}"#, r#"{"a":1,"b":"x","c":[1,2]}"#),
        (&d, r#"{"_id":1}"#, &format!(r#"{{"_id":{ID}}}"#)),
        (&d, r#"{"nope":1}"#, &format!(r#"{{"_id":{ID}}}"#)),
        (&d, r#"{"nope":0}"#, &d),
        (&d, "{}", &d),
    ])
}

#[test]
fn dotted_paths() -> Result<()> {
    let d = r#"{"a":{"b":1,"c":2},"arr":[{"x":1,"y":2},5,[{"x":9}],{"y":3}],"s":7}"#;
    run(&[
        (d, r#"{"a.b":1}"#, r#"{"a":{"b":1}}"#),
        (d, r#"{"a.zz":1}"#, r#"{"a":{}}"#),
        (d, r#"{"s.q":1}"#, "{}"),
        (
            d,
            r#"{"a.b":0}"#,
            r#"{"a":{"c":2},"arr":[{"x":1,"y":2},5,[{"x":9}],{"y":3}],"s":7}"#,
        ),
        (d, r#"{"arr.x":1}"#, r#"{"arr":[{"x":1},{}]}"#),
        (
            d,
            r#"{"arr.x":0}"#,
            r#"{"a":{"b":1,"c":2},"arr":[{"y":2},5,[{"x":9}],{"y":3}],"s":7}"#,
        ),
        (d, r#"{"s.q":0}"#, d),
    ])?;
    // A digits-only segment is a key, never an array index.
    run(&[
        (
            r#"{"a":[{"0":1,"1":2}]}"#,
            r#"{"a.0":1}"#,
            r#"{"a":[{"0":1}]}"#,
        ),
        (r#"{"a":[10,20]}"#, r#"{"a.0":1}"#, r#"{"a":[]}"#),
    ])
}

#[test]
fn rejections() -> Result<()> {
    for bad in [
        r#"{"a":1,"b":0}"#,
        r#"{"a":2}"#,
        r#"{"a":1.0}"#,
        r#"{"a":"x"}"#,
        r#"{"a":1,"a.b":1}"#,
        r#"{"a.b":0,"a":0}"#,
        r#"{"a..b":1}"#,
        r#"{"$a":1}"#,
        r#"{"_id":1,"a":0}"#,
    ] {
        ensure!(rejected(bad)?, "{bad} should be rejected");
    }
    for ok in [r#"{"a":1,"ab":1,"a_b.c":1}"#, "{}", r#"{"a.b":1,"a.c":1}"#] {
        ensure!(!rejected(ok)?, "{ok} should be accepted");
    }
    let many = |n: usize| {
        let body: Vec<String> = (0..n).map(|i| format!(r#""k{i}":1"#)).collect();
        format!("{{{}}}", body.join(","))
    };
    ensure!(!rejected(&many(MAX_PROJECTION_PATHS))?);
    ensure!(rejected(&many(MAX_PROJECTION_PATHS.saturating_add(1)))?);
    Ok(())
}

fn fail(e: impl std::fmt::Display) -> TestCaseError {
    TestCaseError::fail(e.to_string())
}

/// A key that no generated key (at most 6 characters) can equal.
const LONG: &str = "nested_key_long";

fn valid_key(k: &str) -> bool {
    !k.is_empty() && !k.contains('.') && !k.starts_with('$')
}

proptest! {
    #[test]
    fn excluding_a_missing_field_is_identity(
        members in prop::collection::btree_map(".{0,6}", model(), 0..6)
            .prop_map(|m| m.into_iter().collect::<Vec<_>>())
    ) {
        let mut doc = Vec::new();
        let mut b = DocumentBuilder::new(&mut doc);
        feed_members(&mut b, &members).map_err(fail)?;
        b.finish().map_err(fail)?;
        let d = DocumentRef::parse(&doc).map_err(fail)?;

        let mut p = Vec::new();
        parse_json(r#"{"no_such_field_at_all":0}"#, &mut p).map_err(fail)?;
        let pd = DocumentRef::parse(&p).map_err(fail)?;
        let mut out = Vec::new();
        Projection::new(pd.root()).map_err(fail)?.apply(d.root(), &mut out).map_err(fail)?;
        let r = DocumentRef::parse(&out).map_err(fail)?;
        same_members(&members, &r.root()).map_err(fail)?;
        same(&Model::Object(members.clone()), Value::Object(r.root())).map_err(fail)?;
    }

    #[test]
    fn output_parses_and_keys_are_a_subset(
        members in prop::collection::btree_map(".{0,6}", model(), 0..6)
            .prop_map(|m| m.into_iter().collect::<Vec<_>>()),
        nested in model(),
        picks in prop::collection::vec(any::<prop::sample::Index>(), 0..4),
        include in any::<bool>(),
    ) {
        let mut doc = Vec::new();
        let mut b = DocumentBuilder::new(&mut doc);
        feed_members(&mut b, &members).map_err(fail)?;
        b.key(LONG).map_err(fail)?;
        feed(&mut b, &nested).map_err(fail)?;
        b.finish().map_err(fail)?;
        let d = DocumentRef::parse(&doc).map_err(fail)?;

        let mut keys: Vec<&str> = members.iter().map(|(k, _)| k.as_str()).collect();
        keys.push(LONG);
        let mut chosen: Vec<&str> = Vec::new();
        for ix in &picks {
            let Some(&k) = keys.get(ix.index(keys.len())) else { continue };
            if valid_key(k) && !chosen.contains(&k) {
                chosen.push(k);
            }
        }
        let flag = i64::from(include);
        let mut p = Vec::new();
        let mut pb = DocumentBuilder::new(&mut p);
        for k in &chosen {
            pb.key(k).map_err(fail)?;
            pb.int64(flag).map_err(fail)?;
        }
        pb.finish().map_err(fail)?;
        let pd = DocumentRef::parse(&p).map_err(fail)?;

        let mut out = Vec::new();
        Projection::new(pd.root()).map_err(fail)?.apply(d.root(), &mut out).map_err(fail)?;
        let r = DocumentRef::parse(&out).map_err(fail)?;
        let input: ObjectRef<'_> = d.root();
        for (k, _) in &r.root() {
            prop_assert!(input.get(k).is_some(), "output key {k:?} not in input");
        }
    }
}
