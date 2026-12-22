//! Tests for `Update::apply` (phase 7, step 13): a table of ADR 0013 cases,
//! size and depth limits, and property tests.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};
use ceiba::document::json::write_value;
use ceiba::document::order::identical;
use ceiba::document::{DocumentBuilder, DocumentError, DocumentRef, Uuid, Value};
use ceiba::query::update::{Applied, Update};
use ceiba::query::{QueryError, parse_json};
use proptest::prelude::*;

const ID: &str = r#"{"$uuid":"018f0000-0000-7000-8000-000000000001"}"#;

/// Applies the JSON `update` to the JSON `doc`; returns the result as JSON
/// text or the error.
fn run(doc: &str, update: &str) -> Result<Result<(String, Applied), QueryError>> {
    let (mut d, mut u, mut out) = (Vec::new(), Vec::new(), Vec::new());
    parse_json(doc, &mut d)?;
    parse_json(update, &mut u)?;
    let doc = DocumentRef::parse(&d)?;
    let udoc = DocumentRef::parse(&u)?;
    let up = Update::new(udoc.root())?;
    let applied = match up.apply(doc.root(), &mut out) {
        Ok(a) => a,
        Err(e) => return Ok(Err(e)),
    };
    ensure!(applied.len == out.len());
    let res = DocumentRef::parse(&out)?;
    let mut s = String::new();
    write_value(&mut s, Value::Object(res.root()))?;
    Ok(Ok((s, applied)))
}

/// The JSON text of `doc` itself (sorted keys), to compare against results.
fn json(doc: &str) -> Result<String> {
    let mut d = Vec::new();
    parse_json(doc, &mut d)?;
    let doc = DocumentRef::parse(&d)?;
    let mut s = String::new();
    write_value(&mut s, Value::Object(doc.root()))?;
    Ok(s)
}

/// Expected outcome of a table row.
enum Want {
    Ok(&'static str, bool),
    Type,
    Invalid,
    Overflow,
}

fn table(rows: &[(&str, &str, Want)]) -> Result<()> {
    for (i, (doc, update, want)) in rows.iter().enumerate() {
        let doc = &format!(r#"{{"_id":{ID},{doc}}}"#);
        let got = run(doc, update)?;
        let ctx = format!("row {i}: {doc} {update}");
        match (want, got) {
            (Want::Ok(exp, changed), Ok((s, a))) => {
                let exp = json(&format!(r#"{{"_id":{ID},{exp}}}"#))?;
                ensure!(s == exp, "{ctx}: got {s}, wanted {exp}");
                ensure!(a.changed == *changed, "{ctx}: changed {}", a.changed);
            }
            (Want::Type, Err(QueryError::TypeMismatch { .. }))
            | (Want::Invalid, Err(QueryError::InvalidUpdate { .. }))
            | (Want::Overflow, Err(QueryError::Overflow { .. })) => {}
            (_, other) => bail!("{ctx}: unexpected {other:?}"),
        }
    }
    Ok(())
}

#[test]
fn set_rows() -> Result<()> {
    table(&[
        (
            r#""a":1"#,
            r#"{"$set":{"b":2}}"#,
            Want::Ok(r#""a":1,"b":2"#, true),
        ),
        (
            r#""a":1"#,
            r#"{"$set":{"a":2}}"#,
            Want::Ok(r#""a":2"#, true),
        ),
        (
            r#""a":{"b":1}"#,
            r#"{"$set":{"a.b":2}}"#,
            Want::Ok(r#""a":{"b":2}"#, true),
        ),
        (
            r#""a":{"b":1}"#,
            r#"{"$set":{"a.c":2}}"#,
            Want::Ok(r#""a":{"b":1,"c":2}"#, true),
        ),
        (
            r#""a":1"#,
            r#"{"$set":{"x.y.z":1}}"#,
            Want::Ok(r#""a":1,"x":{"y":{"z":1}}"#, true),
        ),
        (
            r#""a":{"b":1}"#,
            r#"{"$set":{"a":5}}"#,
            Want::Ok(r#""a":5"#, true),
        ),
        (
            r#""a":5"#,
            r#"{"$set":{"a":{"b":1}}}"#,
            Want::Ok(r#""a":{"b":1}"#, true),
        ),
        (r#""a":5"#, r#"{"$set":{"a.b":1}}"#, Want::Type),
        (r#""a":null"#, r#"{"$set":{"a.b":1}}"#, Want::Type),
        (r#""a":5"#, r#"{"$set":{"a.b.c":1}}"#, Want::Type),
        (r#""a":[1]"#, r#"{"$set":{"a.b":1}}"#, Want::Invalid),
        (r#""a":[{"b":1}]"#, r#"{"$set":{"a.0.b":1}}"#, Want::Invalid),
        (
            r#""a":[1]"#,
            r#"{"$set":{"a":[2,3]}}"#,
            Want::Ok(r#""a":[2,3]"#, true),
        ),
        (
            r#""a":1"#,
            r#"{"$set":{"x.a":1,"x.b":2}}"#,
            Want::Ok(r#""a":1,"x":{"a":1,"b":2}"#, true),
        ),
        (
            r#""x":{"c":0}"#,
            r#"{"$set":{"x.a":1,"x.b":2}}"#,
            Want::Ok(r#""x":{"a":1,"b":2,"c":0}"#, true),
        ),
        (
            r#""a":1"#,
            r#"{"$set":{"x.a.b":1,"x.a.c":2,"x.d":3}}"#,
            Want::Ok(r#""a":1,"x":{"a":{"b":1,"c":2},"d":3}"#, true),
        ),
        (
            r#""a":1"#,
            r#"{"$set":{"a":1}}"#,
            Want::Ok(r#""a":1"#, false),
        ),
        (
            r#""a":1.0"#,
            r#"{"$set":{"a":1}}"#,
            Want::Ok(r#""a":1"#, true),
        ),
        (
            r#""a":1"#,
            r#"{"$set":{"a":1.0}}"#,
            Want::Ok(r#""a":1.0"#, true),
        ),
        (
            r#""a":{"b":1}"#,
            r#"{"$set":{"a":{"b":1.0}}}"#,
            Want::Ok(r#""a":{"b":1.0}"#, true),
        ),
        (
            r#""a":{"b":1,"c":2}"#,
            r#"{"$set":{"a":{"c":2,"b":1}}}"#,
            Want::Ok(r#""a":{"b":1,"c":2}"#, false),
        ),
        (
            r#""a":0.0"#,
            r#"{"$set":{"a":-0.0}}"#,
            Want::Ok(r#""a":-0.0"#, true),
        ),
    ])
}

#[test]
fn unset_rows() -> Result<()> {
    table(&[
        (
            r#""a":1,"b":2"#,
            r#"{"$unset":{"a":""}}"#,
            Want::Ok(r#""b":2"#, true),
        ),
        (
            r#""a":1"#,
            r#"{"$unset":{"z":1}}"#,
            Want::Ok(r#""a":1"#, false),
        ),
        (
            r#""a":{"b":1,"c":2}"#,
            r#"{"$unset":{"a.b":1}}"#,
            Want::Ok(r#""a":{"c":2}"#, true),
        ),
        (
            r#""a":{"b":1}"#,
            r#"{"$unset":{"a.b":1}}"#,
            Want::Ok(r#""a":{}"#, true),
        ),
        (
            r#""a":1"#,
            r#"{"$unset":{"a.b":1}}"#,
            Want::Ok(r#""a":1"#, false),
        ),
        (
            r#""a":null"#,
            r#"{"$unset":{"a.b.c":1}}"#,
            Want::Ok(r#""a":null"#, false),
        ),
        (
            r#""a":1"#,
            r#"{"$unset":{"x.y":1}}"#,
            Want::Ok(r#""a":1"#, false),
        ),
        (r#""a":[1]"#, r#"{"$unset":{"a.b":1}}"#, Want::Invalid),
        (
            r#""a":[1,2],"b":1"#,
            r#"{"$unset":{"a":1}}"#,
            Want::Ok(r#""b":1"#, true),
        ),
        (
            r#""a":1,"b":{"c":1}"#,
            r#"{"$unset":{"a":1,"b.c":1}}"#,
            Want::Ok(r#""b":{}"#, true),
        ),
    ])
}

#[test]
fn inc_rows() -> Result<()> {
    let max = i64::MAX;
    let min = i64::MIN;
    table(&[
        (
            r#""a":1"#,
            r#"{"$inc":{"a":2}}"#,
            Want::Ok(r#""a":3"#, true),
        ),
        (
            r#""a":1"#,
            r#"{"$inc":{"a":-3}}"#,
            Want::Ok(r#""a":-2"#, true),
        ),
        (
            &format!(r#""a":{max}"#),
            r#"{"$inc":{"a":1}}"#,
            Want::Overflow,
        ),
        (
            &format!(r#""a":{min}"#),
            r#"{"$inc":{"a":-1}}"#,
            Want::Overflow,
        ),
        (
            r#""a":1"#,
            r#"{"$inc":{"a":0.5}}"#,
            Want::Ok(r#""a":1.5"#, true),
        ),
        (
            r#""a":1.5"#,
            r#"{"$inc":{"a":2}}"#,
            Want::Ok(r#""a":3.5"#, true),
        ),
        (
            r#""a":1.5"#,
            r#"{"$inc":{"a":0.25}}"#,
            Want::Ok(r#""a":1.75"#, true),
        ),
        (
            r#""a":1"#,
            r#"{"$inc":{"b":5}}"#,
            Want::Ok(r#""a":1,"b":5"#, true),
        ),
        (
            r#""a":1"#,
            r#"{"$inc":{"b":0.5}}"#,
            Want::Ok(r#""a":1,"b":0.5"#, true),
        ),
        (
            r#""a":1"#,
            r#"{"$inc":{"x.y":5}}"#,
            Want::Ok(r#""a":1,"x":{"y":5}"#, true),
        ),
        (r#""a":"s""#, r#"{"$inc":{"a":1}}"#, Want::Type),
        (r#""a":[1]"#, r#"{"$inc":{"a":1}}"#, Want::Type),
        (r#""a":null"#, r#"{"$inc":{"a":1}}"#, Want::Type),
        (r#""a":5"#, r#"{"$inc":{"a.b":1}}"#, Want::Type),
        (r#""a":[1]"#, r#"{"$inc":{"a.b":1}}"#, Want::Invalid),
        (
            r#""a":1"#,
            r#"{"$inc":{"a":0}}"#,
            Want::Ok(r#""a":1"#, false),
        ),
        (
            r#""a":1.5"#,
            r#"{"$inc":{"a":0}}"#,
            Want::Ok(r#""a":1.5"#, false),
        ),
        (
            r#""a":1"#,
            r#"{"$inc":{"a":0.0}}"#,
            Want::Ok(r#""a":1.0"#, true),
        ),
        (
            r#""a":1"#,
            r#"{"$inc":{"b":0}}"#,
            Want::Ok(r#""a":1,"b":0"#, true),
        ),
    ])
}

#[test]
fn mixed_and_changed_rows() -> Result<()> {
    table(&[
        (
            r#""a":1,"b":2,"c":3"#,
            r#"{"$set":{"a":9},"$unset":{"b":1},"$inc":{"c":1}}"#,
            Want::Ok(r#""a":9,"c":4"#, true),
        ),
        (
            r#""a":{"b":1},"c":2"#,
            r#"{"$set":{"a.d":1},"$unset":{"a.b":1},"$inc":{"a.e":1}}"#,
            Want::Ok(r#""a":{"d":1,"e":1},"c":2"#, true),
        ),
        (
            r#""a":5"#,
            r#"{"$unset":{"a.b":1},"$set":{"a.c":1}}"#,
            Want::Type,
        ),
        (
            r#""a":1"#,
            r#"{"$set":{"a":1},"$inc":{"b":0}}"#,
            Want::Ok(r#""a":1,"b":0"#, true),
        ),
        (
            r#""a":1,"b":2"#,
            r#"{"$set":{"a":1,"b":2}}"#,
            Want::Ok(r#""a":1,"b":2"#, false),
        ),
    ])
}

/// Builds a document `{"_id": id, ...}` with the closure writing the rest.
fn build(f: impl FnOnce(&mut DocumentBuilder<'_>) -> Result<()>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("_id")?;
    b.uuid(Uuid::from_bytes([7; 16]))?;
    f(&mut b)?;
    b.finish()?;
    Ok(out)
}

#[test]
fn too_large_and_too_deep() -> Result<()> {
    let big = "x".repeat(10 * 1024 * 1024);
    let doc = build(|b| {
        b.key("s")?;
        b.string(&big)?;
        Ok(())
    })?;
    let mut u = Vec::new();
    let mut b = DocumentBuilder::new(&mut u);
    b.key("$set")?;
    b.begin_object()?;
    b.key("t")?;
    b.string(&big)?;
    b.end()?;
    b.finish()?;
    let (d, ud) = (DocumentRef::parse(&doc)?, DocumentRef::parse(&u)?);
    let mut out = Vec::new();
    match Update::new(ud.root())?.apply(d.root(), &mut out) {
        Err(QueryError::Document(DocumentError::TooLarge)) => {}
        other => bail!("expected TooLarge, got {other:?}"),
    }

    // A document nested to MAX_DEPTH: creating one more level overflows it.
    let mut json = String::from(r#"{"a":"#);
    let depth = ceiba::document::MAX_DEPTH - 1;
    json.push_str(&r#"{"a":"#.repeat(depth - 1));
    json.push('1');
    json.push_str(&"}".repeat(depth));
    json.push('}');
    let path = vec!["a"; depth].join(".");
    let r = run(&json, &format!(r#"{{"$set":{{"{path}.z":{{"q":1}}}}}}"#));
    match r {
        Err(_) | Ok(Err(QueryError::Document(DocumentError::TooDeep))) => {}
        Ok(other) => bail!("expected TooDeep, got {other:?}"),
    }
    Ok(())
}

/// A small tree of objects, ints and strings.
#[derive(Debug, Clone)]
enum T {
    Int(i64),
    Str(String),
    Obj(BTreeMap<String, Self>),
}

fn tree() -> impl Strategy<Value = T> {
    let leaf = prop_oneof![any::<i64>().prop_map(T::Int), "[a-z]{0,4}".prop_map(T::Str)];
    leaf.prop_recursive(3, 16, 3, |inner| {
        prop::collection::btree_map("[abc]", inner, 0..4).prop_map(T::Obj)
    })
}

fn obj_tree() -> impl Strategy<Value = BTreeMap<String, T>> {
    prop::collection::btree_map("[abc]", tree(), 0..4)
}

fn feed(b: &mut DocumentBuilder<'_>, t: &T) -> Result<()> {
    match t {
        T::Int(i) => b.int64(*i)?,
        T::Str(s) => b.string(s)?,
        T::Obj(m) => {
            b.begin_object()?;
            members(b, m)?;
            b.end()?;
        }
    }
    Ok(())
}

fn members(b: &mut DocumentBuilder<'_>, m: &BTreeMap<String, T>) -> Result<()> {
    for (k, v) in m {
        b.key(k)?;
        feed(b, v)?;
    }
    Ok(())
}

fn doc_bytes(m: &BTreeMap<String, T>) -> Result<Vec<u8>> {
    build(|b| members(b, m))
}

/// `{"<op>": {"<path>": <t>}}`.
fn update_bytes(op: &str, path: &str, t: &T) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key(op)?;
    b.begin_object()?;
    b.key(path)?;
    feed(&mut b, t)?;
    b.end()?;
    b.finish()?;
    Ok(out)
}

/// Applies; `Ok(None)` for a `TypeMismatch` (a scalar on the path).
fn apply(doc: &[u8], update: &[u8], out: &mut Vec<u8>) -> Result<Option<Applied>> {
    let (d, u) = (DocumentRef::parse(doc)?, DocumentRef::parse(update)?);
    match Update::new(u.root())?.apply(d.root(), out) {
        Ok(a) => Ok(Some(a)),
        Err(QueryError::TypeMismatch { .. }) => Ok(None),
        Err(e) => bail!("{e}"),
    }
}

fn fail(e: impl std::fmt::Display) -> TestCaseError {
    TestCaseError::fail(e.to_string())
}

fn path() -> impl Strategy<Value = String> {
    prop::collection::vec("[abc]", 1..4).prop_map(|v| v.join("."))
}

proptest! {
    #[test]
    fn set_then_get_and_off_path_fields(m in obj_tree(), p in path(), v in tree()) {
        let doc = doc_bytes(&m).map_err(fail)?;
        let upd = update_bytes("$set", &p, &v).map_err(fail)?;
        let mut out = Vec::new();
        if apply(&doc, &upd, &mut out).map_err(fail)?.is_some() {
            let (d, r) = (DocumentRef::parse(&doc).map_err(fail)?, DocumentRef::parse(&out).map_err(fail)?);
            prop_assert_eq!(r.id(), d.id());
            let ub = build(|b| { b.key("v")?; feed(b, &v) }).map_err(fail)?;
            let vd = DocumentRef::parse(&ub).map_err(fail)?;
            let want = vd.root().get("v").context("v").map_err(fail)?;
            let got = r.root().get_path(&p).context("path").map_err(fail)?;
            prop_assert!(identical(got, want));
            let first = p.split('.').next().unwrap_or("");
            for (k, old) in &d.root() {
                if k != first {
                    let new = r.root().get(k).context("field").map_err(fail)?;
                    prop_assert!(identical(old, new), "{k}");
                }
            }
        }
    }

    #[test]
    fn set_and_unset_are_idempotent(m in obj_tree(), p in path(), v in tree(), unset in any::<bool>()) {
        let doc = doc_bytes(&m).map_err(fail)?;
        let upd = if unset {
            update_bytes("$unset", &p, &T::Int(1))
        } else {
            update_bytes("$set", &p, &v)
        }
        .map_err(fail)?;
        let (mut once, mut twice) = (Vec::new(), Vec::new());
        if apply(&doc, &upd, &mut once).map_err(fail)?.is_some() {
            let a = apply(&once, &upd, &mut twice).map_err(fail)?.context("second").map_err(fail)?;
            prop_assert!(!a.changed);
            let (x, y) = (DocumentRef::parse(&once).map_err(fail)?, DocumentRef::parse(&twice).map_err(fail)?);
            prop_assert!(identical(Value::Object(x.root()), Value::Object(y.root())));
        }
    }

    #[test]
    fn unchanged_means_identical_root(m in obj_tree(), p in path(), v in tree(), op in 0..3_u8) {
        let doc = doc_bytes(&m).map_err(fail)?;
        let upd = match op {
            0 => update_bytes("$set", &p, &v),
            1 => update_bytes("$unset", &p, &T::Int(1)),
            _ => update_bytes("$inc", &p, &T::Int(0)),
        };
        let upd = upd.map_err(fail)?;
        let mut out = Vec::new();
        let applied = apply(&doc, &upd, &mut out).map_err(fail)?;
        if let Some(a) = applied && !a.changed {
            let (x, y) = (DocumentRef::parse(&doc).map_err(fail)?, DocumentRef::parse(&out).map_err(fail)?);
            prop_assert!(identical(Value::Object(x.root()), Value::Object(y.root())));
        }
    }

    #[test]
    fn inc_int_agrees_with_checked_add(i in any::<i64>(), j in any::<i64>()) {
        let doc = build(|b| { b.key("a")?; b.int64(i)?; Ok(()) }).map_err(fail)?;
        let upd = update_bytes("$inc", "a", &T::Int(j)).map_err(fail)?;
        let (d, u) = (DocumentRef::parse(&doc).map_err(fail)?, DocumentRef::parse(&upd).map_err(fail)?);
        let mut out = Vec::new();
        match (i.checked_add(j), Update::new(u.root()).map_err(fail)?.apply(d.root(), &mut out)) {
            (Some(s), Ok(a)) => {
                let r = DocumentRef::parse(&out).map_err(fail)?;
                prop_assert!(matches!(r.root().get("a"), Some(Value::Int64(x)) if x == s));
                prop_assert_eq!(a.changed, j != 0);
            }
            (None, Err(QueryError::Overflow { .. })) => {}
            (_, other) => prop_assert!(false, "{other:?}"),
        }
    }
}
