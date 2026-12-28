//! Index-backed `$sort` (Phase 10, step 8; ADR 0016, section 11): the same
//! pipeline run with the planner's index order and with the scan forced by
//! `FORCE_SCAN` (an in-memory sort) must give the same sort keys. Ties may come
//! in a different order, so only the sort keys are compared.

use anyhow::ensure;
use proptest::prelude::*;

use super::super::exec::FORCE_SCAN;
use super::{Pipeline, aggregate, explain_aggregate};
use crate::catalog::Database;
use crate::document::{DocumentBuilder, DocumentRef, Uuid, Value, json};
use crate::query::parse_pipeline;
use crate::storage::pager::disk::{Pager, PagerOptions};
use crate::storage::pager::types::PageSize;
use crate::storage::wal::log::SyncMode;

/// Age of a generated document: absent, null, or an integer.
type Age = Option<Option<i64>>;

fn id(n: u16) -> Uuid {
    let [hi, lo] = n.to_be_bytes();
    Uuid::from_bytes([hi, lo, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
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
    for (n, (age, city)) in (0_u16..).zip(docs) {
        let age_json = match age {
            None => String::new(),
            Some(None) => r#""age":null,"#.to_owned(),
            Some(Some(a)) => format!(r#""age":{a},"#),
        };
        let mut buf = Vec::new();
        let mut b = DocumentBuilder::new(&mut buf);
        b.key("_id")?;
        b.uuid(id(n))?;
        json::parse_into(
            &format!(r#"{{{age_json}"city":"c{city}","n":{n}}}"#),
            &mut b,
        )?;
        b.finish()?;
        db.insert("m", id(n), &buf)?;
    }
    Ok(db)
}

/// Runs `text` and returns the sort `keys` of each output, as text.
fn run(db: &Database, text: &str, keys: &[&str]) -> anyhow::Result<Vec<String>> {
    let mut bytes = Vec::new();
    parse_pipeline(text, &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    let mut out = Vec::new();
    aggregate(db, "m", &p, |doc| {
        let r = doc.root();
        out.push(format!(
            "{:?}",
            keys.iter()
                .map(|k| r.get(k).unwrap_or(Value::Null))
                .collect::<Vec<_>>()
        ));
        Ok(std::ops::ControlFlow::Continue(()))
    })?;
    Ok(out)
}

fn plan_of(db: &Database, text: &str) -> anyhow::Result<String> {
    let mut bytes = Vec::new();
    parse_pipeline(text, &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    Ok(explain_aggregate(db, "m", &p, |plan| plan.to_string())?)
}

#[test]
fn sort_uses_the_index_and_a_plain_scan_otherwise() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = build(dir.path(), "a.db", &[(Some(Some(3)), 1), (None, 2)])?;
    let sort = |s: &str| plan_of(&db, &format!(r#"[{{"$sort":{s}}}]"#));
    ensure!(sort(r#"{"age":1}"#)?.starts_with("IndexScan by_age "));
    ensure!(sort(r#"{"city":-1}"#)?.starts_with("IndexScan by_city "));
    ensure!(sort(r#"{"_id":1}"#)? == "CollectionScan");
    ensure!(sort(r#"{"n":1}"#)? == "CollectionScan");
    Ok(())
}

/// A pipeline, and the fields it sorts by.
fn pipeline() -> impl Strategy<Value = (String, &'static [&'static str])> {
    let sort = prop_oneof![
        Just((r#"{"age":1}"#, &["age"][..])),
        Just((r#"{"age":-1}"#, &["age"][..])),
        Just((r#"{"city":1}"#, &["city"][..])),
        Just((r#"{"city":-1}"#, &["city"][..])),
        Just((r#"{"_id":1}"#, &["_id"][..])),
        Just((r#"{"_id":-1}"#, &["_id"][..])),
        Just((r#"[{"age":1},{"city":1}]"#, &["age", "city"][..])),
        Just((r#"[{"age":-1},{"city":-1}]"#, &["age", "city"][..])),
        Just((r#"[{"age":1},{"city":-1}]"#, &["age", "city"][..])),
        Just((r#"{"n":1}"#, &["n"][..])),
    ];
    let head = prop_oneof![
        Just(String::new()),
        Just(r#"{"$match":{"age":{"$gte":2}}},"#.to_owned()),
        Just(r#"{"$match":{"city":"c1"}},"#.to_owned()),
        Just(r#"{"$match":{"n":{"$lt":20}}},"#.to_owned()),
    ];
    let limit = prop_oneof![Just(String::new()), Just(r#",{"$limit":5}"#.to_owned())];
    (head, sort, limit).prop_map(|(h, (s, keys), l)| (format!(r#"[{h}{{"$sort":{s}}}{l}]"#), keys))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn index_sort_matches_forced_scan(
        docs in prop::collection::vec(
            (
                prop_oneof![
                    Just(None),
                    Just(Some(None)),
                    (0_i64..6).prop_map(|a| Some(Some(a))),
                ],
                0_u8..4,
            ),
            0..80,
        ),
        (text, keys) in pipeline(),
    ) {
        let run_all = || -> anyhow::Result<()> {
            let dir = tempfile::tempdir()?;
            let db = build(dir.path(), "a.db", &docs)?;
            FORCE_SCAN.set(true);
            let expected = run(&db, &text, keys);
            FORCE_SCAN.set(false);
            let got = run(&db, &text, keys)?;
            ensure!(got == expected?, "differs for {text}");
            Ok(())
        };
        let result = run_all();
        FORCE_SCAN.set(false);
        prop_assert!(result.is_ok(), "{result:?}");
    }
}
