//! Inclusion and exclusion projections (ADR 0012, section 4).
//!
//! `Projection::new` validates the projection document once; `apply` copies
//! the selected parts of a document into a caller-owned buffer.
//!
//! The projection paths are read from the borrowed root on demand: each field
//! of the input is classified against every path, so the cost is
//! O(fields x paths) with no per-path allocation.

use super::path::{FieldPath, Prefix, overlaps};
use super::{MAX_PROJECTION_PATHS, QueryError};
use crate::document::{DocumentBuilder, ObjectRef, Value};

/// Whether the named paths are kept or removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Include,
    Exclude,
}

/// How a field relates to the projection paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hit {
    /// No path touches the field.
    None,
    /// A path names a descendant of the field.
    Partial,
    /// A path names the field itself.
    Whole,
}

/// A validated projection, borrowed from its parsed document.
#[derive(Debug, Clone, Copy)]
pub struct Projection<'p> {
    root: ObjectRef<'p>,
    mode: Mode,
    include_id: bool,
}

fn invalid(path: &str, reason: &'static str) -> QueryError {
    QueryError::InvalidProjection {
        path: path.to_owned(),
        reason,
    }
}

/// `1`/`true` is `Some(true)`, `0`/`false` is `Some(false)`, else `None`
/// (ADR 0012 lists only `1|0|true|false`, so floats are rejected).
const fn flag(v: Value<'_>) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(b),
        Value::Int64(1) => Some(true),
        Value::Int64(0) => Some(false),
        _ => None,
    }
}

impl<'p> Projection<'p> {
    /// Checks a projection document.
    ///
    /// `"_id": 0` is neutral: it only turns the default `_id` off. Any other
    /// `0` makes an exclusion projection and any other `1` (including
    /// `"_id": 1`) an inclusion one; both together is an error. `{}` and
    /// `{"_id": 0}` are exclusions, so they keep everything else.
    ///
    /// # Errors
    /// `InvalidProjection` for a bad path, a value that is not `1`, `0`,
    /// `true` or `false`, a mix of inclusion and exclusion, colliding paths
    /// (`a` with `a.b`) or more than `MAX_PROJECTION_PATHS` paths.
    pub fn new(root: ObjectRef<'p>) -> Result<Self, QueryError> {
        let (mut inc, mut exc, mut include_id, mut n) = (false, false, true, 0usize);
        for (key, v) in &root {
            n = n.saturating_add(1);
            if n > MAX_PROJECTION_PATHS {
                return Err(invalid("", "too many projection paths"));
            }
            FieldPath::parse(key).map_err(|reason| invalid(key, reason))?;
            let on = flag(v).ok_or_else(|| invalid(key, "value must be 1, 0, true or false"))?;
            if key == "_id" && !on {
                include_id = false;
            } else if on {
                inc = true;
            } else {
                exc = true;
            }
            if inc && exc {
                return Err(invalid(key, "mixes inclusion and exclusion"));
            }
        }
        // O(n^2) over at most MAX_PROJECTION_PATHS paths.
        for (i, (a, _)) in (&root).into_iter().enumerate() {
            for (b, _) in (&root).into_iter().skip(i.saturating_add(1)) {
                if overlaps(a, b) {
                    return Err(invalid(b, "path collides with another path"));
                }
            }
        }
        let mode = if inc { Mode::Include } else { Mode::Exclude };
        Ok(Self {
            root,
            mode,
            include_id,
        })
    }

    /// Writes the projected document into `out` (cleared first) and returns
    /// its length.
    ///
    /// Inclusion keeps parent objects and only the named leaves; a parent with
    /// no matching child stays as `{}`, and a missing path adds nothing.
    /// Through arrays a dotted path applies to the object elements; other
    /// elements are dropped by inclusion and kept by exclusion.
    ///
    /// # Errors
    /// `Document` if the result breaks a builder limit.
    pub fn apply(&self, doc: ObjectRef<'_>, out: &mut Vec<u8>) -> Result<usize, QueryError> {
        out.clear();
        let mut b = DocumentBuilder::new(out);
        self.walk(doc, None, &mut b)?;
        Ok(b.finish()?)
    }

    /// Classifies the field at `prefix` (its keys from the root, innermost
    /// last) against every projection path.
    fn hit(&self, prefix: &Prefix<'_, '_>) -> Hit {
        let mut best = Hit::None;
        for (path, _) in &self.root {
            let mut segs = path.split('.');
            if !prefix.matches(&mut segs) {
                continue;
            }
            if segs.next().is_none() {
                return Hit::Whole;
            }
            best = Hit::Partial;
        }
        best
    }

    /// Writes the kept fields of `obj`; the object is already open.
    fn walk<'d>(
        &self,
        obj: ObjectRef<'d>,
        parent: Option<&Prefix<'_, 'd>>,
        b: &mut DocumentBuilder<'_>,
    ) -> Result<(), QueryError> {
        for (k, v) in &obj {
            let here = Prefix { parent, key: k };
            let top_id = parent.is_none() && k == "_id";
            let hit = if top_id && self.mode == Mode::Include {
                if self.include_id {
                    Hit::Whole
                } else {
                    Hit::None
                }
            } else if top_id && !self.include_id {
                Hit::Whole
            } else {
                self.hit(&here)
            };
            match (self.mode, hit) {
                (Mode::Include, Hit::None) | (Mode::Exclude, Hit::Whole) => {}
                (Mode::Include, Hit::Whole) | (Mode::Exclude, Hit::None) => {
                    b.key(k)?;
                    b.value(v)?;
                }
                (_, Hit::Partial) => self.partial(v, &here, b)?,
            }
        }
        Ok(())
    }

    /// Writes the field at `here` when a path names one of its descendants.
    fn partial<'d>(
        &self,
        value: Value<'d>,
        here: &Prefix<'_, 'd>,
        b: &mut DocumentBuilder<'_>,
    ) -> Result<(), QueryError> {
        match value {
            Value::Object(inner) => {
                b.key(here.key)?;
                b.begin_object()?;
                self.walk(inner, Some(here), b)?;
                b.end()?;
            }
            Value::Array(arr) => {
                b.key(here.key)?;
                b.begin_array()?;
                for elem in &arr {
                    match elem {
                        Value::Object(inner) => {
                            b.begin_object()?;
                            self.walk(inner, Some(here), b)?;
                            b.end()?;
                        }
                        other if self.mode == Mode::Exclude => b.value(other)?,
                        _ => {}
                    }
                }
                b.end()?;
            }
            // A scalar below a named path: inclusion drops it, exclusion keeps it.
            other if self.mode == Mode::Exclude => {
                b.key(here.key)?;
                b.value(other)?;
            }
            _ => {}
        }
        Ok(())
    }
}
