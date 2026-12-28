//! Push executor for aggregation pipelines (ADR 0016, sections 6, 10, 12
//! and 14).
//!
//! `aggregate` plans the head `$match` (if any) like `find`, scans inside
//! `ReadView::read_model`, and pushes each candidate document through the
//! stages. `$match`, `$project`, `$skip` and `$limit` stream; `$count` blocks
//! and emits from `finish`.
//!
//! `$sort` blocks too: `push` copies each document into one arena and
//! `finish` sorts and emits them (ADR 0016, Q7 and Q8).
//!
//! `$group` blocks as well: `push` finds the group of each document in a
//! `BTreeMap` keyed by `index::encode_value` of the `_id` and feeds its
//! accumulators; `finish` emits one document per group, in `_id` order
//! (ADR 0016, Q7 and Q9).
//!
//! `Break` means "stop sending upstream". A stage returns it when it needs no
//! more input (`$limit`) or when the sink asked to stop; it travels back up
//! the chain to `read_scan`, which stops the B+Tree scan. `finish` is separate
//! and always visits every stage in order, so a blocking stage after a `Break`
//! still emits (`[$limit 2, $count]` counts 2).

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::mem::size_of;
use std::ops::{ControlFlow, Range};

use super::exec::{choose_head, read_scan};
use super::group::{Acc, eval};
use super::path::FieldPath;
use super::pipeline::{Direction as SortDirection, GroupId, GroupSpec, Pipeline, SortSpec, Stage};
use super::plan::{IndexKeys, Plan};
use super::{MAX_PIPELINE_STAGES, MAX_STAGE_BYTES, QueryError};
use crate::catalog::ReadSource;
use crate::document::order::compare;
use crate::document::{DocumentBuilder, DocumentError, DocumentRef, ObjectRef, Value};
use crate::index::encode_value;

/// What the stages hand to the user callback.
type Flow = Result<ControlFlow<()>, QueryError>;

/// Fixed bytes charged per `$group` group, on top of its key, `_id` document
/// and accumulators (map node and `Vec` headers, approximately).
const GROUP_OVERHEAD: usize = 128;

/// One `$group` group (ADR 0016, Q7): the first-seen `_id` as a
/// mini-document `{"_id": v}` and one accumulator per output.
#[derive(Debug)]
struct Group {
    id: Vec<u8>,
    accs: Vec<Acc>,
}

/// Bytes held by a `$min` or `$max` extreme.
const fn held_bytes(acc: &Acc) -> usize {
    match acc {
        Acc::Min(Some(b)) | Acc::Max(Some(b)) => b.len(),
        _ => 0,
    }
}

/// Per-stage cur: a counter, a reused output buffer, the `$sort` arena and
/// the `$group` map.
///
/// `n` is the documents skipped (`$skip`), passed (`$limit`) or counted
/// (`$count`). `buf` holds the projected, `$count` or `$group` output
/// document (and, while `$group` runs, the `_id` mini-document). `arena` and
/// `spans` hold the documents `$sort` has collected: the bytes of document
/// `i` are `arena[spans[i]]`. `groups` maps the encoded `_id` to its group,
/// `key` is the scratch for that encoding and `bytes` the approximate size.
#[derive(Debug, Default)]
struct State {
    n: u64,
    buf: Vec<u8>,
    arena: Vec<u8>,
    spans: Vec<Range<usize>>,
    groups: BTreeMap<Vec<u8>, Group>,
    key: Vec<u8>,
    bytes: usize,
    /// Set on a `$sort` that the scan order replaces: documents pass through.
    pass: bool,
}

impl State {
    /// Copies `bytes` into the arena, or fails when the stage would hold more
    /// than `max_bytes` (document bytes plus one span per document).
    fn collect(&mut self, bytes: &[u8], max_bytes: usize) -> Result<(), QueryError> {
        let start = self.arena.len();
        let end = start.checked_add(bytes.len());
        let spans_len = self.spans.len().checked_add(1);
        let total = end.and_then(|e| {
            spans_len
                .and_then(|n| n.checked_mul(size_of::<Range<usize>>()))
                .and_then(|s| s.checked_add(e))
        });
        let (Some(end), Some(total)) = (end, total) else {
            return Err(QueryError::MemoryLimit { stage: "$sort" });
        };
        if total > max_bytes {
            return Err(QueryError::MemoryLimit { stage: "$sort" });
        }
        self.arena.extend_from_slice(bytes);
        self.spans.push(start..end);
        Ok(())
    }

    /// Adds `n` bytes to the `$group` size, or fails over `max_bytes`.
    const fn charge(&mut self, n: usize, max_bytes: usize) -> Result<(), QueryError> {
        match self.bytes.checked_add(n) {
            Some(total) if total <= max_bytes => {
                self.bytes = total;
                Ok(())
            }
            _ => Err(QueryError::MemoryLimit { stage: "$group" }),
        }
    }

    /// Puts `doc` in its group, creating the group on first sight, and feeds
    /// the accumulators.
    ///
    /// The `_id` is built as a mini-document `{"_id": v}` in `buf`: a scalar
    /// expression (missing is null) or, for a composite `_id`, an object of
    /// the evaluated fields (a missing field is omitted). The group key is
    /// `encode_value` of that `_id` value; the builder sorts object keys, so
    /// the key does not depend on the order they were written.
    fn add_group(
        &mut self,
        spec: &GroupSpec<'_>,
        doc: ObjectRef<'_>,
        max_bytes: usize,
    ) -> Result<(), QueryError> {
        let Some(id) = spec.id() else {
            return Err(QueryError::InvalidPipeline {
                path: "$group._id".to_owned(),
                reason: "missing _id",
            });
        };
        self.buf.clear();
        let mut b = DocumentBuilder::new(&mut self.buf);
        b.key("_id")?;
        match id {
            GroupId::Single(expr) => match eval(expr, doc) {
                Some(v) => b.value(v)?,
                None => b.null()?,
            },
            GroupId::Composite(fields) => {
                b.begin_object()?;
                for (name, expr) in GroupSpec::id_fields(fields) {
                    if let Some(v) = eval(expr, doc) {
                        b.key(name)?;
                        b.value(v)?;
                    }
                }
                b.end()?;
            }
        }
        b.finish()?;
        let mini = DocumentRef::parse(&self.buf)?;
        let id_value = mini.root().get("_id").ok_or(DocumentError::Truncated)?;
        self.key.clear();
        encode_value(id_value, &mut self.key)?;

        if !self.groups.contains_key(self.key.as_slice()) {
            let accs: Vec<Acc> = spec.outputs().map(|(_, kind, _)| Acc::new(kind)).collect();
            let cost = accs
                .len()
                .checked_mul(size_of::<Acc>())
                .and_then(|a| a.checked_add(self.key.len()))
                .and_then(|a| a.checked_add(self.buf.len()))
                .and_then(|a| a.checked_add(GROUP_OVERHEAD));
            self.charge(cost.unwrap_or(usize::MAX), max_bytes)?;
            // Owned copies: the group outlives the scan buffer (ADR 0016, Q7).
            self.groups.insert(
                self.key.clone(),
                Group {
                    id: self.buf.clone(),
                    accs,
                },
            );
        }
        let group = self.groups.get_mut(self.key.as_slice()).ok_or_else(|| {
            QueryError::InvalidPipeline {
                path: "$group".to_owned(),
                reason: "group not found",
            }
        })?;
        let mut grown = 0usize;
        let mut shrunk = 0usize;
        for ((name, _, expr), acc) in spec.outputs().zip(group.accs.iter_mut()) {
            let before = held_bytes(acc);
            acc.add(expr.and_then(|e| eval(e, doc)), name)?;
            let after = held_bytes(acc);
            grown = grown.saturating_add(after.saturating_sub(before));
            shrunk = shrunk.saturating_add(before.saturating_sub(after));
        }
        self.bytes = self.bytes.saturating_sub(shrunk);
        self.charge(grown, max_bytes)
    }
}

/// Emits one document per `$group` group, in `_id` order, and pushes it
/// downstream. Stops at `Break`.
fn flush_group(
    spec: &GroupSpec<'_>,
    cur: &mut State,
    rest: &[Stage<'_>],
    rest_slots: &mut [State],
    max_bytes: usize,
    sink: &mut impl FnMut(DocumentRef<'_>) -> Flow,
) -> Result<(), QueryError> {
    for group in cur.groups.values() {
        let held = DocumentRef::parse(&group.id)?;
        let id_value = held.root().get("_id").ok_or(DocumentError::Truncated)?;
        cur.buf.clear();
        let mut b = DocumentBuilder::new(&mut cur.buf);
        b.key("_id")?;
        b.value(id_value)?;
        for ((name, _, _), acc) in spec.outputs().zip(&group.accs) {
            b.key(name)?;
            acc.write(&mut b)?;
        }
        b.finish()?;
        let out = DocumentRef::parse(&cur.buf)?;
        if push(rest, rest_slots, out, max_bytes, sink)?.is_break() {
            break;
        }
    }
    Ok(())
}

/// Compares two documents by the sort keys, in priority order. Missing sorts
/// as null; a descending key reverses its comparison. Never fails.
fn compare_docs(
    keys: &[(FieldPath<'_>, SortDirection)],
    a: &DocumentRef<'_>,
    b: &DocumentRef<'_>,
) -> Ordering {
    for (path, dir) in keys {
        let l = a.root().get_path(path.as_str()).unwrap_or(Value::Null);
        let r = b.root().get_path(path.as_str()).unwrap_or(Value::Null);
        let ord = match dir {
            SortDirection::Asc => compare(l, r),
            SortDirection::Desc => compare(r, l),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

/// Sorts the documents collected by `$sort` and pushes them downstream.
fn flush_sort(
    spec: &SortSpec<'_>,
    cur: &State,
    rest: &[Stage<'_>],
    rest_slots: &mut [State],
    max_bytes: usize,
    sink: &mut impl FnMut(DocumentRef<'_>) -> Flow,
) -> Result<(), QueryError> {
    // The arena is frozen now, so each span is parsed once and borrowed.
    let mut docs = Vec::with_capacity(cur.spans.len());
    for span in &cur.spans {
        let bytes = cur
            .arena
            .get(span.clone())
            .ok_or(DocumentError::Truncated)?;
        docs.push(DocumentRef::parse(bytes)?);
    }
    let keys: Vec<_> = spec.keys().collect();
    // `sort_by` is stable: ties keep scan order (ADR 0016, Q8).
    docs.sort_by(|a, b| compare_docs(&keys, a, b));
    for doc in docs {
        if push(rest, rest_slots, doc, max_bytes, sink)?.is_break() {
            break;
        }
    }
    Ok(())
}

/// Sends `doc` through `stages`, then to `sink`. `slots` has one entry per
/// stage. Returns `Break` when no more input is wanted.
fn push(
    stages: &[Stage<'_>],
    slots: &mut [State],
    doc: DocumentRef<'_>,
    max_bytes: usize,
    sink: &mut impl FnMut(DocumentRef<'_>) -> Flow,
) -> Flow {
    let (Some((stage, rest)), Some((cur, rest_slots))) =
        (stages.split_first(), slots.split_first_mut())
    else {
        return sink(doc);
    };
    match stage {
        Stage::Match(filter) => {
            if filter.matches(doc.root()) {
                push(rest, rest_slots, doc, max_bytes, sink)
            } else {
                Ok(ControlFlow::Continue(()))
            }
        }
        Stage::Project(projection) => {
            projection.apply(doc.root(), &mut cur.buf)?;
            push(
                rest,
                rest_slots,
                DocumentRef::parse(&cur.buf)?,
                max_bytes,
                sink,
            )
        }
        Stage::Skip(n) => {
            if cur.n < *n {
                cur.n = cur.n.saturating_add(1);
                Ok(ControlFlow::Continue(()))
            } else {
                push(rest, rest_slots, doc, max_bytes, sink)
            }
        }
        Stage::Limit(n) => {
            if cur.n >= *n {
                return Ok(ControlFlow::Break(()));
            }
            let flow = push(rest, rest_slots, doc, max_bytes, sink)?;
            cur.n = cur.n.saturating_add(1);
            if flow.is_break() || cur.n >= *n {
                Ok(ControlFlow::Break(()))
            } else {
                Ok(ControlFlow::Continue(()))
            }
        }
        Stage::Count(_) => {
            cur.n = cur.n.saturating_add(1);
            Ok(ControlFlow::Continue(()))
        }
        Stage::Group(spec) => {
            cur.add_group(spec, doc.root(), max_bytes)?;
            Ok(ControlFlow::Continue(()))
        }
        Stage::Sort(_) if cur.pass => push(rest, rest_slots, doc, max_bytes, sink),
        Stage::Sort(_) => {
            // The scan buffer is overwritten by the next entry, so the
            // document cannot be borrowed: copy it into the arena.
            cur.collect(doc.as_bytes(), max_bytes)?;
            Ok(ControlFlow::Continue(()))
        }
    }
}

/// Flushes the blocking stages, in order. Every stage is visited even when a
/// downstream stage answered `Break` to an earlier flush, because a later
/// blocking stage still holds its own input.
fn finish(
    stages: &[Stage<'_>],
    slots: &mut [State],
    max_bytes: usize,
    sink: &mut impl FnMut(DocumentRef<'_>) -> Flow,
) -> Result<(), QueryError> {
    let (Some((stage, rest)), Some((cur, rest_slots))) =
        (stages.split_first(), slots.split_first_mut())
    else {
        return Ok(());
    };
    match stage {
        Stage::Count(name) if cur.n > 0 => {
            cur.buf.clear();
            let mut b = DocumentBuilder::new(&mut cur.buf);
            b.key(name)?;
            b.int64(i64::try_from(cur.n).unwrap_or(i64::MAX))?;
            b.finish()?;
            let _flow = push(
                rest,
                rest_slots,
                DocumentRef::parse(&cur.buf)?,
                max_bytes,
                sink,
            )?;
        }
        Stage::Sort(spec) => flush_sort(spec, cur, rest, rest_slots, max_bytes, sink)?,
        Stage::Group(spec) => flush_group(spec, cur, rest, rest_slots, max_bytes, sink)?,
        _ => {}
    }
    finish(rest, rest_slots, max_bytes, sink)
}

/// Runs the pipeline `p` over `model` and calls `f` with each output document.
///
/// Returns how many documents were passed to `f`. `f` returning `Break` stops
/// the scan, and the blocking stages after it still flush, but `f` is not
/// called again.
///
/// Read only. Inside an open transaction it sees the transaction's writes, and
/// in a doomed transaction it fails with `TransactionAborted` (ADR 0016,
/// section 14).
///
/// # Errors
/// `MemoryLimit` when a `$sort` or `$group` holds more than `MAX_STAGE_BYTES`
/// (nothing is emitted by that stage), `Key` (an `_id` that cannot be
/// encoded, never for valid documents), `Catalog` (for example `ModelNotFound`), `Engine`
/// or `Document` (a corrupt document, or an output over the size limit), or
/// any error returned by `f`.
pub fn aggregate(
    db: &impl ReadSource,
    model: &str,
    p: &Pipeline<'_>,
    f: impl FnMut(DocumentRef<'_>) -> Flow,
) -> Result<u64, QueryError> {
    run(db, model, p, MAX_STAGE_BYTES, f)
}

/// [`aggregate`] with an explicit memory limit per blocking stage.
fn run(
    db: &impl ReadSource,
    model: &str,
    p: &Pipeline<'_>,
    max_bytes: usize,
    mut f: impl FnMut(DocumentRef<'_>) -> Flow,
) -> Result<u64, QueryError> {
    let stages = p.stages();
    // One cur per stage, in a fixed array: no allocation until a stage
    // needs its buffer.
    let mut all: [State; MAX_PIPELINE_STAGES] = std::array::from_fn(|_| State::default());
    let slots = all
        .get_mut(..stages.len())
        .ok_or_else(|| QueryError::InvalidPipeline {
            path: String::new(),
            reason: "too many stages",
        })?;

    let (mut delivered, mut stopped) = (0u64, false);
    let mut sink = |doc: DocumentRef<'_>| -> Flow {
        if stopped {
            return Ok(ControlFlow::Break(()));
        }
        let flow = f(doc)?;
        delivered = delivered.saturating_add(1);
        stopped = flow.is_break();
        Ok(flow)
    };

    // Allowed owned buffer (ADR 0012): the reused value buffer of the scan.
    let mut buf = Vec::new();
    db.read_view()?.read_model(model, |pager, m| {
        let mut keys = IndexKeys::new();
        let head = choose_head(stages, &m, &mut keys);
        if let Some(slot) = head.sort_at.and_then(|i| slots.get_mut(i)) {
            slot.pass = true;
        }
        read_scan(
            pager,
            m,
            head.plan,
            head.direction,
            &mut buf,
            &mut |bytes: &[u8]| {
                push(
                    stages,
                    slots,
                    DocumentRef::parse(bytes)?,
                    max_bytes,
                    &mut sink,
                )
            },
        )?;
        finish(stages, slots, max_bytes, &mut sink)
    })?;
    Ok(delivered)
}

/// Calls `f` with the plan that [`aggregate`] would use to read `model`. It
/// reads no document.
///
/// # Errors
/// `Catalog` (for example `ModelNotFound`) or `Engine`.
pub fn explain_aggregate<R>(
    db: &impl ReadSource,
    model: &str,
    p: &Pipeline<'_>,
    f: impl FnOnce(&Plan<'_>) -> R,
) -> Result<R, QueryError> {
    db.read_view()?.read_model(model, |_, m| {
        let mut keys = IndexKeys::new();
        Ok(f(&choose_head(p.stages(), &m, &mut keys).plan))
    })
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, ensure};

    use super::*;
    use crate::catalog::Database;
    use crate::document::{Uuid, Value, json};
    use crate::query::parse_pipeline;
    use crate::storage::engine::Direction;
    use crate::storage::pager::disk::{Pager, PagerOptions};
    use crate::storage::pager::types::PageSize;
    use crate::storage::wal::log::SyncMode;

    fn id(n: u8) -> Uuid {
        Uuid::from_bytes([n; 16])
    }

    /// A database with model `m` holding `{"_id": id(n), "x": n}` for 1..=`n`.
    fn filled(dir: &std::path::Path, n: u8) -> anyhow::Result<Database> {
        let mut pager = Pager::create(
            &dir.join("t.db"),
            PagerOptions {
                page_size: PageSize::new(512)?,
            },
        )?;
        pager.set_sync_mode(SyncMode::Off);
        let mut db = Database::from_pager(pager)?;
        db.create_model("m", None)?;
        for k in 1..=n {
            let mut buf = Vec::new();
            let mut b = DocumentBuilder::new(&mut buf);
            b.key("_id")?;
            b.uuid(id(k))?;
            json::parse_into(&format!(r#"{{"x":{k}}}"#), &mut b)?;
            b.finish()?;
            db.insert("m", id(k), &buf)?;
        }
        Ok(db)
    }

    /// Runs `text` through the same scan as `aggregate`, and returns how many
    /// documents the B+Tree scan produced and how many reached the sink.
    fn scan_and_sink(db: &Database, text: &str) -> anyhow::Result<(u64, u64)> {
        let mut bytes = Vec::new();
        parse_pipeline(text, &mut bytes)?;
        let doc = DocumentRef::parse(&bytes)?;
        let Some(Value::Array(a)) = doc.root().get("pipeline") else {
            anyhow::bail!("no pipeline");
        };
        let p = Pipeline::new(a)?;
        let stages = p.stages();
        let mut all: [State; MAX_PIPELINE_STAGES] = std::array::from_fn(|_| State::default());
        let slots = all.get_mut(..stages.len()).context("slots")?;
        let (mut visited, mut emitted) = (0u64, 0u64);
        let mut sink = |_: DocumentRef<'_>| -> Flow {
            emitted = emitted.saturating_add(1);
            Ok(ControlFlow::Continue(()))
        };
        let mut buf = Vec::new();
        db.view()
            .read_model("m", |pager, m| -> Result<(), QueryError> {
                read_scan(
                    pager,
                    m,
                    Plan::CollectionScan,
                    Direction::Forward,
                    &mut buf,
                    &mut |bytes: &[u8]| {
                        visited = visited.saturating_add(1);
                        push(
                            stages,
                            slots,
                            DocumentRef::parse(bytes)?,
                            MAX_STAGE_BYTES,
                            &mut sink,
                        )
                    },
                )
            })?;
        Ok((visited, emitted))
    }

    #[test]
    fn limit_stops_the_btree_scan() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = filled(dir.path(), 40)?;
        let cases = [
            (r#"[{"$limit": 3}]"#, 3, 3),
            (r#"[{"$match": {}}, {"$limit": 3}]"#, 3, 3),
            (r#"[{"$match": {"x": {"$gt": 10}}}, {"$limit": 2}]"#, 12, 2),
            (r#"[{"$skip": 5}, {"$limit": 2}]"#, 7, 2),
            (r#"[{"$limit": 3}, {"$skip": 1}]"#, 3, 2),
            (r#"[{"$limit": 100}]"#, 40, 40),
        ];
        for (text, scanned, sunk) in cases {
            let got = scan_and_sink(&db, text)?;
            ensure!(got == (scanned, sunk), "{text}: got {got:?}");
        }
        Ok(())
    }

    #[test]
    fn sort_memory_limit_emits_nothing() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = filled(dir.path(), 20)?;
        let mut bytes = Vec::new();
        parse_pipeline(r#"[{"$sort": {"x": -1}}]"#, &mut bytes)?;
        let doc = DocumentRef::parse(&bytes)?;
        let Some(Value::Array(a)) = doc.root().get("pipeline") else {
            anyhow::bail!("no pipeline");
        };
        let p = Pipeline::new(a)?;
        let mut calls = 0;
        let r = run(&db, "m", &p, 200, |_| {
            calls += 1;
            Ok(ControlFlow::Continue(()))
        });
        ensure!(
            matches!(r, Err(QueryError::MemoryLimit { stage: "$sort" })),
            "{r:?}"
        );
        ensure!(calls == 0);
        // The same pipeline fits under the real limit.
        let n = run(&db, "m", &p, MAX_STAGE_BYTES, |_| {
            Ok(ControlFlow::Continue(()))
        })?;
        ensure!(n == 20);
        Ok(())
    }

    #[test]
    fn group_memory_limit_emits_nothing() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = filled(dir.path(), 20)?;
        let mut bytes = Vec::new();
        parse_pipeline(
            r#"[{"$group": {"_id": "$x", "s": {"$sum": 1}}}]"#,
            &mut bytes,
        )?;
        let doc = DocumentRef::parse(&bytes)?;
        let Some(Value::Array(a)) = doc.root().get("pipeline") else {
            anyhow::bail!("no pipeline");
        };
        let p = Pipeline::new(a)?;
        let mut calls = 0;
        let r = run(&db, "m", &p, 200, |_| {
            calls += 1;
            Ok(ControlFlow::Continue(()))
        });
        ensure!(
            matches!(r, Err(QueryError::MemoryLimit { stage: "$group" })),
            "{r:?}"
        );
        ensure!(calls == 0);
        let n = run(&db, "m", &p, MAX_STAGE_BYTES, |_| {
            Ok(ControlFlow::Continue(()))
        })?;
        ensure!(n == 20);
        Ok(())
    }
}

#[cfg(test)]
#[path = "aggregate_index_tests.rs"]
mod index_tests;
