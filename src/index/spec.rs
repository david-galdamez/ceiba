//! Index specs and keys built from documents (ADR 0014, steps 1 and 2).
//!
//! An index entry is a B+Tree key `enc(field_1) ++ ... ++ enc(field_n) ++ _id`
//! with an empty value. [`build_key`] makes that key, [`build_prefix`] makes
//! the part before the `_id` (the unique probe), and [`validate_spec`] checks
//! the inputs of `create_index`.

use crate::catalog::error::CatalogError;
use crate::catalog::name::ModelName;
use crate::document::{ArrayRef, ObjectRef, Value};
use crate::index::key::encode_value;
use crate::query::path::{FieldPath, overlaps};
use crate::storage::pager::types::PageId;

/// Most indexes one model may have (ADR 0014, option 1).
pub const MAX_INDEXES: usize = 16;
/// Most fields one index may have (ADR 0014, option 1).
pub const MAX_INDEX_FIELDS: usize = 8;
/// Length of the `_id` suffix of every index key.
pub const ID_LEN: usize = 16;

/// A borrowed view of one index descriptor: `{name, fields, unique, root}`.
#[derive(Debug, Clone, Copy)]
pub struct IndexRef<'b> {
    name: &'b str,
    fields: ArrayRef<'b>,
    unique: bool,
    root: PageId,
}

impl<'b> IndexRef<'b> {
    /// Builds a view from its parts. `fields` is an array of path strings
    /// borrowed from the descriptor document; the strict parser (step 3)
    /// checks that every element is a string.
    #[must_use]
    pub const fn new(name: &'b str, fields: ArrayRef<'b>, unique: bool, root: PageId) -> Self {
        Self {
            name,
            fields,
            unique,
            root,
        }
    }

    /// The index name.
    #[must_use]
    pub const fn name(&self) -> &'b str {
        self.name
    }

    /// True if two documents may not share the same field values.
    #[must_use]
    pub const fn unique(&self) -> bool {
        self.unique
    }

    /// The root page of the index tree.
    #[must_use]
    pub const fn root(&self) -> PageId {
        self.root
    }

    /// The stored array of indexed paths, as parsed from the descriptor.
    #[must_use]
    pub const fn fields_array(&self) -> ArrayRef<'b> {
        self.fields
    }

    /// The indexed paths, in key order. Non-string elements are skipped.
    pub fn fields(&self) -> impl Iterator<Item = &'b str> {
        self.fields.iter().filter_map(|v| match v {
            Value::String(s) => Some(s),
            _ => None,
        })
    }
}

/// Resolves a dotted `path` for indexing. A missing field (or a scalar in the
/// middle of the path) is `Null` (ADR 0014, Q5). Array indexes and fan-out are
/// not used here, so `visit_path` does not fit: any array on the way, or as the
/// final value, is [`CatalogError::IndexedArray`].
fn resolve<'d>(root: ObjectRef<'d>, path: &str) -> Result<Value<'d>, CatalogError> {
    let mut cur = Value::Object(root);
    for seg in path.split('.') {
        match cur {
            Value::Object(o) => match o.get(seg) {
                Some(v) => cur = v,
                None => return Ok(Value::Null),
            },
            Value::Array(_) => return Err(CatalogError::IndexedArray),
            _ => return Ok(Value::Null),
        }
    }
    if matches!(cur, Value::Array(_)) {
        return Err(CatalogError::IndexedArray);
    }
    Ok(cur)
}

/// Clears `out` and writes the encoded fields of `doc`, without the `_id`.
/// This is the prefix a unique probe seeks to.
///
/// # Errors
/// [`CatalogError::IndexedArray`] if a path reaches an array.
/// [`CatalogError::IndexKeyTooLarge`] if the prefix plus the 16-byte `_id`
/// would be longer than `max_key_len`, or if a number cannot be encoded.
/// On error `out` is left in an unspecified state.
pub fn build_prefix<'f>(
    fields: impl IntoIterator<Item = &'f str>,
    doc: ObjectRef<'_>,
    max_key_len: usize,
    out: &mut Vec<u8>,
) -> Result<(), CatalogError> {
    out.clear();
    for field in fields {
        let v = resolve(doc, field)?;
        encode_value(v, out).map_err(|_| CatalogError::IndexKeyTooLarge)?;
    }
    if out.len().saturating_add(ID_LEN) > max_key_len {
        return Err(CatalogError::IndexKeyTooLarge);
    }
    Ok(())
}

/// Clears `out` and writes the full index key: the encoded fields of `doc`
/// followed by `id` (ADR 0014, Q4).
///
/// # Errors
/// Same as [`build_prefix`].
pub fn build_key<'f>(
    fields: impl IntoIterator<Item = &'f str>,
    doc: ObjectRef<'_>,
    id: &[u8; ID_LEN],
    max_key_len: usize,
    out: &mut Vec<u8>,
) -> Result<(), CatalogError> {
    build_prefix(fields, doc, max_key_len, out)?;
    out.extend_from_slice(id);
    Ok(())
}

/// Checks the inputs of `create_index`: a valid name, 1 to
/// [`MAX_INDEX_FIELDS`] fields, each a valid path that is not `_id`, and no
/// two fields equal or nested (`a` and `a.b`).
///
/// # Errors
/// [`CatalogError::InvalidName`] for a bad name, otherwise
/// [`CatalogError::InvalidIndex`] with the broken rule.
pub fn validate_spec(name: &str, fields: &[&str]) -> Result<(), CatalogError> {
    ModelName::parse(name)?;
    if fields.is_empty() {
        return Err(CatalogError::InvalidIndex("index has no fields"));
    }
    if fields.len() > MAX_INDEX_FIELDS {
        return Err(CatalogError::InvalidIndex("index has too many fields"));
    }
    for (i, field) in fields.iter().enumerate() {
        FieldPath::parse(field).map_err(CatalogError::InvalidIndex)?;
        if field.split('.').next() == Some("_id") {
            return Err(CatalogError::InvalidIndex("_id cannot be indexed"));
        }
        for other in fields.iter().skip(i.saturating_add(1)) {
            if overlaps(field, other) {
                return Err(CatalogError::InvalidIndex(
                    "fields are duplicated or overlap",
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use anyhow::{Context, ensure};

    use super::*;
    use crate::document::DocumentRef;
    use crate::document::json;
    use crate::document::order::compare;

    const ID_A: [u8; 16] = [1; 16];
    const ID_B: [u8; 16] = [2; 16];
    const MAX: usize = 1001;

    fn doc(json_text: &str) -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        json::parse(json_text, &mut out)?;
        Ok(out)
    }

    fn key(
        fields: &[&str],
        json_text: &str,
        id: &[u8; 16],
        max: usize,
    ) -> Result<Vec<u8>, CatalogError> {
        let bytes = doc(json_text).map_err(|_| CatalogError::InvalidIndex("test json"))?;
        let d = DocumentRef::parse(&bytes)?;
        let mut out = Vec::new();
        build_key(fields.iter().copied(), d.root(), id, max, &mut out)?;
        Ok(out)
    }

    fn enc(v: Value<'_>) -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        encode_value(v, &mut out)?;
        Ok(out)
    }

    #[test]
    fn missing_field_is_null() -> anyhow::Result<()> {
        let k = key(&["a"], r#"{"b":1}"#, &ID_A, MAX)?;
        let mut want = enc(Value::Null)?;
        want.extend_from_slice(&ID_A);
        ensure!(k == want);
        // A scalar in the middle of the path is also missing.
        ensure!(key(&["b.c"], r#"{"b":1}"#, &ID_A, MAX)? == want);
        Ok(())
    }

    #[test]
    fn dotted_path_and_compound_concatenation() -> anyhow::Result<()> {
        let k = key(&["a.b", "c"], r#"{"a":{"b":"x"},"c":7}"#, &ID_A, MAX)?;
        let mut want = enc(Value::String("x"))?;
        want.extend(enc(Value::Int64(7))?);
        want.extend_from_slice(&ID_A);
        ensure!(k == want);
        Ok(())
    }

    #[test]
    fn arrays_are_rejected() -> anyhow::Result<()> {
        let along = key(&["a.b"], r#"{"a":[{"b":1}]}"#, &ID_A, MAX);
        ensure!(matches!(along, Err(CatalogError::IndexedArray)));
        let last = key(&["a"], r#"{"a":[1,2]}"#, &ID_A, MAX);
        ensure!(matches!(last, Err(CatalogError::IndexedArray)));
        Ok(())
    }

    #[test]
    fn key_too_large() -> anyhow::Result<()> {
        let text = r#"{"a":"abcdefghij"}"#;
        let full = key(&["a"], text, &ID_A, MAX)?;
        ensure!(key(&["a"], text, &ID_A, full.len()).is_ok());
        let small = full.len().saturating_sub(1);
        ensure!(matches!(
            key(&["a"], text, &ID_A, small),
            Err(CatalogError::IndexKeyTooLarge)
        ));
        Ok(())
    }

    #[test]
    fn prefix_is_key_without_id() -> anyhow::Result<()> {
        let bytes = doc(r#"{"a":1}"#)?;
        let d = DocumentRef::parse(&bytes)?;
        let (mut p, mut k) = (Vec::new(), Vec::new());
        build_prefix(["a"], d.root(), MAX, &mut p)?;
        build_key(["a"], d.root(), &ID_A, MAX, &mut k)?;
        ensure!(k.get(..p.len()) == Some(p.as_slice()));
        ensure!(k.len() == p.len() + ID_LEN);
        Ok(())
    }

    #[test]
    fn key_order_follows_compare_then_id() -> anyhow::Result<()> {
        let cases = [
            r#"{"a":null}"#,
            r#"{"a":-5}"#,
            r#"{"a":1}"#,
            r#"{"a":1.5}"#,
            r#"{"a":"a"}"#,
            r#"{"a":"b"}"#,
            r#"{"a":true}"#,
        ];
        for x in cases {
            for y in cases {
                let (bx, by) = (doc(x)?, doc(y)?);
                let (dx, dy) = (DocumentRef::parse(&bx)?, DocumentRef::parse(&by)?);
                let vx = dx.root().get("a").context("a")?;
                let vy = dy.root().get("a").context("a")?;
                let kx = key(&["a"], x, &ID_A, MAX)?;
                let ky = key(&["a"], y, &ID_B, MAX)?;
                let want = match compare(vx, vy) {
                    Ordering::Equal => ID_A.cmp(&ID_B),
                    o => o,
                };
                ensure!(kx.cmp(&ky) == want, "{x} vs {y}");
            }
        }
        // Equal values: the id breaks the tie.
        let same = r#"{"a":1}"#;
        ensure!(key(&["a"], same, &ID_A, MAX)? < key(&["a"], same, &ID_B, MAX)?);
        Ok(())
    }

    #[test]
    fn index_ref_reads_fields() -> anyhow::Result<()> {
        let bytes = doc(r#"{"f":["a.b","c"]}"#)?;
        let d = DocumentRef::parse(&bytes)?;
        let Some(Value::Array(arr)) = d.root().get("f") else {
            anyhow::bail!("no array");
        };
        let root = PageId::new(7);
        let r = IndexRef::new("ix", arr, true, root);
        ensure!(r.name() == "ix" && r.unique() && r.root() == root);
        ensure!(r.fields().collect::<Vec<_>>() == ["a.b", "c"]);
        Ok(())
    }

    #[test]
    fn validation_rules() -> anyhow::Result<()> {
        ensure!(validate_spec("ix", &["a", "b.c"]).is_ok());
        ensure!(matches!(
            validate_spec("_ix", &["a"]),
            Err(CatalogError::InvalidName(_))
        ));
        ensure!(matches!(
            validate_spec("a.b", &["a"]),
            Err(CatalogError::InvalidName(_))
        ));
        let nine = ["a", "b", "c", "d", "e", "f", "g", "h", "i"];
        let bad: [&[&str]; 8] = [
            &[],
            &nine,
            &["a..b"],
            &["$a"],
            &["_id"],
            &["_id.x"],
            &["a", "a"],
            &["a", "a.b"],
        ];
        for fields in bad {
            ensure!(
                matches!(
                    validate_spec("ix", fields),
                    Err(CatalogError::InvalidIndex(_))
                ),
                "{fields:?}"
            );
        }
        ensure!(validate_spec("ix", nine.get(..8).context("slice")?).is_ok());
        ensure!(validate_spec("ix", &["ab", "a"]).is_ok());
        Ok(())
    }
}
