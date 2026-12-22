//! Tests for `Filter::matches` (phase 7, step 6): a table of corner cases
//! from ADR 0012 and property tests of the logical laws.

use anyhow::{Result, ensure};
use ceiba::document::DocumentRef;
use ceiba::query::filter::Filter;
use ceiba::query::parse_json;
use proptest::prelude::*;

/// Parses both texts and evaluates the filter against the document.
fn eval(doc: &str, filter: &str) -> Result<bool> {
    let (mut d, mut f) = (Vec::new(), Vec::new());
    parse_json(doc, &mut d)?;
    parse_json(filter, &mut f)?;
    let doc = DocumentRef::parse(&d)?;
    let filter_doc = DocumentRef::parse(&f)?;
    let filter = Filter::new(filter_doc.root())?;
    Ok(filter.matches(doc.root()))
}

const U1: &str = r#"{"$uuid":"018f0000-0000-7000-8000-000000000001"}"#;
const U2: &str = r#"{"$uuid":"018f0000-0000-7000-8000-000000000002"}"#;

/// Evaluates every row and names the failing one.
fn run(rows: &[(&str, &str, bool)]) -> Result<()> {
    for (i, (doc, filter, want)) in rows.iter().enumerate() {
        let got = eval(doc, filter)?;
        ensure!(
            got == *want,
            "row {i}: doc {doc} filter {filter}: got {got}, wanted {want}"
        );
    }
    Ok(())
}

#[test]
fn table_equality_and_order() -> Result<()> {
    let rows: Vec<(&str, &str, bool)> = vec![
        // empty filter and plain equality
        (r#"{"a":1}"#, "{}", true),
        (r"{}", "{}", true),
        (r#"{"a":1}"#, r#"{"a":1}"#, true),
        (r#"{"a":1}"#, r#"{"a":2}"#, false),
        (r#"{"a":1}"#, r#"{"b":1}"#, false),
        (r#"{"a":1}"#, r#"{"a":1.0}"#, true),
        (r#"{"a":1.0}"#, r#"{"a":1}"#, true),
        (r#"{"a":"1"}"#, r#"{"a":1}"#, false),
        (r#"{"a":1}"#, r#"{"a":{"$eq":1}}"#, true),
        (r#"{"a":1}"#, r#"{"a":{"$eq":2}}"#, false),
        // $ne
        (r#"{"a":1}"#, r#"{"a":{"$ne":1}}"#, false),
        (r#"{"a":1}"#, r#"{"a":{"$ne":2}}"#, true),
        (r"{}", r#"{"a":{"$ne":2}}"#, true),
        // range operators and bracketing
        (r#"{"a":1}"#, r#"{"a":{"$gt":0}}"#, true),
        (r#"{"a":1}"#, r#"{"a":{"$gt":1}}"#, false),
        (r#"{"a":1}"#, r#"{"a":{"$gte":1}}"#, true),
        (r#"{"a":1}"#, r#"{"a":{"$lt":2}}"#, true),
        (r#"{"a":1}"#, r#"{"a":{"$lt":1}}"#, false),
        (r#"{"a":1}"#, r#"{"a":{"$lte":1}}"#, true),
        (r#"{"a":"x"}"#, r#"{"a":{"$gt":1}}"#, false),
        (r#"{"a":"x"}"#, r#"{"a":{"$lt":1}}"#, false),
        (r#"{"a":5}"#, r#"{"a":{"$lt":"z"}}"#, false),
        (r#"{"a":"b"}"#, r#"{"a":{"$gt":"a"}}"#, true),
        (r#"{"a":true}"#, r#"{"a":{"$gt":false}}"#, true),
        (r#"{"a":true}"#, r#"{"a":{"$gt":0}}"#, false),
        (r#"{"a":null}"#, r#"{"a":{"$gt":0}}"#, false),
        (r#"{"a":null}"#, r#"{"a":{"$lt":0}}"#, false),
        // int vs float, exact
        (r#"{"a":2}"#, r#"{"a":{"$gt":1.5}}"#, true),
        (r#"{"a":1.5}"#, r#"{"a":{"$lt":2}}"#, true),
        (
            r#"{"a":9007199254740993}"#,
            r#"{"a":{"$gt":9007199254740992.0}}"#,
            true,
        ),
        (
            r#"{"a":{"$float":"NaN"}}"#,
            r#"{"a":{"$float":"NaN"}}"#,
            true,
        ),
        (r#"{"a":{"$float":"NaN"}}"#, r#"{"a":{"$lt":0}}"#, true),
        (r#"{"a":{"$float":"NaN"}}"#, r#"{"a":{"$gt":0}}"#, false),
        // $in and $nin
        (r#"{"a":2}"#, r#"{"a":{"$in":[1,2]}}"#, true),
        (r#"{"a":3}"#, r#"{"a":{"$in":[1,2]}}"#, false),
        (r#"{"a":1}"#, r#"{"a":{"$in":[1.0]}}"#, true),
        (r#"{"a":1}"#, r#"{"a":{"$in":[]}}"#, false),
        (r#"{"a":3}"#, r#"{"a":{"$nin":[1,2]}}"#, true),
        (r#"{"a":1}"#, r#"{"a":{"$nin":[1,2]}}"#, false),
        (r"{}", r#"{"a":{"$nin":[1,2]}}"#, true),
        (r"{}", r#"{"a":{"$in":[null]}}"#, true),
        (r#"{"a":1}"#, r#"{"a":{"$in":[null,1]}}"#, true),
        (r"{}", r#"{"a":{"$in":[1]}}"#, false),
    ];
    run(&rows)
}

#[test]
fn table_null_exists_arrays() -> Result<()> {
    let rows: Vec<(&str, &str, bool)> = vec![
        // null vs missing
        (r"{}", r#"{"a":null}"#, true),
        (r#"{"a":null}"#, r#"{"a":null}"#, true),
        (r#"{"a":1}"#, r#"{"a":null}"#, false),
        (r"{}", r#"{"a":{"$ne":null}}"#, false),
        (r#"{"a":null}"#, r#"{"a":{"$ne":null}}"#, false),
        (r#"{"a":1}"#, r#"{"a":{"$ne":null}}"#, true),
        (r#"{"a":null}"#, r#"{"a":{"$gte":null}}"#, true),
        (r"{}", r#"{"a":{"$gte":null}}"#, true),
        (r"{}", r#"{"a":{"$lte":null}}"#, true),
        (r"{}", r#"{"a":{"$gt":null}}"#, false),
        (r#"{"a":null}"#, r#"{"a":{"$lt":null}}"#, false),
        (r#"{"a":1}"#, r#"{"a":{"$gte":null}}"#, false),
        // $exists
        (r#"{"a":1}"#, r#"{"a":{"$exists":true}}"#, true),
        (r"{}", r#"{"a":{"$exists":true}}"#, false),
        (r"{}", r#"{"a":{"$exists":false}}"#, true),
        (r#"{"a":null}"#, r#"{"a":{"$exists":true}}"#, true),
        (
            r#"{"a":[{"b":1},{"c":2}]}"#,
            r#"{"a.b":{"$exists":true}}"#,
            true,
        ),
        (
            r#"{"a":[{"b":1},{"c":2}]}"#,
            r#"{"a.b":{"$exists":false}}"#,
            false,
        ),
        (r#"{"a":[{"c":2}]}"#, r#"{"a.b":{"$exists":false}}"#, true),
        (r#"{"a":[1]}"#, r#"{"a.b":{"$exists":true}}"#, false),
        // arrays: element, whole array, $ne
        (r#"{"t":["x","y"]}"#, r#"{"t":"x"}"#, true),
        (r#"{"t":["x","y"]}"#, r#"{"t":"z"}"#, false),
        (r#"{"t":["x","y"]}"#, r#"{"t":["x","y"]}"#, true),
        (r#"{"t":["x","y"]}"#, r#"{"t":["y","x"]}"#, false),
        (r#"{"t":[1,2,3]}"#, r#"{"t":{"$gt":2}}"#, true),
        (r#"{"t":[1,2,3]}"#, r#"{"t":{"$gt":3}}"#, false),
        (r#"{"t":[1,2]}"#, r#"{"t":{"$ne":1}}"#, false),
        (r#"{"t":[1,2]}"#, r#"{"t":{"$ne":3}}"#, true),
        (r#"{"t":[1,2]}"#, r#"{"t":{"$ne":[1,2]}}"#, false),
        (r#"{"t":[[1,2]]}"#, r#"{"t":[1,2]}"#, true),
        (r#"{"t":[[1]]}"#, r#"{"t":1}"#, false),
        (r#"{"t":[1,5]}"#, r#"{"t":{"$gt":2,"$lt":4}}"#, true),
        (r#"{"t":[1,2]}"#, r#"{"t":{"$in":[2,9]}}"#, true),
        (r#"{"t":[1,2]}"#, r#"{"t":{"$nin":[2,9]}}"#, false),
        (r#"{"t":[1,2]}"#, r#"{"t":{"$in":[[1,2]]}}"#, true),
        (r#"{"t":[]}"#, r#"{"t":{"$ne":1}}"#, true),
    ];
    run(&rows)
}

#[test]
fn table_paths_types_logic() -> Result<()> {
    let rows: Vec<(&str, &str, bool)> = vec![
        // nested paths, arrays of objects, objects as literals
        (r#"{"a":[{"b":1},{"b":2}]}"#, r#"{"a.b":2}"#, true),
        (r#"{"a":[{"b":1},{"b":2}]}"#, r#"{"a.b":3}"#, false),
        (r#"{"a":[{"b":1},{"b":2}]}"#, r#"{"a.b":{"$gt":1}}"#, true),
        (r#"{"a":[{"b":1},{"b":2}]}"#, r#"{"a.b":{"$ne":1}}"#, false),
        (r#"{"a":{"b":{"c":1}}}"#, r#"{"a.b.c":1}"#, true),
        (r#"{"a":[{"b":1}]}"#, r#"{"a.0.b":1}"#, true),
        (r#"{"a":[{"b":1}]}"#, r#"{"a.1.b":1}"#, false),
        (r#"{"a":[1]}"#, r#"{"a.b":null}"#, true),
        (r#"{"a":[]}"#, r#"{"a.b":null}"#, false),
        (r#"{"a":{"b":1}}"#, r#"{"a":{"b":1}}"#, true),
        (r#"{"a":{"b":1,"c":2}}"#, r#"{"a":{"c":2,"b":1}}"#, true),
        (r#"{"a":{"b":1,"c":2}}"#, r#"{"a":{"b":1}}"#, false),
        (r#"{"a":{}}"#, r#"{"a":{}}"#, true),
        (r#"{"a":{"b":1}}"#, r#"{"a":{}}"#, false),
        // $type
        (r#"{"a":1}"#, r#"{"a":{"$type":"int64"}}"#, true),
        (r#"{"a":1}"#, r#"{"a":{"$type":"float64"}}"#, false),
        (r#"{"a":[1,"x"]}"#, r#"{"a":{"$type":"string"}}"#, true),
        (r#"{"a":[1]}"#, r#"{"a":{"$type":"array"}}"#, true),
        (r#"{"a":[1]}"#, r#"{"a":{"$type":"object"}}"#, false),
        (r#"{"a":1}"#, r#"{"a":{"$type":["string","int64"]}}"#, true),
        (r"{}", r#"{"a":{"$type":"null"}}"#, false),
        (r#"{"a":null}"#, r#"{"a":{"$type":"null"}}"#, true),
        // $not
        (r#"{"a":5}"#, r#"{"a":{"$not":{"$gt":3}}}"#, false),
        (r#"{"a":1}"#, r#"{"a":{"$not":{"$gt":3}}}"#, true),
        (r"{}", r#"{"a":{"$not":{"$gt":3}}}"#, true),
        (r#"{"a":"x"}"#, r#"{"a":{"$not":{"$gt":3}}}"#, true),
        (r#"{"a":[1,5]}"#, r#"{"a":{"$not":{"$gt":3}}}"#, false),
        (r#"{"a":1}"#, r#"{"a":{"$not":{"$gt":0,"$lt":2}}}"#, false),
        // $and, $or, $nor
        (r#"{"a":1,"b":2}"#, r#"{"$and":[{"a":1},{"b":2}]}"#, true),
        (r#"{"a":1,"b":3}"#, r#"{"$and":[{"a":1},{"b":2}]}"#, false),
        (r#"{"a":1,"b":3}"#, r#"{"$or":[{"a":1},{"b":2}]}"#, true),
        (r#"{"a":0,"b":3}"#, r#"{"$or":[{"a":1},{"b":2}]}"#, false),
        (r#"{"a":1}"#, r#"{"$nor":[{"a":1},{"b":2}]}"#, false),
        (r#"{"a":5}"#, r#"{"$nor":[{"a":1},{"b":2}]}"#, true),
        (
            r#"{"a":1,"b":1}"#,
            r#"{"a":1,"$or":[{"b":1},{"b":2}]}"#,
            true,
        ),
        (
            r#"{"a":2,"b":1}"#,
            r#"{"a":1,"$or":[{"b":1},{"b":2}]}"#,
            false,
        ),
        (
            r#"{"c":1}"#,
            r#"{"$or":[{"$and":[{"a":1},{"b":1}]},{"c":1}]}"#,
            true,
        ),
        (
            r#"{"a":1}"#,
            r#"{"$or":[{"$and":[{"a":1},{"b":1}]},{"c":1}]}"#,
            false,
        ),
    ];
    run(&rows)
}

#[test]
fn table_id_and_dates() -> Result<()> {
    let id_doc = format!(r#"{{"_id":{U1},"n":1}}"#);
    let id_eq = format!(r#"{{"_id":{U1}}}"#);
    let id_ne = format!(r#"{{"_id":{U2}}}"#);
    let id_above = format!(r#"{{"_id":{{"$gt":{U1}}}}}"#);
    let id_below = format!(r#"{{"_id":{{"$lt":{U2}}}}}"#);
    let id_in = format!(r#"{{"_id":{{"$in":[{U2},{U1}]}}}}"#);
    let rows: Vec<(&str, &str, bool)> = vec![
        // _id with $uuid, datetime with $date
        (&id_doc, &id_eq, true),
        (&id_doc, &id_ne, false),
        (&id_doc, &id_above, false),
        (&id_doc, &id_below, true),
        (&id_doc, &id_in, true),
        (&id_doc, r#"{"_id":{"$type":"uuid"}}"#, true),
        (&id_doc, r#"{"_id":"x"}"#, false),
        (r#"{"d":{"$date":1000}}"#, r#"{"d":{"$date":1000}}"#, true),
        (
            r#"{"d":{"$date":1000}}"#,
            r#"{"d":{"$gte":{"$date":1000}}}"#,
            true,
        ),
        (
            r#"{"d":{"$date":1000}}"#,
            r#"{"d":{"$gt":{"$date":1000}}}"#,
            false,
        ),
        (
            r#"{"d":{"$date":1000}}"#,
            r#"{"d":{"$lt":{"$date":2000}}}"#,
            true,
        ),
        (r#"{"d":{"$date":1000}}"#, r#"{"d":{"$gt":1}}"#, false),
        (
            r#"{"d":{"$date":1000}}"#,
            r#"{"d":{"$type":"datetime"}}"#,
            true,
        ),
    ];
    run(&rows)
}

/// A JSON literal: scalars, a small array or a small object.
fn value() -> impl Strategy<Value = String> {
    let leaf = prop_oneof![
        Just("null".to_owned()),
        Just("true".to_owned()),
        (-5i64..5).prop_map(|n| n.to_string()),
        Just("1.5".to_owned()),
        "[a-c]{0,2}".prop_map(|s| format!("\"{s}\"")),
    ];
    leaf.prop_recursive(2, 8, 3, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..3).prop_map(|v| format!("[{}]", v.join(","))),
            inner.prop_map(|v| format!(r#"{{"k":{v}}}"#)),
        ]
    })
}

fn document() -> impl Strategy<Value = String> {
    (value(), prop::option::of(value())).prop_map(|(x, y)| {
        y.map_or_else(
            || format!(r#"{{"x":{x}}}"#),
            |y| format!(r#"{{"x":{x},"y":{y}}}"#),
        )
    })
}

/// A grammar-valid filter on one field.
fn leaf_filter() -> impl Strategy<Value = String> {
    let field = prop_oneof![Just("x"), Just("y"), Just("x.k"), Just("x.k.k")];
    let op = prop_oneof![
        Just("$eq"),
        Just("$ne"),
        Just("$gt"),
        Just("$gte"),
        Just("$lt"),
        Just("$lte"),
    ];
    prop_oneof![
        (field.clone(), op, value()).prop_map(|(f, o, v)| format!(r#"{{"{f}":{{"{o}":{v}}}}}"#)),
        (field.clone(), value()).prop_map(|(f, v)| format!(r#"{{"{f}":{v}}}"#)),
        (field.clone(), value()).prop_map(|(f, v)| format!(r#"{{"{f}":{{"$in":[{v}]}}}}"#)),
        (field.clone(), any::<bool>()).prop_map(|(f, b)| format!(r#"{{"{f}":{{"$exists":{b}}}}}"#)),
        (field, value()).prop_map(|(f, v)| format!(r#"{{"{f}":{{"$not":{{"$gte":{v}}}}}}}"#)),
    ]
}

fn fail(e: &anyhow::Error) -> TestCaseError {
    TestCaseError::fail(format!("{e}"))
}

proptest! {
    #[test]
    fn empty_filter_matches_all(d in document()) {
        let all = eval(&d, "{}").map_err(|e| fail(&e))?;
        prop_assert!(all);
    }

    #[test]
    fn logical_laws(d in document(), f in leaf_filter(), g in leaf_filter()) {
        let e = |filter: &str| eval(&d, filter).map_err(|e| fail(&e));
        let (a, b) = (e(&f)?, e(&g)?);
        prop_assert_eq!(e(&format!(r#"{{"$nor":[{f}]}}"#))?, !a);
        prop_assert_eq!(e(&format!(r#"{{"$or":[{f}]}}"#))?, a);
        prop_assert_eq!(e(&format!(r#"{{"$and":[{f}]}}"#))?, a);
        prop_assert_eq!(e(&format!(r#"{{"$or":[{f},{g}]}}"#))?, a || b);
        prop_assert_eq!(e(&format!(r#"{{"$and":[{f},{g}]}}"#))?, a && b);
        prop_assert_eq!(e(&format!(r#"{{"$nor":[{f},{g}]}}"#))?, !(a || b));
    }

    #[test]
    fn equality_and_ne(v in value()) {
        let d = format!(r#"{{"x":{v}}}"#);
        let eq = eval(&d, &format!(r#"{{"x":{v}}}"#)).map_err(|e| fail(&e))?;
        let ne = eval(&d, &format!(r#"{{"x":{{"$ne":{v}}}}}"#)).map_err(|e| fail(&e))?;
        prop_assert!(eq);
        prop_assert!(!ne);
    }

    #[test]
    fn not_gt_is_complement(d in document(), v in value()) {
        let gt = eval(&d, &format!(r#"{{"x":{{"$gt":{v}}}}}"#)).map_err(|e| fail(&e))?;
        let not = eval(&d, &format!(r#"{{"x":{{"$not":{{"$gt":{v}}}}}}}"#)).map_err(|e| fail(&e))?;
        prop_assert_eq!(gt, !not);
    }

    #[test]
    fn no_panic(d in document(), f in leaf_filter()) {
        eval(&d, &f).map_err(|e| fail(&e))?;
    }
}
