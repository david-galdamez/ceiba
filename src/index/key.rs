//! Order-preserving key encoding (ADR 0014, Q3).
//!
//! `encode_value` writes a value so that comparing the encoded bytes with
//! `memcmp` gives exactly [`order::compare`](crate::document::order::compare).
//! Document bytes cannot be used for that, since they are not canonical
//! (ADR 0008). A compound key is the plain concatenation of its components:
//! every component is self-delimiting, so two compound keys compare like
//! tuples, field by field.
//!
//! Each component is a bracket byte (`order::bracket(v) + 1`, so `1..=9`)
//! followed by a payload:
//!
//! ```text
//! Null      -                                   (no payload)
//! Number    00                                  NaN, below every other number
//!           01 <8 bytes> <2 bytes>              everything else, see below
//! String    bytes with 00 escaped as 00 FF, then 00 00
//! Binary    same as String
//! Uuid      16 raw bytes
//! Bool      1 byte (00 false, 01 true)
//! Datetime  i64 big-endian with the sign bit flipped
//! Array     each element as a component, then 00
//! Object    each entry as 01 <key as String payload> <value component>, then 00
//! ```
//!
//! Numbers: `Int64` and `Float64` share one encoding, so `1` and `1.0` encode
//! the same. An `i64` does not fit an `f64` above 2^53, so a number is the
//! pair (`hi`, `delta`):
//!
//! - `hi` is the largest `f64` that is `<=` the value (the value rounded
//!   toward -infinity), order-flipped to 8 big-endian bytes (positive: set the
//!   sign bit; negative: invert all bits). `-0.0` is written as `0.0`.
//! - `delta` is a `u16` big-endian: the exact remainder `value - hi`. For a
//!   float it is 0. For an `i64` it is below 2^11 (the gap between two `f64`s
//!   is at most 2^10 in the `i64` range), so `i64` values are exact.
//!
//! Array and object ends: a component never starts with `00` (bracket bytes
//! are `1..=9`), so `00` ends an array unambiguously and a shorter array
//! sorts first (same as `compare`: element by element, then by length). An
//! object entry needs a leading `01` marker, because an empty or NUL-leading
//! key starts with `00` and would be confused with the object end. Keys use
//! the String escaping, so they order like their UTF-8 bytes.
//!
//! Indexes reject arrays when building keys (step 2), but the array encoding
//! is still order-correct so the encoder agrees with `compare` for every value.
//!
//! See _Database Internals_, ch. 3 (binary encoding, comparable formats).

use thiserror::Error;

use crate::document::Value;
use crate::document::order::{bracket, cmp_i64_f64, i64_to_f64, integral_f64_to_i64};

/// Sub-tag of a `NaN`, below [`SUB_NUMBER`].
const SUB_NAN: u8 = 0;
/// Sub-tag of every other number.
const SUB_NUMBER: u8 = 1;
/// Marks an object entry; the object end is `END`, which sorts below it.
const ENTRY: u8 = 1;
/// Ends strings, binaries, arrays and objects.
const END: u8 = 0;
/// Sign bit of an `i64` or an `f64`'s bits.
const SIGN: u64 = 1 << 63;

/// Why a value could not be encoded.
#[derive(Debug, Error, PartialEq, Eq, Clone, Copy)]
pub enum KeyError {
    /// The exact remainder of an `i64` did not fit the 2-byte delta. This
    /// cannot happen for a correct floor; it is reported instead of writing a
    /// key that would sort wrong.
    #[error("number cannot be encoded exactly")]
    NumberRange,
}

/// Appends the order-preserving encoding of `v` to `out`.
///
/// `out` is not cleared, so calling this once per indexed field builds a
/// compound key. On error `out` may hold a partial component; the caller
/// should discard the buffer.
///
/// # Errors
/// [`KeyError::NumberRange`] if a number's remainder does not fit (never for
/// valid input). Recursion is bounded by the document depth limit
/// ([`MAX_DEPTH`](crate::document::MAX_DEPTH)), since `v` comes from a parsed
/// document.
pub fn encode_value(v: Value<'_>, out: &mut Vec<u8>) -> Result<(), KeyError> {
    out.push(bracket(&v).saturating_add(1));
    match v {
        Value::Null => {}
        Value::Int64(i) => encode_int(i, out)?,
        Value::Float64(f) => encode_float(f, out),
        Value::String(s) => escaped(s.as_bytes(), out),
        Value::Binary(b) => escaped(b, out),
        Value::Uuid(u) => out.extend_from_slice(u.as_bytes()),
        Value::Bool(b) => out.push(u8::from(b)),
        Value::Datetime(ms) => out.extend_from_slice(&(ms ^ i64::MIN).to_be_bytes()),
        Value::Array(a) => {
            for item in &a {
                encode_value(item, out)?;
            }
            out.push(END);
        }
        Value::Object(o) => {
            for (key, item) in &o {
                out.push(ENTRY);
                escaped(key.as_bytes(), out);
                encode_value(item, out)?;
            }
            out.push(END);
        }
    }
    Ok(())
}

/// Writes `bytes` with every `00` as `00 FF`, then `00 00`. A real `00` is
/// followed by `FF`, the terminator by `00`, so the end is unambiguous and the
/// order is the order of the raw bytes (a prefix sorts first).
fn escaped(bytes: &[u8], out: &mut Vec<u8>) {
    for &b in bytes {
        out.push(b);
        if b == 0 {
            out.push(0xFF);
        }
    }
    out.extend_from_slice(&[0, 0]);
}

/// Order-flips an `f64` (never NaN) into 8 big-endian bytes that compare as
/// the number does. `-0.0` becomes `0.0`.
fn flip(f: f64) -> [u8; 8] {
    let f = if f == 0.0 { 0.0 } else { f };
    let bits = f.to_bits();
    let flipped = if bits & SIGN == 0 { bits | SIGN } else { !bits };
    flipped.to_be_bytes()
}

fn encode_float(f: f64, out: &mut Vec<u8>) {
    if f.is_nan() {
        out.push(SUB_NAN);
        return;
    }
    out.push(SUB_NUMBER);
    out.extend_from_slice(&flip(f));
    out.extend_from_slice(&0_u16.to_be_bytes());
}

/// The largest `f64` that is `<= i`.
///
/// `i64_to_f64` rounds to nearest; when that rounded up, the previous `f64`
/// is the floor. `i64::MAX` rounds to 2^63, whose predecessor is 2^63 - 1024.
fn floor_f64(i: i64) -> f64 {
    let f = i64_to_f64(i);
    if cmp_i64_f64(i, f).is_lt() {
        f.next_down()
    } else {
        f
    }
}

fn encode_int(i: i64, out: &mut Vec<u8>) -> Result<(), KeyError> {
    let hi = floor_f64(i);
    let hi_int = integral_f64_to_i64(hi).ok_or(KeyError::NumberRange)?;
    // i128 cannot overflow here, and `hi <= i` makes the remainder >= 0.
    let rem = i128::from(i)
        .checked_sub(i128::from(hi_int))
        .ok_or(KeyError::NumberRange)?;
    let delta = u16::try_from(rem).map_err(|_| KeyError::NumberRange)?;
    out.push(SUB_NUMBER);
    out.extend_from_slice(&flip(hi));
    out.extend_from_slice(&delta.to_be_bytes());
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use anyhow::{Context, ensure};
    use proptest::prelude::*;

    use super::*;
    use crate::document::order::compare;
    use crate::document::{DocumentBuilder, DocumentRef, Uuid};

    const TWO_53: i64 = 1 << 53;

    fn fail(e: impl std::fmt::Display) -> TestCaseError {
        TestCaseError::fail(e.to_string())
    }

    fn enc(v: Value<'_>) -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        encode_value(v, &mut out)?;
        Ok(out)
    }

    fn enc_cmp(a: Value<'_>, b: Value<'_>) -> anyhow::Result<Ordering> {
        Ok(enc(a)?.cmp(&enc(b)?))
    }

    #[test]
    fn nan_below_every_number() -> anyhow::Result<()> {
        let nums = [
            Value::Float64(f64::NEG_INFINITY),
            Value::Int64(i64::MIN),
            Value::Float64(f64::MIN),
            Value::Int64(0),
            Value::Float64(f64::INFINITY),
        ];
        for n in nums {
            ensure!(enc_cmp(Value::Float64(f64::NAN), n)? == Ordering::Less);
        }
        ensure!(enc(Value::Float64(f64::NAN))? == enc(Value::Float64(-f64::NAN))?);
        // NaN is still a number: above Null, below String.
        ensure!(enc_cmp(Value::Null, Value::Float64(f64::NAN))? == Ordering::Less);
        ensure!(enc_cmp(Value::Float64(f64::NAN), Value::String(""))? == Ordering::Less);
        Ok(())
    }

    #[test]
    fn zeros_and_equal_numbers_share_bytes() -> anyhow::Result<()> {
        ensure!(enc(Value::Float64(-0.0))? == enc(Value::Float64(0.0))?);
        ensure!(enc(Value::Float64(0.0))? == enc(Value::Int64(0))?);
        ensure!(enc(Value::Int64(1))? == enc(Value::Float64(1.0))?);
        ensure!(enc(Value::Int64(-7))? == enc(Value::Float64(-7.0))?);
        ensure!(enc(Value::Int64(TWO_53))? == enc(Value::Float64(9_007_199_254_740_992.0))?);
        Ok(())
    }

    #[test]
    fn i64_extremes() -> anyhow::Result<()> {
        let ordered = [
            Value::Float64(f64::NEG_INFINITY),
            Value::Float64(-9.223_372_036_854_778e18),
            Value::Int64(i64::MIN),
            Value::Int64(i64::MIN + 1),
            Value::Int64(-1),
            Value::Int64(0),
            Value::Int64(i64::MAX - 1),
            Value::Int64(i64::MAX),
            Value::Float64(9.223_372_036_854_776e18),
            Value::Float64(f64::INFINITY),
        ];
        for (i, a) in ordered.iter().enumerate() {
            for (j, b) in ordered.iter().enumerate() {
                ensure!(enc_cmp(*a, *b)? == i.cmp(&j), "{a:?} vs {b:?}");
            }
        }
        // i64::MIN is the float -2^63 exactly.
        ensure!(enc(Value::Int64(i64::MIN))? == enc(Value::Float64(-9.223_372_036_854_776e18))?);
        Ok(())
    }

    #[test]
    fn around_two_pow_53() -> anyhow::Result<()> {
        let f53 = Value::Float64(9_007_199_254_740_992.0);
        let f53_2 = Value::Float64(9_007_199_254_740_994.0);
        ensure!(enc_cmp(Value::Int64(TWO_53 - 1), f53)? == Ordering::Less);
        ensure!(enc_cmp(Value::Int64(TWO_53), f53)? == Ordering::Equal);
        ensure!(enc_cmp(Value::Int64(TWO_53 + 1), f53)? == Ordering::Greater);
        ensure!(enc_cmp(Value::Int64(TWO_53 + 1), f53_2)? == Ordering::Less);
        ensure!(enc_cmp(Value::Int64(TWO_53 + 2), f53_2)? == Ordering::Equal);
        ensure!(enc_cmp(Value::Int64(TWO_53 + 3), f53_2)? == Ordering::Greater);
        ensure!(enc_cmp(Value::Int64(TWO_53), Value::Int64(TWO_53 + 1))? == Ordering::Less);
        // Fractions between integers.
        ensure!(enc_cmp(Value::Int64(0), Value::Float64(0.5))? == Ordering::Less);
        ensure!(enc_cmp(Value::Float64(0.5), Value::Int64(1))? == Ordering::Less);
        ensure!(enc_cmp(Value::Float64(-0.5), Value::Int64(0))? == Ordering::Less);
        Ok(())
    }

    #[test]
    fn floor_never_above_and_delta_small() -> anyhow::Result<()> {
        for i in [
            i64::MIN,
            i64::MIN + 1,
            -(TWO_53 + 1),
            -1,
            0,
            1,
            TWO_53 + 1,
            TWO_53 + 3,
            i64::MAX - 1,
            i64::MAX,
        ] {
            let hi = floor_f64(i);
            ensure!(cmp_i64_f64(i, hi) != Ordering::Less, "{i}");
            let hi_int = integral_f64_to_i64(hi).context("range")?;
            ensure!(i128::from(i) - i128::from(hi_int) < 1 << 11, "{i}");
        }
        ensure!(floor_f64(i64::MAX).to_bits() == 9_223_372_036_854_774_784.0_f64.to_bits());
        Ok(())
    }

    #[test]
    fn strings_escape_nul() -> anyhow::Result<()> {
        ensure!(enc(Value::String("a\0b"))? == [3, b'a', 0, 0xFF, b'b', 0, 0]);
        ensure!(enc(Value::String(""))? == [3, 0, 0]);
        ensure!(enc(Value::Binary(&[0, 0]))? == [6, 0, 0xFF, 0, 0xFF, 0, 0]);
        // A prefix sorts first, also around the escape.
        ensure!(enc_cmp(Value::String("a"), Value::String("a\0"))? == Ordering::Less);
        ensure!(enc_cmp(Value::String("a\0"), Value::String("a\0\0"))? == Ordering::Less);
        ensure!(enc_cmp(Value::String("a\0"), Value::String("a\u{1}"))? == Ordering::Less);
        ensure!(enc_cmp(Value::String("a"), Value::String("ab"))? == Ordering::Less);
        Ok(())
    }

    #[test]
    fn fixed_width_types() -> anyhow::Result<()> {
        ensure!(enc(Value::Null)? == [1]);
        ensure!(enc(Value::Bool(true))? == [8, 1]);
        ensure!(enc_cmp(Value::Bool(false), Value::Bool(true))? == Ordering::Less);
        ensure!(enc(Value::Uuid(Uuid::from_bytes([7; 16])))?.len() == 17);
        ensure!(enc_cmp(Value::Datetime(-1), Value::Datetime(0))? == Ordering::Less);
        ensure!(enc_cmp(Value::Datetime(i64::MIN), Value::Datetime(i64::MAX))? == Ordering::Less);
        Ok(())
    }

    // Minimal value tree used to build parsed documents for the proptests.
    #[derive(Debug, Clone)]
    enum Model {
        Null,
        Bool(bool),
        Int64(i64),
        Float64(u64),
        String(String),
        Binary(Vec<u8>),
        Uuid([u8; 16]),
        Datetime(i64),
        Array(Vec<Self>),
        Object(Vec<(String, Self)>),
    }

    fn model() -> impl Strategy<Value = Model> {
        let leaf = prop_oneof![
            Just(Model::Null),
            any::<bool>().prop_map(Model::Bool),
            any::<i64>().prop_map(Model::Int64),
            (-4_i64..4).prop_map(Model::Int64),
            any::<u64>().prop_map(Model::Float64),
            (-4_i32..4).prop_map(|n| Model::Float64(f64::from(n).to_bits())),
            // Strings over a tiny alphabet that includes NUL, to hit escapes.
            prop::collection::vec(prop::sample::select(vec!['\0', 'a', 'b', '\u{1}']), 0..5)
                .prop_map(|c| Model::String(c.into_iter().collect())),
            prop::collection::vec(prop::sample::select(vec![0_u8, 1, 255]), 0..5)
                .prop_map(Model::Binary),
            any::<[u8; 16]>().prop_map(Model::Uuid),
            any::<i64>().prop_map(Model::Datetime),
        ];
        leaf.prop_recursive(3, 24, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(Model::Array),
                prop::collection::btree_map("[\0ab]{0,3}", inner, 0..4)
                    .prop_map(|m| m.into_iter().collect::<Vec<_>>())
                    .prop_shuffle()
                    .prop_map(Model::Object),
            ]
        })
    }

    /// Numbers biased to the places where the encoding could go wrong.
    fn number() -> impl Strategy<Value = Model> {
        prop_oneof![
            any::<i64>().prop_map(Model::Int64),
            any::<u64>().prop_map(Model::Float64),
            (
                -3_i64..=3,
                prop::sample::select(vec![TWO_53, i64::MAX, i64::MIN, 0])
            )
                .prop_map(|(d, base)| Model::Int64(base.saturating_add(d))),
            (-3_i64..=3, -8_i64..8).prop_map(|(d, k)| {
                let n = TWO_53.saturating_add(d);
                Model::Float64(
                    f64::from(i32::try_from(k).unwrap_or(0))
                        .mul_add(2.0, crate::document::order::i64_to_f64(n))
                        .to_bits(),
                )
            }),
        ]
    }

    fn feed(b: &mut DocumentBuilder<'_>, m: &Model) -> anyhow::Result<()> {
        match m {
            Model::Null => b.null()?,
            Model::Bool(v) => b.bool(*v)?,
            Model::Int64(v) => b.int64(*v)?,
            Model::Float64(bits) => b.float64(f64::from_bits(*bits))?,
            Model::String(s) => b.string(s)?,
            Model::Binary(v) => b.binary(v)?,
            Model::Uuid(u) => b.uuid(Uuid::from_bytes(*u))?,
            Model::Datetime(v) => b.datetime(*v)?,
            Model::Array(items) => {
                b.begin_array()?;
                for i in items {
                    feed(b, i)?;
                }
                b.end()?;
            }
            Model::Object(members) => {
                b.begin_object()?;
                for (k, v) in members {
                    b.key(k)?;
                    feed(b, v)?;
                }
                b.end()?;
            }
        }
        Ok(())
    }

    /// Builds `{"0": m0, "1": m1, ...}` and returns the document bytes.
    fn doc_of(models: &[Model]) -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut b = DocumentBuilder::new(&mut out);
        for (i, m) in models.iter().enumerate() {
            b.key(&i.to_string())?;
            feed(&mut b, m)?;
        }
        b.finish()?;
        Ok(out)
    }

    /// Encodes the components of `models` as a compound key and also returns
    /// the tuple order of `a` against `b` through `compare`.
    fn check_tuple(a: &[Model], b: &[Model]) -> anyhow::Result<()> {
        let da = doc_of(a)?;
        let db = doc_of(b)?;
        let ra = DocumentRef::parse(&da)?.root();
        let rb = DocumentRef::parse(&db)?.root();
        let (mut ka, mut kb) = (Vec::new(), Vec::new());
        let mut want = Ordering::Equal;
        for i in 0..a.len() {
            let name = i.to_string();
            let va = ra.get(&name).context("a field")?;
            let vb = rb.get(&name).context("b field")?;
            encode_value(va, &mut ka)?;
            encode_value(vb, &mut kb)?;
            want = want.then_with(|| compare(va, vb));
        }
        ensure!(ka.cmp(&kb) == want, "{a:?} vs {b:?}: want {want:?}");
        Ok(())
    }

    proptest! {
        #[test]
        fn single_value_order_matches_compare(a in model(), b in model()) {
            check_tuple(&[a], &[b]).map_err(fail)?;
        }

        #[test]
        fn number_order_matches_compare(a in number(), b in number()) {
            check_tuple(&[a], &[b]).map_err(fail)?;
        }

        #[test]
        fn compound_order_is_tuple_order(
            (a, b) in (2_usize..=3).prop_flat_map(|n| (
                prop::collection::vec(prop_oneof![model(), number()], n),
                prop::collection::vec(prop_oneof![model(), number()], n),
            )),
        ) {
            check_tuple(&a, &b).map_err(fail)?;
        }

        #[test]
        fn equal_values_encode_equal(a in model()) {
            check_tuple(std::slice::from_ref(&a), std::slice::from_ref(&a)).map_err(fail)?;
        }
    }
}
