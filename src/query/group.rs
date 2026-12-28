//! `$group` accumulators (ADR 0016, Q9). Pure state and functions: no I/O and
//! no scan. The executor feeds `Acc::add` once per document and reads the
//! result with `Acc::write`.

use std::cmp::Ordering;

use super::QueryError;
use super::pipeline::{AccKind, Expr};
use crate::document::order::{compare, i64_to_f64, u64_to_f64};
use crate::document::{DocumentBuilder, DocumentRef, ObjectRef, Value};

/// A running number: int64 until the first float, then f64.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Num {
    /// Exact sum so far.
    Int(i64),
    /// Sum after the first float.
    Float(f64),
}

impl Num {
    /// Adds `v` if it is a number; other values are ignored.
    fn add(self, v: Value<'_>, name: &str) -> Result<Self, QueryError> {
        Ok(match (self, v) {
            (Self::Int(s), Value::Int64(i)) => {
                Self::Int(s.checked_add(i).ok_or_else(|| QueryError::Overflow {
                    path: name.to_owned(),
                })?)
            }
            (Self::Int(s), Value::Float64(f)) => Self::Float(i64_to_f64(s) + f),
            (Self::Float(s), Value::Int64(i)) => Self::Float(s + i64_to_f64(i)),
            (Self::Float(s), Value::Float64(f)) => Self::Float(s + f),
            (n, _) => n,
        })
    }

    fn write(self, b: &mut DocumentBuilder<'_>) -> Result<(), QueryError> {
        match self {
            Self::Int(i) => b.int64(i)?,
            Self::Float(f) => b.float64(f)?,
        }
        Ok(())
    }
}

/// The state of one accumulator in one group.
#[derive(Debug, Clone, PartialEq)]
pub enum Acc {
    /// `$sum`.
    Sum(Num),
    /// `$avg`: the sum and how many numbers were added.
    Avg {
        /// Sum of the numbers.
        sum: Num,
        /// Count of numbers.
        n: u64,
    },
    /// `$min`: the extreme as a mini-document `{"v": value}`, if any.
    Min(Option<Vec<u8>>),
    /// `$max`: like `Min`.
    Max(Option<Vec<u8>>),
    /// `$count`.
    Count(u64),
}

impl Acc {
    /// An empty accumulator of `kind`.
    // Min and Max hold owned bytes: the group outlives the scan buffer that
    // the value came from, so it cannot be borrowed (ADR 0016, Q7).
    #[must_use]
    pub const fn new(kind: AccKind) -> Self {
        match kind {
            AccKind::Sum => Self::Sum(Num::Int(0)),
            AccKind::Avg => Self::Avg {
                sum: Num::Int(0),
                n: 0,
            },
            AccKind::Min => Self::Min(None),
            AccKind::Max => Self::Max(None),
            AccKind::Count => Self::Count(0),
        }
    }

    /// Adds one evaluated expression (`None` is missing). `name` is the
    /// output field, used as the `Overflow` path.
    ///
    /// # Errors
    /// `Overflow` when an int64 sum overflows; `Document` if a `$min` or
    /// `$max` value cannot be copied.
    pub fn add(&mut self, v: Option<Value<'_>>, name: &str) -> Result<(), QueryError> {
        match self {
            Self::Sum(sum) => {
                if let Some(v) = v {
                    *sum = sum.add(v, name)?;
                }
            }
            Self::Avg { sum, n } => {
                if let Some(v @ (Value::Int64(_) | Value::Float64(_))) = v {
                    *sum = sum.add(v, name)?;
                    *n = n.saturating_add(1);
                }
            }
            Self::Min(cur) => extreme(cur, v, Ordering::Less)?,
            Self::Max(cur) => extreme(cur, v, Ordering::Greater)?,
            Self::Count(n) => *n = n.saturating_add(1),
        }
        Ok(())
    }

    /// Writes the result as the next value of `b` (call `key` first).
    ///
    /// # Errors
    /// `Document` if the builder refuses the value.
    pub fn write(&self, b: &mut DocumentBuilder<'_>) -> Result<(), QueryError> {
        match self {
            Self::Sum(sum) => sum.write(b),
            Self::Avg { sum, n } => {
                if *n == 0 {
                    b.null()?;
                } else {
                    let total = match *sum {
                        Num::Int(i) => i64_to_f64(i),
                        Num::Float(f) => f,
                    };
                    b.float64(total / u64_to_f64(*n))?;
                }
                Ok(())
            }
            Self::Min(cur) | Self::Max(cur) => {
                let held = cur.as_deref().map(DocumentRef::parse).transpose()?;
                match held.and_then(|d| d.root().get("v")) {
                    Some(v) => b.value(v)?,
                    None => b.null()?,
                }
                Ok(())
            }
            Self::Count(n) => {
                b.int64(i64::try_from(*n).unwrap_or(i64::MAX))?;
                Ok(())
            }
        }
    }
}

/// Keeps in `cur` the smaller (`want == Less`) or larger value, ignoring
/// missing and null.
fn extreme(
    cur: &mut Option<Vec<u8>>,
    v: Option<Value<'_>>,
    want: Ordering,
) -> Result<(), QueryError> {
    let Some(v) = v.filter(|v| !matches!(v, Value::Null)) else {
        return Ok(());
    };
    let better = match cur.as_deref() {
        None => true,
        Some(bytes) => DocumentRef::parse(bytes)?
            .root()
            .get("v")
            .is_none_or(|held| compare(v, held) == want),
    };
    if better {
        let bytes = cur.get_or_insert_with(Vec::new);
        bytes.clear();
        let mut b = DocumentBuilder::new(bytes);
        b.key("v")?;
        b.value(v)?;
        b.finish()?;
    }
    Ok(())
}

/// Evaluates `expr` against `doc`: a field reference through `get_path`
/// (no array fan-out; `None` is missing), or the constant.
#[must_use]
pub fn eval<'a>(expr: Expr<'a>, doc: ObjectRef<'a>) -> Option<Value<'a>> {
    match expr {
        Expr::Field(path) => doc.get_path(path.as_str()),
        Expr::Const(v) => Some(v),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{bail, ensure};

    /// Runs `kind` over `values` and returns the result as JSON-ish text.
    fn run(kind: AccKind, values: &[Option<Value<'_>>]) -> anyhow::Result<String> {
        let mut acc = Acc::new(kind);
        for v in values {
            acc.add(*v, "t")?;
        }
        let mut out = Vec::new();
        let mut b = DocumentBuilder::new(&mut out);
        b.key("r")?;
        acc.write(&mut b)?;
        b.finish()?;
        let doc = DocumentRef::parse(&out)?;
        Ok(match doc.root().get("r") {
            Some(Value::Int64(i)) => format!("i{i}"),
            Some(Value::Float64(f)) => format!("f{f}"),
            Some(Value::Null) => "null".to_owned(),
            Some(Value::String(s)) => format!("s{s}"),
            Some(Value::Bool(x)) => format!("b{x}"),
            other => bail!("unexpected {other:?}"),
        })
    }

    #[test]
    fn sum_rules() -> anyhow::Result<()> {
        let s = AccKind::Sum;
        ensure!(
            run(
                s,
                &[
                    Some(Value::Int64(1)),
                    Some(Value::Int64(2)),
                    Some(Value::Int64(3))
                ]
            )? == "i6"
        );
        ensure!(
            run(s, &[Some(Value::Int64(1)), Some(Value::Float64(0.5))])? == "f1.5",
            "int then float"
        );
        ensure!(
            run(s, &[Some(Value::Float64(0.5)), Some(Value::Int64(1))])? == "f1.5",
            "float then int"
        );
        ensure!(
            run(
                s,
                &[
                    Some(Value::Int64(1)),
                    Some(Value::Float64(0.5)),
                    Some(Value::Int64(2))
                ]
            )? == "f3.5"
        );
        ensure!(run(s, &[Some(Value::String("x")), None, Some(Value::Null)])? == "i0");
        ensure!(run(s, &[Some(Value::Int64(5)), Some(Value::Bool(true)), None])? == "i5");
        ensure!(run(s, &[])? == "i0", "nothing");
        // A constant counts each document.
        ensure!(
            run(
                s,
                &[
                    Some(Value::Int64(1)),
                    Some(Value::Int64(1)),
                    Some(Value::Int64(1))
                ]
            )? == "i3"
        );
        Ok(())
    }

    #[test]
    fn sum_overflow() -> anyhow::Result<()> {
        let mut acc = Acc::new(AccKind::Sum);
        acc.add(Some(Value::Int64(i64::MAX)), "total")?;
        match acc.add(Some(Value::Int64(1)), "total") {
            Err(QueryError::Overflow { path }) if path == "total" => Ok(()),
            other => bail!("expected Overflow, got {other:?}"),
        }
    }

    #[test]
    fn avg_rules() -> anyhow::Result<()> {
        let a = AccKind::Avg;
        ensure!(run(a, &[])? == "null");
        ensure!(run(a, &[Some(Value::String("x")), None])? == "null");
        ensure!(run(a, &[Some(Value::Int64(1)), Some(Value::Int64(2))])? == "f1.5");
        ensure!(
            run(
                a,
                &[
                    Some(Value::Int64(1)),
                    Some(Value::Float64(2.0)),
                    Some(Value::Null),
                    None
                ]
            )? == "f1.5"
        );
        Ok(())
    }

    #[test]
    fn min_max_rules() -> anyhow::Result<()> {
        let (lo, hi) = (AccKind::Min, AccKind::Max);
        let mixed = [
            Some(Value::String("b")),
            Some(Value::Int64(7)),
            Some(Value::Null),
            None,
            Some(Value::Float64(2.5)),
            Some(Value::Bool(false)),
        ];
        // Order: Null < numbers < String < ... < Bool.
        ensure!(run(lo, &mixed)? == "f2.5");
        ensure!(run(hi, &mixed)? == "bfalse");
        ensure!(
            run(
                lo,
                &[
                    Some(Value::Int64(3)),
                    Some(Value::Float64(3.0)),
                    Some(Value::Int64(4))
                ]
            )? == "i3",
            "equal keeps first"
        );
        ensure!(run(hi, &[Some(Value::String("a")), Some(Value::String("b"))])? == "sb");
        ensure!(run(lo, &[Some(Value::Null), None])? == "null", "all null");
        ensure!(run(hi, &[])? == "null", "nothing");
        Ok(())
    }

    #[test]
    fn count_counts_every_document() -> anyhow::Result<()> {
        ensure!(
            run(
                AccKind::Count,
                &[None, Some(Value::Null), Some(Value::Int64(1))]
            )? == "i3"
        );
        ensure!(run(AccKind::Count, &[])? == "i0");
        Ok(())
    }

    #[test]
    fn eval_field_and_const() -> anyhow::Result<()> {
        use crate::query::path::FieldPath;
        let mut out = Vec::new();
        crate::query::parse_json(r#"{"a": {"b": 4}, "arr": [{"x": 1}]}"#, &mut out)?;
        let doc = DocumentRef::parse(&out)?;
        let field = |p| FieldPath::parse(p).map(Expr::Field);
        let root = doc.root();
        ensure!(matches!(
            eval(field("a.b").map_err(anyhow::Error::msg)?, root),
            Some(Value::Int64(4))
        ));
        ensure!(eval(field("a.c").map_err(anyhow::Error::msg)?, root).is_none());
        ensure!(
            eval(field("arr.x").map_err(anyhow::Error::msg)?, root).is_none(),
            "no fan-out"
        );
        ensure!(matches!(
            eval(Expr::Const(Value::Int64(1)), root),
            Some(Value::Int64(1))
        ));
        Ok(())
    }
}
