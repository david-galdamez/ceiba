//! The model descriptor (ADR 0010, ADR 0014).
//!
//! The value stored in the catalog tree for each model. One document,
//! `{"root": <int64>, "schema": <object>?, "indexes": <array>?}`, where each
//! index is `{"name": <string>, "fields": [<string>], "unique": <bool>,
//! "root": <int64>}`.
//!
//! Decoding is strict. A descriptor that does not parse as a document is
//! reported as [`CatalogError::CorruptCatalog`], not as a `DocumentError`: at
//! this layer the bytes came from the catalog, so the file is damaged. The
//! file header is not bumped for `indexes`: an older binary rejects the
//! unknown key instead of ignoring it.

use crate::catalog::error::CatalogError;
use crate::catalog::name::ModelName;
use crate::catalog::schema::check_schema;
use crate::document::{ArrayRef, DocumentBuilder, DocumentRef, ObjectRef, Value, json};
use crate::index::spec::{IndexRef, MAX_INDEX_FIELDS, MAX_INDEXES};
use crate::query::path::FieldPath;
use crate::storage::pager::types::PageId;

/// A parsed descriptor, borrowing the bytes it was parsed from.
#[derive(Debug, Clone, Copy)]
pub struct Descriptor<'a> {
    /// Root page of the model's tree. Never page 0.
    pub root: PageId,
    /// The validation schema, if the model has one.
    pub schema: Option<ObjectRef<'a>>,
    /// The index array, checked by [`Descriptor::parse`]. `None` if absent.
    pub indexes: Option<ArrayRef<'a>>,
}

/// Checks one element of the `indexes` array and builds its view.
fn parse_index(value: Value<'_>) -> Result<IndexRef<'_>, CatalogError> {
    let Value::Object(obj) = value else {
        return Err(CatalogError::CorruptCatalog("index is not an object"));
    };
    let (mut name, mut fields, mut unique, mut root) = (None, None, None, None);
    for (key, v) in &obj {
        match (key, v) {
            ("name", Value::String(s)) => name = Some(s),
            ("name", _) => return Err(CatalogError::CorruptCatalog("index name is not a string")),
            ("fields", Value::Array(a)) => fields = Some(a),
            ("fields", _) => {
                return Err(CatalogError::CorruptCatalog("index fields is not an array"));
            }
            ("unique", Value::Bool(b)) => unique = Some(b),
            ("unique", _) => {
                return Err(CatalogError::CorruptCatalog("index unique is not a bool"));
            }
            ("root", Value::Int64(n)) => root = Some(n),
            ("root", _) => return Err(CatalogError::CorruptCatalog("index root is not an int64")),
            _ => return Err(CatalogError::CorruptCatalog("unknown index key")),
        }
    }
    let name = name.ok_or(CatalogError::CorruptCatalog("index has no name"))?;
    let fields = fields.ok_or(CatalogError::CorruptCatalog("index has no fields"))?;
    let unique = unique.ok_or(CatalogError::CorruptCatalog("index has no unique"))?;
    let root = root.ok_or(CatalogError::CorruptCatalog("index has no root"))?;

    ModelName::parse(name).map_err(|_| CatalogError::CorruptCatalog("index name is invalid"))?;
    if fields.is_empty() {
        return Err(CatalogError::CorruptCatalog("index has no field paths"));
    }
    if fields.len() > MAX_INDEX_FIELDS {
        return Err(CatalogError::CorruptCatalog("index has too many fields"));
    }
    for field in &fields {
        let Value::String(path) = field else {
            return Err(CatalogError::CorruptCatalog("index field is not a string"));
        };
        FieldPath::parse(path)
            .map_err(|_| CatalogError::CorruptCatalog("index field path is invalid"))?;
    }
    let root = u32::try_from(root)
        .ok()
        .filter(|n| *n != 0)
        .ok_or(CatalogError::CorruptCatalog("index root is out of range"))?;
    Ok(IndexRef::new(name, fields, unique, PageId::new(root)))
}

impl<'a> Descriptor<'a> {
    /// Decodes a descriptor strictly: only the keys `root`, `schema` and
    /// `indexes`; `root` an int64 in `1..=u32::MAX`, `schema` an object,
    /// `indexes` an array of at most [`MAX_INDEXES`] valid index objects with
    /// distinct names (each with `name`, `fields`, `unique` and `root`, nothing
    /// else).
    ///
    /// # Errors
    ///
    /// [`CatalogError::CorruptCatalog`] for bytes that are not a document and
    /// for any rule above that is broken.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, CatalogError> {
        let doc = DocumentRef::parse(bytes)
            .map_err(|_| CatalogError::CorruptCatalog("descriptor is not a valid document"))?;
        let mut root = None;
        let mut schema = None;
        let mut indexes = None;
        for (key, value) in &doc.root() {
            match (key, value) {
                ("root", Value::Int64(n)) => root = Some(n),
                ("root", _) => {
                    return Err(CatalogError::CorruptCatalog(
                        "descriptor root is not an int64",
                    ));
                }
                ("schema", Value::Object(s)) => schema = Some(s),
                ("schema", _) => {
                    return Err(CatalogError::CorruptCatalog(
                        "descriptor schema is not an object",
                    ));
                }
                ("indexes", Value::Array(a)) => indexes = Some(a),
                ("indexes", _) => {
                    return Err(CatalogError::CorruptCatalog(
                        "descriptor indexes is not an array",
                    ));
                }
                _ => return Err(CatalogError::CorruptCatalog("unknown descriptor key")),
            }
        }
        let root = root.ok_or(CatalogError::CorruptCatalog("descriptor has no root"))?;
        let root =
            u32::try_from(root)
                .ok()
                .filter(|n| *n != 0)
                .ok_or(CatalogError::CorruptCatalog(
                    "descriptor root is out of range",
                ))?;

        if let Some(list) = indexes {
            if list.len() > MAX_INDEXES {
                return Err(CatalogError::CorruptCatalog(
                    "descriptor has too many indexes",
                ));
            }
            for (i, value) in list.iter().enumerate() {
                let ix = parse_index(value)?;
                let later = list.iter().skip(i.saturating_add(1));
                let dup = later
                    .filter_map(|v| parse_index(v).ok())
                    .any(|other| other.name() == ix.name());
                if dup {
                    return Err(CatalogError::CorruptCatalog("duplicate index name"));
                }
            }
        }

        Ok(Self {
            root: PageId::new(root),
            schema,
            indexes,
        })
    }

    /// The indexes of the model, in stored order. Empty if there are none.
    /// Does not allocate; elements were checked by [`Descriptor::parse`].
    pub fn indexes(&self) -> impl Iterator<Item = IndexRef<'a>> {
        self.indexes
            .into_iter()
            .flat_map(|list| list.iter())
            .filter_map(|v| parse_index(v).ok())
    }

    /// The index called `name`, if any.
    #[must_use]
    pub fn index(&self, name: &str) -> Option<IndexRef<'a>> {
        self.indexes().find(|ix| ix.name() == name)
    }
}

/// The fields of an index given to [`encode`].
#[derive(Debug, Clone, Copy)]
pub enum IndexFields<'a> {
    /// New paths, for example from `create_index`.
    Paths(&'a [&'a str]),
    /// The stored array of an index read from a descriptor.
    Stored(ArrayRef<'a>),
}

/// One index to write into a descriptor.
#[derive(Debug, Clone, Copy)]
pub struct IndexInput<'a> {
    /// The index name.
    pub name: &'a str,
    /// The indexed paths.
    pub fields: IndexFields<'a>,
    /// True for a unique index.
    pub unique: bool,
    /// Root page of the index tree.
    pub root: PageId,
}

impl<'a> From<IndexRef<'a>> for IndexInput<'a> {
    fn from(ix: IndexRef<'a>) -> Self {
        Self {
            name: ix.name(),
            fields: IndexFields::Stored(ix.fields_array()),
            unique: ix.unique(),
            root: ix.root(),
        }
    }
}

/// Where the schema written by [`write`] comes from.
#[derive(Clone, Copy)]
enum SchemaSource<'a> {
    None,
    Json(&'a str),
    Stored(ObjectRef<'a>),
}

/// Appends the descriptor of a model and returns the document length.
///
/// `root` is the tree root, `schema_json` an optional schema as JSON text and
/// `indexes` the indexes in stored order (`indexes` is written only if the
/// slice is not empty). The schema is checked ([`check_schema`]) and the
/// result is parsed back before this returns, so an invalid descriptor is
/// never stored. On error `out` may hold partial bytes: discard it.
///
/// # Errors
///
/// [`CatalogError::Document`] for malformed schema JSON or a builder error,
/// [`CatalogError::InvalidSchema`] if the schema breaks ADR 0011, and
/// [`CatalogError::CorruptCatalog`] if the indexes break the descriptor rules.
pub fn encode(
    root: PageId,
    schema_json: Option<&str>,
    indexes: &[IndexInput<'_>],
    out: &mut Vec<u8>,
) -> Result<usize, CatalogError> {
    let schema = schema_json.map_or(SchemaSource::None, SchemaSource::Json);
    write(root, schema, indexes, out)
}

/// Like [`encode`], but the schema is copied from an already stored one (for
/// example `Descriptor::schema` when an index is added). The schema is not
/// checked again.
///
/// # Errors
///
/// Same as [`encode`], except for the schema JSON errors.
pub fn encode_stored(
    root: PageId,
    schema: Option<ObjectRef<'_>>,
    indexes: &[IndexInput<'_>],
    out: &mut Vec<u8>,
) -> Result<usize, CatalogError> {
    let schema = schema.map_or(SchemaSource::None, SchemaSource::Stored);
    write(root, schema, indexes, out)
}

fn write(
    root: PageId,
    schema: SchemaSource<'_>,
    indexes: &[IndexInput<'_>],
    out: &mut Vec<u8>,
) -> Result<usize, CatalogError> {
    let start = out.len();
    let mut b = DocumentBuilder::new(out);
    b.key("root")?;
    b.int64(i64::from(root.get()))?;
    let has_json = matches!(schema, SchemaSource::Json(_));
    match schema {
        SchemaSource::None => {}
        SchemaSource::Json(text) => {
            b.key("schema")?;
            b.begin_object()?;
            json::parse_into(text, &mut b)?;
            b.end()?;
        }
        SchemaSource::Stored(s) => {
            b.key("schema")?;
            b.value(Value::Object(s))?;
        }
    }
    if !indexes.is_empty() {
        b.key("indexes")?;
        b.begin_array()?;
        for ix in indexes {
            b.begin_object()?;
            b.key("name")?;
            b.string(ix.name)?;
            b.key("fields")?;
            b.begin_array()?;
            match ix.fields {
                IndexFields::Paths(paths) => {
                    for p in paths {
                        b.string(p)?;
                    }
                }
                IndexFields::Stored(arr) => {
                    for v in &arr {
                        b.value(v)?;
                    }
                }
            }
            b.end()?;
            b.key("unique")?;
            b.bool(ix.unique)?;
            b.key("root")?;
            b.int64(i64::from(ix.root.get()))?;
            b.end()?;
        }
        b.end()?;
    }
    let len = b.finish()?;

    if has_json || !indexes.is_empty() {
        let written = out.get(start..).unwrap_or_default();
        let parsed = Descriptor::parse(written)?;
        if has_json && let Some(schema) = parsed.schema {
            check_schema(schema)?;
        }
    }

    Ok(len)
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, ensure};

    use super::*;

    const SCHEMA: &str = r#"{"type":"object","properties":{"a":{"type":"string"}}}"#;

    fn enc(schema: Option<&str>, indexes: &[IndexInput<'_>]) -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        let len = encode(PageId::new(3), schema, indexes, &mut out)?;
        ensure!(len == out.len());
        Ok(out)
    }

    fn input<'a>(name: &'a str, fields: &'a [&'a str], unique: bool, root: u32) -> IndexInput<'a> {
        IndexInput {
            name,
            fields: IndexFields::Paths(fields),
            unique,
            root: PageId::new(root),
        }
    }

    /// A descriptor built from JSON text, bypassing the encoder.
    fn raw(text: &str) -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        json::parse(text, &mut out)?;
        Ok(out)
    }

    fn corrupt(text: &str) -> anyhow::Result<&'static str> {
        let bytes = raw(text)?;
        match Descriptor::parse(&bytes) {
            Err(CatalogError::CorruptCatalog(r)) => Ok(r),
            other => anyhow::bail!("expected corrupt, got {other:?}"),
        }
    }

    /// A descriptor whose single index is `{index_body}`.
    fn one(index_body: &str) -> String {
        format!(r#"{{"root":1,"indexes":[{{{index_body}}}]}}"#)
    }

    const GOOD: &str = r#""name":"ix","fields":["a"],"unique":false,"root":9"#;

    #[test]
    fn round_trip_without_indexes() -> anyhow::Result<()> {
        let bytes = enc(None, &[])?;
        let d = Descriptor::parse(&bytes)?;
        ensure!(d.root == PageId::new(3) && d.schema.is_none() && d.indexes.is_none());
        ensure!(d.indexes().next().is_none() && d.index("ix").is_none());
        // Old format with a schema still parses.
        let bytes = enc(Some(SCHEMA), &[])?;
        let d = Descriptor::parse(&bytes)?;
        ensure!(d.schema.is_some() && d.indexes().count() == 0);
        Ok(())
    }

    #[test]
    fn round_trip_one_and_several_indexes() -> anyhow::Result<()> {
        let one = [input("by_a", &["a"], false, 5)];
        let bytes = enc(None, &one)?;
        let d = Descriptor::parse(&bytes)?;
        let ix = d.index("by_a").context("by_a")?;
        ensure!(!ix.unique() && ix.root() == PageId::new(5));
        ensure!(ix.fields().collect::<Vec<_>>() == ["a"]);

        let many = [
            input("by_a", &["a"], false, 5),
            input("email", &["email"], true, 6),
            input("compound", &["a.b", "c", "d"], true, 7),
        ];
        let bytes = enc(None, &many)?;
        let d = Descriptor::parse(&bytes)?;
        ensure!(d.indexes().count() == 3);
        let names: Vec<_> = d.indexes().map(|i| i.name()).collect();
        ensure!(names == ["by_a", "email", "compound"]);
        let c = d.index("compound").context("compound")?;
        ensure!(c.unique() && c.root() == PageId::new(7));
        ensure!(c.fields().collect::<Vec<_>>() == ["a.b", "c", "d"]);
        ensure!(d.index("missing").is_none());
        Ok(())
    }

    #[test]
    fn schema_and_indexes_together_and_reencode() -> anyhow::Result<()> {
        let many = [
            input("x", &["a"], true, 5),
            input("y", &["a", "b"], false, 6),
        ];
        let bytes = enc(Some(SCHEMA), &many)?;
        let d = Descriptor::parse(&bytes)?;
        ensure!(d.schema.is_some() && d.indexes().count() == 2);

        // Copy everything from the stored descriptor, plus one more index.
        let mut inputs: Vec<IndexInput<'_>> = d.indexes().map(IndexInput::from).collect();
        let extra = ["c"];
        inputs.push(input("z", &extra, false, 8));
        let mut out = Vec::new();
        encode_stored(d.root, d.schema, &inputs, &mut out)?;
        let d2 = Descriptor::parse(&out)?;
        ensure!(d2.schema.is_some() && d2.indexes().count() == 3);
        let y = d2.index("y").context("y")?;
        ensure!(y.fields().collect::<Vec<_>>() == ["a", "b"]);
        Ok(())
    }

    #[test]
    fn encode_rejects_invalid_indexes() -> anyhow::Result<()> {
        let dup = [input("x", &["a"], false, 5), input("x", &["b"], false, 6)];
        ensure!(matches!(
            encode(PageId::new(1), None, &dup, &mut Vec::new()),
            Err(CatalogError::CorruptCatalog(_))
        ));
        Ok(())
    }

    #[test]
    fn old_formats_parse() -> anyhow::Result<()> {
        for text in [r#"{"root":4}"#, r#"{"root":4,"schema":{"type":"object"}}"#] {
            let bytes = raw(text)?;
            let d = Descriptor::parse(&bytes)?;
            ensure!(d.indexes.is_none() && d.indexes().count() == 0, "{text}");
        }
        Ok(())
    }

    #[test]
    fn good_raw_index_parses() -> anyhow::Result<()> {
        let bytes = raw(&one(GOOD))?;
        ensure!(Descriptor::parse(&bytes)?.indexes().count() == 1);
        Ok(())
    }

    #[test]
    fn corrupt_indexes_container() -> anyhow::Result<()> {
        ensure!(corrupt(r#"{"root":1,"indexes":{}}"#)? == "descriptor indexes is not an array");
        ensure!(corrupt(r#"{"root":1,"indexes":[1]}"#)? == "index is not an object");
        ensure!(corrupt(&one(&format!("{GOOD},\"extra\":1")))? == "unknown index key");
        let seventeen = (0..17)
            .map(|i| format!(r#"{{"name":"i{i}","fields":["a"],"unique":false,"root":9}}"#))
            .collect::<Vec<_>>()
            .join(",");
        let text = format!(r#"{{"root":1,"indexes":[{seventeen}]}}"#);
        ensure!(corrupt(&text)? == "descriptor has too many indexes");
        let sixteen = (0..16)
            .map(|i| format!(r#"{{"name":"i{i}","fields":["a"],"unique":false,"root":9}}"#))
            .collect::<Vec<_>>()
            .join(",");
        let bytes = raw(&format!(r#"{{"root":1,"indexes":[{sixteen}]}}"#))?;
        ensure!(Descriptor::parse(&bytes)?.indexes().count() == 16);
        let dup = format!(
            r#"{{"root":1,"indexes":[{{{GOOD}}},{{"name":"ix","fields":["b"],"unique":true,"root":10}}]}}"#
        );
        ensure!(corrupt(&dup)? == "duplicate index name");
        Ok(())
    }

    #[test]
    fn corrupt_missing_keys() -> anyhow::Result<()> {
        ensure!(corrupt(&one(r#""fields":["a"],"unique":false,"root":9"#))? == "index has no name");
        ensure!(corrupt(&one(r#""name":"ix","unique":false,"root":9"#))? == "index has no fields");
        ensure!(corrupt(&one(r#""name":"ix","fields":["a"],"root":9"#))? == "index has no unique");
        ensure!(
            corrupt(&one(r#""name":"ix","fields":["a"],"unique":false"#))? == "index has no root"
        );
        Ok(())
    }

    #[test]
    fn corrupt_name() -> anyhow::Result<()> {
        let body = |name: &str| format!(r#""name":{name},"fields":["a"],"unique":false,"root":9"#);
        ensure!(corrupt(&one(&body("1")))? == "index name is not a string");
        for bad in ["\"\"", "\"_x\"", "\"a.b\"", "\"9x\""] {
            ensure!(
                corrupt(&one(&body(bad)))? == "index name is invalid",
                "{bad}"
            );
        }
        Ok(())
    }

    #[test]
    fn corrupt_fields() -> anyhow::Result<()> {
        let body = |f: &str| format!(r#""name":"ix","fields":{f},"unique":false,"root":9"#);
        ensure!(corrupt(&one(&body("\"a\"")))? == "index fields is not an array");
        ensure!(corrupt(&one(&body("[]")))? == "index has no field paths");
        let nine = r#"["a","b","c","d","e","f","g","h","i"]"#;
        ensure!(corrupt(&one(&body(nine)))? == "index has too many fields");
        ensure!(corrupt(&one(&body(r#"["a",1]"#)))? == "index field is not a string");
        ensure!(corrupt(&one(&body(r#"["a..b"]"#)))? == "index field path is invalid");
        let eight = r#"["a","b","c","d","e","f","g","h"]"#;
        let bytes = raw(&one(&body(eight)))?;
        ensure!(Descriptor::parse(&bytes).is_ok());
        Ok(())
    }

    #[test]
    fn corrupt_unique_and_root() -> anyhow::Result<()> {
        let u = |v: &str| format!(r#""name":"ix","fields":["a"],"unique":{v},"root":9"#);
        ensure!(corrupt(&one(&u("1")))? == "index unique is not a bool");
        let r = |v: &str| format!(r#""name":"ix","fields":["a"],"unique":true,"root":{v}"#);
        ensure!(corrupt(&one(&r("\"9\"")))? == "index root is not an int64");
        ensure!(corrupt(&one(&r("9.5")))? == "index root is not an int64");
        for bad in ["0", "-1", "4294967296"] {
            ensure!(
                corrupt(&one(&r(bad)))? == "index root is out of range",
                "{bad}"
            );
        }
        let bytes = raw(&one(&r("4294967295")))?;
        ensure!(Descriptor::parse(&bytes).is_ok());
        Ok(())
    }
}
