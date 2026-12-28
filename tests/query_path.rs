//! Tests for `query::path` (phase 7, step 4): fan-out rules, early stop,
//! parse rejections and agreement with `ObjectRef::get_path` without arrays.

use std::ops::ControlFlow;

use anyhow::{Result, ensure};
use ceiba::document::json::write_value;
use ceiba::document::{DocumentBuilder, DocumentRef, Value};
use ceiba::query::path::{FieldPath, visit_path};
use ceiba::query::{MAX_PATH_SEGMENTS, parse_json};
use proptest::prelude::*;

#[path = "support/doc_model.rs"]
mod doc_model;

use doc_model::{Model, feed, model, same, same_members};

/// Visits `path` in the JSON `doc`; each item is the value as JSON or `None`.
fn visit(doc: &str, path: &str) -> Result<Vec<Option<String>>> {
    let mut buf = Vec::new();
    parse_json(doc, &mut buf)?;
    let d = DocumentRef::parse(&buf)?;
    let mut out = Vec::new();
    let p = FieldPath::parse(path).map_err(anyhow::Error::msg)?;
    let _ = visit_path(d.root(), p, &mut |v| {
        out.push(v.map(|v| {
            let mut s = String::new();
            let _ = write_value(&mut s, v);
            s
        }));
        ControlFlow::Continue(())
    });
    Ok(out)
}

fn some(items: &[&str]) -> Vec<Option<String>> {
    items.iter().map(|s| Some((*s).to_owned())).collect()
}

#[test]
fn nested_objects() -> Result<()> {
    ensure!(visit(r#"{"a":{"b":{"c":1}}}"#, "a.b.c")? == some(&["1"]));
    ensure!(visit(r#"{"a":{"b":1}}"#, "a.x")? == vec![None]);
    ensure!(visit(r#"{"a":1}"#, "x")? == vec![None]);
    Ok(())
}

#[test]
fn array_of_objects_fans_out() -> Result<()> {
    let doc = r#"{"a":[{"b":1},{"c":2},{"b":3}]}"#;
    ensure!(visit(doc, "a.b")? == vec![Some("1".into()), None, Some("3".into())]);
    Ok(())
}

#[test]
fn array_at_leaf_is_passed_whole() -> Result<()> {
    ensure!(visit(r#"{"a":[1,2]}"#, "a")? == some(&["[1,2]"]));
    Ok(())
}

#[test]
fn numeric_index_and_numeric_key() -> Result<()> {
    ensure!(visit(r#"{"a":[10,20]}"#, "a.1")? == some(&["20"]));
    ensure!(visit(r#"{"a":[10,20]}"#, "a.2")? == vec![None]);
    ensure!(visit(r#"{"a":[{"b":1}]}"#, "a.0.b")? == some(&["1"]));
    ensure!(visit(r#"{"a":{"1":"x"}}"#, "a.1")? == some(&["\"x\""]));
    Ok(())
}

#[test]
fn scalar_mid_path_and_non_object_elements() -> Result<()> {
    ensure!(visit(r#"{"a":1}"#, "a.b")? == vec![None]);
    ensure!(visit(r#"{"a":[1]}"#, "a.b")? == vec![None]);
    ensure!(visit(r#"{"a":[]}"#, "a.b")?.is_empty());
    Ok(())
}

#[test]
fn nested_arrays_are_not_entered() -> Result<()> {
    ensure!(visit(r#"{"a":[[{"b":1}]]}"#, "a.b")? == vec![None]);
    Ok(())
}

#[test]
fn break_stops_the_walk() -> Result<()> {
    let mut buf = Vec::new();
    parse_json(r#"{"a":[{"b":1},{"b":2},{"b":3}]}"#, &mut buf)?;
    let d = DocumentRef::parse(&buf)?;
    let mut n = 0;
    let r = visit_path(
        d.root(),
        FieldPath::parse("a.b").map_err(anyhow::Error::msg)?,
        &mut |_| {
            n += 1;
            if n == 2 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        },
    );
    ensure!(n == 2 && r.is_break());
    Ok(())
}

#[test]
fn parse_rejections() {
    for bad in ["", "a..b", "a.", "$a"] {
        assert!(FieldPath::parse(bad).is_err(), "{bad}");
    }
    let long = vec!["a"; MAX_PATH_SEGMENTS + 1].join(".");
    assert!(FieldPath::parse(&long).is_err());
}

/// True when the tree has no arrays, so `get_path` is the whole story.
fn without_arrays(m: &Model) -> bool {
    match m {
        Model::Array(_) => false,
        Model::Object(members) => members.iter().all(|(_, v)| without_arrays(v)),
        _ => true,
    }
}

/// Follows the first member of each object; returns the dotted path suffix
/// and the model reached.
fn descend<'m>(m: &'m Model, path: &mut Vec<&'m str>) -> &'m Model {
    match m {
        Model::Object(members) => match members.first() {
            Some((k, v)) => {
                path.push(k);
                descend(v, path)
            }
            None => m,
        },
        _ => m,
    }
}

fn fail(e: impl std::fmt::Display) -> TestCaseError {
    TestCaseError::fail(e.to_string())
}

proptest! {
    #[test]
    fn matches_get_path_without_arrays(m in model(), missing in any::<bool>()) {
        prop_assume!(without_arrays(&m));
        let mut out = Vec::new();
        let mut b = DocumentBuilder::new(&mut out);
        b.key("v").map_err(fail)?;
        feed(&mut b, &m).map_err(fail)?;
        b.finish().map_err(fail)?;
        let d = DocumentRef::parse(&out).map_err(fail)?;

        let mut parts = vec!["v"];
        let leaf = descend(&m, &mut parts);
        prop_assume!(parts.iter().all(|k| !k.is_empty() && !k.contains('.') && !k.starts_with('$')));
        if missing {
            parts.push("nope");
        }
        let text = parts.join(".");
        let p = FieldPath::parse(&text).map_err(TestCaseError::fail)?;
        let mut items: Vec<Option<Value<'_>>> = Vec::new();
        let _ = visit_path(d.root(), p, &mut |v| { items.push(v); ControlFlow::Continue(()) });
        prop_assert_eq!(items.len(), 1);
        match (items.first().copied().flatten(), d.root().get_path(&text)) {
            (None, None) => prop_assert!(missing),
            (Some(a), Some(b)) => {
                let (mut x, mut y) = (String::new(), String::new());
                write_value(&mut x, a).map_err(fail)?;
                write_value(&mut y, b).map_err(fail)?;
                prop_assert_eq!(x, y);
                if !missing {
                    same(leaf, a).map_err(fail)?;
                }
            }
            _ => prop_assert!(false, "presence differs"),
        }
        same_members(&[("v".to_owned(), m)], &d.root()).map_err(fail)?;
    }
}
