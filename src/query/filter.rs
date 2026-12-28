//! Filter grammar check (ADR 0012). `Filter::new` validates the whole filter
//! once and keeps the borrowed root; nothing is built or allocated on success.
//!
//! Clauses are counted against `MAX_FILTER_CLAUSES` as follows: each field
//! clause with a literal counts 1, each operator inside an operator object
//! counts 1 (a `$not` counts 1 plus the operators inside it), and each
//! filter inside `$and`/`$or`/`$nor` counts 1 (the logical key itself counts
//! 0), plus whatever that filter contains.
//!
//! The location of a problem is a stack-allocated [`Trail`], rendered to a
//! `String` only on failure. Recursion is bounded by the document depth
//! (`MAX_DEPTH`).

use std::cmp::Ordering;
use std::ops::ControlFlow;

use super::path::{FieldPath, visit_path};
use super::{MAX_FILTER_CLAUSES, MAX_IN_LEN, QueryError};
use crate::document::order::{bracket, compare};
use crate::document::{ObjectRef, TYPE_NAMES, Value};

/// One step of a filter location.
#[derive(Debug, Clone, Copy)]
enum Segment<'a> {
    Key(&'a str),
    Index(usize),
}

/// Location of the value being checked, as a linked list on the call stack.
#[derive(Debug, Clone, Copy)]
struct Trail<'t, 'a> {
    parent: Option<&'t Self>,
    segment: Segment<'a>,
}

fn render(trail: Option<&Trail<'_, '_>>, out: &mut String) {
    if let Some(t) = trail {
        render(t.parent, out);
        if !out.is_empty() {
            out.push('.');
        }
        match t.segment {
            Segment::Key(k) => out.push_str(k),
            Segment::Index(i) => out.push_str(&i.to_string()),
        }
    }
}

fn invalid(trail: Option<&Trail<'_, '_>>, reason: &'static str) -> QueryError {
    let mut path = String::new();
    render(trail, &mut path);
    QueryError::InvalidFilter { path, reason }
}

/// A grammar-checked filter, borrowed from its parsed document.
#[derive(Debug, Clone, Copy)]
pub struct Filter<'f> {
    root: ObjectRef<'f>,
}

impl<'f> Filter<'f> {
    /// Checks every grammar rule of ADR 0012 and counts clauses.
    ///
    /// # Errors
    /// `InvalidFilter` with the filter location (for example `$or.1.age.$gt`)
    /// for an unknown operator, a malformed argument, a mixed operator object,
    /// a bad path, an `$in`/`$nin` list over `MAX_IN_LEN`, or more than
    /// `MAX_FILTER_CLAUSES` clauses.
    pub fn new(root: ObjectRef<'f>) -> Result<Self, QueryError> {
        let mut count = 0usize;
        check_filter(root, None, &mut count)?;
        Ok(Self { root })
    }

    /// The borrowed filter document.
    #[must_use]
    pub const fn root(&self) -> ObjectRef<'f> {
        self.root
    }
}

impl Filter<'_> {
    /// True when `doc` satisfies the filter (ADR 0012, sections 2 and 3).
    ///
    /// Never fails and never allocates. The grammar was checked by
    /// [`Filter::new`]; a clause that cannot be evaluated counts as false.
    /// Recursion is bounded by the filter depth.
    #[must_use]
    pub fn matches(&self, doc: ObjectRef<'_>) -> bool {
        match_filter(self.root, doc)
    }
}

/// Comparison operators that share one evaluation path.
#[derive(Clone, Copy)]
enum Cmp {
    Eq,
    Gt,
    Gte,
    Lt,
    Lte,
}

impl Cmp {
    fn from_op(op: &str) -> Option<Self> {
        Some(match op {
            "$eq" | "$ne" => Self::Eq,
            "$gt" => Self::Gt,
            "$gte" => Self::Gte,
            "$lt" => Self::Lt,
            "$lte" => Self::Lte,
            _ => return None,
        })
    }

    const fn accepts(self, o: Ordering) -> bool {
        match self {
            Self::Eq => o.is_eq(),
            Self::Gt => o.is_gt(),
            Self::Gte => o.is_ge(),
            Self::Lt => o.is_lt(),
            Self::Lte => o.is_le(),
        }
    }
}

fn match_filter(filter: ObjectRef<'_>, doc: ObjectRef<'_>) -> bool {
    (&filter).into_iter().all(|(key, value)| match key {
        "$and" => branches(value).all(|f| match_filter(f, doc)),
        "$or" => branches(value).any(|f| match_filter(f, doc)),
        "$nor" => !branches(value).any(|f| match_filter(f, doc)),
        _ => match_field(key, value, doc),
    })
}

/// The filter objects of a logical array (non-objects are skipped).
fn branches(value: Value<'_>) -> impl Iterator<Item = ObjectRef<'_>> {
    let items = match value {
        Value::Array(a) => Some(a),
        _ => None,
    };
    items
        .into_iter()
        .flat_map(|a| a.iter())
        .filter_map(|v| match v {
            Value::Object(o) => Some(o),
            _ => None,
        })
}

/// A field clause: a literal means `$eq`; an operator object means all its
/// operators hold. A `$`-free object (even `{}`) is a literal.
fn match_field(key: &str, value: Value<'_>, doc: ObjectRef<'_>) -> bool {
    let Ok(path) = FieldPath::parse(key) else {
        return false;
    };
    match value {
        Value::Object(o) if is_operator_object(o) => ops_hold(path, o, doc),
        lit => any_branch(doc, path, |b| cmp_branch(b, lit, Cmp::Eq)),
    }
}

fn is_operator_object(o: ObjectRef<'_>) -> bool {
    (&o).into_iter().any(|(k, _)| k.starts_with('$'))
}

fn ops_hold(path: FieldPath<'_>, ops: ObjectRef<'_>, doc: ObjectRef<'_>) -> bool {
    (&ops)
        .into_iter()
        .all(|(op, arg)| op_holds(path, op, arg, doc))
}

fn any_branch<'d>(
    doc: ObjectRef<'d>,
    path: FieldPath<'_>,
    mut f: impl FnMut(Option<Value<'d>>) -> bool,
) -> bool {
    visit_path(doc, path, &mut |b| {
        if f(b) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

fn op_holds(path: FieldPath<'_>, op: &str, arg: Value<'_>, doc: ObjectRef<'_>) -> bool {
    match op {
        "$eq" | "$gt" | "$gte" | "$lt" | "$lte" => {
            Cmp::from_op(op).is_some_and(|c| any_branch(doc, path, |b| cmp_branch(b, arg, c)))
        }
        "$ne" => !op_holds(path, "$eq", arg, doc),
        "$in" => match arg {
            Value::Array(list) => any_branch(doc, path, |b| {
                list.iter().any(|lit| cmp_branch(b, lit, Cmp::Eq))
            }),
            _ => false,
        },
        "$nin" => !op_holds(path, "$in", arg, doc),
        "$exists" => match arg {
            Value::Bool(want) => any_branch(doc, path, |b| b.is_some()) == want,
            _ => false,
        },
        "$type" => any_branch(doc, path, |b| b.is_some_and(|v| type_matches(v, arg))),
        "$not" => match arg {
            Value::Object(inner) => !ops_hold(path, inner, doc),
            _ => false,
        },
        _ => false,
    }
}

/// One branch against a literal: the value, or any element one level down
/// when it is an array. A missing branch acts like `null` for the operators
/// that include equality.
fn cmp_branch(branch: Option<Value<'_>>, lit: Value<'_>, c: Cmp) -> bool {
    let hit = |v: Value<'_>| bracket(&v) == bracket(&lit) && c.accepts(compare(v, lit));
    match branch {
        None => matches!(lit, Value::Null) && matches!(c, Cmp::Eq | Cmp::Gte | Cmp::Lte),
        Some(Value::Array(a)) => hit(Value::Array(a)) || a.iter().any(hit),
        Some(v) => hit(v),
    }
}

/// `$type` against a value and, for an array, its elements.
fn type_matches(v: Value<'_>, arg: Value<'_>) -> bool {
    let named = |v: &Value<'_>| match arg {
        Value::String(n) => v.type_name() == n,
        Value::Array(names) => names
            .iter()
            .any(|n| matches!(n, Value::String(n) if v.type_name() == n)),
        _ => false,
    };
    named(&v) || matches!(v, Value::Array(a) if a.iter().any(|e| named(&e)))
}

/// Counts one clause; fails when the limit is passed.
fn bump(trail: Option<&Trail<'_, '_>>, count: &mut usize) -> Result<(), QueryError> {
    *count = count.saturating_add(1);
    if *count > MAX_FILTER_CLAUSES {
        return Err(invalid(trail, "too many filter clauses"));
    }
    Ok(())
}

fn check_filter(
    filter: ObjectRef<'_>,
    trail: Option<&Trail<'_, '_>>,
    count: &mut usize,
) -> Result<(), QueryError> {
    for (key, value) in &filter {
        let here = Trail {
            parent: trail,
            segment: Segment::Key(key),
        };
        if key.starts_with('$') {
            match key {
                "$and" | "$or" | "$nor" => check_logical(value, &here, count)?,
                _ => return Err(invalid(Some(&here), "unknown top-level operator")),
            }
        } else {
            FieldPath::parse(key).map_err(|reason| invalid(Some(&here), reason))?;
            check_clause(value, &here, count)?;
        }
    }
    Ok(())
}

fn check_logical(
    value: Value<'_>,
    trail: &Trail<'_, '_>,
    count: &mut usize,
) -> Result<(), QueryError> {
    let Value::Array(branches) = value else {
        return Err(invalid(Some(trail), "logical operator needs an array"));
    };
    if branches.is_empty() {
        return Err(invalid(
            Some(trail),
            "logical operator needs a non-empty array",
        ));
    }
    for (i, branch) in branches.iter().enumerate() {
        let here = Trail {
            parent: Some(trail),
            segment: Segment::Index(i),
        };
        let Value::Object(sub) = branch else {
            return Err(invalid(Some(&here), "branch must be a filter object"));
        };
        bump(Some(&here), count)?;
        check_filter(sub, Some(&here), count)?;
    }
    Ok(())
}

/// What a value object is: equality with a document, or operators.
enum Shape {
    Literal,
    Operators,
    Mixed,
}

fn shape(o: ObjectRef<'_>) -> Shape {
    let (mut ops, mut plain) = (false, false);
    for (k, _) in &o {
        if k.starts_with('$') {
            ops = true;
        } else {
            plain = true;
        }
    }
    match (ops, plain) {
        (true, true) => Shape::Mixed,
        (true, false) => Shape::Operators,
        _ => Shape::Literal,
    }
}

fn check_clause(
    value: Value<'_>,
    trail: &Trail<'_, '_>,
    count: &mut usize,
) -> Result<(), QueryError> {
    if let Value::Object(o) = value {
        match shape(o) {
            Shape::Literal => {}
            Shape::Operators => return check_operators(o, trail, count),
            Shape::Mixed => {
                return Err(invalid(Some(trail), "mixes operators and plain keys"));
            }
        }
    }
    bump(Some(trail), count)
}

fn check_operators(
    ops: ObjectRef<'_>,
    trail: &Trail<'_, '_>,
    count: &mut usize,
) -> Result<(), QueryError> {
    for (op, arg) in &ops {
        let here = Trail {
            parent: Some(trail),
            segment: Segment::Key(op),
        };
        bump(Some(&here), count)?;
        match op {
            "$eq" | "$ne" | "$gt" | "$gte" | "$lt" | "$lte" => {}
            "$in" | "$nin" => match arg {
                Value::Array(a) if a.len() <= MAX_IN_LEN => {}
                Value::Array(_) => return Err(invalid(Some(&here), "list is too long")),
                _ => return Err(invalid(Some(&here), "needs an array")),
            },
            "$exists" => {
                if !matches!(arg, Value::Bool(_)) {
                    return Err(invalid(Some(&here), "$exists needs a bool"));
                }
            }
            "$type" => check_type(arg, &here)?,
            "$not" => match arg {
                Value::Object(o) if !o.is_empty() && matches!(shape(o), Shape::Operators) => {
                    check_operators(o, &here, count)?;
                }
                _ => return Err(invalid(Some(&here), "$not needs an operator object")),
            },
            _ => return Err(invalid(Some(&here), "unknown operator")),
        }
    }
    Ok(())
}

fn check_type(arg: Value<'_>, here: &Trail<'_, '_>) -> Result<(), QueryError> {
    let known = |v: Value<'_>| matches!(v, Value::String(n) if TYPE_NAMES.contains(&n));
    match arg {
        Value::Array(names) => {
            if names.is_empty() {
                return Err(invalid(Some(here), "type list is empty"));
            }
            if !names.iter().all(known) {
                return Err(invalid(Some(here), "unknown type name"));
            }
        }
        single if known(single) => {}
        _ => return Err(invalid(Some(here), "unknown type name")),
    }
    Ok(())
}
