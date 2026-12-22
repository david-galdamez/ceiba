//! Model test for `aggregate` (phase 10, step 7; ADR 0016, Q17).
//!
//! Random small documents are inserted into one model (no indexes, so the
//! scan order is `_id` order) and random pipelines of one to five stages run
//! through `aggregate`. The same pipeline runs through a naive model that
//! works on a plain `Vec<Vec<u8>>` of encoded documents, one stage after the
//! other, and the two outputs must be the same documents in the same order
//! (`order::identical`, which tells `1` from `1.0` and `-0.0` from `0.0`).
//!
//! What the model shares with the executor: the document builder and reader,
//! `Filter::matches` and `Projection::apply` (both have their own tests) and
//! `order::compare`. What it does not share: `Pipeline` and its stage
//! validation, the streaming `push`/`finish` machinery, `Acc`, `Num`, the
//! `BTreeMap` of groups and `encode_value` as the group key. The model groups
//! with a linear scan and `order::compare(..) == Equal`, computes every
//! accumulator from scratch over the members of a group, and sorts with a
//! plain stable `sort_by`.
//!
//! Pipelines are generated from specs that are resolved stage by stage
//! against the fields that exist at that point (after `$group` only `_id` and
//! the outputs exist, after `$count` only `n`), so later stages are not
//! always run on missing fields.

#[path = "support/db.rs"]
mod db;

use std::cmp::Ordering;
use std::ops::ControlFlow;

use anyhow::{Result, bail, ensure};
use ceiba::catalog::Database;
use ceiba::document::order::{compare, identical};
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid, Value, json};
use ceiba::query::filter::Filter;
use ceiba::query::pipeline::Pipeline;
use ceiba::query::projection::Projection;
use ceiba::query::{aggregate, parse_json, parse_pipeline};
use db::{new_pager, temp_db};
use proptest::prelude::*;

// ---------------------------------------------------------------- documents

/// A field value of a generated document.
#[derive(Debug, Clone)]
enum Val {
    Int(i64),
    /// An index into [`FLOATS`].
    Float(usize),
    /// An index into [`STRINGS`].
    Str(usize),
    Null,
    Bool(bool),
    Missing,
}

/// Floats that include `0.0`, `-0.0` and values equal to an int.
const FLOATS: [f64; 5] = [0.0, -0.0, 1.0, -1.0, 2.5];
const STRINGS: [&str; 3] = ["x", "y", "z"];

impl Val {
    /// The JSON text, or `None` for a missing field.
    fn json(&self) -> Option<String> {
        Some(match self {
            Self::Int(i) => i.to_string(),
            Self::Float(i) => format!("{:?}", FLOATS.get(*i).copied().unwrap_or(0.0)),
            Self::Str(i) => format!("\"{}\"", STRINGS.get(*i).copied().unwrap_or("x")),
            Self::Null => "null".to_owned(),
            Self::Bool(b) => b.to_string(),
            Self::Missing => return None,
        })
    }
}

fn val() -> impl Strategy<Value = Val> {
    prop_oneof![
        4 => (-2i64..=2).prop_map(Val::Int),
        2 => (0usize..FLOATS.len()).prop_map(Val::Float),
        2 => (0usize..STRINGS.len()).prop_map(Val::Str),
        1 => Just(Val::Null),
        1 => any::<bool>().prop_map(Val::Bool),
        2 => Just(Val::Missing),
    ]
}

/// Fields `a`, `b` and `n.x` (`n` is absent when `nx` is missing).
type DocSpec = (Val, Val, Val);

fn doc_spec() -> impl Strategy<Value = DocSpec> {
    (val(), val(), val())
}

fn doc_json(spec: &DocSpec) -> String {
    let mut parts = Vec::new();
    if let Some(a) = spec.0.json() {
        parts.push(format!("\"a\":{a}"));
    }
    if let Some(b) = spec.1.json() {
        parts.push(format!("\"b\":{b}"));
    }
    if let Some(x) = spec.2.json() {
        parts.push(format!("\"n\":{{\"x\":{x}}}"));
    }
    format!("{{{}}}", parts.join(","))
}

/// The `_id` of the `k`-th document: bytes grow with `k`, so `_id` order is
/// insertion order.
fn id(k: u8) -> Uuid {
    Uuid::from_bytes([k; 16])
}

fn encode_doc(k: u8, spec: &DocSpec) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut b = DocumentBuilder::new(&mut buf);
    b.key("_id")?;
    b.uuid(id(k))?;
    json::parse_into(&doc_json(spec), &mut b)?;
    b.finish()?;
    Ok(buf)
}

// ------------------------------------------------------------ stage specs

#[derive(Debug, Clone)]
enum StageSpec {
    Match {
        field: usize,
        op: u8,
        v: Val,
    },
    Project {
        fields: Vec<usize>,
        exclude: bool,
    },
    Skip(u8),
    Limit(u8),
    Sort {
        keys: Vec<(usize, bool)>,
        array_form: bool,
    },
    Count,
    Group {
        id_kind: u8,
        id_fields: (usize, usize),
        outs: Vec<(u8, usize, bool)>,
    },
}

fn stage_spec() -> impl Strategy<Value = StageSpec> {
    prop_oneof![
        3 => (0usize..8, 0u8..5, val())
            .prop_map(|(field, op, v)| StageSpec::Match { field, op, v }),
        2 => (prop::collection::vec(0usize..8, 1..=3), any::<bool>())
            .prop_map(|(fields, exclude)| StageSpec::Project { fields, exclude }),
        1 => (0u8..4).prop_map(StageSpec::Skip),
        1 => (1u8..6).prop_map(StageSpec::Limit),
        3 => (prop::collection::vec((0usize..8, any::<bool>()), 1..=2), any::<bool>())
            .prop_map(|(keys, array_form)| StageSpec::Sort { keys, array_form }),
        1 => Just(StageSpec::Count),
        4 => (
            0u8..3,
            (0usize..8, 0usize..8),
            prop::collection::vec((0u8..5, 0usize..8, any::<bool>()), 1..=3),
        )
            .prop_map(|(id_kind, id_fields, outs)| StageSpec::Group {
                id_kind,
                id_fields,
                outs,
            }),
    ]
}

// ------------------------------------------------------------ model stages

#[derive(Debug, Clone)]
enum GroupId {
    Null,
    Field(String),
    /// `(output name, source path)`.
    Composite(Vec<(String, String)>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccKind {
    Sum,
    Avg,
    Min,
    Max,
    Count,
}

#[derive(Debug, Clone)]
enum Arg {
    Field(String),
    /// The constant `1`.
    One,
    /// `$count` takes no argument.
    Nothing,
}

#[derive(Debug, Clone)]
enum Model {
    Match(String),
    Project(String),
    Skip(usize),
    Limit(usize),
    /// `(path, descending)` in priority order.
    Sort(Vec<(String, bool)>),
    Count(String),
    Group(GroupId, Vec<(String, AccKind, Arg)>),
}

fn pick(fields: &[String], sel: usize) -> String {
    sel.checked_rem(fields.len())
        .and_then(|i| fields.get(i))
        .cloned()
        .unwrap_or_default()
}

fn val_json(v: &Val) -> String {
    v.json().unwrap_or_else(|| "null".to_owned())
}

/// Turns the specs into the pipeline JSON text and the model stages.
fn resolve(specs: &[StageSpec]) -> (String, Vec<Model>) {
    let mut fields: Vec<String> = ["a", "b", "n.x"].map(str::to_owned).to_vec();
    let mut texts = Vec::new();
    let mut model = Vec::new();
    for spec in specs {
        match spec {
            StageSpec::Match { field, op, v } => {
                let f = pick(&fields, *field);
                let filter = match op {
                    0 => format!("{{\"{f}\":{}}}", val_json(v)),
                    1 => format!("{{\"{f}\":{{\"$gt\":{}}}}}", val_json(v)),
                    2 => format!("{{\"{f}\":{{\"$lt\":{}}}}}", val_json(v)),
                    3 => format!("{{\"{f}\":{{\"$ne\":{}}}}}", val_json(v)),
                    _ => format!("{{\"{f}\":{{\"$exists\":{}}}}}", !matches!(v, Val::Missing)),
                };
                texts.push(format!("{{\"$match\":{filter}}}"));
                model.push(Model::Match(filter));
            }
            StageSpec::Project {
                fields: sel,
                exclude,
            } => {
                let mut paths: Vec<String> = Vec::new();
                for s in sel {
                    let p = pick(&fields, *s);
                    if !paths.contains(&p) {
                        paths.push(p);
                    }
                }
                let flag = i32::from(!*exclude);
                let body: Vec<String> = paths.iter().map(|p| format!("\"{p}\":{flag}")).collect();
                let proj = format!("{{{}}}", body.join(","));
                texts.push(format!("{{\"$project\":{proj}}}"));
                model.push(Model::Project(proj));
            }
            StageSpec::Skip(n) => {
                texts.push(format!("{{\"$skip\":{n}}}"));
                model.push(Model::Skip(usize::from(*n)));
            }
            StageSpec::Limit(n) => {
                texts.push(format!("{{\"$limit\":{n}}}"));
                model.push(Model::Limit(usize::from(*n)));
            }
            StageSpec::Sort { keys, array_form } => {
                let (text, stage) = sort_stage(&fields, keys, *array_form);
                texts.push(text);
                model.push(stage);
            }
            StageSpec::Count => {
                texts.push("{\"$count\":\"n\"}".to_owned());
                model.push(Model::Count("n".to_owned()));
                fields = vec!["n".to_owned()];
            }
            StageSpec::Group {
                id_kind,
                id_fields,
                outs,
            } => {
                let (text, stage, names) = group_stage(&fields, *id_kind, *id_fields, outs);
                texts.push(text);
                model.push(stage);
                fields = names;
            }
        }
    }
    (format!("[{}]", texts.join(",")), model)
}

/// The `$sort` stage text and its model: the object form for one key (when
/// `array_form` is off), the array form otherwise. Repeated paths are dropped.
fn sort_stage(fields: &[String], keys: &[(usize, bool)], array_form: bool) -> (String, Model) {
    let mut ks: Vec<(String, bool)> = Vec::new();
    for (s, desc) in keys {
        let p = pick(fields, *s);
        if !ks.iter().any(|(q, _)| *q == p) {
            ks.push((p, *desc));
        }
    }
    let items: Vec<String> = ks
        .iter()
        .map(|(p, d)| format!("\"{p}\":{}", if *d { -1 } else { 1 }))
        .collect();
    let arg = if ks.len() == 1 && !array_form {
        format!("{{{}}}", items.join(","))
    } else {
        let objects: Vec<String> = items.iter().map(|i| format!("{{{i}}}")).collect();
        format!("[{}]", objects.join(","))
    };
    (format!("{{\"$sort\":{arg}}}"), Model::Sort(ks))
}

/// The `$group` stage text, its model and the field names it leaves.
fn group_stage(
    fields: &[String],
    id_kind: u8,
    id_fields: (usize, usize),
    outs: &[(u8, usize, bool)],
) -> (String, Model, Vec<String>) {
    let (gid, id_text) = match id_kind {
        0 => (GroupId::Null, "null".to_owned()),
        1 => {
            let f = pick(fields, id_fields.0);
            (GroupId::Field(f.clone()), format!("\"${f}\""))
        }
        _ => {
            let (x, y) = (pick(fields, id_fields.0), pick(fields, id_fields.1));
            (
                GroupId::Composite(vec![
                    ("x".to_owned(), x.clone()),
                    ("y".to_owned(), y.clone()),
                ]),
                format!("{{\"x\":\"${x}\",\"y\":\"${y}\"}}"),
            )
        }
    };
    let mut body = vec![format!("\"_id\":{id_text}")];
    let mut accs = Vec::new();
    let mut names = vec!["_id".to_owned()];
    for (i, (kind, f, one)) in outs.iter().enumerate() {
        let name = format!("o{i}");
        let field = pick(fields, *f);
        let (kind, text, arg) = match kind {
            0 if *one => (AccKind::Sum, "{\"$sum\":1}".to_owned(), Arg::One),
            0 => (
                AccKind::Sum,
                format!("{{\"$sum\":\"${field}\"}}"),
                Arg::Field(field),
            ),
            1 => (
                AccKind::Avg,
                format!("{{\"$avg\":\"${field}\"}}"),
                Arg::Field(field),
            ),
            2 => (
                AccKind::Min,
                format!("{{\"$min\":\"${field}\"}}"),
                Arg::Field(field),
            ),
            3 => (
                AccKind::Max,
                format!("{{\"$max\":\"${field}\"}}"),
                Arg::Field(field),
            ),
            _ => (AccKind::Count, "{\"$count\":{}}".to_owned(), Arg::Nothing),
        };
        body.push(format!("\"{name}\":{text}"));
        names.push(name.clone());
        accs.push((name, kind, arg));
    }
    (
        format!("{{\"$group\":{{{}}}}}", body.join(",")),
        Model::Group(gid, accs),
        names,
    )
}

// ------------------------------------------------------------ the model

fn path_value<'a>(doc: &DocumentRef<'a>, path: &str) -> Option<Value<'a>> {
    doc.root().get_path(path)
}

/// Applies the model stage to the encoded documents.
fn apply(stage: &Model, docs: &[Vec<u8>]) -> Result<Vec<Vec<u8>>> {
    match stage {
        Model::Match(text) => {
            let mut f = Vec::new();
            parse_json(text, &mut f)?;
            let fdoc = DocumentRef::parse(&f)?;
            let filter = Filter::new(fdoc.root())?;
            let mut out = Vec::new();
            for d in docs {
                if filter.matches(DocumentRef::parse(d)?.root()) {
                    out.push(d.clone());
                }
            }
            Ok(out)
        }
        Model::Project(text) => {
            let mut p = Vec::new();
            parse_json(text, &mut p)?;
            let pdoc = DocumentRef::parse(&p)?;
            let proj = Projection::new(pdoc.root())?;
            let mut out = Vec::new();
            for d in docs {
                let mut buf = Vec::new();
                proj.apply(DocumentRef::parse(d)?.root(), &mut buf)?;
                out.push(buf);
            }
            Ok(out)
        }
        Model::Skip(n) => Ok(docs.iter().skip(*n).cloned().collect()),
        Model::Limit(n) => Ok(docs.iter().take(*n).cloned().collect()),
        Model::Sort(keys) => {
            let mut parsed = Vec::new();
            for (i, d) in docs.iter().enumerate() {
                parsed.push((DocumentRef::parse(d)?, i));
            }
            parsed.sort_by(|(l, _), (r, _)| {
                for (path, desc) in keys {
                    let lv = path_value(l, path).unwrap_or(Value::Null);
                    let rv = path_value(r, path).unwrap_or(Value::Null);
                    let ord = compare(lv, rv);
                    let ord = if *desc { ord.reverse() } else { ord };
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                Ordering::Equal
            });
            Ok(parsed
                .iter()
                .filter_map(|(_, i)| docs.get(*i).cloned())
                .collect())
        }
        Model::Count(name) => {
            if docs.is_empty() {
                return Ok(Vec::new());
            }
            let mut buf = Vec::new();
            let mut b = DocumentBuilder::new(&mut buf);
            b.key(name)?;
            b.int64(i64::try_from(docs.len())?)?;
            b.finish()?;
            Ok(vec![buf])
        }
        Model::Group(gid, outs) => group(gid, outs, docs),
    }
}

/// The `_id` of `doc` as a mini document `{"_id": v}`.
fn group_id_doc(gid: &GroupId, doc: &DocumentRef<'_>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("_id")?;
    match gid {
        GroupId::Null => b.null()?,
        GroupId::Field(p) => match path_value(doc, p) {
            Some(v) => b.value(v)?,
            None => b.null()?,
        },
        GroupId::Composite(fields) => {
            b.begin_object()?;
            for (name, p) in fields {
                if let Some(v) = path_value(doc, p) {
                    b.key(name)?;
                    b.value(v)?;
                }
            }
            b.end()?;
        }
    }
    b.finish()?;
    Ok(out)
}

fn id_of<'a>(mini: &'a DocumentRef<'a>) -> Result<Value<'a>> {
    match mini.root().get("_id") {
        Some(v) => Ok(v),
        None => bail!("group id without _id"),
    }
}

fn group(gid: &GroupId, outs: &[(String, AccKind, Arg)], docs: &[Vec<u8>]) -> Result<Vec<Vec<u8>>> {
    let mut parsed = Vec::new();
    for d in docs {
        parsed.push(DocumentRef::parse(d)?);
    }
    // A linear scan over the groups: `(id mini document, member indices)`.
    // The first document of a group keeps its `_id` spelling (`1` or `1.0`).
    let mut groups: Vec<(Vec<u8>, Vec<usize>)> = Vec::new();
    for (i, d) in parsed.iter().enumerate() {
        let mini = group_id_doc(gid, d)?;
        let mut found = None;
        for (n, (held, _)) in groups.iter().enumerate() {
            let held = DocumentRef::parse(held)?;
            let new = DocumentRef::parse(&mini)?;
            if compare(id_of(&new)?, id_of(&held)?) == Ordering::Equal {
                found = Some(n);
                break;
            }
        }
        match found.and_then(|n| groups.get_mut(n)) {
            Some((_, members)) => members.push(i),
            None => groups.push((mini, vec![i])),
        }
    }
    // Groups are never equal to each other, so the sort has no ties.
    let mut keyed = Vec::new();
    for (mini, members) in &groups {
        keyed.push((DocumentRef::parse(mini)?, members));
    }
    let mut sorted = Vec::new();
    for (mini, members) in &keyed {
        sorted.push((id_of(mini)?, members));
    }
    sorted.sort_by(|(l, _), (r, _)| compare(*l, *r));

    let mut out = Vec::new();
    for (id_value, members) in sorted {
        let mut buf = Vec::new();
        let mut b = DocumentBuilder::new(&mut buf);
        b.key("_id")?;
        b.value(id_value)?;
        for (name, kind, arg) in outs {
            let values: Vec<Option<Value<'_>>> = members
                .iter()
                .map(|i| {
                    let d = parsed.get(*i)?;
                    match arg {
                        Arg::Field(p) => path_value(d, p),
                        Arg::One => Some(Value::Int64(1)),
                        Arg::Nothing => None,
                    }
                })
                .collect();
            b.key(name)?;
            accumulate(*kind, &values, members.len(), &mut b)?;
        }
        b.finish()?;
        out.push(buf);
    }
    Ok(out)
}

fn to_f64(i: i64) -> Result<f64> {
    Ok(f64::from(i32::try_from(i)?))
}

/// Sum of the numbers in `values`: int64 with checked addition until the
/// first float, then f64. Returns `(sum as int, sum as float, is float, how
/// many numbers)`.
fn total(values: &[Option<Value<'_>>]) -> Result<(i64, f64, bool, u32)> {
    let (mut int, mut float, mut is_float, mut n) = (0i64, 0.0f64, false, 0u32);
    for v in values.iter().flatten() {
        match *v {
            Value::Int64(i) if is_float => float += to_f64(i)?,
            Value::Int64(i) => match int.checked_add(i) {
                Some(s) => int = s,
                None => bail!("model sum overflow"),
            },
            Value::Float64(f) => {
                if !is_float {
                    float = to_f64(int)?;
                    is_float = true;
                }
                float += f;
            }
            _ => continue,
        }
        n = n.saturating_add(1);
    }
    Ok((int, float, is_float, n))
}

fn accumulate(
    kind: AccKind,
    values: &[Option<Value<'_>>],
    members: usize,
    b: &mut DocumentBuilder<'_>,
) -> Result<()> {
    match kind {
        AccKind::Sum => {
            let (int, float, is_float, _) = total(values)?;
            if is_float {
                b.float64(float)?;
            } else {
                b.int64(int)?;
            }
        }
        AccKind::Avg => {
            let (int, float, is_float, n) = total(values)?;
            if n == 0 {
                b.null()?;
            } else {
                let sum = if is_float { float } else { to_f64(int)? };
                b.float64(sum / f64::from(n))?;
            }
        }
        AccKind::Min | AccKind::Max => {
            let want = if kind == AccKind::Min {
                Ordering::Less
            } else {
                Ordering::Greater
            };
            let mut best: Option<Value<'_>> = None;
            for v in values.iter().flatten() {
                if matches!(v, Value::Null) {
                    continue;
                }
                // Only a strictly better value replaces the first one seen.
                if best.is_none_or(|cur| compare(*v, cur) == want) {
                    best = Some(*v);
                }
            }
            match best {
                Some(v) => b.value(v)?,
                None => b.null()?,
            }
        }
        AccKind::Count => b.int64(i64::try_from(members)?)?,
    }
    Ok(())
}

// ------------------------------------------------------------ the test

fn run_case(docs: &[DocSpec], specs: &[StageSpec]) -> Result<()> {
    let (text, model) = resolve(specs);
    let context = format!(
        "pipeline {text}, documents {:?}",
        docs.iter().map(doc_json).collect::<Vec<_>>()
    );

    let (_dir, path) = temp_db()?;
    let mut db = Database::from_pager(new_pager(&path)?)?;
    db.create_model("m", None)?;
    let mut input = Vec::new();
    for (k, spec) in (1u8..).zip(docs) {
        let bytes = encode_doc(k, spec)?;
        db.insert("m", id(k), &bytes)?;
        input.push(bytes);
    }

    // The naive model.
    let mut expected = input;
    for stage in &model {
        expected = apply(stage, &expected)?;
    }
    let mut expected_docs = Vec::new();
    for e in &expected {
        expected_docs.push(DocumentRef::parse(e)?);
    }

    // The executor.
    let mut bytes = Vec::new();
    parse_pipeline(&text, &mut bytes)?;
    let parsed = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(stages)) = parsed.root().get("pipeline") else {
        bail!("no pipeline in {text}");
    };
    let p = Pipeline::new(stages)?;
    let mut seen = 0usize;
    let mut failure: Option<String> = None;
    aggregate(&db, "m", &p, |doc| {
        if failure.is_none() {
            let same = expected_docs
                .get(seen)
                .is_some_and(|e| identical(Value::Object(e.root()), Value::Object(doc.root())));
            if !same {
                failure = Some(format!("output document {seen} differs"));
            }
        }
        seen = seen.saturating_add(1);
        Ok(ControlFlow::Continue(()))
    })?;
    if let Some(f) = failure {
        bail!("{f}: {context}");
    }
    ensure!(
        seen == expected_docs.len(),
        "executor returned {seen} documents, model {}: {context}",
        expected_docs.len()
    );
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn prop_aggregate_matches_model(
        docs in prop::collection::vec(doc_spec(), 0..=25),
        specs in prop::collection::vec(stage_spec(), 1..=5),
    ) {
        run_case(&docs, &specs).map_err(|e| TestCaseError::fail(format!("{e:#}")))?;
    }
}
