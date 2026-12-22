//! Tests for the model descriptor (Phase 6, step 5; ADR 0010).

use anyhow::ensure;
use ceiba::catalog::CatalogError;
use ceiba::catalog::descriptor::{Descriptor, encode};
use ceiba::document::{DocumentBuilder, Value};
use ceiba::storage::pager::types::PageId;

fn encoded(root: u32, schema: Option<&str>) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    let len = encode(PageId::new(root), schema, &[], &mut out)?;
    ensure!(len == out.len(), "length");
    Ok(out)
}

fn corrupt(bytes: &[u8]) -> Option<&'static str> {
    match Descriptor::parse(bytes) {
        Err(CatalogError::CorruptCatalog(reason)) => Some(reason),
        _ => None,
    }
}

/// A descriptor with `root` as the given value written by the builder.
fn with_members(
    f: impl FnOnce(&mut DocumentBuilder<'_>) -> anyhow::Result<()>,
) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    f(&mut b)?;
    b.finish()?;
    Ok(out)
}

#[test]
fn round_trip_without_schema() -> anyhow::Result<()> {
    let bytes = encoded(7, None)?;
    let d = Descriptor::parse(&bytes)?;
    ensure!(d.root == PageId::new(7));
    ensure!(d.schema.is_none());
    Ok(())
}

#[test]
fn round_trip_with_nested_schema() -> anyhow::Result<()> {
    let schema = r#"{"required":["a"],"properties":{"a":{"type":"object","properties":{"b":{"type":["string","null"]}}}}}"#;
    let bytes = encoded(u32::MAX, Some(schema))?;
    let d = Descriptor::parse(&bytes)?;
    ensure!(d.root == PageId::new(u32::MAX));
    let s = d.schema.ok_or_else(|| anyhow::anyhow!("no schema"))?;
    ensure!(matches!(s.get("required"), Some(Value::Array(a)) if a.len() == 1));
    let Some(Value::Object(props)) = s.get("properties") else {
        anyhow::bail!("no properties");
    };
    let Some(Value::Object(a)) = props.get("a") else {
        anyhow::bail!("no a");
    };
    ensure!(matches!(a.get("type"), Some(Value::String("object"))));
    ensure!(matches!(a.get("properties"), Some(Value::Object(_))));
    Ok(())
}

/// ADR 0008 layout of `{"root": 1}`: 36 bytes.
#[test]
fn golden_bytes_without_schema() -> anyhow::Result<()> {
    let expected: Vec<u8> = vec![
        1, // document version
        35, 0, 0, 0, // root container length: 8 header + 15 entry + 4 key + 8 value
        1, 0, 0, 0, // entry count
        2, // entry: tag 2 (int64)
        4, 0, // key length 4
        23, 0, 0, 0, // key offset (after header and entry)
        27, 0, 0, 0, // value offset (after the key)
        8, 0, 0, 0, // value length 8
        b'r', b'o', b'o', b't', // key area
        1, 0, 0, 0, 0, 0, 0, 0, // value area: int64 1, little endian
    ];
    ensure!(encoded(1, None)? == expected, "{:?}", encoded(1, None)?);
    Ok(())
}

#[test]
fn strict_decode_rejections() -> anyhow::Result<()> {
    let extra = with_members(|b| {
        b.key("root")?;
        b.int64(1)?;
        b.key("extra")?;
        b.null()?;
        Ok(())
    })?;
    ensure!(corrupt(&extra) == Some("unknown descriptor key"));

    let missing = with_members(|b| {
        b.key("schema")?;
        b.begin_object()?;
        b.end()?;
        Ok(())
    })?;
    ensure!(corrupt(&missing) == Some("descriptor has no root"));

    let not_int = with_members(|b| {
        b.key("root")?;
        b.string("1")?;
        Ok(())
    })?;
    ensure!(corrupt(&not_int) == Some("descriptor root is not an int64"));

    for (root, label) in [
        (0i64, "zero"),
        (i64::from(u32::MAX) + 1, "above u32::MAX"),
        (-1, "negative"),
    ] {
        let bytes = with_members(|b| {
            b.key("root")?;
            b.int64(root)?;
            Ok(())
        })?;
        ensure!(
            corrupt(&bytes) == Some("descriptor root is out of range"),
            "{label}"
        );
    }

    let bad_schema = with_members(|b| {
        b.key("root")?;
        b.int64(1)?;
        b.key("schema")?;
        b.string("x")?;
        Ok(())
    })?;
    ensure!(corrupt(&bad_schema) == Some("descriptor schema is not an object"));

    ensure!(corrupt(b"garbage") == Some("descriptor is not a valid document"));
    ensure!(corrupt(&[]) == Some("descriptor is not a valid document"));
    Ok(())
}

#[test]
fn encode_rejects_an_invalid_schema() -> anyhow::Result<()> {
    let mut out = Vec::new();
    let result = encode(PageId::new(1), Some(r#"{"bogus":1}"#), &[], &mut out);
    ensure!(matches!(result, Err(CatalogError::InvalidSchema { .. })));
    let result = encode(
        PageId::new(1),
        Some(r#"{"type":"string"}"#),
        &[],
        &mut Vec::new(),
    );
    ensure!(matches!(result, Err(CatalogError::InvalidSchema { .. })));
    Ok(())
}

#[test]
fn encode_rejects_malformed_schema_json() -> anyhow::Result<()> {
    for text in ["{", "[]", "1", r#"{"a":}"#, ""] {
        let result = encode(PageId::new(1), Some(text), &[], &mut Vec::new());
        ensure!(matches!(result, Err(CatalogError::Document(_))), "{text}");
    }
    Ok(())
}
