//! A model-based test of index plans (Phase 8, step 9): the same filter run
//! with the planner's index plan and with the scan forced by `FORCE_SCAN` must
//! give the same documents, and `delete_many` must leave the same model.

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use anyhow::{Context, ensure};
use proptest::prelude::*;

use super::{FORCE_SCAN, FindOptions, count, delete_many, find};
use crate::catalog::Database;
use crate::document::{DocumentBuilder, DocumentRef, Uuid, Value, json};
use crate::query::filter::Filter;
use crate::query::parse_json;
use crate::storage::pager::disk::{Pager, PagerOptions};
use crate::storage::pager::types::PageSize;
use crate::storage::wal::log::SyncMode;

/// Age of a generated document: absent, null, or an integer.
type Age = Option<Option<i64>>;

fn id(n: u16) -> Uuid {
    let [hi, lo] = n.to_be_bytes();
    Uuid::from_bytes([hi, lo, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
}

fn doc_bytes(n: u16, age: Age, city: u8) -> anyhow::Result<Vec<u8>> {
    let age_json = match age {
        None => String::new(),
        Some(None) => r#""age":null,"#.to_owned(),
        Some(Some(a)) => format!(r#""age":{a},"#),
    };
    let text = format!(r#"{{{age_json}"city":"c{city}","n":{n}}}"#);
    let mut buf = Vec::new();
    let mut b = DocumentBuilder::new(&mut buf);
    b.key("_id")?;
    b.uuid(id(n))?;
    json::parse_into(&text, &mut b)?;
    b.finish()?;
    Ok(buf)
}

fn build(dir: &std::path::Path, name: &str, docs: &[(Age, u8)]) -> anyhow::Result<Database> {
    let mut pager = Pager::create(
        &dir.join(name),
        PagerOptions {
            page_size: PageSize::new(512)?,
        },
    )?;
    pager.set_sync_mode(SyncMode::Off);
    let mut db = Database::from_pager(pager)?;
    db.create_model("m", None)?;
    db.create_index("m", "by_age", &["age"], false)?;
    db.create_index("m", "by_age_city", &["age", "city"], false)?;
    db.create_index("m", "by_city", &["city"], false)?;
    db.create_index("m", "by_n", &["n"], true)?;
    for (n, (age, city)) in (0_u16..).zip(docs) {
        db.insert("m", id(n), &doc_bytes(n, *age, *city)?)?;
    }
    Ok(db)
}

fn ids(db: &Database, filter: &str) -> anyhow::Result<BTreeSet<Vec<u8>>> {
    let mut f = Vec::new();
    parse_json(filter, &mut f)?;
    let f = DocumentRef::parse(&f)?;
    let filter = Filter::new(f.root())?;
    let mut out = BTreeSet::new();
    let n = find(db, "m", &filter, FindOptions::default(), |d| {
        let Some(Value::Uuid(u)) = d.root().get("_id") else {
            return Ok(ControlFlow::Break(()));
        };
        out.insert(u.as_bytes().to_vec());
        Ok(ControlFlow::Continue(()))
    })?;
    ensure!(
        n == u64::try_from(out.len())?,
        "a document was visited twice"
    );
    ensure!(count(db, "m", &filter)? == n);
    Ok(out)
}

fn run_delete(db: &mut Database, filter: &str) -> anyhow::Result<u64> {
    let mut f = Vec::new();
    parse_json(filter, &mut f)?;
    let f = DocumentRef::parse(&f)?;
    Ok(delete_many(db, "m", &Filter::new(f.root())?)?)
}

fn age_clause() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        Just(None),
        (0_i64..6).prop_map(|a| Some(format!(r#""age":{a}"#))),
        Just(Some(r#""age":null"#.to_owned())),
        (0_i64..6).prop_map(|a| Some(format!(r#""age":{{"$gt":{a}}}"#))),
        (0_i64..6).prop_map(|a| Some(format!(r#""age":{{"$lte":{a}}}"#))),
        (0_i64..6, 0_i64..6).prop_map(|(a, b)| Some(format!(r#""age":{{"$gte":{a},"$lt":{b}}}"#))),
    ]
}

fn city_clause() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        Just(None),
        (0_u8..4).prop_map(|c| Some(format!(r#""city":"c{c}""#))),
        (0_u8..4).prop_map(|c| Some(format!(r#""city":{{"$gt":"c{c}"}}"#))),
    ]
}

fn n_clause() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        3 => Just(None),
        1 => (0_u16..90).prop_map(|n| Some(format!(r#""n":{n}"#))),
        1 => (0_u16..90).prop_map(|n| Some(format!(r#""n":{{"$gte":{n}}}"#))),
    ]
}

fn filter_text() -> impl Strategy<Value = String> {
    (age_clause(), city_clause(), n_clause()).prop_map(|(a, c, n)| {
        let parts: Vec<String> = vec![a, c, n].into_iter().flatten().collect();
        format!("{{{}}}", parts.join(","))
    })
}

fn docs() -> impl Strategy<Value = Vec<(Age, u8)>> {
    let age = prop_oneof![
        Just(None),
        Just(Some(None)),
        (0_i64..6).prop_map(|a| Some(Some(a))),
    ];
    prop::collection::vec((age, 0_u8..4), 0..80)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn index_plan_matches_forced_scan(docs in docs(), filter in filter_text()) {
        let run = || -> anyhow::Result<()> {
            let dir = tempfile::tempdir()?;
            let mut with_index = build(dir.path(), "a.db", &docs)?;
            let mut forced = build(dir.path(), "b.db", &docs)?;

            FORCE_SCAN.set(true);
            let expected = ids(&forced, &filter);
            FORCE_SCAN.set(false);
            let expected = expected?;
            let got = ids(&with_index, &filter)?;
            ensure!(got == expected, "find differs for {filter}");

            let deleted = run_delete(&mut with_index, &filter)?;
            FORCE_SCAN.set(true);
            let deleted_forced = run_delete(&mut forced, &filter);
            FORCE_SCAN.set(false);
            ensure!(deleted == deleted_forced?, "delete count differs for {filter}");
            ensure!(deleted == u64::try_from(expected.len())?);
            with_index.verify().context("verify after indexed delete")?;
            forced.verify().context("verify after forced delete")?;
            ensure!(ids(&with_index, "{}")? == ids(&forced, "{}")?);
            Ok(())
        };
        let result = run();
        FORCE_SCAN.set(false);
        prop_assert!(result.is_ok(), "{result:?}");
    }
}
