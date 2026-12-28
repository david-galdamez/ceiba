//! The planner (ADR 0012, section 5; ADR 0014, decisions 8 and 9). It only
//! narrows the keys to read; the executor still evaluates the whole filter on
//! every candidate.
//!
//! [`plan`] knows only `_id`. [`plan_with_indexes`] also looks at the secondary
//! indexes of a model. The executor (`exec`) calls it for `find`, `count`,
//! `delete_many` and the update paths, and runs a [`Plan::IndexScan`].

use std::cmp::Ordering;
use std::fmt;
use std::ops::Bound;

use super::filter::Filter;
use super::update::Update;
use crate::document::{ObjectRef, Uuid, Value};
use crate::index::encode_value;
use crate::index::spec::IndexRef;

/// How to find the candidate documents of a filter.
///
/// The lifetime `'k` is that of the key buffer ([`IndexKeys`]) and the index
/// descriptors that an [`Plan::IndexScan`] borrows from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan<'k> {
    /// Read one document by `_id`.
    IdLookup(Uuid),
    /// Scan the `_id` interval between the bounds (it may be empty).
    IdRange {
        /// Lower bound, in `_id` byte order.
        lower: Bound<Uuid>,
        /// Upper bound, in `_id` byte order.
        upper: Bound<Uuid>,
    },
    /// Scan the entries of a secondary index between the bounds, in index
    /// order. The bounds are full index keys (`enc(fields) ++ _id`, ADR 0014)
    /// and may describe an empty range. They only narrow the candidates: the
    /// whole filter is still checked on each document.
    IndexScan {
        /// Name of the index to scan.
        index: &'k str,
        /// Lower bound, borrowed from the caller's [`IndexKeys`].
        lower: Bound<&'k [u8]>,
        /// Upper bound, borrowed from the caller's [`IndexKeys`].
        upper: Bound<&'k [u8]>,
    },
    /// Scan every document.
    CollectionScan,
}

/// Scratch buffers that the bounds of an [`Plan::IndexScan`] borrow from. The
/// caller owns it so the plan can stay a borrowed view (AGENTS.md 5.1).
#[derive(Debug, Default, Clone)]
pub struct IndexKeys {
    prefix: Vec<u8>,
    tmp: Vec<u8>,
    lower: Vec<u8>,
    upper: Vec<u8>,
}

impl IndexKeys {
    /// An empty set of buffers.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            prefix: Vec::new(),
            tmp: Vec::new(),
            lower: Vec::new(),
            upper: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.prefix.clear();
        self.tmp.clear();
        self.lower.clear();
        self.upper.clear();
    }
}

/// Keeps the tighter of two bounds of the same side: `want` is `Greater` for a
/// lower bound (the larger wins) and `Less` for an upper bound (the smaller
/// wins). On a tie `Excluded` wins.
fn tighten(cur: Bound<Uuid>, new: Bound<Uuid>, want: Ordering) -> Bound<Uuid> {
    match (cur, new) {
        (Bound::Unbounded, b) | (b, Bound::Unbounded) => b,
        (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
            match b.cmp(&a) {
                o if o == want => new,
                Ordering::Equal if matches!(new, Bound::Excluded(_)) => new,
                _ => cur,
            }
        }
    }
}

/// Plans a filter.
///
/// Only a top-level `_id` takes part: a uuid literal or
/// `$eq` gives `IdLookup`; `$gt`/`$gte`/`$lt`/`$lte` with uuid literals give
/// `IdRange`. Anything else (a non-uuid literal, another operator, `_id` under
/// `$or` and friends) gives `CollectionScan`.
#[must_use]
pub fn plan(filter: &Filter<'_>) -> Plan<'static> {
    match filter.root().get("_id") {
        Some(Value::Uuid(id)) => Plan::IdLookup(id),
        Some(Value::Object(ops)) => {
            let (mut eq, mut lower, mut upper) = (None, Bound::Unbounded, Bound::Unbounded);
            let mut seen = false;
            for (op, value) in &ops {
                let Value::Uuid(id) = value else {
                    return Plan::CollectionScan;
                };
                match op {
                    "$eq" => eq = Some(id),
                    "$gt" => lower = tighten(lower, Bound::Excluded(id), Ordering::Greater),
                    "$gte" => lower = tighten(lower, Bound::Included(id), Ordering::Greater),
                    "$lt" => upper = tighten(upper, Bound::Excluded(id), Ordering::Less),
                    "$lte" => upper = tighten(upper, Bound::Included(id), Ordering::Less),
                    _ => return Plan::CollectionScan,
                }
                seen = true;
            }
            match (eq, seen) {
                (Some(id), _) => Plan::IdLookup(id),
                (None, true) => Plan::IdRange { lower, upper },
                (None, false) => Plan::CollectionScan,
            }
        }
        _ => Plan::CollectionScan,
    }
}

fn write_bound(
    f: &mut fmt::Formatter<'_>,
    b: &Bound<Uuid>,
    open: &str,
    closed: &str,
) -> fmt::Result {
    match b {
        Bound::Unbounded => f.write_str("unbounded"),
        Bound::Included(id) => write!(f, "{closed} {id}"),
        Bound::Excluded(id) => write!(f, "{open} {id}"),
    }
}

impl fmt::Display for Plan<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdLookup(id) => write!(f, "IdLookup {id}"),
            Self::IdRange { lower, upper } => {
                f.write_str("IdRange lower ")?;
                write_bound(f, lower, ">", ">=")?;
                f.write_str(", upper ")?;
                write_bound(f, upper, "<", "<=")
            }
            Self::IndexScan {
                index,
                lower,
                upper,
            } => {
                write!(f, "IndexScan {index} lower ")?;
                write_key_bound(f, lower, ">", ">=")?;
                f.write_str(", upper ")?;
                write_key_bound(f, upper, "<", "<=")
            }
            Self::CollectionScan => f.write_str("CollectionScan"),
        }
    }
}

fn write_key_bound(
    f: &mut fmt::Formatter<'_>,
    b: &Bound<&[u8]>,
    open: &str,
    closed: &str,
) -> fmt::Result {
    let (op, key) = match b {
        Bound::Unbounded => return f.write_str("unbounded"),
        Bound::Included(k) => (closed, k),
        Bound::Excluded(k) => (open, k),
    };
    write!(f, "{op} 0x")?;
    key.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
}

/// What a filter says about one field, from the conditions that an index can
/// use: scalar, non-array literals with `$eq`, `$gt`, `$gte`, `$lt`, `$lte`.
/// Anything else is ignored, which is safe: the filter is rechecked on every
/// candidate, so ignoring a condition can only widen the candidate set.
#[derive(Debug, Default, Clone, Copy)]
struct Conds<'f> {
    eq: Option<Value<'f>>,
    gt: Option<Value<'f>>,
    gte: Option<Value<'f>>,
    lt: Option<Value<'f>>,
    lte: Option<Value<'f>>,
}

impl Conds<'_> {
    const fn has_range(&self) -> bool {
        self.gt.is_some() || self.gte.is_some() || self.lt.is_some() || self.lte.is_some()
    }
}

const fn is_scalar(v: &Value<'_>) -> bool {
    !matches!(v, Value::Array(_) | Value::Object(_))
}

/// Reads the top-level clause of `path`. A bare literal is `$eq`. `$gte: null`
/// and `$lte: null` are `$eq: null`, since the null bracket holds one value
/// (a missing field counts as null). `$gt: null` and `$lt: null` match nothing
/// and are ignored.
fn conds<'f>(root: ObjectRef<'f>, path: &str) -> Conds<'f> {
    let mut c = Conds::default();
    match root.get(path) {
        Some(Value::Object(ops)) if (&ops).into_iter().any(|(k, _)| k.starts_with('$')) => {
            for (op, v) in &ops {
                if !is_scalar(&v) {
                    continue;
                }
                let is_null = matches!(v, Value::Null);
                match op {
                    "$eq" => c.eq = c.eq.or(Some(v)),
                    "$gte" | "$lte" if is_null => c.eq = c.eq.or(Some(v)),
                    "$gt" if !is_null => c.gt = Some(v),
                    "$gte" => c.gte = Some(v),
                    "$lt" if !is_null => c.lt = Some(v),
                    "$lte" => c.lte = Some(v),
                    _ => {}
                }
            }
        }
        Some(v) if is_scalar(&v) => c.eq = Some(v),
        _ => {}
    }
    c
}

/// How much of an index a filter can use.
struct Shape<'f> {
    /// Leading fields with an equality.
    n_eq: usize,
    n_fields: usize,
    /// Range conditions on the field after the equality prefix.
    range: Option<Conds<'f>>,
}

fn analyze<'f>(index: &IndexRef<'_>, root: ObjectRef<'f>) -> Shape<'f> {
    let mut shape = Shape {
        n_eq: 0,
        n_fields: 0,
        range: None,
    };
    let mut open = true;
    for field in index.fields() {
        shape.n_fields = shape.n_fields.saturating_add(1);
        if !open {
            continue;
        }
        let c = conds(root, field);
        if c.eq.is_some() {
            shape.n_eq = shape.n_eq.saturating_add(1);
        } else {
            open = false;
            if c.has_range() {
                shape.range = Some(c);
            }
        }
    }
    shape
}

/// Replaces `buf` with its prefix successor: the smallest byte string greater
/// than every string that starts with `buf`. False if there is none.
fn successor(buf: &mut Vec<u8>) -> bool {
    while buf.last() == Some(&0xFF) {
        buf.pop();
    }
    buf.last_mut().is_some_and(|b| {
        *b = b.saturating_add(1);
        true
    })
}

/// Keeps the larger of `dst` and `cand`. An empty `dst` is unset.
fn merge_max(dst: &mut Vec<u8>, cand: &[u8]) {
    if dst.is_empty() || cand > dst.as_slice() {
        dst.clear();
        dst.extend_from_slice(cand);
    }
}

/// Keeps the smaller of `dst` and `cand`. An empty `dst` is unset.
fn merge_min(dst: &mut Vec<u8>, cand: &[u8]) {
    if dst.is_empty() || cand < dst.as_slice() {
        dst.clear();
        dst.extend_from_slice(cand);
    }
}

#[derive(Clone, Copy)]
enum Side {
    Gt,
    Gte,
    Lt,
    Lte,
}

/// Intersects the range conditions of `c` into `keys.lower` (inclusive) and
/// `keys.upper` (exclusive), after the equality prefix in `keys.prefix`. Each
/// literal also clamps the other side to its own type bracket, so a range on
/// numbers never reads strings (the filter compares only inside a bracket).
fn add_range(c: &Conds<'_>, keys: &mut IndexKeys) -> Option<()> {
    let sides = [
        (Side::Gt, c.gt),
        (Side::Gte, c.gte),
        (Side::Lt, c.lt),
        (Side::Lte, c.lte),
    ];
    for (side, lit) in sides {
        let Some(v) = lit else { continue };
        let start = keys.prefix.len();
        keys.tmp.clear();
        keys.tmp.extend_from_slice(&keys.prefix);
        encode_value(v, &mut keys.tmp).ok()?;
        let bracket = *keys.tmp.get(start)?;
        let is_lower = matches!(side, Side::Gt | Side::Gte);
        // `> L` starts after every key that begins with L; `<= L` ends after.
        if matches!(side, Side::Gt | Side::Lte) && !successor(&mut keys.tmp) {
            return None;
        }
        if is_lower {
            merge_max(&mut keys.lower, &keys.tmp);
        } else {
            merge_min(&mut keys.upper, &keys.tmp);
        }
        // The other side is the edge of the literal's bracket.
        keys.tmp.truncate(start);
        keys.tmp.push(bracket);
        if is_lower {
            if !successor(&mut keys.tmp) {
                return None;
            }
            merge_min(&mut keys.upper, &keys.tmp);
        } else {
            merge_max(&mut keys.lower, &keys.tmp);
        }
    }
    (!keys.lower.is_empty() && !keys.upper.is_empty()).then_some(())
}

/// Encodes the bounds of `index` for `root`. `None` if a value cannot be
/// encoded (the caller then falls back to the `_id` plan).
fn build<'k>(
    index: IndexRef<'k>,
    root: ObjectRef<'_>,
    keys: &'k mut IndexKeys,
) -> Option<Plan<'k>> {
    keys.clear();
    let shape = analyze(&index, root);
    for field in index.fields().take(shape.n_eq) {
        let v = conds(root, field).eq?;
        encode_value(v, &mut keys.prefix).ok()?;
    }
    if let Some(range) = &shape.range {
        add_range(range, keys)?;
    } else {
        // Equality prefix: every key that starts with it.
        keys.lower.extend_from_slice(&keys.prefix);
        keys.upper.extend_from_slice(&keys.prefix);
        if !successor(&mut keys.upper) {
            return None;
        }
    }
    let keys: &'k IndexKeys = keys;
    Some(Plan::IndexScan {
        index: index.name(),
        lower: Bound::Included(keys.lower.as_slice()),
        upper: Bound::Excluded(keys.upper.as_slice()),
    })
}

/// Plans a filter with the secondary `indexes` of the model (ADR 0014,
/// decisions 8 and 9). Order of choice:
///
/// 1. `_id` equality;
/// 2. a unique index with an equality on all its fields;
/// 3. the longest equality prefix, then an index that also has a range on the
///    next field; on a tie the first index in `indexes` (descriptor order);
/// 4. an `_id` range;
/// 5. a full scan.
///
/// Only top-level keys count (not `$and`, `$or`, `$nor`) and only scalar
/// literals with `$eq`, `$gt`, `$gte`, `$lt`, `$lte`.
///
/// For a write, pass the `update`: an index whose fields overlap an update
/// path is skipped (`path::overlaps`), because the update could move a
/// document forward in the index and visit it twice (the Halloween problem).
/// Then the `_id` plan or a full scan is used. `delete_many` passes `None`.
///
/// The bounds of an `IndexScan` borrow `keys`.
#[must_use]
pub fn plan_with_indexes<'k, 'b: 'k>(
    filter: &Filter<'_>,
    indexes: &[IndexRef<'b>],
    update: Option<&Update<'_>>,
    keys: &'k mut IndexKeys,
) -> Plan<'k> {
    let base = plan(filter);
    if matches!(base, Plan::IdLookup(_)) {
        return base;
    }
    let root = filter.root();
    let mut unique_pick = None;
    let mut best: Option<(usize, usize, bool)> = None;
    for (i, ix) in indexes.iter().enumerate() {
        if update.is_some_and(|u| ix.fields().any(|f| u.touches(f))) {
            continue;
        }
        let shape = analyze(ix, root);
        let has_range = shape.range.is_some();
        if shape.n_eq == 0 && !has_range {
            continue;
        }
        if ix.unique() && shape.n_eq == shape.n_fields {
            unique_pick = Some(i);
            break;
        }
        if best.is_none_or(|(_, n, r)| (shape.n_eq, has_range) > (n, r)) {
            best = Some((i, shape.n_eq, has_range));
        }
    }
    let pick = unique_pick.or_else(|| best.map(|(i, _, _)| i));
    pick.and_then(|i| indexes.get(i))
        .and_then(|ix| build(*ix, root, keys))
        .unwrap_or(base)
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, ensure};

    use super::*;
    use crate::document::{DocumentRef, json};
    use crate::query::parse_json;
    use crate::storage::pager::types::PageId;

    /// An owned copy of a plan, to compare in tables.
    #[derive(Debug, PartialEq, Eq)]
    enum Got {
        Id,
        IdRange,
        Scan,
        Index(String, Vec<u8>, Vec<u8>),
    }

    /// `(name, fields json, unique)`.
    type Spec = (&'static str, &'static str, bool);

    fn run(filter: &str, specs: &[Spec], update: Option<&str>) -> anyhow::Result<Got> {
        let docs = specs
            .iter()
            .map(|(_, f, _)| {
                let mut b = Vec::new();
                json::parse(&format!(r#"{{"f":{f}}}"#), &mut b)?;
                Ok(b)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let parsed = docs
            .iter()
            .map(|b| DocumentRef::parse(b).map_err(anyhow::Error::from))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut refs = Vec::new();
        for (d, (name, _, unique)) in parsed.iter().zip(specs) {
            let Some(Value::Array(arr)) = d.root().get("f") else {
                anyhow::bail!("no array");
            };
            refs.push(IndexRef::new(name, arr, *unique, PageId::new(2)));
        }
        let mut fb = Vec::new();
        parse_json(filter, &mut fb)?;
        let fd = DocumentRef::parse(&fb)?;
        let filter = Filter::new(fd.root())?;
        let mut ub = Vec::new();
        let upd = match update {
            Some(u) => {
                parse_json(u, &mut ub)?;
                let ud = DocumentRef::parse(&ub)?;
                Some(Update::new(ud.root())?)
            }
            None => None,
        };
        let mut keys = IndexKeys::new();
        Ok(
            match plan_with_indexes(&filter, &refs, upd.as_ref(), &mut keys) {
                Plan::IdLookup(_) => Got::Id,
                Plan::IdRange { .. } => Got::IdRange,
                Plan::CollectionScan => Got::Scan,
                Plan::IndexScan {
                    index,
                    lower: Bound::Included(lo),
                    upper: Bound::Excluded(hi),
                } => Got::Index(index.to_owned(), lo.to_vec(), hi.to_vec()),
                Plan::IndexScan { .. } => anyhow::bail!("unexpected bound kinds"),
            },
        )
    }

    /// Encoded key of the literals, as the planner builds a prefix.
    fn enc(vals: &[&str]) -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        for v in vals {
            let mut b = Vec::new();
            json::parse(&format!(r#"{{"v":{v}}}"#), &mut b)?;
            let d = DocumentRef::parse(&b)?;
            let x = d.root().get("v").context("v")?;
            encode_value(x, &mut out)?;
        }
        Ok(out)
    }

    fn succ(mut v: Vec<u8>) -> Vec<u8> {
        successor(&mut v);
        v
    }

    fn eq(name: &str, vals: &[&str]) -> anyhow::Result<Got> {
        let p = enc(vals)?;
        Ok(Got::Index(name.into(), p.clone(), succ(p)))
    }

    /// Range after the equality values `pre`, on a literal `lit`.
    /// `lo_exact`/`hi_exact`: which side the literal bounds.
    fn range(
        name: &str,
        pre: &[&str],
        lo: Option<(&str, bool)>,
        hi: Option<(&str, bool)>,
    ) -> anyhow::Result<Got> {
        let p = enc(pre)?;
        let with = |l: &str| -> anyhow::Result<Vec<u8>> {
            let mut k = p.clone();
            k.extend(enc(&[l])?);
            Ok(k)
        };
        let bracket_start = |l: &str| -> anyhow::Result<Vec<u8>> {
            let mut k = p.clone();
            k.push(*enc(&[l])?.first().context("empty")?);
            Ok(k)
        };
        let (lower, upper) = match (lo, hi) {
            (Some((l, incl)), None) => (
                if incl { with(l)? } else { succ(with(l)?) },
                succ(bracket_start(l)?),
            ),
            (None, Some((h, incl))) => (
                bracket_start(h)?,
                if incl { succ(with(h)?) } else { with(h)? },
            ),
            (Some((l, li)), Some((h, hi_incl))) => (
                if li { with(l)? } else { succ(with(l)?) },
                if hi_incl { succ(with(h)?) } else { with(h)? },
            ),
            (None, None) => anyhow::bail!("no bound"),
        };
        Ok(Got::Index(name.into(), lower, upper))
    }

    const A: Spec = ("a", r#"["a"]"#, false);
    const B: Spec = ("b", r#"["b"]"#, false);
    const AB: Spec = ("ab", r#"["a","b"]"#, false);
    const UA: Spec = ("ua", r#"["a"]"#, true);
    const UAB: Spec = ("uab", r#"["a","b"]"#, true);

    #[test]
    fn equality_and_choice_order() -> anyhow::Result<()> {
        let id = "\"00000000-0000-7000-8000-000000000001\"";
        let idq = format!(r#"{{"_id":{{"$uuid":{id}}},"a":1}}"#);
        // (filter, indexes, expected)
        let rows: Vec<(String, Vec<Spec>, Got)> = vec![
            // 1. _id equality beats every index.
            (idq, vec![UA], Got::Id),
            // Bare literal and $eq are the same.
            (r#"{"a":5}"#.into(), vec![A], eq("a", &["5"])?),
            (r#"{"a":{"$eq":5}}"#.into(), vec![A], eq("a", &["5"])?),
            // Int and float of the same value share bytes.
            (r#"{"a":5.0}"#.into(), vec![A], eq("a", &["5"])?),
            // 2. a unique index with equality on all fields beats a longer
            // non-unique one that comes first.
            (r#"{"a":1,"b":2}"#.into(), vec![AB, UA], eq("ua", &["1"])?),
            // A unique compound index needs every field for rule 2; with a
            // partial prefix it only ties by descriptor order.
            (r#"{"a":1}"#.into(), vec![UAB, A], eq("uab", &["1"])?),
            (
                r#"{"a":1,"b":2}"#.into(),
                vec![A, UAB],
                eq("uab", &["1", "2"])?,
            ),
            // 3. longest equality prefix.
            (
                r#"{"a":1,"b":2}"#.into(),
                vec![A, AB],
                eq("ab", &["1", "2"])?,
            ),
            // Equality prefix stops at the first field without equality.
            (r#"{"a":1,"c":2}"#.into(), vec![AB], eq("ab", &["1"])?),
            // The first field of the index has no condition: unusable.
            (r#"{"b":2}"#.into(), vec![AB], Got::Scan),
            // 4. tie: first in descriptor order.
            (r#"{"a":1}"#.into(), vec![A, UAB, AB], eq("a", &["1"])?),
            (r#"{"a":1}"#.into(), vec![AB, A], eq("ab", &["1"])?),
            // Equality on a nested path.
            (
                r#"{"x.y":"s"}"#.into(),
                vec![("xy", r#"["x.y"]"#, false)],
                eq("xy", &[r#""s""#])?,
            ),
            // No indexes, no useful key: scan.
            (r#"{"a":1}"#.into(), vec![], Got::Scan),
            ("{}".into(), vec![A], Got::Scan),
        ];
        for (filter, specs, want) in rows {
            let got = run(&filter, &specs, None)?;
            ensure!(got == want, "{filter}: {got:?} != {want:?}");
        }
        Ok(())
    }

    #[test]
    fn ranges() -> anyhow::Result<()> {
        let rows: Vec<(&str, Vec<Spec>, Got)> = vec![
            (
                r#"{"a":{"$gt":5}}"#,
                vec![A],
                range("a", &[], Some(("5", false)), None)?,
            ),
            (
                r#"{"a":{"$gte":5}}"#,
                vec![A],
                range("a", &[], Some(("5", true)), None)?,
            ),
            (
                r#"{"a":{"$lt":5}}"#,
                vec![A],
                range("a", &[], None, Some(("5", false)))?,
            ),
            (
                r#"{"a":{"$lte":5}}"#,
                vec![A],
                range("a", &[], None, Some(("5", true)))?,
            ),
            (
                r#"{"a":{"$gte":5,"$lt":9}}"#,
                vec![A],
                range("a", &[], Some(("5", true)), Some(("9", false)))?,
            ),
            // The tighter of two lower bounds wins.
            (
                r#"{"a":{"$gt":5,"$gte":7}}"#,
                vec![A],
                range("a", &[], Some(("7", true)), None)?,
            ),
            // Equality prefix, then a range on the next field.
            (
                r#"{"a":1,"b":{"$gt":"m"}}"#,
                vec![AB],
                range("ab", &["1"], Some((r#""m""#, false)), None)?,
            ),
            // Equality on the range field wins over its range.
            (r#"{"a":{"$eq":3,"$gt":1}}"#, vec![A], eq("a", &["3"])?),
            // The index with a range beats an equal prefix without one.
            (
                r#"{"a":1,"b":{"$gt":2}}"#,
                vec![A, AB],
                range("ab", &["1"], Some(("2", false)), None)?,
            ),
            // A longer prefix beats a range on a shorter one.
            (
                r#"{"a":1,"b":2,"c":{"$gt":0}}"#,
                vec![("ac", r#"["a","c"]"#, false), AB],
                eq("ab", &["1", "2"])?,
            ),
            // A range with no equality still beats the _id range and a scan.
            (
                r#"{"a":{"$lt":3},"_id":{"$gt":{"$uuid":"00000000-0000-7000-8000-000000000001"}}}"#,
                vec![A],
                range("a", &[], None, Some(("3", false)))?,
            ),
            // Types stay in their bracket: a string range never reads numbers.
            (
                r#"{"a":{"$gt":"k"}}"#,
                vec![A],
                range("a", &[], Some((r#""k""#, false)), None)?,
            ),
        ];
        for (filter, specs, want) in rows {
            let got = run(filter, &specs, None)?;
            ensure!(got == want, "{filter}: {got:?} != {want:?}");
        }
        // Mixed types give an empty (inverted) range, not an error.
        let Got::Index(_, lo, hi) = run(r#"{"a":{"$gt":5,"$lt":"x"}}"#, &[A], None)? else {
            anyhow::bail!("expected an index plan");
        };
        ensure!(lo >= hi, "range over mixed types should be empty");
        Ok(())
    }

    #[test]
    fn id_range_beats_scan_but_not_an_index() -> anyhow::Result<()> {
        let u = r#"{"$uuid":"00000000-0000-7000-8000-000000000001"}"#;
        let f = format!(r#"{{"_id":{{"$gt":{u}}}}}"#);
        ensure!(run(&f, &[A], None)? == Got::IdRange);
        let f = format!(r#"{{"_id":{{"$gt":{u}}},"a":2}}"#);
        ensure!(run(&f, &[A], None)? == eq("a", &["2"])?);
        Ok(())
    }

    #[test]
    fn null_handling() -> anyhow::Result<()> {
        let rows: Vec<(&str, Got)> = vec![
            (r#"{"a":null}"#, eq("a", &["null"])?),
            (r#"{"a":{"$eq":null}}"#, eq("a", &["null"])?),
            // `$gte: null` and `$lte: null` are `$eq: null`.
            (r#"{"a":{"$gte":null}}"#, eq("a", &["null"])?),
            (r#"{"a":{"$lte":null}}"#, eq("a", &["null"])?),
            // `$gt: null` and `$lt: null` match nothing and are not used.
            (r#"{"a":{"$gt":null}}"#, Got::Scan),
            (r#"{"a":{"$lt":null}}"#, Got::Scan),
        ];
        for (filter, want) in rows {
            let got = run(filter, &[A], None)?;
            ensure!(got == want, "{filter}: {got:?} != {want:?}");
        }
        Ok(())
    }

    #[test]
    fn unsupported_filters_fall_back() -> anyhow::Result<()> {
        let rows = [
            // Array and object literals.
            r#"{"a":[1,2]}"#,
            r#"{"a":{"x":1}}"#,
            r#"{"a":{}}"#,
            r#"{"a":{"$eq":[1]}}"#,
            r#"{"a":{"$gt":{"x":1}}}"#,
            // Other operators.
            r#"{"a":{"$ne":1}}"#,
            r#"{"a":{"$in":[1,2]}}"#,
            r#"{"a":{"$exists":true}}"#,
            r#"{"a":{"$type":"int64"}}"#,
            r#"{"a":{"$not":{"$gt":1}}}"#,
            // Only top-level keys count.
            r#"{"$or":[{"a":1},{"a":2}]}"#,
            r#"{"$and":[{"a":1}]}"#,
            r#"{"$nor":[{"a":1}]}"#,
        ];
        for filter in rows {
            let got = run(filter, &[A], None)?;
            ensure!(got == Got::Scan, "{filter}: {got:?}");
        }
        // An unusable operator next to a usable one is ignored.
        ensure!(run(r#"{"a":{"$eq":1,"$ne":2}}"#, &[A], None)? == eq("a", &["1"])?);
        ensure!(
            run(r#"{"a":{"$gt":[1],"$lt":4}}"#, &[A], None)?
                == range("a", &[], None, Some(("4", false)))?
        );
        // A usable top-level key next to `$or` still counts.
        ensure!(run(r#"{"a":1,"$or":[{"b":1}]}"#, &[A], None)? == eq("a", &["1"])?);
        Ok(())
    }

    #[test]
    fn update_overlap_rule() -> anyhow::Result<()> {
        let f = r#"{"a":1,"b":2}"#;
        let set = |p: &str| format!(r#"{{"$set":{{"{p}":0}}}}"#);
        // An update path on another field leaves the index usable.
        ensure!(run(f, &[A], Some(&set("c")))? == eq("a", &["1"])?);
        // Equal path, a path above, and a path below an index field overlap.
        for p in ["a", "a.x"] {
            ensure!(run(f, &[A], Some(&set(p)))? == Got::Scan, "{p}");
        }
        ensure!(
            run(
                r#"{"a.b":1}"#,
                &[("ab", r#"["a.b"]"#, false)],
                Some(&set("a"))
            )? == Got::Scan
        );
        // Any field of a compound index counts, even one not in the filter.
        ensure!(run(r#"{"a":1}"#, &[AB], Some(&set("b")))? == Got::Scan);
        // $unset and $inc count too.
        for u in [r#"{"$unset":{"a":""}}"#, r#"{"$inc":{"a":1}}"#] {
            ensure!(run(f, &[A], Some(u))? == Got::Scan, "{u}");
        }
        // Another index that is not touched is still chosen.
        ensure!(run(f, &[A, B], Some(&set("a")))? == eq("b", &["2"])?);
        // The _id plan is unaffected by the rule.
        let id = r#"{"_id":{"$uuid":"00000000-0000-7000-8000-000000000001"},"a":1}"#;
        ensure!(run(id, &[A], Some(&set("a")))? == Got::Id);
        let idr = r#"{"_id":{"$gt":{"$uuid":"00000000-0000-7000-8000-000000000001"}},"a":1}"#;
        ensure!(run(idr, &[A], Some(&set("a")))? == Got::IdRange);
        // A delete (no update) may use any index.
        ensure!(run(f, &[A], None)? == eq("a", &["1"])?);
        Ok(())
    }

    #[test]
    fn display_of_an_index_scan() -> anyhow::Result<()> {
        let lo = [1_u8, 0x0A];
        let hi = [1_u8, 0x0B];
        let p = Plan::IndexScan {
            index: "a",
            lower: Bound::Included(&lo[..]),
            upper: Bound::Excluded(&hi[..]),
        };
        ensure!(p.to_string() == "IndexScan a lower >= 0x010a, upper < 0x010b");
        let p = Plan::IndexScan {
            index: "a",
            lower: Bound::Unbounded,
            upper: Bound::Unbounded,
        };
        ensure!(p.to_string() == "IndexScan a lower unbounded, upper unbounded");
        Ok(())
    }

    #[test]
    fn successor_carries_over_ff() {
        let mut v = vec![1, 0xFF, 0xFF];
        assert!(successor(&mut v));
        assert_eq!(v, [2]);
        let mut v = vec![0xFF];
        assert!(!successor(&mut v));
    }
}
