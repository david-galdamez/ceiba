//! Partial updates (ADR 0013): `$set`, `$unset` and `$inc`.
//!
//! `Update::new` validates the update document once, without any target
//! document. It only reads the borrowed update, so it allocates nothing
//! unless it fails (the error path string).

use super::path::{FieldPath, Prefix, overlaps};
use super::{MAX_UPDATE_PATHS, QueryError};
use crate::document::order::{i64_to_f64, identical};
use crate::document::{DocumentBuilder, ObjectRef, Value};

/// Result of `Update::apply`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Applied {
    /// True when some touched path is not `identical` before and after.
    pub changed: bool,
    /// Length of the rebuilt document in the output buffer.
    pub len: usize,
}

/// How a document field relates to the update paths.
enum Hit<'u> {
    None,
    /// A path names the field itself.
    Whole(&'static str, Value<'u>),
    /// Paths name descendants; `bad` is the first one that is not `$unset`.
    Partial {
        bad: Option<&'u str>,
        any: &'u str,
    },
}

/// A validated update, borrowed from its parsed document. Each field holds
/// the argument object of one operator, if the update has it.
#[derive(Debug, Clone, Copy)]
pub struct Update<'u> {
    set: Option<ObjectRef<'u>>,
    unset: Option<ObjectRef<'u>>,
    inc: Option<ObjectRef<'u>>,
}

const fn invalid(path: String, reason: &'static str) -> QueryError {
    QueryError::InvalidUpdate { path, reason }
}

/// The location `$op.path` of a path inside an operator.
fn at(op: &str, path: &str) -> String {
    format!("{op}.{path}")
}

impl<'u> Update<'u> {
    /// Checks an update document (ADR 0013, "Checks in `Update::new`").
    ///
    /// # Errors
    /// `InvalidUpdate` when the root is empty, a root key is not `$set`,
    /// `$unset` or `$inc`, an operator argument is not a non-empty object, a
    /// path is invalid, a `$inc` value is not a number, there are more than
    /// `MAX_UPDATE_PATHS` paths, or two paths are equal or one is a
    /// segment-wise prefix of the other (across operators). `ImmutableId` when
    /// a path starts with `_id`.
    pub fn new(root: ObjectRef<'u>) -> Result<Self, QueryError> {
        let mut up = Self {
            set: None,
            unset: None,
            inc: None,
        };
        let mut n_ops = 0usize;
        let mut n_paths = 0usize;
        for (key, v) in &root {
            n_ops = n_ops.saturating_add(1);
            let slot = match key {
                "$set" => &mut up.set,
                "$unset" => &mut up.unset,
                "$inc" => &mut up.inc,
                k if k.starts_with('$') => {
                    return Err(invalid(k.to_owned(), "unknown update operator"));
                }
                k => {
                    return Err(invalid(k.to_owned(), "use replace for a whole document"));
                }
            };
            let Value::Object(args) = v else {
                return Err(invalid(
                    key.to_owned(),
                    "operator argument must be an object",
                ));
            };
            if (&args).into_iter().next().is_none() {
                return Err(invalid(key.to_owned(), "operator argument is empty"));
            }
            for (path, value) in &args {
                n_paths = n_paths.saturating_add(1);
                if n_paths > MAX_UPDATE_PATHS {
                    return Err(invalid(String::new(), "too many update paths"));
                }
                FieldPath::parse(path).map_err(|reason| invalid(at(key, path), reason))?;
                if path.split('.').next() == Some("_id") {
                    return Err(QueryError::ImmutableId);
                }
                if key == "$inc" && !matches!(value, Value::Int64(_) | Value::Float64(_)) {
                    return Err(invalid(at(key, path), "$inc value must be a number"));
                }
            }
            *slot = Some(args);
        }
        if n_ops == 0 {
            return Err(invalid(String::new(), "update has no operator"));
        }
        up.check_conflicts()?;
        Ok(up)
    }

    /// Every `(operator, path, value)`, in operator order then key order.
    fn paths(&self) -> impl Iterator<Item = (&'static str, &'u str, Value<'u>)> {
        [
            ("$set", self.set),
            ("$unset", self.unset),
            ("$inc", self.inc),
        ]
        .into_iter()
        .filter_map(|(op, args)| args.map(|a| (op, a)))
        .flat_map(|(op, args)| args.into_iter().map(move |(path, v)| (op, path, v)))
    }

    /// True if any update path overlaps `field` (equal, or one is a
    /// segment-wise prefix of the other). The planner uses this to keep an
    /// update from scanning an index it changes (ADR 0014, decision 9).
    #[must_use]
    pub fn touches(&self, field: &str) -> bool {
        self.paths().any(|(_, path, _)| overlaps(path, field))
    }

    /// Rejects equal or nested paths across all operators. O(n^2) over at
    /// most `MAX_UPDATE_PATHS` paths.
    fn check_conflicts(&self) -> Result<(), QueryError> {
        for (i, (_, a, _)) in self.paths().enumerate() {
            for (op, b, _) in self.paths().skip(i.saturating_add(1)) {
                if overlaps(a, b) {
                    return Err(invalid(at(op, b), "path conflicts with another path"));
                }
            }
        }
        Ok(())
    }

    /// Applies the update to `doc`, writing the rebuilt document into `out`
    /// (cleared first). Paths go through objects only (ADR 0013).
    ///
    /// # Errors
    /// `InvalidUpdate` when a path must go through an array, `TypeMismatch`
    /// for `$set` or `$inc` through a non-object or `$inc` on a non-number,
    /// `Overflow` for int64 `$inc`, `Document` if the result is too large or
    /// too deep.
    pub fn apply(&self, doc: ObjectRef<'_>, out: &mut Vec<u8>) -> Result<Applied, QueryError> {
        out.clear();
        let mut b = DocumentBuilder::new(out);
        let mut changed = false;
        self.walk(Some(doc), None, &mut b, &mut changed)?;
        Ok(Applied {
            changed,
            len: b.finish()?,
        })
    }

    /// Classifies the field at `here` against every update path.
    fn hit(&self, here: &Prefix<'_, '_>) -> Hit<'u> {
        let mut best = Hit::None;
        for (op, path, v) in self.paths() {
            let mut segs = path.split('.');
            if !here.matches(&mut segs) {
                continue;
            }
            if segs.next().is_none() {
                return Hit::Whole(op, v);
            }
            best = match best {
                Hit::Partial { bad: None, any } if op != "$unset" => Hit::Partial {
                    bad: Some(path),
                    any,
                },
                Hit::Partial { bad, any } => Hit::Partial { bad, any },
                _ => Hit::Partial {
                    bad: (op != "$unset").then_some(path),
                    any: path,
                },
            };
        }
        best
    }

    /// Writes the fields of `obj` (absent when the object is being created),
    /// then the missing keys that `$set` and `$inc` paths create. The object
    /// is already open.
    fn walk(
        &self,
        obj: Option<ObjectRef<'_>>,
        parent: Option<&Prefix<'_, '_>>,
        b: &mut DocumentBuilder<'_>,
        changed: &mut bool,
    ) -> Result<(), QueryError> {
        for (k, v) in obj.iter().flatten() {
            let here = Prefix { parent, key: k };
            match self.hit(&here) {
                Hit::None => {
                    b.key(k)?;
                    b.value(v)?;
                }
                Hit::Whole("$unset", _) => *changed = true,
                Hit::Whole(op, arg) => {
                    let new = if op == "$set" {
                        arg
                    } else {
                        inc_value(v, arg, || full_path(&here))?
                    };
                    *changed |= !identical(v, new);
                    b.key(k)?;
                    b.value(new)?;
                }
                Hit::Partial { bad, any } => {
                    b.key(k)?;
                    match v {
                        Value::Object(inner) => {
                            b.begin_object()?;
                            self.walk(Some(inner), Some(&here), b, changed)?;
                            b.end()?;
                        }
                        Value::Array(_) => {
                            return Err(invalid(any.to_owned(), "path goes through an array"));
                        }
                        other => match bad {
                            Some(p) => {
                                return Err(QueryError::TypeMismatch {
                                    path: p.to_owned(),
                                    reason: "path goes through a non-object",
                                });
                            }
                            None => b.value(other)?,
                        },
                    }
                }
            }
        }
        self.create(obj, parent, b, changed)
    }

    /// Writes the keys below `parent` that the document lacks, once each.
    fn create(
        &self,
        obj: Option<ObjectRef<'_>>,
        parent: Option<&Prefix<'_, '_>>,
        b: &mut DocumentBuilder<'_>,
        changed: &mut bool,
    ) -> Result<(), QueryError> {
        // The next segment and remaining count of a non-$unset path under `parent`.
        let next = |op: &str, path: &'u str| {
            if op == "$unset" {
                return None;
            }
            let mut segs = path.split('.');
            if !parent.is_none_or(|p| p.matches(&mut segs)) {
                return None;
            }
            let key = segs.next()?;
            Some((key, segs.next().is_some()))
        };
        for (i, (op, path, v)) in self.paths().enumerate() {
            let Some((key, deeper)) = next(op, path) else {
                continue;
            };
            if obj.is_some_and(|o| o.get(key).is_some()) {
                continue;
            }
            // Skip a key an earlier path already created.
            if self
                .paths()
                .take(i)
                .any(|(o2, p2, _)| next(o2, p2).is_some_and(|(k2, _)| k2 == key))
            {
                continue;
            }
            *changed = true;
            b.key(key)?;
            if deeper {
                let here = Prefix { parent, key };
                b.begin_object()?;
                self.walk(None, Some(&here), b, changed)?;
                b.end()?;
            } else {
                b.value(v)?;
            }
        }
        Ok(())
    }
}

/// The dotted path of the field at `here`, for error messages.
fn full_path(here: &Prefix<'_, '_>) -> String {
    let mut s = here.parent.map_or_default(full_path);
    if !s.is_empty() {
        s.push('.');
    }
    s.push_str(here.key);
    s
}

/// `old + by` for `$inc` (ADR 0013, table). `by` is a number (checked by
/// `Update::new`).
fn inc_value<'a>(
    old: Value<'_>,
    by: Value<'_>,
    path: impl FnOnce() -> String,
) -> Result<Value<'a>, QueryError> {
    match (old, by) {
        (Value::Int64(i), Value::Int64(j)) => i
            .checked_add(j)
            .map(Value::Int64)
            .ok_or_else(|| QueryError::Overflow { path: path() }),
        (Value::Int64(i), Value::Float64(g)) => Ok(Value::Float64(i64_to_f64(i) + g)),
        (Value::Float64(f), Value::Int64(j)) => Ok(Value::Float64(f + i64_to_f64(j))),
        (Value::Float64(f), Value::Float64(g)) => Ok(Value::Float64(f + g)),
        _ => Err(QueryError::TypeMismatch {
            path: path(),
            reason: "$inc target must be a number",
        }),
    }
}
