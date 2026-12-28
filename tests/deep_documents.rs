//! Documents at the depth limit (`MAX_DEPTH`, the root object is depth 1)
//! through the whole library: parse, create a model, insert, find, count and
//! render. Every recursion in the library is bounded by `MAX_DEPTH`, so this
//! must work on the smallest stack we care about: the 1 MiB default of the
//! main thread on Windows. The test runs in a thread with exactly that stack.

use std::ops::ControlFlow;
use std::path::Path;
use std::thread;

use anyhow::{Context, bail, ensure};
use ceiba::catalog::{CatalogError, Database};
use ceiba::document::json::{self, JsonMode};
use ceiba::document::{DocumentBuilder, DocumentError, DocumentRef, MAX_DEPTH, Uuid, Value};
use ceiba::query::exec::{FindOptions, count, find};
use ceiba::query::filter::Filter;
use ceiba::query::parse_json;
use ceiba::storage::pager::disk::PagerOptions;

/// The default stack of the main thread on Windows.
const STACK_SIZE: usize = 1024 * 1024;

/// Runs `f` in a thread with a small stack. A panic becomes an error.
fn on_small_stack(f: impl FnOnce() -> anyhow::Result<()> + Send + 'static) -> anyhow::Result<()> {
    let handle = thread::Builder::new().stack_size(STACK_SIZE).spawn(f)?;
    match handle.join() {
        Ok(result) => result,
        Err(payload) => {
            let text = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            bail!("the test thread panicked: {text}")
        }
    }
}

/// The depth of a value: 1 for an empty container, 0 for a scalar.
fn depth(v: Value<'_>) -> usize {
    match v {
        Value::Object(o) => {
            1usize.saturating_add(o.iter().map(|(_, v)| depth(v)).max().unwrap_or(0))
        }
        Value::Array(a) => 1usize.saturating_add(a.iter().map(depth).max().unwrap_or(0)),
        _ => 0,
    }
}

/// `{"a":{"a":...{}}}` with `levels` objects.
fn nested_objects(levels: usize) -> String {
    let inner = levels.saturating_sub(1);
    format!("{}{{}}{}", "{\"a\":".repeat(inner), "}".repeat(inner))
}

/// `[[...[]]]` with `levels` arrays.
fn nested_arrays(levels: usize) -> String {
    format!("{}{}", "[".repeat(levels), "]".repeat(levels))
}

/// The bytes of `{"_id": id, ...members}`, where `members` is JSON text.
fn doc(id: Uuid, members: &str) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("_id")?;
    b.uuid(id)?;
    json::parse_into(members, &mut b)?;
    b.finish()?;
    Ok(out)
}

/// The JSON members `d` and `n` of a test document.
fn members(d: &str, n: i64) -> String {
    format!("{{\"d\":{d},\"n\":{n}}}")
}

/// The depth of the document `{"_id":..., "d": d, "n": n}` is `depth(d) + 1`.
fn check_depth(bytes: &[u8]) -> anyhow::Result<()> {
    let parsed = DocumentRef::parse(bytes)?;
    ensure!(
        depth(Value::Object(parsed.root())) == MAX_DEPTH,
        "the document is not at the depth limit"
    );
    Ok(())
}

/// Counts the documents of `model` that match the JSON `filter` text.
fn count_of(db: &Database, model: &str, filter: &str) -> anyhow::Result<u64> {
    let mut bytes = Vec::new();
    parse_json(filter, &mut bytes)?;
    let parsed = DocumentRef::parse(&bytes)?;
    let filter = Filter::new(parsed.root())?;
    Ok(count(db, model, &filter)?)
}

/// The `_id`s of the documents of `model` that match the JSON `filter` text.
fn ids_of(db: &Database, model: &str, filter: &str) -> anyhow::Result<Vec<Uuid>> {
    let mut bytes = Vec::new();
    parse_json(filter, &mut bytes)?;
    let parsed = DocumentRef::parse(&bytes)?;
    let filter = Filter::new(parsed.root())?;
    let mut ids = Vec::new();
    find(db, model, &filter, FindOptions::default(), |found| {
        ids.extend(found.id());
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(ids)
}

/// A filter of 24 alternating `$and`/`$or` levels over `{"n": ...}` with
/// `nots` nested `$not` operators around `{"$gt": 0}`. Its depth is
/// `2 * 24 + 2 + nots`.
fn deep_filter(nots: usize) -> String {
    let mut open = String::new();
    let mut close = String::new();
    for level in 0..24 {
        open.push_str(if level % 2 == 0 {
            "{\"$and\":["
        } else {
            "{\"$or\":["
        });
        close.push_str("]}");
    }
    let leaf = format!(
        "{{\"n\":{}{{\"$gt\":0}}{}}}",
        "{\"$not\":".repeat(nots),
        "}".repeat(nots)
    );
    format!("{open}{leaf}{close}")
}

/// The schema of the model for objects: `d.a.a...` is checked down to the
/// deepest level the descriptor allows (the schema has depth 99).
fn object_schema(levels: usize) -> String {
    format!(
        "{{\"type\":\"object\",\"properties\":{{\"d\":{}{{\"type\":\"object\"}}{}}}}}",
        "{\"type\":\"object\",\"properties\":{\"a\":".repeat(levels),
        "}}".repeat(levels)
    )
}

/// The schema of the model for arrays: `d` and its `items`, `levels` deep.
fn array_schema(levels: usize) -> String {
    format!(
        "{{\"type\":\"object\",\"properties\":{{\"d\":{}{{\"type\":\"array\"}}{}}}}}",
        "{\"type\":\"array\",\"items\":".repeat(levels),
        "}".repeat(levels)
    )
}

fn id(n: u8) -> Uuid {
    Uuid::from_bytes([n; 16])
}

fn parsing() -> anyhow::Result<()> {
    // The root object is depth 1, so `d` holds `MAX_DEPTH - 1` levels.
    let object = nested_objects(MAX_DEPTH.saturating_sub(1));
    let array = nested_arrays(MAX_DEPTH.saturating_sub(1));
    for (name, d) in [("object", &object), ("array", &array)] {
        let mut out = Vec::new();
        json::parse(&members(d, 1), &mut out)?;
        check_depth(&out).with_context(|| name)?;
        // One more level is refused.
        let too_deep = if name == "object" {
            nested_objects(MAX_DEPTH)
        } else {
            nested_arrays(MAX_DEPTH)
        };
        ensure!(matches!(
            json::parse(&members(&too_deep, 1), &mut Vec::new()),
            Err(DocumentError::TooDeep)
        ));
    }
    Ok(())
}

fn store(path: &Path) -> anyhow::Result<()> {
    let mut db = Database::create(path, PagerOptions::default())?;
    let object = nested_objects(MAX_DEPTH.saturating_sub(1));
    let array = nested_arrays(MAX_DEPTH.saturating_sub(1));

    // The schemas go as deep as the descriptor allows (it wraps the schema in
    // one more object), and one level more is refused.
    db.create_model("objs", Some(&object_schema(48)))?;
    db.create_model("arrs", Some(&array_schema(96)))?;
    ensure!(matches!(
        db.create_model("too_deep_objs", Some(&object_schema(49))),
        Err(CatalogError::Document(DocumentError::TooDeep))
    ));
    ensure!(matches!(
        db.create_model("too_deep_arrs", Some(&array_schema(97))),
        Err(CatalogError::Document(DocumentError::TooDeep))
    ));

    // Two documents per model: `n` tells them apart.
    let objs = [
        doc(id(1), &members(&object, 5))?,
        doc(id(2), &members(&object, -5))?,
    ];
    let arrs = [
        doc(id(1), &members(&array, 5))?,
        doc(id(2), &members(&array, -5))?,
    ];
    for (model, docs) in [("objs", &objs), ("arrs", &arrs)] {
        for (n, bytes) in (1u8..).zip(docs) {
            check_depth(bytes)?;
            db.insert(model, id(n), bytes)?;
            // The document comes back as it went in, and renders as JSON.
            let mut back = Vec::new();
            ensure!(db.find(model, id(n), &mut back)?, "{model} {n} not found");
            ensure!(&back == bytes, "{model} {n} changed");
            let mut text = String::new();
            json::write_object(&mut text, DocumentRef::parse(&back)?.root())?;
            let expected_n = if n == 1 { 5 } else { -5 };
            let d = if model == "objs" { &object } else { &array };
            ensure!(
                text == format!(
                    "{{\"_id\":{{\"$uuid\":\"{}\"}},\"d\":{d},\"n\":{expected_n}}}",
                    id(n)
                ),
                "{model} {n} renders wrongly"
            );
            // The rendered text parses back to the same bytes.
            let mut again = Vec::new();
            let mut b = DocumentBuilder::new(&mut again);
            json::parse_into_mode(&text, &mut b, JsonMode::Extended)?;
            b.finish()?;
            ensure!(&again == bytes, "{model} {n} does not round trip");
        }
    }

    // The schema checks the document down to its deepest level: a number
    // where the schema wants an object, 48 levels down, is refused.
    let bad = format!("{}1{}", "{\"a\":".repeat(48), "}".repeat(48));
    let rejected = db.insert("objs", id(3), &doc(id(3), &members(&bad, 1))?);
    match rejected {
        Err(CatalogError::Validation { path, .. }) => {
            ensure!(path == format!("d{}", ".a".repeat(48)), "path {path}");
        }
        other => bail!("expected a validation error, got {other:?}"),
    }

    // Equality against the deep value, in both models.
    for (model, d) in [("objs", &object), ("arrs", &array)] {
        ensure!(count_of(&db, model, &format!("{{\"d\":{d}}}"))? == 2);
        ensure!(ids_of(&db, model, &format!("{{\"d\":{d},\"n\":-5}}"))? == [id(2)]);
    }
    // A different deep value matches nothing.
    let other_object = format!(
        "{}{{\"b\":1}}{}",
        "{\"a\":".repeat(MAX_DEPTH.saturating_sub(2)),
        "}".repeat(MAX_DEPTH.saturating_sub(2))
    );
    ensure!(count_of(&db, "objs", &format!("{{\"d\":{other_object}}}"))? == 0);
    let other_array = format!(
        "{}1{}",
        "[".repeat(MAX_DEPTH.saturating_sub(1)),
        "]".repeat(MAX_DEPTH.saturating_sub(1))
    );
    ensure!(count_of(&db, "arrs", &format!("{{\"d\":{other_array}}}"))? == 0);

    // Deeply nested logical filters. An even number of `$not` keeps the
    // meaning of `$gt: 0` (only n = 5), an odd number flips it (only n = -5).
    let even = deep_filter(50);
    let odd = deep_filter(49);
    let mut filter_bytes = Vec::new();
    parse_json(&even, &mut filter_bytes)?;
    ensure!(
        depth(Value::Object(DocumentRef::parse(&filter_bytes)?.root())) == MAX_DEPTH,
        "the filter is not at the depth limit"
    );
    for model in ["objs", "arrs"] {
        ensure!(ids_of(&db, model, &even)? == [id(1)], "{model} even");
        ensure!(ids_of(&db, model, &odd)? == [id(2)], "{model} odd");
        ensure!(count_of(&db, model, "{}")? == 2);
    }
    ensure!(parse_json(&deep_filter(51), &mut Vec::new()).is_err());
    Ok(())
}

#[test]
fn documents_at_the_depth_limit_work_on_a_one_mib_stack() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("deep.db");
    on_small_stack(move || {
        parsing()?;
        store(&path)
    })
}
