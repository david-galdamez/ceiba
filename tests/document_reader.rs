//! Tests for `document::reader` (phase 5, step 2): hand-laid byte fixtures,
//! every rejection rule of ADR 0008, accessors, and robustness proptests.
//!
//! Layout reminder (offsets relative to the container, which starts at byte 1
//! of a document): `len u32 | count u32 | entries (15 B) | keys | values`;
//! entry = `tag u8 | key_len u16 | key_off u32 | value_off u32 | value_len u32`.

use anyhow::{Context, ensure};
use ceiba::document::{
    ArrayRef, DocumentError, DocumentRef, MAX_DEPTH, MAX_DOCUMENT_SIZE, ObjectRef, Uuid, Value,
};
use proptest::prelude::*;

fn fail(e: impl std::fmt::Display) -> TestCaseError {
    TestCaseError::fail(e.to_string())
}

/// One entry to lay out: `(tag, key, value bytes)`.
type Ent<'a> = (u8, &'a [u8], Vec<u8>);

/// Lays out a container: table, then keys, then values, in the given order.
/// Object entries must be passed already sorted by key.
fn container(entries: &[Ent<'_>]) -> anyhow::Result<Vec<u8>> {
    let table_end = 15usize.saturating_mul(entries.len()).saturating_add(8);
    let keys_len: usize = entries.iter().map(|e| e.1.len()).sum();
    let (mut key_off, mut val_off) = (table_end, table_end.saturating_add(keys_len));
    let (mut table, mut keys, mut vals) = (Vec::new(), Vec::new(), Vec::new());
    for (tag, key, val) in entries {
        table.push(*tag);
        table.extend(u16::try_from(key.len())?.to_le_bytes());
        table.extend(u32::try_from(key_off)?.to_le_bytes());
        table.extend(u32::try_from(val_off)?.to_le_bytes());
        table.extend(u32::try_from(val.len())?.to_le_bytes());
        keys.extend_from_slice(key);
        vals.extend_from_slice(val);
        key_off = key_off.saturating_add(key.len());
        val_off = val_off.saturating_add(val.len());
    }
    let len = [table.len(), keys.len(), vals.len()]
        .iter()
        .sum::<usize>()
        .saturating_add(8);
    let mut out = u32::try_from(len)?.to_le_bytes().to_vec();
    out.extend(u32::try_from(entries.len())?.to_le_bytes());
    out.extend(table);
    out.extend(keys);
    out.extend(vals);
    Ok(out)
}

/// A whole document: version byte 1, then the root container.
fn doc(entries: &[Ent<'_>]) -> anyhow::Result<Vec<u8>> {
    let mut out = vec![1];
    out.extend(container(entries)?);
    Ok(out)
}

fn int(n: i64) -> Vec<u8> {
    n.to_le_bytes().to_vec()
}

/// Overwrites `bytes[at..at + new.len()]` (absolute offsets in the document).
fn patch(mut bytes: Vec<u8>, at: usize, new: &[u8]) -> anyhow::Result<Vec<u8>> {
    bytes
        .get_mut(at..at.saturating_add(new.len()))
        .context("patch out of range")?
        .copy_from_slice(new);
    Ok(bytes)
}

// Absolute offsets in a one-entry document (container starts at byte 1).
const TAG0: usize = 9;
const KEY_LEN0: usize = 10;
const KEY_OFF0: usize = 12;
const VAL_OFF0: usize = 16;
const VAL_LEN0: usize = 20;

fn is_err(bytes: &[u8], check: impl Fn(&DocumentError) -> bool) -> anyhow::Result<()> {
    match DocumentRef::parse(bytes) {
        Err(e) if check(&e) => Ok(()),
        Err(e) => anyhow::bail!("wrong error: {e:?}"),
        Ok(_) => anyhow::bail!("parse unexpectedly succeeded"),
    }
}

// ---------- fixtures ----------

const UUID_BYTES: [u8; 16] = [
    0x01, 0x8f, 0x00, 0x00, 0x00, 0x00, 0x70, 0x01, 0x80, 0x02, 3, 4, 5, 6, 7, 8,
];

/// Every scalar type, keys already sorted.
fn scalars() -> anyhow::Result<Vec<u8>> {
    doc(&[
        (1, b"b", vec![1]),
        (9, b"d", int(-5)),
        (3, b"f", 1.5f64.to_le_bytes().to_vec()),
        (2, b"i", int(-42)),
        (0, b"n", vec![]),
        (4, b"s", "héllo".as_bytes().to_vec()),
        (8, b"u", UUID_BYTES.to_vec()),
        (5, b"x", vec![0, 255, 7]),
    ])
}

/// `{"arr": [10, "x", {"k": true}], "obj": {"2": "two", "k": {"deep": 1}}, "z": 3}`.
fn nested() -> anyhow::Result<Vec<u8>> {
    let inner_obj = container(&[(1, b"k", vec![1])])?;
    let arr = container(&[
        (2, b"", int(10)),
        (4, b"", b"x".to_vec()),
        (7, b"", inner_obj),
    ])?;
    let deep = container(&[(2, b"deep", int(1))])?;
    let obj = container(&[(4, b"2", b"two".to_vec()), (7, b"k", deep)])?;
    doc(&[(6, b"arr", arr), (7, b"obj", obj), (2, b"z", int(3))])
}

fn with_id() -> anyhow::Result<Vec<u8>> {
    doc(&[(8, b"_id", UUID_BYTES.to_vec()), (2, b"n", int(1))])
}

fn one_int() -> anyhow::Result<Vec<u8>> {
    doc(&[(2, b"a", int(1))])
}

fn nest(depth: usize) -> anyhow::Result<Vec<u8>> {
    let mut c = container(&[])?;
    for _ in 1..depth {
        c = container(&[(7, b"a", c)])?;
    }
    let mut out = vec![1];
    out.extend(c);
    Ok(out)
}

// ---------- accepted documents ----------

#[test]
fn empty_object() -> anyhow::Result<()> {
    let bytes = doc(&[])?;
    ensure!(bytes == [1, 8, 0, 0, 0, 0, 0, 0, 0]);
    let d = DocumentRef::parse(&bytes)?;
    ensure!(d.root().is_empty());
    ensure!(d.root().iter().next().is_none());
    ensure!(d.root().get("a").is_none());
    ensure!(d.id().is_none());
    Ok(())
}

#[test]
fn adr_example_is_33_bytes_byte_for_byte() -> anyhow::Result<()> {
    let adr: [u8; 33] = [
        0x01, 0x20, 0, 0, 0, 0x01, 0, 0, 0, 0x02, 0x01, 0, 0x17, 0, 0, 0, 0x18, 0, 0, 0, 0x08, 0,
        0, 0, 0x61, 0x01, 0, 0, 0, 0, 0, 0, 0,
    ];
    ensure!(one_int()? == adr, "helper layout differs from the ADR");
    let d = DocumentRef::parse(&adr)?;
    ensure!(d.root().len() == 1);
    ensure!(matches!(d.root().get("a"), Some(Value::Int64(1))));
    Ok(())
}

#[test]
fn every_scalar_type() -> anyhow::Result<()> {
    let bytes = scalars()?;
    let o = DocumentRef::parse(&bytes)?.root();
    ensure!(o.len() == 8);
    ensure!(matches!(o.get("b"), Some(Value::Bool(true))));
    ensure!(matches!(o.get("d"), Some(Value::Datetime(-5))));
    ensure!(matches!(o.get("f"), Some(Value::Float64(f)) if f.to_bits() == 1.5f64.to_bits()));
    ensure!(matches!(o.get("i"), Some(Value::Int64(-42))));
    ensure!(matches!(o.get("n"), Some(Value::Null)));
    ensure!(matches!(o.get("s"), Some(Value::String("héllo"))));
    ensure!(matches!(o.get("u"), Some(Value::Uuid(u)) if *u.as_bytes() == UUID_BYTES));
    ensure!(matches!(o.get("x"), Some(Value::Binary(&[0, 255, 7]))));
    let keys: Vec<&str> = o.iter().map(|(k, _)| k).collect();
    ensure!(keys == ["b", "d", "f", "i", "n", "s", "u", "x"]);
    Ok(())
}

#[test]
fn nested_object_and_array() -> anyhow::Result<()> {
    let bytes = nested()?;
    let o = DocumentRef::parse(&bytes)?.root();
    let Some(Value::Array(a)) = o.get("arr") else {
        anyhow::bail!("arr is not an array");
    };
    ensure!(a.len() == 3 && !a.is_empty());
    ensure!(matches!(a.get(0), Some(Value::Int64(10))));
    ensure!(matches!(a.get(1), Some(Value::String("x"))));
    ensure!(matches!(a.get(2), Some(Value::Object(_))));
    ensure!(a.get(3).is_none());
    ensure!(a.iter().count() == 3);
    ensure!((&a).into_iter().count() == 3);
    ensure!(matches!(o.get("z"), Some(Value::Int64(3))));
    Ok(())
}

#[test]
fn id_is_the_uuid_field() -> anyhow::Result<()> {
    let bytes = with_id()?;
    let d = DocumentRef::parse(&bytes)?;
    ensure!(d.id() == Some(Uuid::from_bytes(UUID_BYTES)));
    // `_id` present but not a uuid: no id.
    let bytes = doc(&[(2, b"_id", int(1))])?;
    ensure!(DocumentRef::parse(&bytes)?.id().is_none());
    ensure!(DocumentRef::parse(&one_int()?)?.id().is_none());
    Ok(())
}

#[test]
fn get_path_hits_and_misses() -> anyhow::Result<()> {
    let bytes = nested()?;
    let o = DocumentRef::parse(&bytes)?.root();
    ensure!(matches!(o.get_path("z"), Some(Value::Int64(3))));
    ensure!(matches!(o.get_path("arr.0"), Some(Value::Int64(10))));
    ensure!(matches!(o.get_path("arr.2.k"), Some(Value::Bool(true))));
    ensure!(matches!(o.get_path("obj.k.deep"), Some(Value::Int64(1))));
    // On an object a numeric segment is a key.
    ensure!(matches!(o.get_path("obj.2"), Some(Value::String("two"))));
    // Misses.
    ensure!(o.get_path("nope").is_none());
    ensure!(o.get_path("arr.3").is_none());
    ensure!(o.get_path("arr.99999999999999999999999").is_none());
    ensure!(o.get_path("arr.x").is_none());
    ensure!(o.get_path("arr.+1").is_none());
    ensure!(o.get_path("arr.").is_none());
    ensure!(o.get_path("z.a").is_none(), "path through a scalar");
    ensure!(o.get_path("obj.k.deep.x").is_none());
    ensure!(o.get_path("").is_none());
    Ok(())
}

#[test]
fn get_misses_and_binary_search_over_many_keys() -> anyhow::Result<()> {
    let names: Vec<String> = (0..50).map(|i| format!("k{i:02}")).collect();
    let ents: Vec<Ent<'_>> = names
        .iter()
        .enumerate()
        .map(|(i, n)| Ok((2, n.as_bytes(), int(i64::try_from(i)?))))
        .collect::<anyhow::Result<_>>()?;
    let bytes = doc(&ents)?;
    let o = DocumentRef::parse(&bytes)?.root();
    for (i, n) in names.iter().enumerate() {
        ensure!(matches!(o.get(n), Some(Value::Int64(v)) if usize::try_from(v)? == i));
    }
    for miss in ["", "a", "k", "k50", "k00x", "z"] {
        ensure!(o.get(miss).is_none(), "{miss}");
    }
    Ok(())
}

// ---------- rejections, one per ADR rule ----------

#[test]
fn rejects_empty_and_short_input() -> anyhow::Result<()> {
    is_err(&[], |e| matches!(e, DocumentError::Truncated))?;
    is_err(&[1], |e| matches!(e, DocumentError::Truncated))?;
    is_err(&[1, 8, 0, 0, 0, 0, 0, 0], |e| {
        matches!(e, DocumentError::Truncated)
    })
}

#[test]
fn rejects_bad_version() -> anyhow::Result<()> {
    for v in [0, 2, 255] {
        let bytes = patch(one_int()?, 0, &[v])?;
        is_err(
            &bytes,
            |e| matches!(e, DocumentError::BadVersion(x) if *x == v),
        )?;
    }
    Ok(())
}

#[test]
fn rejects_container_len_longer_than_slice() -> anyhow::Result<()> {
    let mut bytes = one_int()?;
    bytes.pop();
    is_err(&bytes, |e| matches!(e, DocumentError::Truncated))
}

#[test]
fn rejects_trailing_bytes() -> anyhow::Result<()> {
    let mut bytes = one_int()?;
    bytes.push(0);
    is_err(&bytes, |e| matches!(e, DocumentError::Malformed(_)))
}

#[test]
fn rejects_count_that_does_not_fit() -> anyhow::Result<()> {
    for count in [2u32, 1000, u32::MAX] {
        let bytes = patch(one_int()?, 5, &count.to_le_bytes())?;
        is_err(&bytes, |e| matches!(e, DocumentError::Truncated))?;
    }
    Ok(())
}

#[test]
fn rejects_key_range_outside_container() -> anyhow::Result<()> {
    let bytes = patch(one_int()?, KEY_OFF0, &32u32.to_le_bytes())?;
    is_err(&bytes, |e| matches!(e, DocumentError::Truncated))?;
    let bytes = patch(one_int()?, KEY_OFF0, &u32::MAX.to_le_bytes())?;
    is_err(&bytes, |e| matches!(e, DocumentError::Truncated))?;
    let bytes = patch(one_int()?, KEY_LEN0, &10u16.to_le_bytes())?;
    is_err(&bytes, |e| matches!(e, DocumentError::Truncated))
}

#[test]
fn rejects_value_range_outside_container() -> anyhow::Result<()> {
    let bytes = patch(one_int()?, VAL_OFF0, &25u32.to_le_bytes())?;
    is_err(&bytes, |e| matches!(e, DocumentError::Truncated))?;
    let bytes = patch(one_int()?, VAL_OFF0, &u32::MAX.to_le_bytes())?;
    is_err(&bytes, |e| matches!(e, DocumentError::Truncated))?;
    let bytes = patch(one_int()?, VAL_LEN0, &u32::MAX.to_le_bytes())?;
    is_err(&bytes, |e| matches!(e, DocumentError::Truncated))
}

#[test]
fn rejects_unknown_tag() -> anyhow::Result<()> {
    for tag in [10, 11, 255] {
        let bytes = patch(one_int()?, TAG0, &[tag])?;
        is_err(
            &bytes,
            |e| matches!(e, DocumentError::BadTag(t) if *t == tag),
        )?;
    }
    Ok(())
}

#[test]
fn rejects_fixed_width_values_with_wrong_length() -> anyhow::Result<()> {
    let cases: [(u8, usize); 8] = [
        (0, 1),
        (1, 0),
        (1, 2),
        (2, 4),
        (3, 9),
        (9, 7),
        (8, 15),
        (8, 17),
    ];
    for (tag, n) in cases {
        let bytes = doc(&[(tag, b"a", vec![0; n])])?;
        is_err(&bytes, |e| matches!(e, DocumentError::Malformed(_)))?;
    }
    Ok(())
}

#[test]
fn rejects_bool_other_than_0_or_1() -> anyhow::Result<()> {
    let bytes = doc(&[(1, b"a", vec![2])])?;
    is_err(&bytes, |e| matches!(e, DocumentError::Malformed(_)))
}

#[test]
fn rejects_invalid_utf8_in_string_and_key() -> anyhow::Result<()> {
    let bytes = doc(&[(4, b"a", vec![0xff, 0xfe])])?;
    is_err(&bytes, |e| matches!(e, DocumentError::InvalidUtf8))?;
    let bytes = doc(&[(2, &[0xc3], int(1))])?;
    is_err(&bytes, |e| matches!(e, DocumentError::InvalidUtf8))
}

#[test]
fn rejects_unsorted_object_keys() -> anyhow::Result<()> {
    let bytes = doc(&[(2, b"b", int(1)), (2, b"a", int(2))])?;
    is_err(&bytes, |e| matches!(e, DocumentError::Malformed(_)))
}

#[test]
fn rejects_duplicate_object_keys() -> anyhow::Result<()> {
    let bytes = doc(&[(2, b"a", int(1)), (2, b"a", int(2))])?;
    is_err(&bytes, |e| matches!(e, DocumentError::DuplicateKey))
}

#[test]
fn rejects_array_with_a_key() -> anyhow::Result<()> {
    let arr = container(&[(2, b"k", int(1))])?;
    let bytes = doc(&[(6, b"arr", arr)])?;
    is_err(&bytes, |e| matches!(e, DocumentError::Malformed(_)))
}

#[test]
fn rejects_nested_len_different_from_value_len() -> anyhow::Result<()> {
    // Nested container claims 1 byte more than the entry's value_len.
    let mut inner = container(&[])?;
    inner.push(0);
    is_err(&doc(&[(7, b"o", inner)])?, |e| {
        matches!(e, DocumentError::Malformed(_))
    })?;
    // And 1 byte less (value_len has a trailing byte).
    let mut inner = container(&[])?;
    inner.push(0);
    inner = patch(inner, 0, &8u32.to_le_bytes())?;
    is_err(&doc(&[(6, b"a", inner)])?, |e| {
        matches!(e, DocumentError::Malformed(_))
    })?;
    // A container value too short to hold its own len.
    is_err(&doc(&[(7, b"o", vec![1, 0])])?, |e| {
        matches!(e, DocumentError::Truncated)
    })
}

#[test]
fn depth_limit() -> anyhow::Result<()> {
    DocumentRef::parse(&nest(MAX_DEPTH)?)?;
    is_err(&nest(MAX_DEPTH + 1)?, |e| {
        matches!(e, DocumentError::TooDeep)
    })
}

#[test]
fn size_limit() -> anyhow::Result<()> {
    DocumentRef::parse(&doc(&[(5, b"x", vec![0; MAX_DOCUMENT_SIZE - 9 - 15 - 1])])?)?;
    let mut big = vec![1];
    big.resize(MAX_DOCUMENT_SIZE + 1, 0);
    is_err(&big, |e| matches!(e, DocumentError::TooLarge))
}

// ---------- robustness ----------

/// Touches every reachable value; returns how many it visited.
fn walk_value(v: Value<'_>) -> usize {
    match v {
        Value::Array(a) => walk_array(a),
        Value::Object(o) => walk_object(o),
        _ => 1,
    }
}

fn walk_array(a: ArrayRef<'_>) -> usize {
    let n: usize = a.iter().map(walk_value).sum();
    // iter and get(i) agree on what is there.
    assert_eq!(a.iter().count(), a.len());
    assert_eq!((0..a.len()).filter_map(|i| a.get(i)).count(), a.len());
    let _ = a.get(a.len());
    n
}

fn walk_object(o: ObjectRef<'_>) -> usize {
    let mut n = 1usize;
    for (k, v) in &o {
        // Sorted and unique, so a lookup by key must find it.
        assert!(o.get(k).is_some());
        n = n.saturating_add(walk_value(v));
    }
    assert_eq!(o.iter().count(), o.len());
    n
}

fn exercise(bytes: &[u8], keys: &[String], paths: &[String]) {
    if let Ok(d) = DocumentRef::parse(bytes) {
        let _ = walk_object(d.root());
        let _ = d.id();
        for k in keys {
            let _ = d.root().get(k);
        }
        for p in paths {
            let _ = d.root().get_path(p);
        }
    }
}

fn rich() -> anyhow::Result<Vec<u8>> {
    let inner = container(&[(2, b"deep", int(1)), (4, b"s", b"txt".to_vec())])?;
    let arr = container(&[
        (2, b"", int(1)),
        (7, b"", inner.clone()),
        (5, b"", vec![1, 2]),
    ])?;
    doc(&[
        (8, b"_id", UUID_BYTES.to_vec()),
        (6, b"arr", arr),
        (1, b"b", vec![1]),
        (3, b"f", 2.5f64.to_le_bytes().to_vec()),
        (7, b"o", inner),
        (4, b"s", b"hello".to_vec()),
    ])
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn arbitrary_bytes_never_panic(
        bytes in proptest::collection::vec(any::<u8>(), 0..300),
        keys in proptest::collection::vec("[a-z0-9_]{0,4}", 0..4),
        paths in proptest::collection::vec("[a-z0-9.]{0,12}", 0..4),
    ) {
        exercise(&bytes, &keys, &paths);
    }

    #[test]
    fn arbitrary_bytes_after_a_valid_header_never_panic(
        tail in proptest::collection::vec(any::<u8>(), 0..200),
    ) {
        // Make the version and root `len` right so the deeper checks run.
        let len = u32::try_from(tail.len().saturating_add(4)).map_err(fail)?;
        let mut bytes = vec![1];
        bytes.extend(len.to_le_bytes());
        bytes.extend(tail);
        exercise(&bytes, &["a".to_owned()], &["a.0".to_owned()]);
    }

    #[test]
    fn byte_flips_in_a_valid_document_never_panic(
        flips in proptest::collection::vec((any::<usize>(), any::<u8>()), 1..5),
        keys in proptest::collection::vec("[a-z_]{0,4}", 0..4),
        paths in proptest::collection::vec("[a-z0-9.]{0,12}", 0..4),
    ) {
        let mut bytes = rich().map_err(fail)?;
        prop_assert!(DocumentRef::parse(&bytes).is_ok());
        for (i, b) in flips {
            let at = i.checked_rem(bytes.len()).ok_or_else(|| fail("empty"))?;
            *bytes.get_mut(at).ok_or_else(|| fail("oob"))? ^= b;
        }
        exercise(&bytes, &keys, &paths);
    }
}
