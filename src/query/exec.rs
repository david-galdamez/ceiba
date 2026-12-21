//! Push executor for `find`, `count`, `delete_many`, `update_many` and
//! `update_one`.
//!
//! `find` and `count` (ADR 0012, section 5) run inside `ReadView::read_model`,
//! and the write loop (ADR 0013) inside `Database::write_model`. Both plan with
//! the secondary indexes of the model (ADR 0014, decisions 8 to 10) and execute
//! an `IndexScan`: the index cursor yields entries `enc(fields) ++ _id`, and
//! each `_id` is looked up in the model tree. The whole filter is still
//! checked on every candidate document.

use std::ops::{Bound, ControlFlow};

#[cfg(test)]
use std::cell::Cell;

use super::QueryError;
use super::filter::Filter;
use super::pipeline::{Direction as SortDirection, Stage};
use super::plan::{IndexKeys, Plan, plan_with_indexes};
use super::projection::Projection;
use super::update::Update;
use crate::catalog::database::{ModelRef, check_document};
use crate::catalog::indexing::maintain;
use crate::catalog::{CatalogError, Database, ReadSource};
use crate::document::{DocumentRef, Uuid};
use crate::index::spec::{ID_LEN, IndexRef};
use crate::storage::btree::BTree;
use crate::storage::btree::overflow::read_value;
use crate::storage::engine::{Direction, EngineCursor};
use crate::storage::pager::disk::Pager;
use crate::storage::pager::read::PageRead;

/// Options of [`find`].
#[derive(Debug, Clone, Copy)]
pub struct FindOptions<'q> {
    /// Applied to each matched document before the callback sees it.
    pub projection: Option<&'q Projection<'q>>,
    /// Matched documents to skip first.
    pub skip: u64,
    /// Most matched documents to pass to the callback.
    pub limit: Option<u64>,
    /// `Forward` gives `_id` ascending, `Reverse` descending. When the planner
    /// picks an index scan, the results come in index order (the order of the
    /// indexed values, then `_id`), not in `_id` order, and `direction`
    /// applies to that order. The only way to rely on `_id` order is a filter
    /// that no index can serve.
    pub direction: Direction,
}

impl Default for FindOptions<'_> {
    fn default() -> Self {
        Self {
            projection: None,
            skip: 0,
            limit: None,
            direction: Direction::Forward,
        }
    }
}

fn key_bound(b: &Bound<Uuid>) -> Bound<&[u8]> {
    b.as_ref().map(|id| id.as_bytes().as_slice())
}

#[cfg(test)]
thread_local! {
    /// Test switch: when set, the planner ignores secondary indexes, so a test
    /// can compare an index plan with a forced scan of the same data.
    pub(super) static FORCE_SCAN: Cell<bool> = const { Cell::new(false) };
}

/// Plans `filter` with the indexes of `model`. `update` is `Some` for an
/// update, which must skip the indexes it changes (ADR 0014, decision 9).
pub(super) fn choose<'k, 'b: 'k>(
    filter: &Filter<'_>,
    model: &ModelRef<'b>,
    update: Option<&Update<'_>>,
    keys: &'k mut IndexKeys,
) -> Plan<'k> {
    #[cfg(test)]
    if FORCE_SCAN.get() {
        return super::plan::plan(filter);
    }
    plan_with_indexes(filter, &model.index_list(), update, keys)
}

/// How an aggregation reads its input (ADR 0016, section 11).
#[derive(Debug, Clone, Copy)]
pub(super) struct HeadPlan<'k> {
    /// What to scan.
    pub plan: Plan<'k>,
    /// The scan direction.
    pub direction: Direction,
    /// The stage index of a `$sort` that the scan order already satisfies.
    pub sort_at: Option<usize>,
}

/// Plans the head of a pipeline: `[$match?] [$sort ...]`. A `$match` at stage 0
/// is planned like `find`. A `$sort` right after it (or at stage 0) is dropped
/// when the scan can return the documents in sort order: all keys in the same
/// direction and either `_id` only, an `IdLookup`, an `IndexScan` whose index
/// starts with the sort paths, or a full scan that some index with that prefix
/// can replace. Correct because missing is indexed as null, indexes hold no
/// arrays (ADR 0014) and index ties are broken by `_id`. The order of ties
/// may differ from the in-memory sort, which keeps scan order.
pub(super) fn choose_head<'k, 'b: 'k>(
    stages: &[Stage<'_>],
    model: &ModelRef<'b>,
    keys: &'k mut IndexKeys,
) -> HeadPlan<'k> {
    let (filter, sort) = match stages {
        [Stage::Match(f), Stage::Sort(s), ..] => (Some(f), Some((1, s))),
        [Stage::Sort(s), ..] => (None, Some((0, s))),
        [Stage::Match(f), ..] => (Some(f), None),
        _ => (None, None),
    };
    let plan = filter.map_or(Plan::CollectionScan, |f| choose(f, model, None, keys));
    let kept = HeadPlan {
        plan,
        direction: Direction::Forward,
        sort_at: None,
    };
    let Some((at, spec)) = sort else { return kept };
    #[cfg(test)]
    if FORCE_SCAN.get() {
        return kept;
    }
    let Some((_, first)) = spec.keys().next() else {
        return kept;
    };
    if spec.keys().any(|(_, d)| d != first) {
        return kept;
    }
    let direction = match first {
        SortDirection::Asc => Direction::Forward,
        SortDirection::Desc => Direction::Reverse,
    };
    let served = HeadPlan {
        plan,
        direction,
        sort_at: Some(at),
    };
    let has_prefix = |ix: &IndexRef<'_>| {
        let n = spec.keys().count();
        n <= ix.fields().count()
            && ix
                .fields()
                .zip(spec.keys())
                .all(|(f, (p, _))| f == p.as_str())
    };
    match plan {
        Plan::IdLookup(_) => HeadPlan {
            direction: Direction::Forward,
            ..served
        },
        Plan::IdRange { .. } | Plan::CollectionScan
            if spec.keys().all(|(p, _)| p.as_str() == "_id") =>
        {
            served
        }
        Plan::IndexScan { index, .. }
            if model
                .index_list()
                .iter()
                .any(|ix| ix.name() == index && has_prefix(ix)) =>
        {
            served
        }
        Plan::CollectionScan => {
            model
                .index_list()
                .iter()
                .find(|ix| has_prefix(ix))
                .map_or(kept, |ix| HeadPlan {
                    plan: Plan::IndexScan {
                        index: ix.name(),
                        lower: Bound::Unbounded,
                        upper: Bound::Unbounded,
                    },
                    ..served
                })
        }
        _ => kept,
    }
}

/// The `_id` at the end of an index key (`enc(fields) ++ _id`).
fn index_key_id(key: &[u8]) -> Result<[u8; ID_LEN], CatalogError> {
    key.len()
        .checked_sub(ID_LEN)
        .and_then(|n| key.get(n..))
        .and_then(|tail| <[u8; ID_LEN]>::try_from(tail).ok())
        .ok_or(CatalogError::CorruptCatalog("index key has no _id"))
}

/// Opens the tree of the planned index `name`.
pub(super) fn index_tree(
    pager: &dyn PageRead,
    model: &ModelRef<'_>,
    name: &str,
) -> Result<BTree, QueryError> {
    let ix = model
        .index_list()
        .into_iter()
        .find(|ix| ix.name() == name)
        .ok_or(CatalogError::CorruptCatalog("planned index is missing"))?;
    Ok(BTree::open(pager, ix.root())?)
}

/// Reads the document of an index entry into `buf` (cleared first).
pub(super) fn load_indexed(
    pager: &dyn PageRead,
    model: &ModelRef<'_>,
    index_key: &[u8],
    buf: &mut Vec<u8>,
) -> Result<[u8; ID_LEN], QueryError> {
    let id = index_key_id(index_key)?;
    buf.clear();
    if !model.tree.get(pager, &id, buf)? {
        return Err(CatalogError::CorruptCatalog("index entry without a document").into());
    }
    Ok(id)
}

/// Feeds `visit` the bytes of each candidate document of `plan`, in plan
/// order, until it breaks. The index cursor and the document lookups both
/// borrow the pager, so no re-seek is needed.
pub(super) fn read_scan(
    pager: &dyn PageRead,
    model: ModelRef<'_>,
    plan: Plan<'_>,
    direction: Direction,
    buf: &mut Vec<u8>,
    visit: &mut impl FnMut(&[u8]) -> Result<ControlFlow<()>, QueryError>,
) -> Result<(), QueryError> {
    let (id_lower, id_upper) = match plan {
        Plan::IdLookup(id) => {
            buf.clear();
            if model.tree.get(pager, id.as_bytes(), buf)? {
                let _flow = visit(buf)?;
            }
            return Ok(());
        }
        Plan::IndexScan {
            index,
            lower,
            upper,
        } => {
            let tree = index_tree(pager, &model, index)?;
            let mut cursor = tree.range(pager, lower, upper, direction)?;
            while let Some(cell) = cursor.next_entry()? {
                load_indexed(pager, &model, cell.key, buf)?;
                if visit(buf)?.is_break() {
                    break;
                }
            }
            return Ok(());
        }
        Plan::IdRange { lower, upper } => (lower, upper),
        Plan::CollectionScan => (Bound::Unbounded, Bound::Unbounded),
    };
    let mut cursor =
        model
            .tree
            .range(pager, key_bound(&id_lower), key_bound(&id_upper), direction)?;
    while let Some(cell) = cursor.next_entry()? {
        buf.clear();
        read_value(pager, cell.value, buf)?;
        if visit(buf)?.is_break() {
            break;
        }
    }
    Ok(())
}

/// Calls `f` for each document of `model` that matches `filter`, after `skip`
/// and up to `limit`, and returns how many documents were passed to `f`.
/// `f` returning `Break` stops the scan.
///
/// # Errors
/// `Catalog` (for example `ModelNotFound`), `Engine` or `Document` (a corrupt
/// document), or any error returned by `f`.
pub fn find(
    db: &impl ReadSource,
    model: &str,
    filter: &Filter<'_>,
    options: FindOptions<'_>,
    mut f: impl FnMut(DocumentRef<'_>) -> Result<ControlFlow<()>, QueryError>,
) -> Result<u64, QueryError> {
    // Allowed owned buffers (ADR 0012): the reused value buffer and the reused
    // projection output, each allocated once for the whole call.
    let mut buf = Vec::new();
    let mut proj_buf = Vec::new();
    let (mut skipped, mut passed) = (0u64, 0u64);

    let mut visit = |bytes: &[u8]| -> Result<ControlFlow<()>, QueryError> {
        let doc = DocumentRef::parse(bytes)?;
        if !filter.matches(doc.root()) {
            return Ok(ControlFlow::Continue(()));
        }
        if skipped < options.skip {
            skipped = skipped.saturating_add(1);
            return Ok(ControlFlow::Continue(()));
        }
        let flow = match options.projection {
            Some(p) => {
                p.apply(doc.root(), &mut proj_buf)?;
                f(DocumentRef::parse(&proj_buf)?)?
            }
            None => f(doc)?,
        };
        passed = passed.saturating_add(1);
        if flow.is_break() || options.limit.is_some_and(|l| passed >= l) {
            return Ok(ControlFlow::Break(()));
        }
        Ok(ControlFlow::Continue(()))
    };

    // The model is still looked up so a missing model is an error.
    let view = db.read_view()?;
    if options.limit == Some(0) {
        view.scan(model, Bound::Unbounded, Bound::Unbounded, options.direction)?;
        return Ok(0);
    }
    view.read_model(model, |pager, m| {
        let mut keys = IndexKeys::new();
        let plan = choose(filter, &m, None, &mut keys);
        read_scan(pager, m, plan, options.direction, &mut buf, &mut visit)
    })?;
    Ok(passed)
}

/// Calls `f` with the plan that [`find`] and [`count`] would use for `filter`
/// on `model`, with the real indexes of the model. It reads no document.
///
/// # Errors
/// `Catalog` (for example `ModelNotFound`) or `Engine`.
pub fn explain<R>(
    db: &impl ReadSource,
    model: &str,
    filter: &Filter<'_>,
    f: impl FnOnce(&Plan<'_>) -> R,
) -> Result<R, QueryError> {
    db.read_view()?.read_model(model, |_, m| {
        let mut keys = IndexKeys::new();
        Ok(f(&choose(filter, &m, None, &mut keys)))
    })
}

/// Counts the documents of `model` that match `filter`.
///
/// With an empty filter the scan asks for keys only (`next_entry(None)`), so
/// no value and no overflow page is read.
///
/// # Errors
/// As [`find`].
pub fn count(db: &impl ReadSource, model: &str, filter: &Filter<'_>) -> Result<u64, QueryError> {
    if !filter.root().is_empty() {
        return find(db, model, filter, FindOptions::default(), |_| {
            Ok(ControlFlow::Continue(()))
        });
    }
    let mut cursor = db.read_view()?.scan(
        model,
        Bound::Unbounded,
        Bound::Unbounded,
        Direction::Forward,
    )?;
    let mut n = 0u64;
    while cursor.next_entry(None)?.is_some() {
        n = n.saturating_add(1);
    }
    Ok(n)
}

/// What a write loop does after a match (the result of `Writer::on_match`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    /// Nothing to write; the scan goes on.
    Continue,
    /// Write this document, then the scan goes on.
    Write,
    /// Nothing to write; the scan ends.
    Stop,
    /// Write this document, then the scan ends.
    WriteAndStop,
}

/// What a write loop does with each match. A trait and not two closures,
/// because an update needs the same output buffer in both phases.
trait Writer {
    /// Called for each document that matches, while the cursor is alive.
    /// `doc` is `None` when the scan reads keys only. Returns whether the
    /// document must be written and whether the scan goes on.
    fn on_match(&mut self, doc: Option<DocumentRef<'_>>) -> Result<Action, QueryError>;

    /// Writes the document `id`, after the cursor has been dropped. `old` is
    /// the stored document (the bytes `on_match` saw) and `indexes` are the
    /// indexes of the model, which the writer keeps in step in the same
    /// atomic operation. When the model has no index, a keys-only scan leaves
    /// `old` empty.
    fn write(
        &mut self,
        pager: &mut Pager,
        model: ModelRef<'_>,
        indexes: &[IndexRef<'_>],
        id: Uuid,
        old: &[u8],
    ) -> Result<(), QueryError>;
}

/// Scans `model` forward over the keys of `plan`, and for each match asked for
/// by `w.on_match` calls `w.write`. All inside the caller's one `atomic`.
///
/// The cursor borrows the pager, so it cannot be alive during a write. The
/// loop takes the id of the match out of the cursor scope (only a `Uuid`, never
/// a `DocumentRef`), drops the cursor, writes, and reopens it from
/// `Excluded(id)`. That costs one extra descent per write (ADR 0013). `_id`
/// never changes, so a document is visited once. `keys_only` skips the value
/// read, and `w.on_match` gets `None`; it is ignored for a model with indexes,
/// because index maintenance needs the old document to build its keys.
///
/// When the write is made, `buf` still holds the old document bytes, so they
/// are handed to `w.write` without a second read.
fn write_scan(
    pager: &mut Pager,
    model: ModelRef<'_>,
    plan: Plan,
    filter: &Filter<'_>,
    keys_only: bool,
    w: &mut impl Writer,
) -> Result<(), QueryError> {
    // Allowed owned buffer (ADR 0012): the reused value buffer.
    let mut buf = Vec::new();
    let indexes = model.index_list();
    let keys_only = keys_only && indexes.is_empty();

    let (lower, upper) = match plan {
        Plan::IdLookup(id) => {
            buf.clear();
            if model.tree.get(pager, id.as_bytes(), &mut buf)? {
                let doc = DocumentRef::parse(&buf)?;
                if filter.matches(doc.root())
                    && matches!(w.on_match(Some(doc))?, Action::Write | Action::WriteAndStop)
                {
                    w.write(pager, model, &indexes, id, &buf)?;
                }
            }
            return Ok(());
        }
        Plan::IdRange { lower, upper } => (lower, upper),
        Plan::IndexScan {
            index,
            lower,
            upper,
        } => return index_write_scan(pager, model, index, (lower, upper), filter, &mut buf, w),
        Plan::CollectionScan => (Bound::Unbounded, Bound::Unbounded),
    };

    let mut last: Option<Uuid> = None;
    loop {
        let from = last.as_ref().map_or_else(
            || key_bound(&lower),
            |id| Bound::Excluded(id.as_bytes().as_slice()),
        );
        let found: Option<(Uuid, bool)> = {
            let mut cursor =
                model
                    .tree
                    .range(pager, from, key_bound(&upper), Direction::Forward)?;
            loop {
                let Some(cell) = cursor.next_entry()? else {
                    break None;
                };
                let key: [u8; 16] = cell.key.try_into().map_err(|_| CatalogError::IdMismatch)?;
                let id = Uuid::from_bytes(key);
                let action = if keys_only {
                    w.on_match(None)?
                } else {
                    buf.clear();
                    read_value(pager, cell.value, &mut buf)?;
                    let doc = DocumentRef::parse(&buf)?;
                    if !filter.matches(doc.root()) {
                        continue;
                    }
                    w.on_match(Some(doc))?
                };
                match action {
                    Action::Continue => {}
                    Action::Write => break Some((id, false)),
                    Action::WriteAndStop => break Some((id, true)),
                    Action::Stop => return Ok(()),
                }
            }
        };
        let Some((id, stop)) = found else {
            return Ok(());
        };
        w.write(pager, model, &indexes, id, &buf)?;
        if stop {
            return Ok(());
        }
        last = Some(id);
    }
}

/// The write loop over an index range: like the `_id` loop of [`write_scan`],
/// but it re-seeks the index from `Excluded(last index key)` after each write
/// (ADR 0014, decision 9). The write changes the index tree, so the cursor
/// cannot stay open. The last key is copied into a reused buffer, because it
/// borrows the cursor. A document is visited once: `delete_many` removes the
/// entry it just visited, and an update only runs here if it leaves every
/// field of this index alone (see [`choose`]), so the entry keeps its place.
fn index_write_scan(
    pager: &mut Pager,
    model: ModelRef<'_>,
    index: &str,
    bounds: (Bound<&[u8]>, Bound<&[u8]>),
    filter: &Filter<'_>,
    buf: &mut Vec<u8>,
    w: &mut impl Writer,
) -> Result<(), QueryError> {
    let (lower, upper) = bounds;
    let indexes = model.index_list();
    // Allowed owned buffers (ADR 0014): the key the cursor re-seeks from, and
    // the key of the entry just written. The cursor borrows the first while it
    // is open, so the second is filled and then swapped in.
    let mut last: Vec<u8> = Vec::new();
    let mut next: Vec<u8> = Vec::new();
    let mut seeking = false;
    loop {
        let from = if seeking {
            Bound::Excluded(last.as_slice())
        } else {
            lower
        };
        let found: Option<([u8; ID_LEN], bool)> = {
            let tree = index_tree(pager, &model, index)?;
            let mut cursor = tree.range(pager, from, upper, Direction::Forward)?;
            loop {
                let Some(cell) = cursor.next_entry()? else {
                    break None;
                };
                let id = load_indexed(pager, &model, cell.key, buf)?;
                let doc = DocumentRef::parse(buf)?;
                if !filter.matches(doc.root()) {
                    continue;
                }
                match w.on_match(Some(doc))? {
                    Action::Continue => {}
                    Action::Write => {
                        next.clear();
                        next.extend_from_slice(cell.key);
                        break Some((id, false));
                    }
                    Action::WriteAndStop => {
                        next.clear();
                        next.extend_from_slice(cell.key);
                        break Some((id, true));
                    }
                    Action::Stop => return Ok(()),
                }
            }
        };
        let Some((id, stop)) = found else {
            return Ok(());
        };
        w.write(pager, model, &indexes, Uuid::from_bytes(id), buf)?;
        if stop {
            return Ok(());
        }
        std::mem::swap(&mut last, &mut next);
        seeking = true;
    }
}

/// Deletes the documents of `model` that match `filter` and returns how many.
///
/// It is one pager operation, all or nothing: an error aborts the whole call,
/// so no document is deleted. Does not sync.
///
/// With an empty filter and a model without indexes the scan reads keys only,
/// so no overflow page is read to find what to delete. A model with indexes
/// reads every document, because the index keys are built from it. Any index
/// plan may serve the filter (ADR 0014, decision 9). Each
/// deletion also removes the index entries of the document, in the same
/// operation (ADR 0014, decision 6).
///
/// # Errors
/// `Catalog` (for example `ModelNotFound`, or `IdMismatch` for a key that is
/// not 16 bytes), `Engine` or `Document` (a corrupt document), or `Pager`.
pub fn delete_many(db: &mut Database, model: &str, filter: &Filter<'_>) -> Result<u64, QueryError> {
    struct Delete {
        deleted: u64,
    }
    impl Writer for Delete {
        fn on_match(&mut self, _doc: Option<DocumentRef<'_>>) -> Result<Action, QueryError> {
            Ok(Action::Write)
        }

        fn write(
            &mut self,
            pager: &mut Pager,
            model: ModelRef<'_>,
            indexes: &[IndexRef<'_>],
            id: Uuid,
            old: &[u8],
        ) -> Result<(), QueryError> {
            if !model.tree.delete(pager, id.as_bytes())? {
                return Err(CatalogError::NotFound.into());
            }
            if !indexes.is_empty() {
                maintain(pager, indexes, id.as_bytes(), Some(old), None)?;
            }
            self.deleted = self.deleted.saturating_add(1);
            Ok(())
        }
    }

    let keys_only = filter.root().is_empty();
    db.write_model(model, |pager, m| {
        let mut keys = IndexKeys::new();
        let plan = choose(filter, &m, None, &mut keys);
        let mut w = Delete { deleted: 0 };
        write_scan(pager, m, plan, filter, keys_only, &mut w)?;
        Ok(w.deleted)
    })
}

/// Result of [`update_many`] and [`update_one`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UpdateResult {
    /// Documents that matched the filter (and were visited).
    pub matched: u64,
    /// Matched documents whose content changed and were written.
    pub modified: u64,
}

/// The writer shared by `update_many` and `update_one`.
struct UpdateWriter<'u, 'q> {
    update: &'q Update<'u>,
    one: bool,
    result: UpdateResult,
    /// The reused output buffer: the rebuilt document between `on_match` and
    /// `write`.
    out: Vec<u8>,
}

impl Writer for UpdateWriter<'_, '_> {
    fn on_match(&mut self, doc: Option<DocumentRef<'_>>) -> Result<Action, QueryError> {
        let doc = doc.ok_or(CatalogError::IdMismatch)?;
        self.result.matched = self.result.matched.saturating_add(1);
        let applied = self.update.apply(doc.root(), &mut self.out)?;
        Ok(match (applied.changed, self.one) {
            (true, false) => Action::Write,
            (true, true) => Action::WriteAndStop,
            (false, false) => Action::Continue,
            (false, true) => Action::Stop,
        })
    }

    fn write(
        &mut self,
        pager: &mut Pager,
        model: ModelRef<'_>,
        indexes: &[IndexRef<'_>],
        id: Uuid,
        old: &[u8],
    ) -> Result<(), QueryError> {
        check_document(model.schema, id, &self.out)?;
        if !model.tree.put(pager, id.as_bytes(), &self.out)? {
            return Err(CatalogError::NotFound.into());
        }
        if !indexes.is_empty() {
            maintain(pager, indexes, id.as_bytes(), Some(old), Some(&self.out))?;
        }
        self.result.modified = self.result.modified.saturating_add(1);
        Ok(())
    }
}

fn run_update(
    db: &mut Database,
    model: &str,
    filter: &Filter<'_>,
    update: &Update<'_>,
    one: bool,
) -> Result<UpdateResult, QueryError> {
    db.write_model(model, |pager, m| {
        // The planner skips an index whose fields the update touches, so the
        // update never scans an index it is changing (the Halloween problem,
        // ADR 0014, decision 9).
        let mut keys = IndexKeys::new();
        let plan = choose(filter, &m, Some(update), &mut keys);
        let mut w = UpdateWriter {
            update,
            one,
            result: UpdateResult::default(),
            out: Vec::new(),
        };
        write_scan(pager, m, plan, filter, false, &mut w)?;
        Ok(w.result)
    })
}

/// Applies `update` to every document of `model` that matches `filter`.
///
/// One pager operation, all or nothing: any error aborts the whole call and
/// the model is left as it was. A document the update does not change counts
/// as matched and is not written; if no document changes, nothing is logged.
/// Each rebuilt document is checked like an insert (`_id`, schema), and its
/// index entries are moved in the same operation (ADR 0014, decision 6). A
/// unique index is checked after each document (decision 11), so an update
/// that would need a temporary duplicate (swapping two unique values) fails
/// with `DuplicateKey`, and the whole call is aborted. Does not sync.
///
/// # Errors
/// `Catalog` (`ModelNotFound`, `Validation`, `IdMismatch`, `DuplicateKey`...),
/// `Engine`,
/// `Document` (a corrupt or too large document), `TypeMismatch`, `Overflow`
/// or `InvalidUpdate` from applying the update, or `Pager`.
pub fn update_many(
    db: &mut Database,
    model: &str,
    filter: &Filter<'_>,
    update: &Update<'_>,
) -> Result<UpdateResult, QueryError> {
    run_update(db, model, filter, update, false)
}

/// Like [`update_many`], but only for the first match.
///
/// The first match is in scan order: `_id` order, or index order when the
/// planner picks an index that the update does not change (see
/// [`FindOptions`]). That document counts as matched even if the update does
/// not change it, and the scan stops there.
///
/// # Errors
/// As [`update_many`].
pub fn update_one(
    db: &mut Database,
    model: &str,
    filter: &Filter<'_>,
    update: &Update<'_>,
) -> Result<UpdateResult, QueryError> {
    run_update(db, model, filter, update, true)
}

#[cfg(test)]
#[path = "exec_index_tests.rs"]
mod index_tests;
