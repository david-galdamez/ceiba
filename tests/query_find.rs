//! Tests for the `_id` planner, `find` and `count` (phase 7, step 8;
//! ADR 0012, section 5). Page size is 512 bytes.

#[path = "support/db.rs"]
mod db;

use std::ops::{Bound, ControlFlow};

use anyhow::{Result, ensure};
use ceiba::catalog::{CatalogError, Database};
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid, json};
use ceiba::query::exec::{FindOptions, count, find};
use ceiba::query::filter::Filter;
use ceiba::query::plan::{Plan, plan};
use ceiba::query::projection::Projection;
use ceiba::query::{QueryError, parse_json};
use ceiba::storage::engine::{Direction, EngineCursor};
use db::{new_pager, temp_db};
use proptest::prelude::*;

const fn id(n: u8) -> Uuid {
    Uuid::from_bytes([n; 16])
}

fn uj(n: u8) -> String {
    format!(r#"{{"$uuid":"{}"}}"#, id(n))
}

fn doc(id: Uuid, json_text: &str) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut b = DocumentBuilder::new(&mut buf);
    b.key("_id")?;
    b.uuid(id)?;
    json::parse_into(json_text, &mut b)?;
    b.finish()?;
    Ok(buf)
}

/// A database with model `m` holding `{"_id": id(n), "x": n % 5}` for each n.
fn filled(path: &std::path::Path, ns: &[u8]) -> Result<Database> {
    let mut db = Database::from_pager(new_pager(path)?)?;
    db.create_model("m", None)?;
    for &n in ns {
        db.insert("m", id(n), &doc(id(n), &format!(r#"{{"x":{}}}"#, n % 5))?)?;
    }
    Ok(db)
}

fn plan_of(text: &str) -> Result<Plan<'static>> {
    let mut b = Vec::new();
    parse_json(text, &mut b)?;
    let d = DocumentRef::parse(&b)?;
    Ok(plan(&Filter::new(d.root())?))
}

/// Runs `find` and returns the `_id` numbers (first byte) of the results.
fn run(db: &Database, model: &str, filter: &str, opts: FindOptions<'_>) -> Result<Vec<u8>> {
    let mut b = Vec::new();
    parse_json(filter, &mut b)?;
    let d = DocumentRef::parse(&b)?;
    let filter = Filter::new(d.root())?;
    let mut got = Vec::new();
    let n = find(db, model, &filter, opts, |doc| {
        got.push(doc.id().map_or(0, |u| u.as_bytes()[0]));
        Ok(ControlFlow::Continue(()))
    })?;
    ensure!(n == u64::try_from(got.len())?, "return value != callbacks");
    Ok(got)
}

#[test]
fn planner_table() -> Result<()> {
    let (a, b) = (id(1), id(2));
    let rows: Vec<(String, Plan)> = vec![
        (format!(r#"{{"_id":{}}}"#, uj(1)), Plan::IdLookup(a)),
        (
            format!(r#"{{"_id":{{"$eq":{}}}}}"#, uj(1)),
            Plan::IdLookup(a),
        ),
        (
            format!(r#"{{"_id":{{"$gte":{},"$lt":{}}}}}"#, uj(1), uj(2)),
            Plan::IdRange {
                lower: Bound::Included(a),
                upper: Bound::Excluded(b),
            },
        ),
        // Tightest bounds; on a tie Excluded wins.
        (
            format!(
                r#"{{"_id":{{"$gt":{},"$gte":{},"$lte":{},"$lt":{}}}}}"#,
                uj(1),
                uj(1),
                uj(2),
                uj(2)
            ),
            Plan::IdRange {
                lower: Bound::Excluded(a),
                upper: Bound::Excluded(b),
            },
        ),
        (
            format!(r#"{{"_id":{{"$gte":{},"$gt":{}}}}}"#, uj(2), uj(1)),
            Plan::IdRange {
                lower: Bound::Included(b),
                upper: Bound::Unbounded,
            },
        ),
        // $eq wins over ranges.
        (
            format!(r#"{{"_id":{{"$eq":{},"$gt":{}}}}}"#, uj(1), uj(2)),
            Plan::IdLookup(a),
        ),
        (r#"{"_id":"x"}"#.into(), Plan::CollectionScan),
        (r#"{"_id":{"$gt":5}}"#.into(), Plan::CollectionScan),
        (
            format!(r#"{{"_id":{{"$ne":{}}}}}"#, uj(1)),
            Plan::CollectionScan,
        ),
        (
            format!(r#"{{"_id":{{"$in":[{}]}}}}"#, uj(1)),
            Plan::CollectionScan,
        ),
        (
            format!(r#"{{"$or":[{{"_id":{}}},{{"x":1}}]}}"#, uj(1)),
            Plan::CollectionScan,
        ),
        (r#"{"_id":{}}"#.into(), Plan::CollectionScan),
        ("{}".into(), Plan::CollectionScan),
        (r#"{"x":1}"#.into(), Plan::CollectionScan),
        (
            format!(r#"{{"x":{{"$gt":1}},"_id":{}}}"#, uj(1)),
            Plan::IdLookup(a),
        ),
    ];
    for (text, want) in rows {
        let got = plan_of(&text)?;
        ensure!(got == want, "{text}: got {got:?}, wanted {want:?}");
    }
    ensure!(Plan::CollectionScan.to_string() == "CollectionScan");
    ensure!(Plan::IdLookup(id(1)).to_string().starts_with("IdLookup "));
    Ok(())
}

#[test]
fn lookup_with_residual_filter_and_missing_id() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, &[1, 2, 3])?;
    let opts = FindOptions::default();
    // id(2) has x = 2: residual filter keeps or drops it.
    let f = |x: &str| format!(r#"{{"_id":{},"x":{x}}}"#, uj(2));
    ensure!(run(&db, "m", &f("2"), opts)? == [2]);
    ensure!(run(&db, "m", &f("3"), opts)?.is_empty());
    ensure!(run(&db, "m", &format!(r#"{{"_id":{}}}"#, uj(9)), opts)?.is_empty());
    // $eq with a range: the residual filter checks the bounds.
    let f = format!(r#"{{"_id":{{"$eq":{},"$gt":{}}}}}"#, uj(2), uj(2));
    ensure!(run(&db, "m", &f, opts)?.is_empty());
    Ok(())
}

#[test]
fn empty_interval_returns_nothing() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, &[1, 2, 3, 4])?;
    for dir in [Direction::Forward, Direction::Reverse] {
        let opts = FindOptions {
            direction: dir,
            ..FindOptions::default()
        };
        let inverted = format!(r#"{{"_id":{{"$gt":{},"$lt":{}}}}}"#, uj(4), uj(1));
        ensure!(run(&db, "m", &inverted, opts)?.is_empty());
        let point = format!(r#"{{"_id":{{"$gt":{},"$lte":{}}}}}"#, uj(2), uj(2));
        ensure!(run(&db, "m", &point, opts)?.is_empty());
    }
    Ok(())
}

#[test]
fn skip_limit_break_and_projection() -> Result<()> {
    let (_d, path) = temp_db()?;
    let ns: Vec<u8> = (1..=10).collect();
    let db = filled(&path, &ns)?;
    let all = run(&db, "m", "{}", FindOptions::default())?;
    ensure!(all == ns);
    for (skip, limit) in [
        (0, None),
        (3, None),
        (0, Some(4)),
        (2, Some(3)),
        (20, Some(1)),
        (0, Some(0)),
    ] {
        let opts = FindOptions {
            skip,
            limit,
            ..FindOptions::default()
        };
        let got = run(&db, "m", "{}", opts)?;
        let want: Vec<u8> = all
            .iter()
            .skip(usize::try_from(skip)?)
            .take(limit.map_or(usize::MAX, |l| usize::try_from(l).unwrap_or(0)))
            .copied()
            .collect();
        ensure!(got == want, "skip {skip} limit {limit:?}: {got:?}");
    }
    // skip counts matched documents only: x == 0 matches 5 and 10.
    let opts = FindOptions {
        skip: 1,
        ..FindOptions::default()
    };
    ensure!(run(&db, "m", r#"{"x":0}"#, opts)? == [10]);

    // Break stops the scan.
    let mut b = Vec::new();
    parse_json("{}", &mut b)?;
    let d = DocumentRef::parse(&b)?;
    let filter = Filter::new(d.root())?;
    let mut seen = 0;
    let n = find(&db, "m", &filter, FindOptions::default(), |_| {
        seen += 1;
        Ok(if seen == 3 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        })
    })?;
    ensure!(n == 3 && seen == 3);

    // Projection through find.
    let mut pb = Vec::new();
    parse_json(r#"{"x":1}"#, &mut pb)?;
    let pd = DocumentRef::parse(&pb)?;
    let proj = Projection::new(pd.root())?;
    let opts = FindOptions {
        projection: Some(&proj),
        limit: Some(2),
        ..FindOptions::default()
    };
    let mut seen = Vec::new();
    find(&db, "m", &filter, opts, |doc| {
        seen.push((doc.root().len(), doc.root().get("x").is_some()));
        Ok(ControlFlow::Continue(()))
    })?;
    // Inclusion of x keeps _id and x.
    ensure!(seen == [(2, true), (2, true)], "{seen:?}");
    Ok(())
}

#[test]
fn errors_and_overflow_count() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = filled(&path, &[])?;
    let mut b = Vec::new();
    parse_json("{}", &mut b)?;
    let d = DocumentRef::parse(&b)?;
    let filter = Filter::new(d.root())?;
    let missing = |r: Result<u64, QueryError>| {
        matches!(r, Err(QueryError::Catalog(CatalogError::ModelNotFound)))
    };
    ensure!(missing(count(&db, "nope", &filter)));
    ensure!(missing(find(
        &db,
        "nope",
        &filter,
        FindOptions::default(),
        |_| { Ok(ControlFlow::Continue(())) }
    )));
    let zero = FindOptions {
        limit: Some(0),
        ..FindOptions::default()
    };
    ensure!(missing(find(&db, "nope", &filter, zero, |_| Ok(
        ControlFlow::Continue(())
    ))));

    // Overflow documents at 512-byte pages.
    let big = "z".repeat(3000);
    for n in 1..=12u8 {
        db.insert("m", id(n), &doc(id(n), &format!(r#"{{"s":"{big}"}}"#))?)?;
    }
    let mut cursor = db.scan("m", Bound::Unbounded, Bound::Unbounded, Direction::Forward)?;
    let mut len = 0u64;
    while cursor.next_entry(None)?.is_some() {
        len += 1;
    }
    ensure!(len == 12 && count(&db, "m", &filter)? == 12);
    ensure!(
        count(&db, "m", &{
            parse_json(r#"{"s":{"$exists":true}}"#, &mut b)?;
            Filter::new(DocumentRef::parse(&b)?.root())?
        })? == 12
    );
    Ok(())
}

fn filter_text(x: Option<u8>, lo: Option<(u8, bool)>, hi: Option<(u8, bool)>, or: bool) -> String {
    let mut parts = Vec::new();
    if let Some(x) = x {
        parts.push(format!(r#""x":{{"$gte":{x}}}"#));
    }
    let mut ops = Vec::new();
    if let Some((n, ex)) = lo {
        ops.push(format!(
            r#""{}":{}"#,
            if ex { "$gt" } else { "$gte" },
            uj(n)
        ));
    }
    if let Some((n, ex)) = hi {
        ops.push(format!(
            r#""{}":{}"#,
            if ex { "$lt" } else { "$lte" },
            uj(n)
        ));
    }
    if !ops.is_empty() {
        parts.push(format!(r#""_id":{{{}}}"#, ops.join(",")));
    }
    let body = parts.join(",");
    if or {
        format!(r#"{{"$or":[{{{body}}},{{"x":0}}]}}"#)
    } else {
        format!("{{{body}}}")
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn find_equals_brute_force(
        ns in proptest::collection::btree_set(1u8..30, 0..20),
        x in proptest::option::of(0u8..5),
        lo in proptest::option::of((0u8..31, any::<bool>())),
        hi in proptest::option::of((0u8..31, any::<bool>())),
        or in any::<bool>(),
    ) {
        let run_case = || -> Result<()> {
            let (_d, path) = temp_db()?;
            let ns: Vec<u8> = ns.iter().copied().collect();
            let db = filled(&path, &ns)?;
            let text = filter_text(x, lo, hi, or);
            let mut fb = Vec::new();
            parse_json(&text, &mut fb)?;
            let fd = DocumentRef::parse(&fb)?;
            let filter = Filter::new(fd.root())?;
            // Brute force: every document, in key order, through `matches`.
            let mut want = Vec::new();
            let mut cursor = db.scan("m", Bound::Unbounded, Bound::Unbounded, Direction::Forward)?;
            let mut v = Vec::new();
            while cursor.next_entry(Some(&mut v))?.is_some() {
                let d = DocumentRef::parse(&v)?;
                if filter.matches(d.root()) {
                    want.push(d.id().map_or(0, |u| u.as_bytes()[0]));
                }
            }
            for dir in [Direction::Forward, Direction::Reverse] {
                let opts = FindOptions { direction: dir, ..FindOptions::default() };
                let got = run(&db, "m", &text, opts)?;
                let mut w = want.clone();
                if dir == Direction::Reverse { w.reverse(); }
                ensure!(got == w, "{text} {dir:?}: {got:?} vs {w:?}");
            }
            ensure!(count(&db, "m", &filter)? == u64::try_from(want.len())?);
            Ok(())
        };
        run_case().map_err(|e| TestCaseError::fail(format!("{e:#}")))?;
    }
}
