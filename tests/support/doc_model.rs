//! A small document model shared by the document tests: a strategy for
//! random trees, a feeder into `DocumentBuilder` and an exact comparison
//! against a parsed document.
//!
//! Included with `#[path = "support/doc_model.rs"] mod doc_model;`. Every
//! binary that includes it must use all of it, or `dead_code` fires.

use anyhow::{Context, ensure};
use ceiba::document::{DocumentBuilder, DocumentError, ObjectRef, Uuid, Value};
use proptest::prelude::*;

#[derive(Debug, Clone)]
pub enum Model {
    Null,
    Bool(bool),
    Int64(i64),
    Float64(u64), // bits, so NaN payloads survive
    String(String),
    Binary(Vec<u8>),
    Uuid([u8; 16]),
    Datetime(i64),
    Array(Vec<Self>),
    /// Unique keys, in the (shuffled) order they are fed to the builder.
    Object(Vec<(String, Self)>),
}

pub fn model() -> impl Strategy<Value = Model> {
    let leaf = prop_oneof![
        Just(Model::Null),
        any::<bool>().prop_map(Model::Bool),
        any::<i64>().prop_map(Model::Int64),
        any::<u64>().prop_map(Model::Float64),
        ".{0,12}".prop_map(Model::String),
        prop::collection::vec(any::<u8>(), 0..16).prop_map(Model::Binary),
        any::<[u8; 16]>().prop_map(Model::Uuid),
        any::<i64>().prop_map(Model::Datetime),
    ];
    leaf.prop_recursive(4, 48, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Model::Array),
            prop::collection::btree_map(".{0,6}", inner, 0..6)
                .prop_map(|m| m.into_iter().collect::<Vec<_>>())
                .prop_shuffle()
                .prop_map(Model::Object),
        ]
    })
}

pub fn feed(b: &mut DocumentBuilder<'_>, m: &Model) -> Result<(), DocumentError> {
    match m {
        Model::Null => b.null(),
        Model::Bool(v) => b.bool(*v),
        Model::Int64(v) => b.int64(*v),
        Model::Float64(bits) => b.float64(f64::from_bits(*bits)),
        Model::String(s) => b.string(s),
        Model::Binary(v) => b.binary(v),
        Model::Uuid(u) => b.uuid(Uuid::from_bytes(*u)),
        Model::Datetime(v) => b.datetime(*v),
        Model::Array(items) => {
            b.begin_array()?;
            for i in items {
                feed(b, i)?;
            }
            b.end()
        }
        Model::Object(members) => {
            b.begin_object()?;
            feed_members(b, members)?;
            b.end()
        }
    }
}

pub fn feed_members(
    b: &mut DocumentBuilder<'_>,
    members: &[(String, Model)],
) -> Result<(), DocumentError> {
    for (k, v) in members {
        b.key(k)?;
        feed(b, v)?;
    }
    Ok(())
}

pub fn same(m: &Model, v: Value<'_>) -> anyhow::Result<()> {
    match (m, v) {
        (Model::Null, Value::Null) => {}
        (Model::Bool(a), Value::Bool(b)) => ensure!(*a == b),
        (Model::Int64(a), Value::Int64(b)) | (Model::Datetime(a), Value::Datetime(b)) => {
            ensure!(*a == b);
        }
        (Model::Float64(a), Value::Float64(b)) => ensure!(*a == b.to_bits()),
        (Model::String(a), Value::String(b)) => ensure!(a == b),
        (Model::Binary(a), Value::Binary(b)) => ensure!(a.as_slice() == b),
        (Model::Uuid(a), Value::Uuid(b)) => ensure!(a == b.as_bytes()),
        (Model::Array(items), Value::Array(arr)) => {
            ensure!(items.len() == arr.len());
            for (i, item) in items.iter().enumerate() {
                same(item, arr.get(i).context("missing element")?)?;
            }
        }
        (Model::Object(members), Value::Object(obj)) => same_members(members, &obj)?,
        _ => anyhow::bail!("type mismatch: {m:?}"),
    }
    Ok(())
}

pub fn same_members(members: &[(String, Model)], obj: &ObjectRef<'_>) -> anyhow::Result<()> {
    ensure!(members.len() == obj.len());
    for (k, v) in members {
        same(v, obj.get(k).context("missing key")?)?;
    }
    Ok(())
}
