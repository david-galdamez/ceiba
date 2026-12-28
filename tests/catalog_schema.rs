//! Tests for `check_schema` and `validate` (Phase 6, step 4; ADR 0011).
//! Schemas and documents are written as JSON and parsed to document bytes.

#[path = "support/doc_model.rs"]
mod doc_model;

use anyhow::{Context, ensure};
use ceiba::catalog::CatalogError;
use ceiba::catalog::schema::{check_schema, validate};
use ceiba::document::{DocumentBuilder, DocumentRef, json as doc_json};
use doc_model::{Model, feed_members, model, same_members};
use proptest::prelude::*;
use serde_json::{Value as Json, json};

fn bytes(text: &str) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    doc_json::parse(text, &mut out)?;
    Ok(out)
}

/// `None` if the document is valid, else the path and rule of the failure.
fn check(schema: &str, doc: &str) -> anyhow::Result<Option<(String, &'static str)>> {
    let (s, d) = (bytes(schema)?, bytes(doc)?);
    let result = validate(
        DocumentRef::parse(&s)?.root(),
        DocumentRef::parse(&d)?.root(),
    );
    match result {
        Ok(()) => Ok(None),
        Err(CatalogError::Validation { path, rule }) => Ok(Some((path, rule))),
        Err(other) => Err(other.into()),
    }
}

/// `None` if the schema is accepted, else the path and reason.
fn schema_error(schema: &str) -> anyhow::Result<Option<(String, &'static str)>> {
    let s = bytes(schema)?;
    match check_schema(DocumentRef::parse(&s)?.root()) {
        Ok(()) => Ok(None),
        Err(CatalogError::InvalidSchema { path, reason }) => Ok(Some((path, reason))),
        Err(other) => Err(other.into()),
    }
}

fn accepts(cases: &[(&str, &str)]) -> anyhow::Result<()> {
    for (schema, doc) in cases {
        let got = check(schema, doc)?;
        ensure!(got.is_none(), "{schema} on {doc}: {got:?}");
    }
    Ok(())
}

fn rejects(cases: &[(&str, &str, &str, &str)]) -> anyhow::Result<()> {
    for (schema, doc, path, rule) in cases {
        let got = check(schema, doc)?;
        ensure!(
            got.as_ref().map(|(p, r)| (p.as_str(), *r)) == Some((*path, *rule)),
            "{schema} on {doc}: {got:?}"
        );
    }
    Ok(())
}

#[test]
fn type_single_and_union() -> anyhow::Result<()> {
    accepts(&[
        (r#"{"properties":{"a":{"type":"string"}}}"#, r#"{"a":"x"}"#),
        (r#"{"properties":{"a":{"type":"int64"}}}"#, r#"{"a":1}"#),
        (r#"{"properties":{"a":{"type":"float64"}}}"#, r#"{"a":1.5}"#),
        (r#"{"properties":{"a":{"type":"bool"}}}"#, r#"{"a":true}"#),
        (r#"{"properties":{"a":{"type":"null"}}}"#, r#"{"a":null}"#),
        (r#"{"properties":{"a":{"type":"array"}}}"#, r#"{"a":[]}"#),
        (r#"{"properties":{"a":{"type":"object"}}}"#, r#"{"a":{}}"#),
        (
            r#"{"properties":{"a":{"type":["string","null"]}}}"#,
            r#"{"a":null}"#,
        ),
        (
            r#"{"properties":{"a":{"type":["string","null"]}}}"#,
            r#"{"a":"x"}"#,
        ),
        (r#"{"type":"object"}"#, r"{}"),
        (r"{}", r#"{"a":[1,{"b":null}]}"#),
    ])?;
    rejects(&[
        (
            r#"{"properties":{"a":{"type":"string"}}}"#,
            r#"{"a":1}"#,
            "a",
            "type does not match",
        ),
        (
            r#"{"properties":{"a":{"type":"int64"}}}"#,
            r#"{"a":1.5}"#,
            "a",
            "type does not match",
        ),
        (
            r#"{"properties":{"a":{"type":["string","null"]}}}"#,
            r#"{"a":1}"#,
            "a",
            "type does not match",
        ),
    ])
}

#[test]
fn required_missing_vs_null() -> anyhow::Result<()> {
    accepts(&[
        (r#"{"required":["a"]}"#, r#"{"a":null}"#),
        (r#"{"required":["a","b"]}"#, r#"{"a":1,"b":2,"c":3}"#),
        (r#"{"required":[]}"#, r"{}"),
        // `required` applies only to objects.
        (r#"{"properties":{"a":{"required":["x"]}}}"#, r#"{"a":[1]}"#),
    ])?;
    rejects(&[
        (
            r#"{"required":["a"]}"#,
            r#"{"b":1}"#,
            "a",
            "required field is missing",
        ),
        (
            r#"{"properties":{"a":{"required":["x"]}}}"#,
            r#"{"a":{}}"#,
            "a.x",
            "required field is missing",
        ),
    ])
}

#[test]
fn properties_nested_three_levels() -> anyhow::Result<()> {
    let schema = r#"{"properties":{"a":{"type":"object","properties":{"b":{"type":"object",
        "properties":{"c":{"type":"string"}}}}}}}"#;
    accepts(&[
        (schema, r"{}"),
        (schema, r#"{"a":{}}"#),
        (schema, r#"{"a":{"b":{"c":"x"}}}"#),
        (schema, r#"{"a":{"b":{"c":"x","d":1}}}"#),
    ])?;
    rejects(&[
        (
            schema,
            r#"{"a":{"b":{"c":1}}}"#,
            "a.b.c",
            "type does not match",
        ),
        (schema, r#"{"a":{"b":3}}"#, "a.b", "type does not match"),
        (schema, r#"{"a":"x"}"#, "a", "type does not match"),
    ])
}

#[test]
fn additional_properties_and_the_id_exemption() -> anyhow::Result<()> {
    let root = r#"{"additionalProperties":false,"properties":{"a":{}}}"#;
    // `_id` is a uuid in real documents; any value counts for the exemption.
    accepts(&[
        (root, r#"{"a":1}"#),
        (root, r#"{"_id":"x","a":1}"#),
        (root, r"{}"),
        (r#"{"additionalProperties":true}"#, r#"{"z":1}"#),
        (r#"{"properties":{"a":{}}}"#, r#"{"z":1}"#),
        // Only objects are constrained.
        (
            r#"{"properties":{"a":{"additionalProperties":false}}}"#,
            r#"{"a":[1]}"#,
        ),
    ])?;
    rejects(&[
        (root, r#"{"b":1}"#, "b", "additional property not allowed"),
        // Not exempt in nested objects.
        (
            r#"{"properties":{"a":{"additionalProperties":false}}}"#,
            r#"{"a":{"_id":1}}"#,
            "a._id",
            "additional property not allowed",
        ),
    ])
}

#[test]
fn items_over_arrays() -> anyhow::Result<()> {
    let schema = r#"{"properties":{"a":{"type":"array","items":{"type":"array",
        "items":{"type":"int64"}}}}}"#;
    accepts(&[
        (schema, r#"{"a":[]}"#),
        (schema, r#"{"a":[[],[1,2],[3]]}"#),
        // `items` applies only to arrays.
        (
            r#"{"properties":{"a":{"items":{"type":"int64"}}}}"#,
            r#"{"a":"x"}"#,
        ),
    ])?;
    rejects(&[
        (
            schema,
            r#"{"a":[[1],[2,"x"]]}"#,
            "a.1.1",
            "type does not match",
        ),
        (schema, r#"{"a":[1]}"#, "a.0", "type does not match"),
        (
            r#"{"properties":{"a":{"items":{"required":["k"]}}}}"#,
            r#"{"a":[{"k":1},{}]}"#,
            "a.1.k",
            "required field is missing",
        ),
    ])
}

#[test]
fn error_paths_use_numbers_for_array_indexes() -> anyhow::Result<()> {
    rejects(&[(
        r#"{"properties":{"a":{"properties":{"b":{"items":{"type":"string"}}}}}}"#,
        r#"{"a":{"b":["x","y",3]}}"#,
        "a.b.2",
        "type does not match",
    )])
}

#[test]
fn root_type_failure_has_an_empty_path() -> anyhow::Result<()> {
    // `validate` takes an object root, so a root-level failure is a root rule.
    rejects(&[(r#"{"type":["null"]}"#, r"{}", "", "type does not match")])
}

#[test]
fn check_schema_accepts_valid_schemas() -> anyhow::Result<()> {
    for schema in [
        r"{}",
        r#"{"type":"object"}"#,
        r#"{"type":["object"]}"#,
        r#"{"required":["a"],"additionalProperties":false,"properties":{"a":{"type":["string","null"],"items":{}}}}"#,
        r#"{"properties":{"a":{"properties":{"_id":{}}}}}"#,
        r#"{"properties":{"a":{"required":["_id"]}}}"#,
    ] {
        let got = schema_error(schema)?;
        ensure!(got.is_none(), "{schema}: {got:?}");
    }
    Ok(())
}

#[test]
fn check_schema_rejections() -> anyhow::Result<()> {
    let cases: &[(&str, &str, &str)] = &[
        (r#"{"bogus":1}"#, "bogus", "unknown keyword"),
        (
            r#"{"properties":{"a":{"minimum":1}}}"#,
            "properties.a.minimum",
            "unknown keyword",
        ),
        (r#"{"type":"text"}"#, "type", "unknown type name"),
        (r#"{"type":["object","text"]}"#, "type", "unknown type name"),
        (r#"{"type":1}"#, "type", "type names must be strings"),
        (r#"{"type":[1]}"#, "type", "type names must be strings"),
        (r#"{"type":[]}"#, "type", "type list is empty"),
        (
            r#"{"type":"string"}"#,
            "type",
            "root type must be \"object\"",
        ),
        (
            r#"{"type":["object","null"]}"#,
            "type",
            "root type must be \"object\"",
        ),
        (
            r#"{"required":"a"}"#,
            "required",
            "required must be an array of strings",
        ),
        (
            r#"{"required":[1]}"#,
            "required",
            "required must be an array of strings",
        ),
        (
            r#"{"required":["_id"]}"#,
            "required",
            "_id cannot be required",
        ),
        (
            r#"{"additionalProperties":"no"}"#,
            "additionalProperties",
            "additionalProperties must be a bool",
        ),
        (
            r#"{"properties":[]}"#,
            "properties",
            "properties must be an object of schemas",
        ),
        (
            r#"{"properties":{"a":1}}"#,
            "properties.a",
            "a property schema must be an object",
        ),
        (
            r#"{"properties":{"_id":{}}}"#,
            "properties._id",
            "_id cannot be in properties",
        ),
        (
            r#"{"items":true}"#,
            "items",
            "items must be a schema object",
        ),
        (
            r#"{"properties":{"a":{"items":{"type":"nope"}}}}"#,
            "properties.a.items.type",
            "unknown type name",
        ),
        (
            r#"{"properties":{"a":{"type":"string"},"b":{"type":"int"}}}"#,
            "properties.b.type",
            "unknown type name",
        ),
    ];
    for (schema, path, reason) in cases {
        let got = schema_error(schema)?;
        ensure!(
            got.as_ref().map(|(p, r)| (p.as_str(), *r)) == Some((*path, *reason)),
            "{schema}: {got:?}"
        );
    }
    Ok(())
}

// -------------------------------------------------------------- proptests

fn fail(e: impl std::fmt::Display) -> TestCaseError {
    TestCaseError::fail(format!("{e:#}"))
}

fn members() -> impl Strategy<Value = Vec<(String, Model)>> {
    prop::collection::btree_map(".{0,6}", model(), 0..6)
        .prop_map(|m| m.into_iter().collect::<Vec<_>>())
        .prop_shuffle()
}

fn doc_bytes(members: &[(String, Model)]) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    feed_members(&mut b, members)?;
    b.finish()?;
    // Sanity: the builder wrote what the model says.
    same_members(members, &DocumentRef::parse(&out)?.root())?;
    Ok(out)
}

const fn type_of(m: &Model) -> &'static str {
    match m {
        Model::Null => "null",
        Model::Bool(_) => "bool",
        Model::Int64(_) => "int64",
        Model::Float64(_) => "float64",
        Model::String(_) => "string",
        Model::Binary(_) => "binary",
        Model::Uuid(_) => "uuid",
        Model::Datetime(_) => "datetime",
        Model::Array(_) => "array",
        Model::Object(_) => "object",
    }
}

/// The strict schema of a value: every field typed and required, no extra
/// fields. Array items are only constrained to the types they hold.
fn derive(m: &Model) -> Json {
    match m {
        Model::Object(members) => derive_members(members),
        Model::Array(items) => {
            let mut types: Vec<&str> = items.iter().map(type_of).collect();
            types.sort_unstable();
            types.dedup();
            if types.is_empty() {
                json!({"type": "array"})
            } else {
                json!({"type": "array", "items": {"type": types}})
            }
        }
        leaf => json!({"type": type_of(leaf)}),
    }
}

fn derive_members(members: &[(String, Model)]) -> Json {
    let required: Vec<&str> = members.iter().map(|(k, _)| k.as_str()).collect();
    let properties: serde_json::Map<String, Json> = members
        .iter()
        .map(|(k, v)| (k.clone(), derive(v)))
        .collect();
    json!({
        "type": "object",
        "required": required,
        "properties": properties,
        "additionalProperties": false,
    })
}

fn run_validate(schema: &Json, doc: &[u8]) -> anyhow::Result<Result<(), CatalogError>> {
    let s = bytes(&schema.to_string())?;
    Ok(validate(
        DocumentRef::parse(&s)?.root(),
        DocumentRef::parse(doc)?.root(),
    ))
}

fn derived_schema_case(members: &[(String, Model)], pick: usize) -> anyhow::Result<()> {
    let doc = doc_bytes(members)?;
    let schema = derive_members(members);
    run_validate(&schema, &doc)?.context("derived schema rejected its document")?;
    // Same document with one field changed to a different type.
    if let Some(index) = pick.checked_rem(members.len()) {
        let mut changed = members.to_vec();
        let slot = changed.get_mut(index).context("index")?;
        slot.1 = if matches!(slot.1, Model::Null) {
            Model::Bool(true)
        } else {
            Model::Null
        };
        let result = run_validate(&schema, &doc_bytes(&changed)?)?;
        ensure!(
            matches!(result, Err(CatalogError::Validation { .. })),
            "changed field type was accepted"
        );
    }
    Ok(())
}

/// A schema-like JSON value, with wrong shapes mixed in.
fn schema_json() -> impl Strategy<Value = Json> {
    let value = prop_oneof![
        Just(json!("string")),
        Just(json!("object")),
        Just(json!("nope")),
        Just(json!(["null", "int64"])),
        Just(json!([])),
        Just(json!(true)),
        Just(json!(1)),
        Just(json!(["a", 1])),
        Just(json!({})),
    ];
    let keyword = prop::sample::select(vec![
        "type",
        "required",
        "properties",
        "additionalProperties",
        "items",
        "bogus",
        "a",
    ]);
    let leaf = prop::collection::btree_map(keyword.clone(), value, 0..4)
        .prop_map(|m| Json::Object(m.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()));
    leaf.prop_recursive(3, 24, 4, move |inner| {
        prop::collection::btree_map(keyword.clone(), inner, 0..4)
            .prop_map(|m| Json::Object(m.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()))
    })
}

proptest! {
    #[test]
    fn permissive_schemas_accept_every_document(m in members()) {
        let doc = doc_bytes(&m).map_err(fail)?;
        for schema in [json!({"additionalProperties": true}), json!({})] {
            let result = run_validate(&schema, &doc).map_err(fail)?;
            prop_assert!(result.is_ok());
        }
    }

    #[test]
    fn derived_schema_accepts_its_document_and_rejects_a_changed_type(
        m in members(),
        pick in any::<usize>(),
    ) {
        derived_schema_case(&m, pick).map_err(fail)?;
    }

    #[test]
    fn nothing_panics_on_random_pairs(schema in schema_json(), m in members()) {
        let doc = doc_bytes(&m).map_err(fail)?;
        let s = bytes(&schema.to_string()).map_err(fail)?;
        let root = DocumentRef::parse(&s).map_err(fail)?.root();
        let _ = check_schema(root);
        let _ = validate(root, DocumentRef::parse(&doc).map_err(fail)?.root());
    }
}
