//! Tests for `document::order` (phase 7, step 1): bracket order, numeric edge
//! cases, object order independence and the laws of a total order.

use std::cmp::Ordering;

use anyhow::{Context, ensure};
use ceiba::document::order::{bracket, compare, identical, same_value};
use ceiba::document::{DocumentBuilder, DocumentRef, TYPE_NAMES, Uuid, Value};
use proptest::prelude::*;

#[path = "support/doc_model.rs"]
mod doc_model;

use doc_model::{Model, feed, feed_members, model, same, same_members};

fn fail(e: impl std::fmt::Display) -> TestCaseError {
    TestCaseError::fail(e.to_string())
}

/// Builds `{"v": <m>}` and returns the document bytes.
fn doc_of(m: &Model) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("v")?;
    feed(&mut b, m)?;
    b.finish()?;
    Ok(out)
}

/// Builds `{"v": <member values>}` documents for every model, parses them and
/// hands the `v` values to `f`.
fn with_values<'m, R>(
    models: impl IntoIterator<Item = &'m Model>,
    f: impl FnOnce(&[Value<'_>]) -> anyhow::Result<R>,
) -> anyhow::Result<R> {
    let docs = models
        .into_iter()
        .map(doc_of)
        .collect::<anyhow::Result<Vec<_>>>()?;
    let parsed = docs
        .iter()
        .map(|d| DocumentRef::parse(d).map_err(anyhow::Error::from))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let values = parsed
        .iter()
        .map(|d| d.root().get("v").context("missing v"))
        .collect::<anyhow::Result<Vec<_>>>()?;
    f(&values)
}

fn cmp_models(a: &Model, b: &Model) -> anyhow::Result<Ordering> {
    with_values([a, b], |v| {
        let x = *v.first().context("a")?;
        let y = *v.get(1).context("b")?;
        Ok(compare(x, y))
    })
}

fn num_cmp(a: &Model, b: &Model) -> anyhow::Result<Ordering> {
    cmp_models(a, b)
}

#[test]
fn bracket_order_table() -> anyhow::Result<()> {
    let models = [
        Model::Null,
        Model::Int64(i64::MAX),
        Model::String(String::new()),
        Model::Object(vec![]),
        Model::Array(vec![]),
        Model::Binary(vec![]),
        Model::Uuid([0; 16]),
        Model::Bool(false),
        Model::Datetime(i64::MIN),
    ];
    for (i, a) in models.iter().enumerate() {
        for (j, b) in models.iter().enumerate() {
            ensure!(cmp_models(a, b)? == i.cmp(&j), "{a:?} vs {b:?}");
        }
    }
    with_values(&models, |vs| {
        for (i, v) in vs.iter().enumerate() {
            ensure!(usize::from(bracket(v)) == i);
        }
        Ok(())
    })?;
    // Float shares the number bracket, above Null and below String.
    ensure!(
        cmp_models(&Model::Null, &Model::Float64(f64::NEG_INFINITY.to_bits()))? == Ordering::Less
    );
    ensure!(
        cmp_models(
            &Model::Float64(f64::INFINITY.to_bits()),
            &Model::String(String::new())
        )? == Ordering::Less
    );
    Ok(())
}

const fn f(v: f64) -> Model {
    Model::Float64(v.to_bits())
}

#[test]
fn numeric_edges() -> anyhow::Result<()> {
    let two53 = 1_i64 << 53;
    let cases = [
        (
            Model::Int64(two53),
            f(9_007_199_254_740_992.0),
            Ordering::Equal,
        ),
        (
            Model::Int64(two53 + 1),
            f(9_007_199_254_740_992.0),
            Ordering::Greater,
        ),
        (
            Model::Int64(i64::MAX),
            f(9.223_372_036_854_776e18),
            Ordering::Less,
        ),
        (
            Model::Int64(i64::MIN),
            f(-9.223_372_036_854_776e18),
            Ordering::Equal,
        ),
        (Model::Int64(0), f(0.5), Ordering::Less),
        (Model::Int64(1), f(0.5), Ordering::Greater),
        (Model::Int64(0), f(-0.0), Ordering::Equal),
        (f(-0.0), f(0.0), Ordering::Equal),
        (f(f64::NAN), f(f64::NAN), Ordering::Equal),
        (f(f64::NAN), f(f64::NEG_INFINITY), Ordering::Less),
        (f(f64::NAN), Model::Int64(i64::MIN), Ordering::Less),
        (Model::Int64(i64::MIN), f(f64::NAN), Ordering::Greater),
        (f(f64::INFINITY), Model::Int64(i64::MAX), Ordering::Greater),
        (f(f64::NEG_INFINITY), Model::Int64(i64::MIN), Ordering::Less),
        (Model::Int64(3), f(3.0), Ordering::Equal),
        (f(2.5), Model::Int64(3), Ordering::Less),
    ];
    for (a, b, want) in cases {
        ensure!(num_cmp(&a, &b)? == want, "{a:?} vs {b:?}: want {want:?}");
        ensure!(
            num_cmp(&b, &a)? == want.reverse(),
            "reverse of {a:?} vs {b:?}"
        );
    }
    Ok(())
}

#[test]
fn same_value_needs_same_type() -> anyhow::Result<()> {
    ensure!(!same_value(Value::Int64(1), Value::Float64(1.0)));
    ensure!(compare(Value::Int64(1), Value::Float64(1.0)) == Ordering::Equal);
    ensure!(same_value(Value::Int64(1), Value::Int64(1)));
    ensure!(same_value(
        Value::Float64(f64::NAN),
        Value::Float64(f64::NAN)
    ));
    ensure!(!same_value(Value::Int64(1), Value::Int64(2)));
    ensure!(
        compare(
            Value::Uuid(Uuid::from_bytes([1; 16])),
            Value::Uuid(Uuid::from_bytes([2; 16]))
        ) == Ordering::Less
    );
    Ok(())
}

#[test]
fn type_names_match_table() -> anyhow::Result<()> {
    let models = [
        Model::Null,
        Model::Bool(true),
        Model::Int64(0),
        f(0.0),
        Model::String(String::new()),
        Model::Binary(vec![]),
        Model::Array(vec![]),
        Model::Object(vec![]),
        Model::Uuid([0; 16]),
        Model::Datetime(0),
    ];
    with_values(&models, |vs| {
        for (v, name) in vs.iter().zip(TYPE_NAMES) {
            ensure!(v.type_name() == name);
        }
        Ok(())
    })
}

#[test]
fn containers() -> anyhow::Result<()> {
    let arr = |v: Vec<Model>| Model::Array(v);
    let one = Model::Int64(1);
    ensure!(cmp_models(&arr(vec![]), &arr(vec![one.clone()]))? == Ordering::Less);
    ensure!(
        cmp_models(
            &arr(vec![one.clone()]),
            &arr(vec![one.clone(), one.clone()])
        )? == Ordering::Less
    );
    ensure!(
        cmp_models(
            &arr(vec![Model::Int64(2)]),
            &arr(vec![one.clone(), one.clone()])
        )? == Ordering::Greater
    );
    let obj = |v: Vec<(&str, Model)>| {
        Model::Object(v.into_iter().map(|(k, m)| (k.to_owned(), m)).collect())
    };
    ensure!(
        cmp_models(
            &obj(vec![("a", one.clone())]),
            &obj(vec![("b", Model::Null)])
        )? == Ordering::Less
    );
    ensure!(
        cmp_models(
            &obj(vec![("a", one.clone())]),
            &obj(vec![("a", one.clone()), ("b", Model::Null)])
        )? == Ordering::Less
    );
    ensure!(
        cmp_models(
            &obj(vec![("a", Model::Int64(2))]),
            &obj(vec![("a", one), ("b", Model::Null)])
        )? == Ordering::Greater
    );
    Ok(())
}

#[test]
fn object_order_ignores_insertion_order() -> anyhow::Result<()> {
    let build = |keys: &[&str]| -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut b = DocumentBuilder::new(&mut out);
        b.key("o")?;
        b.begin_object()?;
        for k in keys {
            b.key(k)?;
            b.int64(7)?;
        }
        b.end()?;
        b.finish()?;
        Ok(out)
    };
    let (c1, c2) = (build(&["x", "y", "z"])?, build(&["z", "y", "x"])?);
    let (p1, p2) = (DocumentRef::parse(&c1)?, DocumentRef::parse(&c2)?);
    let (v1, v2) = (
        p1.root().get("o").context("o")?,
        p2.root().get("o").context("o")?,
    );
    ensure!(compare(v1, v2) == Ordering::Equal);
    ensure!(same_value(v1, v2));
    Ok(())
}

#[test]
fn identical_is_stricter_than_same_value() -> anyhow::Result<()> {
    let obj = |v: Model| Model::Object(vec![("b".to_owned(), v)]);
    let cases = [
        (Model::Int64(1), f(1.0), false),
        (f(0.0), f(-0.0), false),
        (f(f64::NAN), f(f64::NAN), true),
        (obj(Model::Int64(1)), obj(f(1.0)), false),
        (obj(Model::Int64(1)), obj(Model::Int64(1)), true),
        (
            Model::Array(vec![Model::Int64(1)]),
            Model::Array(vec![f(1.0)]),
            false,
        ),
        (
            Model::Object(vec![
                ("a".to_owned(), Model::Null),
                ("b".to_owned(), Model::Bool(true)),
            ]),
            Model::Object(vec![
                ("b".to_owned(), Model::Bool(true)),
                ("a".to_owned(), Model::Null),
            ]),
            true,
        ),
    ];
    for (i, (a, b, want)) in cases.iter().enumerate() {
        with_values([a, b], |vs| {
            let (x, y) = (*vs.first().context("a")?, *vs.get(1).context("b")?);
            ensure!(identical(x, y) == *want, "row {i}");
            Ok(())
        })?;
    }
    Ok(())
}

proptest! {
    #[test]
    fn identical_laws(a in model(), b in model()) {
        with_values([&a, &b], |vs| {
            let (x, y) = (*vs.first().context("a")?, *vs.get(1).context("b")?);
            ensure!(identical(x, x), "reflexive");
            ensure!(identical(x, y) == identical(y, x), "symmetric");
            if identical(x, y) {
                ensure!(same_value(x, y), "same_value");
                ensure!(compare(x, y) == Ordering::Equal, "compare");
            }
            Ok(())
        })
        .map_err(fail)?;
    }

    #[test]
    fn total_order_laws(a in model(), b in model(), c in model()) {
        with_values([&a, &b, &c], |vs| {
            let (x, y, z) = (
                *vs.first().context("a")?,
                *vs.get(1).context("b")?,
                *vs.get(2).context("c")?,
            );
            ensure!(compare(x, x) == Ordering::Equal, "reflexive");
            ensure!(compare(x, y) == compare(y, x).reverse(), "antisymmetric");
            ensure!(compare(y, z) == compare(z, y).reverse(), "antisymmetric");
            if compare(x, y) != Ordering::Greater && compare(y, z) != Ordering::Greater {
                ensure!(compare(x, z) != Ordering::Greater, "transitive");
            }
            if compare(x, y) == Ordering::Less && compare(y, z) == Ordering::Less {
                ensure!(compare(x, z) == Ordering::Less, "transitive strict");
            }
            if same_value(x, y) {
                ensure!(compare(x, y) == Ordering::Equal);
            }
            Ok(())
        })
        .map_err(fail)?;
    }

    #[test]
    fn rebuilt_values_are_same(a in model()) {
        // The same model fed twice (and a clone) is `same_value` as itself.
        with_values([&a, &a], |vs| {
            let (x, y) = (*vs.first().context("a")?, *vs.get(1).context("b")?);
            ensure!(same_value(x, y));
            same(&a, x)
        })
        .map_err(fail)?;
    }

    #[test]
    fn shuffled_objects_are_equal(
        members in prop::collection::btree_map(".{0,6}", model(), 0..6)
            .prop_map(|m| m.into_iter().collect::<Vec<_>>())
            .prop_shuffle(),
        seed in any::<usize>(),
    ) {
        let mut rotated = members.clone();
        if !rotated.is_empty() {
            let n = seed.checked_rem(rotated.len()).unwrap_or(0);
            rotated.rotate_left(n);
        }
        let (mut o1, mut o2) = (Vec::new(), Vec::new());
        let mut b1 = DocumentBuilder::new(&mut o1);
        feed_members(&mut b1, &members).map_err(fail)?;
        b1.finish().map_err(fail)?;
        let mut b2 = DocumentBuilder::new(&mut o2);
        feed_members(&mut b2, &rotated).map_err(fail)?;
        b2.finish().map_err(fail)?;
        let (d1, d2) = (DocumentRef::parse(&o1).map_err(fail)?, DocumentRef::parse(&o2).map_err(fail)?);
        same_members(&members, &d1.root()).map_err(fail)?;
        prop_assert!(compare(Value::Object(d1.root()), Value::Object(d2.root())) == Ordering::Equal);
    }
}
