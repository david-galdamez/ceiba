//! Field paths and the fan-out walk of ADR 0012.

use std::ops::ControlFlow;
use std::str::Split;

use super::MAX_PATH_SEGMENTS;
use crate::document::{ObjectRef, Value};

/// A validated dotted field path such as `a.b.2.c`, borrowed from its text.
#[derive(Debug, Clone, Copy)]
pub struct FieldPath<'a>(&'a str);

impl<'a> FieldPath<'a> {
    /// Checks a dotted path.
    ///
    /// # Errors
    /// A reason when a segment is empty or starts with `$`, or when there are
    /// more than `MAX_PATH_SEGMENTS` segments.
    pub fn parse(s: &'a str) -> Result<Self, &'static str> {
        let mut n = 0usize;
        for seg in s.split('.') {
            if seg.is_empty() {
                return Err("empty path segment");
            }
            if seg.starts_with('$') {
                return Err("path segment starts with '$'");
            }
            n = n.saturating_add(1);
        }
        if n > MAX_PATH_SEGMENTS {
            return Err("path has too many segments");
        }
        Ok(Self(s))
    }

    /// The path text.
    #[must_use]
    pub const fn as_str(&self) -> &'a str {
        self.0
    }

    /// The segments, in order.
    #[must_use]
    pub fn segments(&self) -> Split<'a, char> {
        self.0.split('.')
    }
}

/// True when one path is a segment-wise prefix of the other (or equal), so
/// `a` overlaps `a.b` but not `ab`. Shared by projections and updates.
pub(crate) fn overlaps(a: &str, b: &str) -> bool {
    a.split('.').zip(b.split('.')).all(|(x, y)| x == y)
}

/// The keys from the root to the current field, as a linked list on the
/// call stack (no allocation). Shared by projections and updates.
pub(crate) struct Prefix<'t, 'd> {
    pub(crate) parent: Option<&'t Self>,
    pub(crate) key: &'d str,
}

impl Prefix<'_, '_> {
    /// Consumes one segment per key, from the root; true if all are equal.
    pub(crate) fn matches(&self, segs: &mut Split<'_, char>) -> bool {
        self.parent.is_none_or(|p| p.matches(segs)) && segs.next() == Some(self.key)
    }
}

/// Resolves `path` from `root` and calls `f(Some(value))` for each value
/// reached and `f(None)` for each branch where the path is missing. Stops at
/// the first `Break`.
///
/// On an object a segment is a key. On an array an all-digits segment is an
/// index; any other segment fans out over the elements that are objects, one
/// level deep (a non-object element, nested arrays included, is a missing
/// branch; an empty array gives no branch). A scalar mid-path is a missing
/// branch. An array reached at the end of the path is passed whole: the
/// operators look at its elements (ADR 0012, section 3).
pub fn visit_path<'d>(
    root: ObjectRef<'d>,
    path: FieldPath<'_>,
    f: &mut impl FnMut(Option<Value<'d>>) -> ControlFlow<()>,
) -> ControlFlow<()> {
    step(Value::Object(root), path.segments(), f)
}

fn step<'d>(
    v: Value<'d>,
    mut rest: Split<'_, char>,
    f: &mut impl FnMut(Option<Value<'d>>) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let Some(seg) = rest.next() else {
        return f(Some(v));
    };
    match v {
        Value::Object(o) => step_opt(o.get(seg), rest, f),
        Value::Array(a) if !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()) => {
            step_opt(seg.parse().ok().and_then(|i| a.get(i)), rest, f)
        }
        Value::Array(a) => {
            for e in &a {
                match e {
                    Value::Object(o) => step_opt(o.get(seg), rest.clone(), f)?,
                    _ => f(None)?,
                }
            }
            ControlFlow::Continue(())
        }
        _ => f(None),
    }
}

fn step_opt<'d>(
    v: Option<Value<'d>>,
    rest: Split<'_, char>,
    f: &mut impl FnMut(Option<Value<'d>>) -> ControlFlow<()>,
) -> ControlFlow<()> {
    match v {
        Some(v) => step(v, rest, f),
        None => f(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_accepts_and_rejects() {
        assert!(FieldPath::parse("a.b.2").is_ok());
        assert_eq!(FieldPath::parse("a.b").map(|p| p.segments().count()), Ok(2));
        for bad in ["", "a..b", "a.", ".a", "$a", "a.$b"] {
            assert!(FieldPath::parse(bad).is_err(), "{bad}");
        }
        let long = vec!["a"; MAX_PATH_SEGMENTS.saturating_add(1)].join(".");
        assert!(FieldPath::parse(&long).is_err());
        let ok = vec!["a"; MAX_PATH_SEGMENTS].join(".");
        assert!(FieldPath::parse(&ok).is_ok());
    }

    /// Brute-force reference: compare the segment vectors directly.
    fn reference(a: &[&str], b: &[&str]) -> bool {
        a.starts_with(b) || b.starts_with(a)
    }

    #[test]
    fn overlaps_examples() {
        assert!(overlaps("a", "a"));
        assert!(overlaps("a", "a.b"));
        assert!(overlaps("a.b", "a"));
        assert!(!overlaps("a", "ab"));
        assert!(!overlaps("a.b", "a.c"));
        assert!(!overlaps("a-b", "a.b"));
    }

    proptest::proptest! {
        #[test]
        fn overlaps_matches_reference_and_is_symmetric(
            a in proptest::collection::vec("[ab]{1,2}", 1..5),
            b in proptest::collection::vec("[ab]{1,2}", 1..5),
        ) {
            let (ja, jb) = (a.join("."), b.join("."));
            let ra: Vec<&str> = a.iter().map(String::as_str).collect();
            let rb: Vec<&str> = b.iter().map(String::as_str).collect();
            proptest::prop_assert_eq!(overlaps(&ja, &jb), reference(&ra, &rb));
            proptest::prop_assert_eq!(overlaps(&ja, &jb), overlaps(&jb, &ja));
        }
    }
}
