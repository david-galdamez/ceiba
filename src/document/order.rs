//! The total order over document values (Phase 7, ADR 0012).
//!
//! One order for all ten types, with BSON-like type brackets:
//!
//! ```text
//! Null < Numbers (int64, float64) < String < Object < Array < Binary < Uuid < Bool < Datetime
//! ```
//!
//! Document bytes are not canonical (ADR 0008), so containers are compared by
//! value, never by bytes. Within a bracket:
//!
//! - numbers compare by exact mathematical value across `int64` and `float64`
//!   (no rounding); `-0.0` equals `0`; NaN equals NaN and is below every other
//!   number, including `i64::MIN` and `-Infinity`;
//! - strings compare by UTF-8 bytes (which is code point order);
//! - objects compare entry by entry in stored (sorted) key order: key bytes,
//!   then value, and finally the entry count, so insertion order never matters;
//! - arrays compare element by element, then by length;
//! - binary and uuid compare as bytes (a v7 uuid is therefore time ordered);
//! - `false < true`; datetimes compare as `i64`.

use std::cmp::Ordering;

use super::Value;

/// `2^63` as an `f64`; exactly representable.
const TWO_POW_63: f64 = 9.223_372_036_854_776e18;

/// Position of a value's type in the bracket order (`Null` is 0, numbers
/// share one bracket).
#[must_use]
pub const fn bracket(v: &Value<'_>) -> u8 {
    match v {
        Value::Null => 0,
        Value::Int64(_) | Value::Float64(_) => 1,
        Value::String(_) => 2,
        Value::Object(_) => 3,
        Value::Array(_) => 4,
        Value::Binary(_) => 5,
        Value::Uuid(_) => 6,
        Value::Bool(_) => 7,
        Value::Datetime(_) => 8,
    }
}

/// Compares two values in the total order described in the module docs.
///
/// The recursion is bounded: the inputs are parsed documents, whose nesting is
/// at most [`MAX_DEPTH`](super::MAX_DEPTH).
#[must_use]
pub fn compare(lhs: Value<'_>, rhs: Value<'_>) -> Ordering {
    match (lhs, rhs) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Int64(l), Value::Int64(r)) | (Value::Datetime(l), Value::Datetime(r)) => l.cmp(&r),
        (Value::Float64(l), Value::Float64(r)) => cmp_f64(l, r),
        (Value::Int64(i), Value::Float64(f)) => cmp_i64_f64(i, f),
        (Value::Float64(f), Value::Int64(i)) => cmp_i64_f64(i, f).reverse(),
        (Value::String(l), Value::String(r)) => l.as_bytes().cmp(r.as_bytes()),
        (Value::Binary(l), Value::Binary(r)) => l.cmp(r),
        (Value::Uuid(l), Value::Uuid(r)) => l.as_bytes().cmp(r.as_bytes()),
        (Value::Bool(l), Value::Bool(r)) => l.cmp(&r),
        (Value::Array(l), Value::Array(r)) => {
            lexicographic(l.iter(), r.iter(), |lv, rv| compare(lv, rv))
        }
        (Value::Object(l), Value::Object(r)) => {
            lexicographic(l.iter(), r.iter(), |(lk, lv), (rk, rv)| {
                lk.as_bytes()
                    .cmp(rk.as_bytes())
                    .then_with(|| compare(lv, rv))
            })
        }
        (l, r) => bracket(&l).cmp(&bracket(&r)),
    }
}

/// Compares two sequences item by item, then by length.
fn lexicographic<T>(
    mut lhs: impl Iterator<Item = T>,
    mut rhs: impl Iterator<Item = T>,
    mut item: impl FnMut(T, T) -> Ordering,
) -> Ordering {
    loop {
        match (lhs.next(), rhs.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(l), Some(r)) => {
                let o = item(l, r);
                if o != Ordering::Equal {
                    return o;
                }
            }
        }
    }
}

/// True when both values have the same type tag and compare equal. Unlike
/// `compare(..) == Equal`, `Int64(1)` and `Float64(1.0)` are not the same.
#[must_use]
pub fn same_value(lhs: Value<'_>, rhs: Value<'_>) -> bool {
    lhs.type_name() == rhs.type_name() && compare(lhs, rhs) == Ordering::Equal
}

/// Deep identity (ADR 0013).
///
/// The same type at every level, equal values, floats by bit pattern (`-0.0` differs from `0.0`, NaN equals the same NaN)
/// and objects by key, ignoring insertion order. Stricter than [`same_value`].
#[must_use]
pub fn identical(lhs: Value<'_>, rhs: Value<'_>) -> bool {
    match (lhs, rhs) {
        (Value::Null, Value::Null) => true,
        (Value::Int64(l), Value::Int64(r)) | (Value::Datetime(l), Value::Datetime(r)) => l == r,
        (Value::Float64(l), Value::Float64(r)) => l.to_bits() == r.to_bits(),
        (Value::String(l), Value::String(r)) => l == r,
        (Value::Binary(l), Value::Binary(r)) => l == r,
        (Value::Uuid(l), Value::Uuid(r)) => l.as_bytes() == r.as_bytes(),
        (Value::Bool(l), Value::Bool(r)) => l == r,
        (Value::Array(l), Value::Array(r)) => {
            l.len() == r.len() && l.iter().zip(r.iter()).all(|(a, b)| identical(a, b))
        }
        (Value::Object(l), Value::Object(r)) => {
            l.len() == r.len()
                && l.iter()
                    .all(|(k, v)| r.get(k).is_some_and(|w| identical(v, w)))
        }
        _ => false,
    }
}

/// Float against float: `-0.0 == 0.0`, NaN equals NaN and is the smallest.
fn cmp_f64(lhs: f64, rhs: f64) -> Ordering {
    match (lhs.is_nan(), rhs.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => lhs.partial_cmp(&rhs).unwrap_or(Ordering::Equal),
    }
}

/// Converts a finite, integral `f64` in `[-2^63, 2^63)` to `i64` exactly.
///
/// Bit decomposition: `|t| = mantissa * 2^(exp - 1075)`. In range the shift is
/// at most 10, so the magnitude fits in `u64`.
pub(crate) fn integral_f64_to_i64(t: f64) -> Option<i64> {
    let bits = t.to_bits();
    let exp = i32::try_from((bits >> 52) & 0x7ff).ok()?;
    if exp == 0 {
        return Some(0); // zero (a subnormal never survives `trunc`)
    }
    let mantissa = (bits & ((1_u64 << 52) - 1)) | (1_u64 << 52);
    let shift = exp.saturating_sub(1075);
    let mag = if shift >= 0 {
        mantissa.checked_shl(u32::try_from(shift).ok()?)?
    } else {
        mantissa.checked_shr(shift.unsigned_abs()).unwrap_or(0)
    };
    if bits >> 63 == 0 {
        i64::try_from(mag).ok()
    } else if mag == 1_u64 << 63 {
        Some(i64::MIN)
    } else {
        i64::try_from(mag).ok().map(i64::wrapping_neg)
    }
}

/// Exact comparison of an `i64` with an `f64`: no `as`, no rounding.
///
/// NaN is below every integer (it equals only NaN, see [`compare`]);
/// `-0.0 == 0`. Algorithm for finite `f`:
///
/// 1. `f >= 2^63` is above every `i64`, `f < -2^63` below every `i64`
///    (both bounds are exact `f64`s).
/// 2. Otherwise `t = f.trunc()` is an integral `f64` in `[-2^63, 2^63)`;
///    [`integral_f64_to_i64`] turns its bits (mantissa and exponent) into the
///    exact `i64` `ti`, with no rounding at any step.
/// 3. If `i != ti` that order is the answer, because `ti` is `f` moved toward
///    zero by less than 1, so it cannot cross another integer.
/// 4. If `i == ti`, only the fraction `f - t` decides (`f - t` is exact for
///    finite `f`): positive means `f` is larger, negative smaller, zero equal.
pub(crate) fn cmp_i64_f64(i: i64, f: f64) -> Ordering {
    if f.is_nan() {
        return Ordering::Greater;
    }
    if f >= TWO_POW_63 {
        return Ordering::Less; // also +Infinity
    }
    if f < -TWO_POW_63 {
        return Ordering::Greater; // also -Infinity
    }
    let t = f.trunc();
    let Some(ti) = integral_f64_to_i64(t) else {
        return Ordering::Equal; // unreachable in range; see step 2
    };
    i.cmp(&ti)
        .then_with(|| 0.0_f64.partial_cmp(&(f - t)).unwrap_or(Ordering::Equal))
}

/// `u64` to `f64` with round-to-nearest-even, without `as`: the high and low
/// halves are exact in `f64`, and the fused multiply-add rounds once.
pub(crate) fn u64_to_f64(v: u64) -> f64 {
    let hi = u32::try_from(v >> 32).unwrap_or(u32::MAX);
    let lo = u32::try_from(v & 0xFFFF_FFFF).unwrap_or(u32::MAX);
    f64::from(hi).mul_add(4_294_967_296.0, f64::from(lo))
}

/// `i64` to `f64` with round-to-nearest-even, without `as`. Rounding is
/// symmetric, so the magnitude is converted and the sign applied after.
#[must_use]
pub(crate) fn i64_to_f64(i: i64) -> f64 {
    let m = u64_to_f64(i.unsigned_abs());
    if i < 0 { -m } else { m }
}

#[cfg(test)]
mod tests {
    use anyhow::ensure;
    use proptest::prelude::*;

    use super::*;

    fn fail(e: impl std::fmt::Display) -> TestCaseError {
        TestCaseError::fail(e.to_string())
    }

    const TWO_53: i64 = 1 << 53;

    #[test]
    fn cmp_edges() -> anyhow::Result<()> {
        let cases: [(i64, f64, Ordering); 20] = [
            (TWO_53, 9_007_199_254_740_992.0, Ordering::Equal),
            (TWO_53 + 1, 9_007_199_254_740_992.0, Ordering::Greater),
            (TWO_53 - 1, 9_007_199_254_740_992.0, Ordering::Less),
            (i64::MAX, 9.223_372_036_854_776e18, Ordering::Less),
            (i64::MAX, 9.223_372_036_854_775e18, Ordering::Greater),
            (i64::MIN, -9.223_372_036_854_776e18, Ordering::Equal),
            (i64::MIN, -9.223_372_036_854_778e18, Ordering::Greater),
            (i64::MIN + 1, -9.223_372_036_854_776e18, Ordering::Greater),
            (0, 0.5, Ordering::Less),
            (1, 0.5, Ordering::Greater),
            (0, -0.5, Ordering::Greater),
            (-1, -0.5, Ordering::Less),
            (0, -0.0, Ordering::Equal),
            (0, 0.0, Ordering::Equal),
            (0, f64::NAN, Ordering::Greater),
            (i64::MIN, f64::NAN, Ordering::Greater),
            (i64::MAX, f64::INFINITY, Ordering::Less),
            (i64::MIN, f64::NEG_INFINITY, Ordering::Greater),
            (0, 5e-324, Ordering::Less),
            (-3, -3.0, Ordering::Equal),
        ];
        for (i, f, want) in cases {
            ensure!(cmp_i64_f64(i, f) == want, "{i} vs {f}: want {want:?}");
        }
        Ok(())
    }

    #[test]
    fn i64_to_f64_cases() -> anyhow::Result<()> {
        for i in [
            0,
            1,
            -1,
            TWO_53,
            TWO_53 + 1,
            TWO_53 + 3,
            -(TWO_53 + 1),
            i64::MAX,
            i64::MIN,
            i64::MIN + 1,
        ] {
            let want = i.to_string().parse::<f64>()?;
            ensure!(i64_to_f64(i).to_bits() == want.to_bits(), "{i}");
        }
        Ok(())
    }

    proptest! {
        #[test]
        fn small_ints_agree_with_float_compare(
            i in -TWO_53..=TWO_53,
            f in prop_oneof![
                any::<f64>(),
                (-TWO_53..=TWO_53, -4_i32..4).prop_map(|(n, k)| f64::from(k).mul_add(0.25, i64_to_f64(n))),
            ],
        ) {
            if f.is_nan() {
                prop_assert!(cmp_i64_f64(i, f) == Ordering::Greater);
            } else {
                // |i| <= 2^53, so the conversion is exact.
                let want = i64_to_f64(i).partial_cmp(&f).ok_or_else(|| fail("nan"))?;
                prop_assert!(cmp_i64_f64(i, f) == want, "{i} vs {f}");
            }
        }

        #[test]
        fn monotone_in_i(a in any::<i64>(), b in any::<i64>(), f in any::<f64>()) {
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            prop_assert!(cmp_i64_f64(lo, f) <= cmp_i64_f64(hi, f));
        }

        #[test]
        fn matches_i64_to_f64_round_trip(i in any::<i64>()) {
            let want = i.to_string().parse::<f64>().map_err(fail)?;
            prop_assert!(i64_to_f64(i).to_bits() == want.to_bits());
            // The rounded float is within half an ulp: compare is consistent.
            let o = cmp_i64_f64(i, i64_to_f64(i));
            prop_assert!(o != Ordering::Equal || integral_f64_to_i64(want) == Some(i));
        }
    }
}
