//! Tests for `query::update::Update::new` (phase 7, step 12): rejections,
//! accepted forms, error paths and no panics on random objects.

use anyhow::{Result, bail, ensure};
use ceiba::document::DocumentRef;
use ceiba::query::update::Update;
use ceiba::query::{MAX_PATH_SEGMENTS, MAX_UPDATE_PATHS, QueryError, parse_json};
use proptest::prelude::*;

/// Parses `json` as an update and checks it.
fn check(json: &str) -> Result<Result<(), QueryError>> {
    let mut buf = Vec::new();
    parse_json(json, &mut buf)?;
    let doc = DocumentRef::parse(&buf)?;
    Ok(Update::new(doc.root()).map(|_| ()))
}

fn ok(json: &str) -> Result<()> {
    match check(json)? {
        Ok(()) => Ok(()),
        Err(e) => bail!("{json} rejected: {e}"),
    }
}

/// The update must be rejected with `InvalidUpdate` at `path`.
fn rejected(json: &str, path: &str) -> Result<()> {
    match check(json)? {
        Err(QueryError::InvalidUpdate { path: p, .. }) => {
            ensure!(p == path, "{json}: path {p:?}, wanted {path:?}");
            Ok(())
        }
        other => bail!("{json}: expected InvalidUpdate, got {other:?}"),
    }
}

fn immutable(json: &str) -> Result<()> {
    match check(json)? {
        Err(QueryError::ImmutableId) => Ok(()),
        other => bail!("{json}: expected ImmutableId, got {other:?}"),
    }
}

/// An update with `n` distinct `$set` paths `p0`, `p1`, ...
fn many_paths(n: usize) -> String {
    let body: Vec<String> = (0..n).map(|i| format!(r#""p{i}":1"#)).collect();
    format!(r#"{{"$set":{{{}}}}}"#, body.join(","))
}

#[test]
fn root_rejections() -> Result<()> {
    rejected("{}", "")?;
    rejected(r#"{"a":1}"#, "a")?;
    rejected(r#"{"$set":{"a":1},"b":1}"#, "b")?;
    rejected(r#"{"$push":{"a":1}}"#, "$push")?;
    rejected(r#"{"$rename":{"a":"b"}}"#, "$rename")?;
    rejected(r#"{"$set":1}"#, "$set")?;
    rejected(r#"{"$unset":[1]}"#, "$unset")?;
    rejected(r#"{"$set":{}}"#, "$set")?;
    rejected(r#"{"$inc":{}}"#, "$inc")?;
    Ok(())
}

#[test]
fn bad_paths_are_rejected_with_their_location() -> Result<()> {
    rejected(r#"{"$set":{"":1}}"#, "$set.")?;
    rejected(r#"{"$set":{"a..b":1}}"#, "$set.a..b")?;
    rejected(r#"{"$unset":{"a.":1}}"#, "$unset.a.")?;
    rejected(r#"{"$set":{"a.$":1}}"#, "$set.a.$")?;
    rejected(r#"{"$inc":{"a.$[]":1}}"#, "$inc.a.$[]")?;
    let long = vec!["a"; MAX_PATH_SEGMENTS.saturating_add(1)].join(".");
    rejected(
        &format!(r#"{{"$set":{{"{long}":1}}}}"#),
        &format!("$set.{long}"),
    )?;
    Ok(())
}

#[test]
fn id_is_immutable_under_every_operator() -> Result<()> {
    for op in ["$set", "$unset", "$inc"] {
        immutable(&format!(r#"{{"{op}":{{"_id":1}}}}"#))?;
        immutable(&format!(r#"{{"{op}":{{"_id.x":1}}}}"#))?;
    }
    ok(r#"{"$set":{"_ids":1,"x._id":1}}"#)
}

#[test]
fn inc_needs_a_number() -> Result<()> {
    rejected(r#"{"$inc":{"a":"x"}}"#, "$inc.a")?;
    rejected(r#"{"$inc":{"a":null}}"#, "$inc.a")?;
    rejected(r#"{"$inc":{"a":true}}"#, "$inc.a")?;
    rejected(r#"{"$inc":{"a":{"$date":0}}}"#, "$inc.a")?;
    ok(r#"{"$inc":{"a":1,"b":-2.5}}"#)
}

#[test]
fn conflicts_across_operators() -> Result<()> {
    rejected(r#"{"$set":{"a":1,"a.b":2}}"#, "$set.a.b")?;
    rejected(r#"{"$set":{"a.b":1},"$unset":{"a":1}}"#, "$unset.a")?;
    rejected(r#"{"$set":{"a":1},"$unset":{"a":1}}"#, "$unset.a")?;
    rejected(r#"{"$inc":{"a":1},"$set":{"a.b":1}}"#, "$inc.a")?;
    Ok(())
}

#[test]
fn path_count_limit() -> Result<()> {
    ok(&many_paths(MAX_UPDATE_PATHS))?;
    rejected(&many_paths(MAX_UPDATE_PATHS.saturating_add(1)), "")?;
    // The limit counts paths across operators.
    let half = MAX_UPDATE_PATHS / 2;
    let set: Vec<String> = (0..half).map(|i| format!(r#""s{i}":1"#)).collect();
    let unset: Vec<String> = (0..=half).map(|i| format!(r#""u{i}":1"#)).collect();
    let json = format!(
        r#"{{"$set":{{{}}},"$unset":{{{}}}}}"#,
        set.join(","),
        unset.join(",")
    );
    rejected(&json, "")
}

#[test]
fn accepted_forms() -> Result<()> {
    ok(r#"{"$set":{"a":1,"ab":2}}"#)?;
    ok(r#"{"$set":{"a.b":1,"a.c":2}}"#)?;
    ok(r#"{"$set":{"a-b":1,"a.b":2}}"#)?;
    ok(r#"{"$set":{"a":1},"$unset":{"b":""},"$inc":{"c":1}}"#)?;
    ok(r#"{"$set":{"at":{"$date":0}}}"#)?;
    ok(r#"{"$set":{"a":{"$weird":1}}}"#)?;
    ok(r#"{"$unset":{"a":null,"b.c":[1]}}"#)?;
    ok(r#"{"$set":{"a.0":1}}"#)
}

/// A random JSON value from a small pool (strings, numbers, nesting).
fn value() -> impl Strategy<Value = String> {
    prop::sample::select(vec![
        "1",
        "-2.5",
        "null",
        "true",
        r#""x""#,
        "[1,2]",
        "{}",
        r#"{"b":1}"#,
        r#"{"$date":0}"#,
        r#"{"$weird":1}"#,
    ])
    .prop_map(str::to_owned)
}

/// A random key: operators, paths with dots, `$` and `_id` forms.
fn key() -> impl Strategy<Value = String> {
    prop_oneof![
        prop::sample::select(vec![
            "$set", "$unset", "$inc", "$push", "_id", "_id.x", "a", "a.b", "a..b", "a.$", "",
        ])
        .prop_map(str::to_owned),
        "[a-c.$]{0,5}",
    ]
}

/// A JSON object with random keys and values (duplicate keys are skipped).
fn object(vals: BoxedStrategy<String>) -> impl Strategy<Value = String> {
    prop::collection::btree_map(key(), vals, 0..5).prop_map(|m| {
        let body: Vec<String> = m
            .into_iter()
            .map(|(k, v)| format!("{}:{v}", serde_json::Value::String(k)))
            .collect();
        format!("{{{}}}", body.join(","))
    })
}

proptest! {
    #[test]
    fn new_never_panics_on_random_objects(json in object(value().boxed())) {
        // The result may be Ok or Err; only a panic fails the test.
        let _ = check(&json);
    }

    #[test]
    fn new_never_panics_on_random_operator_arguments(
        json in object(object(value().boxed()).boxed())
    ) {
        let _ = check(&json);
    }
}
