//! Validation schemas (ADR 0011): a small, strict subset of JSON Schema.
//!
//! A schema is a document object. [`check_schema`] checks its shape once, at
//! model creation. [`validate`] walks the schema and a document together on
//! every insert and replace. Nothing is compiled and nothing is allocated on
//! success.
//!
//! The location of a problem is tracked as a [`Trail`]: a linked list of
//! segments that lives on the call stack and borrows the keys from the schema
//! or the document. The path `String` is built from it only when an error is
//! returned.
//!
//! Recursion depth: a schema or a document is a parsed [`ObjectRef`], so its
//! nesting is at most `MAX_DEPTH` (100). The recursion is bounded by that.

use crate::catalog::error::CatalogError;
use crate::document::{ObjectRef, TYPE_NAMES, Value};

/// One step of a path.
#[derive(Debug, Clone, Copy)]
enum Segment<'a> {
    Key(&'a str),
    Index(usize),
}

/// The path from the root to the value being checked, as a stack-allocated
/// linked list (the root has no trail).
#[derive(Debug, Clone, Copy)]
struct Trail<'t, 'a> {
    parent: Option<&'t Self>,
    segment: Segment<'a>,
}

/// Dotted text of a trail, from the root down.
fn render(trail: Option<&Trail<'_, '_>>, out: &mut String) {
    if let Some(t) = trail {
        render(t.parent, out);
        if !out.is_empty() {
            out.push('.');
        }
        match t.segment {
            Segment::Key(k) => out.push_str(k),
            Segment::Index(i) => out.push_str(&i.to_string()),
        }
    }
}

fn path_of(trail: Option<&Trail<'_, '_>>) -> String {
    let mut out = String::new();
    render(trail, &mut out);
    out
}

fn bad_schema(trail: Option<&Trail<'_, '_>>, key: &str, reason: &'static str) -> CatalogError {
    CatalogError::InvalidSchema {
        path: path_of(Some(&Trail {
            parent: trail,
            segment: Segment::Key(key),
        })),
        reason,
    }
}

fn rejected(trail: Option<&Trail<'_, '_>>, rule: &'static str) -> CatalogError {
    CatalogError::Validation {
        path: path_of(trail),
        rule,
    }
}

// ------------------------------------------------------------ check_schema

/// Checks the shape of a schema (ADR 0011, "Checks at model creation").
///
/// # Errors
///
/// [`CatalogError::InvalidSchema`] for an unknown keyword or type name, a
/// keyword value of the wrong shape, a root `type` other than `"object"`, or
/// `_id` in the root `properties` or `required`.
pub fn check_schema(schema: ObjectRef<'_>) -> Result<(), CatalogError> {
    check_node(schema, None, true)
}

fn check_node(
    schema: ObjectRef<'_>,
    trail: Option<&Trail<'_, '_>>,
    root: bool,
) -> Result<(), CatalogError> {
    for (keyword, value) in &schema {
        match keyword {
            "type" => check_type(value, trail, root)?,
            "required" => check_required(value, trail, root)?,
            "properties" => check_properties(value, trail, root)?,
            "additionalProperties" => {
                if !matches!(value, Value::Bool(_)) {
                    return Err(bad_schema(
                        trail,
                        keyword,
                        "additionalProperties must be a bool",
                    ));
                }
            }
            "items" => {
                let Value::Object(sub) = value else {
                    return Err(bad_schema(trail, keyword, "items must be a schema object"));
                };
                let here = Trail {
                    parent: trail,
                    segment: Segment::Key(keyword),
                };
                check_node(sub, Some(&here), false)?;
            }
            _ => return Err(bad_schema(trail, keyword, "unknown keyword")),
        }
    }

    Ok(())
}

/// A known type name, or an error at `type`.
fn check_type_name(
    value: Value<'_>,
    trail: Option<&Trail<'_, '_>>,
    root: bool,
) -> Result<(), CatalogError> {
    let Value::String(name) = value else {
        return Err(bad_schema(trail, "type", "type names must be strings"));
    };
    if !TYPE_NAMES.contains(&name) {
        return Err(bad_schema(trail, "type", "unknown type name"));
    }
    if root && name != "object" {
        return Err(bad_schema(trail, "type", "root type must be \"object\""));
    }

    Ok(())
}

fn check_type(
    value: Value<'_>,
    trail: Option<&Trail<'_, '_>>,
    root: bool,
) -> Result<(), CatalogError> {
    match value {
        Value::Array(names) => {
            if names.is_empty() {
                return Err(bad_schema(trail, "type", "type list is empty"));
            }
            for name in &names {
                check_type_name(name, trail, root)?;
            }
            Ok(())
        }
        single => check_type_name(single, trail, root),
    }
}

fn check_required(
    value: Value<'_>,
    trail: Option<&Trail<'_, '_>>,
    root: bool,
) -> Result<(), CatalogError> {
    let Value::Array(names) = value else {
        return Err(bad_schema(
            trail,
            "required",
            "required must be an array of strings",
        ));
    };
    for name in &names {
        let Value::String(name) = name else {
            return Err(bad_schema(
                trail,
                "required",
                "required must be an array of strings",
            ));
        };
        if root && name == "_id" {
            return Err(bad_schema(trail, "required", "_id cannot be required"));
        }
    }

    Ok(())
}

fn check_properties(
    value: Value<'_>,
    trail: Option<&Trail<'_, '_>>,
    root: bool,
) -> Result<(), CatalogError> {
    let Value::Object(props) = value else {
        return Err(bad_schema(
            trail,
            "properties",
            "properties must be an object of schemas",
        ));
    };
    let here = Trail {
        parent: trail,
        segment: Segment::Key("properties"),
    };
    for (name, sub) in &props {
        if root && name == "_id" {
            return Err(bad_schema(Some(&here), name, "_id cannot be in properties"));
        }
        let Value::Object(sub) = sub else {
            return Err(bad_schema(
                Some(&here),
                name,
                "a property schema must be an object",
            ));
        };
        let child = Trail {
            parent: Some(&here),
            segment: Segment::Key(name),
        };
        check_node(sub, Some(&child), false)?;
    }

    Ok(())
}

// ---------------------------------------------------------------- validate

/// Checks that the document root `doc` matches `schema` (ADR 0011,
/// "Semantics"). `schema` must have passed [`check_schema`]; a keyword with a
/// wrong shape is ignored here.
///
/// # Errors
///
/// [`CatalogError::Validation`] with the path of the first field that breaks
/// a rule (empty for the root) and the rule.
pub fn validate(schema: ObjectRef<'_>, doc: ObjectRef<'_>) -> Result<(), CatalogError> {
    validate_value(schema, Value::Object(doc), None, true)
}

fn validate_value(
    schema: ObjectRef<'_>,
    value: Value<'_>,
    trail: Option<&Trail<'_, '_>>,
    root: bool,
) -> Result<(), CatalogError> {
    if let Some(types) = schema.get("type") {
        let ok = match types {
            Value::String(name) => name == value.type_name(),
            Value::Array(names) => names
                .iter()
                .any(|n| matches!(n, Value::String(name) if name == value.type_name())),
            _ => true,
        };
        if !ok {
            return Err(rejected(trail, "type does not match"));
        }
    }

    match value {
        Value::Object(obj) => validate_object(schema, obj, trail, root),
        Value::Array(items) => {
            if let Some(Value::Object(sub)) = schema.get("items") {
                for (index, item) in items.iter().enumerate() {
                    let here = Trail {
                        parent: trail,
                        segment: Segment::Index(index),
                    };
                    validate_value(sub, item, Some(&here), false)?;
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_object(
    schema: ObjectRef<'_>,
    obj: ObjectRef<'_>,
    trail: Option<&Trail<'_, '_>>,
    root: bool,
) -> Result<(), CatalogError> {
    if let Some(Value::Array(required)) = schema.get("required") {
        for name in &required {
            if let Value::String(name) = name
                && obj.get(name).is_none()
            {
                let here = Trail {
                    parent: trail,
                    segment: Segment::Key(name),
                };
                return Err(rejected(Some(&here), "required field is missing"));
            }
        }
    }

    let props = match schema.get("properties") {
        Some(Value::Object(props)) => Some(props),
        _ => None,
    };
    if let Some(props) = props {
        for (name, sub) in &props {
            if let (Value::Object(sub), Some(field)) = (sub, obj.get(name)) {
                let here = Trail {
                    parent: trail,
                    segment: Segment::Key(name),
                };
                validate_value(sub, field, Some(&here), false)?;
            }
        }
    }

    if matches!(schema.get("additionalProperties"), Some(Value::Bool(false))) {
        for (name, _) in &obj {
            let listed = props.is_some_and(|p| p.get(name).is_some());
            if !listed && (!root || name != "_id") {
                let here = Trail {
                    parent: trail,
                    segment: Segment::Key(name),
                };
                return Err(rejected(Some(&here), "additional property not allowed"));
            }
        }
    }

    Ok(())
}
