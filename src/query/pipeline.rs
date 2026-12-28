//! Aggregation pipelines: validation into borrowed stage views (ADR 0016,
//! sections 2, 3 and 5).
//!
//! `Pipeline::new` checks every stage once and keeps views into the parsed
//! query document. The `Vec` holds views only, bounded by
//! `MAX_PIPELINE_STAGES`, so it is not the owned AST of ADR 0012.

use super::filter::Filter;
use super::path::FieldPath;
use super::projection::Projection;
use super::{MAX_GROUP_FIELDS, MAX_PIPELINE_STAGES, MAX_SORT_KEYS, QueryError};
use crate::document::{ArrayRef, ObjectRef, Value};

/// Sort direction of one key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Direction `1`.
    Asc,
    /// Direction `-1`.
    Desc,
}

/// A validated `$sort`, borrowed from the query document. The object form
/// (`{"a": -1}`) has one key; the array form (`[{"a": 1}, {"b": -1}]`) keeps
/// the key order that an object cannot (ADR 0008).
#[derive(Debug, Clone, Copy)]
pub struct SortSpec<'p> {
    object: Option<ObjectRef<'p>>,
    array: Option<ArrayRef<'p>>,
}

impl<'p> SortSpec<'p> {
    /// The sort keys in priority order.
    pub fn keys(&self) -> impl Iterator<Item = (FieldPath<'p>, Direction)> + use<'p> {
        let elements = self
            .array
            .into_iter()
            .flat_map(|a| a.iter())
            .filter_map(|v| match v {
                Value::Object(o) => Some(o),
                _ => None,
            });
        self.object
            .into_iter()
            .chain(elements)
            .flat_map(|o| o.iter())
            .filter_map(|(key, v)| {
                let dir = direction(v)?;
                Some((FieldPath::parse(key).ok()?, dir))
            })
    }
}

/// An expression: a field reference (`"$a.b"`) or a constant (ADR 0016, Q4).
#[derive(Debug, Clone, Copy)]
pub enum Expr<'p> {
    /// `"$path"`, resolved with `ObjectRef::get_path` (no array fan-out).
    Field(FieldPath<'p>),
    /// Any other value.
    Const(Value<'p>),
}

impl<'p> Expr<'p> {
    /// A string that starts with `$` is always a field reference.
    fn parse(v: Value<'p>) -> Result<Self, &'static str> {
        match v {
            Value::String(s) => s.strip_prefix('$').map_or(Ok(Self::Const(v)), |path| {
                FieldPath::parse(path).map(Self::Field)
            }),
            other => Ok(Self::Const(other)),
        }
    }
}

/// The accumulator of one `$group` output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccKind {
    /// `$sum`.
    Sum,
    /// `$avg`.
    Avg,
    /// `$min`.
    Min,
    /// `$max`.
    Max,
    /// `$count`.
    Count,
}

/// The `_id` of a `$group`.
#[derive(Debug, Clone, Copy)]
pub enum GroupId<'p> {
    /// One expression.
    Single(Expr<'p>),
    /// A one-level object of expressions; the keys are in stored order.
    Composite(ObjectRef<'p>),
}

/// A validated `$group`, borrowed from the query document. It keeps the
/// argument object and walks it lazily.
#[derive(Debug, Clone, Copy)]
pub struct GroupSpec<'p> {
    args: ObjectRef<'p>,
}

impl<'p> GroupSpec<'p> {
    /// The `_id` expression.
    #[must_use]
    pub fn id(&self) -> Option<GroupId<'p>> {
        match self.args.get("_id")? {
            Value::Object(o) => Some(GroupId::Composite(o)),
            v => Expr::parse(v).ok().map(GroupId::Single),
        }
    }

    /// The fields of a composite `_id`: `(name, expression)`.
    pub fn id_fields(id: ObjectRef<'p>) -> impl Iterator<Item = (&'p str, Expr<'p>)> + use<'p> {
        id.iter()
            .filter_map(|(k, v)| Some((k, Expr::parse(v).ok()?)))
    }

    /// The outputs, in stored key order: `(name, accumulator, argument)`.
    /// A `$count` accumulator has no argument.
    pub fn outputs(&self) -> impl Iterator<Item = (&'p str, AccKind, Option<Expr<'p>>)> + use<'p> {
        self.args
            .iter()
            .filter(|(k, _)| *k != "_id")
            .filter_map(|(k, v)| {
                let Value::Object(o) = v else { return None };
                let (acc, arg) = o.iter().next()?;
                let kind = acc_kind(acc)?;
                let expr = if kind == AccKind::Count {
                    None
                } else {
                    Some(Expr::parse(arg).ok()?)
                };
                Some((k, kind, expr))
            })
    }
}

fn acc_kind(name: &str) -> Option<AccKind> {
    match name {
        "$sum" => Some(AccKind::Sum),
        "$avg" => Some(AccKind::Avg),
        "$min" => Some(AccKind::Min),
        "$max" => Some(AccKind::Max),
        "$count" => Some(AccKind::Count),
        _ => None,
    }
}

/// A validated stage.
#[derive(Debug, Clone, Copy)]
pub enum Stage<'p> {
    /// `$match`.
    Match(Filter<'p>),
    /// `$project`.
    Project(Projection<'p>),
    /// `$skip`.
    Skip(u64),
    /// `$limit`.
    Limit(u64),
    /// `$sort`.
    Sort(SortSpec<'p>),
    /// `$count`, with the output field name.
    Count(&'p str),
    /// `$group`.
    Group(GroupSpec<'p>),
}

/// A validated pipeline: a bounded list of borrowed stage views.
#[derive(Debug, Clone)]
pub struct Pipeline<'p> {
    stages: Vec<Stage<'p>>,
}

const fn invalid(path: String, reason: &'static str) -> QueryError {
    QueryError::InvalidPipeline { path, reason }
}

const fn direction(v: Value<'_>) -> Option<Direction> {
    match v {
        Value::Int64(1) => Some(Direction::Asc),
        Value::Int64(-1) => Some(Direction::Desc),
        _ => None,
    }
}

impl<'p> Pipeline<'p> {
    /// Checks every stage of the `pipeline` array.
    ///
    /// # Errors
    /// `InvalidPipeline` with the stage location (for example `2.$sort.a`)
    /// for more than `MAX_PIPELINE_STAGES` stages, a stage that is not an
    /// object with exactly one key, an unknown or unsupported stage name, or a
    /// malformed argument. A bad `$match` or `$project` keeps its own
    /// `InvalidFilter` or `InvalidProjection` error.
    pub fn new(stages: ArrayRef<'p>) -> Result<Self, QueryError> {
        if stages.len() > MAX_PIPELINE_STAGES {
            return Err(invalid(String::new(), "too many stages"));
        }
        let mut out = Vec::with_capacity(stages.len());
        for (i, v) in stages.iter().enumerate() {
            out.push(stage(i, v)?);
        }
        Ok(Self { stages: out })
    }

    /// The validated stages, in order.
    #[must_use]
    pub fn stages(&self) -> &[Stage<'p>] {
        &self.stages
    }
}

fn stage(i: usize, v: Value<'_>) -> Result<Stage<'_>, QueryError> {
    let Value::Object(obj) = v else {
        return Err(invalid(i.to_string(), "a stage must be an object"));
    };
    if obj.len() != 1 {
        return Err(invalid(i.to_string(), "a stage needs exactly one key"));
    }
    let Some((name, arg)) = obj.iter().next() else {
        return Err(invalid(i.to_string(), "a stage needs exactly one key"));
    };
    let at = |reason| invalid(format!("{i}.{name}"), reason);
    match name {
        "$match" => match arg {
            Value::Object(o) => Ok(Stage::Match(Filter::new(o)?)),
            _ => Err(at("$match needs an object")),
        },
        "$project" => match arg {
            Value::Object(o) => Ok(Stage::Project(Projection::new(o)?)),
            _ => Err(at("$project needs an object")),
        },
        "$skip" => match arg {
            Value::Int64(n) => u64::try_from(n)
                .map(Stage::Skip)
                .map_err(|_| at("$skip must be >= 0")),
            _ => Err(at("$skip needs an int64")),
        },
        "$limit" => match arg {
            Value::Int64(n) => u64::try_from(n)
                .ok()
                .filter(|&n| n > 0)
                .map(Stage::Limit)
                .ok_or_else(|| at("$limit must be > 0")),
            _ => Err(at("$limit needs an int64")),
        },
        "$count" => match arg {
            Value::String("") => Err(at("$count name is empty")),
            Value::String(s) if s.starts_with('$') => Err(at("$count name starts with '$'")),
            Value::String(s) if s.contains('.') => Err(at("$count name contains '.'")),
            Value::String(s) => Ok(Stage::Count(s)),
            _ => Err(at("$count needs a string")),
        },
        "$sort" => sort(i, arg).map(Stage::Sort),
        "$group" => match arg {
            Value::Object(o) => group(i, o).map(Stage::Group),
            _ => Err(at("$group needs an object")),
        },
        _ => Err(at("unknown stage")),
    }
}

/// Checks one sort key object `{"path": 1 | -1}` and returns its path.
fn sort_key<'p>(i: usize, key: &'p str, v: Value<'_>) -> Result<FieldPath<'p>, QueryError> {
    let path =
        FieldPath::parse(key).map_err(|reason| invalid(format!("{i}.$sort.{key}"), reason))?;
    if direction(v).is_none() {
        return Err(invalid(
            format!("{i}.$sort.{key}"),
            "direction must be 1 or -1",
        ));
    }
    Ok(path)
}

/// Checks the `$group` argument (ADR 0016, Q4 and Q5).
fn group(i: usize, args: ObjectRef<'_>) -> Result<GroupSpec<'_>, QueryError> {
    let at = |reason| invalid(format!("{i}.$group"), reason);
    let Some(id) = args.get("_id") else {
        return Err(at("$group needs _id"));
    };
    if let Value::Object(o) = id {
        for (k, v) in &o {
            let here = |reason| invalid(format!("{i}.$group._id.{k}"), reason);
            if k.is_empty() || k.contains('.') || k.starts_with('$') {
                return Err(here("composite _id key is invalid"));
            }
            if matches!(v, Value::Object(_)) {
                return Err(here("composite _id cannot nest objects"));
            }
            Expr::parse(v).map_err(here)?;
        }
    } else {
        Expr::parse(id).map_err(|r| invalid(format!("{i}.$group._id"), r))?;
    }
    if args.len() > MAX_GROUP_FIELDS.saturating_add(1) {
        return Err(at("too many output fields"));
    }
    for (name, v) in &args {
        if name == "_id" {
            continue;
        }
        let here = |reason| invalid(format!("{i}.$group.{name}"), reason);
        if name.is_empty() || name.contains('.') || name.starts_with('$') {
            return Err(here("output name is invalid"));
        }
        let Value::Object(acc) = v else {
            return Err(here("an output must be an accumulator object"));
        };
        let Some((key, arg)) = acc.iter().next().filter(|_| acc.len() == 1) else {
            return Err(here("an accumulator needs exactly one key"));
        };
        let Some(kind) = acc_kind(key) else {
            return Err(here("unknown accumulator"));
        };
        if kind == AccKind::Count {
            if !matches!(arg, Value::Object(o) if o.is_empty()) {
                return Err(here("$count takes {}"));
            }
        } else {
            Expr::parse(arg).map_err(here)?;
        }
    }
    Ok(GroupSpec { args })
}

fn sort(i: usize, arg: Value<'_>) -> Result<SortSpec<'_>, QueryError> {
    let at = |reason| invalid(format!("{i}.$sort"), reason);
    match arg {
        Value::Object(o) => {
            if o.len() > 1 {
                return Err(at("several sort keys need the array form"));
            }
            let Some((key, v)) = o.iter().next() else {
                return Err(at("$sort needs at least one key"));
            };
            sort_key(i, key, v)?;
            Ok(SortSpec {
                object: Some(o),
                array: None,
            })
        }
        Value::Array(a) => {
            if a.is_empty() {
                return Err(at("$sort needs at least one key"));
            }
            if a.len() > MAX_SORT_KEYS {
                return Err(at("too many sort keys"));
            }
            for (n, el) in a.iter().enumerate() {
                let Value::Object(o) = el else {
                    return Err(invalid(
                        format!("{i}.$sort.{n}"),
                        "a sort key must be an object",
                    ));
                };
                let Some((key, v)) = o.iter().next().filter(|_| o.len() == 1) else {
                    return Err(invalid(
                        format!("{i}.$sort.{n}"),
                        "a sort key object needs exactly one key",
                    ));
                };
                sort_key(i, key, v)?;
            }
            // O(n^2) over at most MAX_SORT_KEYS keys.
            let key_at = |n: usize| match a.get(n) {
                Some(Value::Object(o)) => o.iter().next().map(|(k, _)| k),
                _ => None,
            };
            for n in 1..a.len() {
                let Some(key) = key_at(n) else { continue };
                if (0..n).any(|m| key_at(m) == Some(key)) {
                    return Err(invalid(format!("{i}.$sort.{key}"), "duplicate sort path"));
                }
            }
            Ok(SortSpec {
                object: None,
                array: Some(a),
            })
        }
        _ => Err(at("$sort needs an object or an array")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::DocumentRef;
    use crate::query::parse_pipeline;
    use anyhow::ensure;

    /// Parses and validates `text`, returning the stage count.
    fn check(text: &str) -> Result<usize, QueryError> {
        let mut buf = Vec::new();
        parse_pipeline(text, &mut buf)?;
        let doc = DocumentRef::parse(&buf)?;
        let Some(Value::Array(a)) = doc.root().get("pipeline") else {
            return Err(invalid(String::new(), "missing pipeline"));
        };
        Ok(Pipeline::new(a)?.stages().len())
    }

    #[test]
    fn valid_pipelines() -> anyhow::Result<()> {
        let cases = [
            ("[]", 0),
            (r#"[{"$match": {"a": 1}}]"#, 1),
            (r#"[{"$project": {"a": 1}}]"#, 1),
            (r#"[{"$skip": 0}, {"$limit": 5}]"#, 2),
            (r#"[{"$sort": {"a": -1}}]"#, 1),
            (r#"[{"$sort": [{"a": 1}, {"b": -1}]}]"#, 1),
            (r#"[{"$count": "n"}]"#, 1),
            (
                r#"[{"$match": {}}, {"$sort": {"a.b": 1}}, {"$skip": 1}, {"$limit": 2}, {"$project": {"a": 1}}, {"$count": "n"}]"#,
                6,
            ),
        ];
        for (text, n) in cases {
            let got = check(text).map_err(|e| anyhow::anyhow!("{text}: {e}"))?;
            ensure!(got == n, "{text}: got {got} stages, want {n}");
        }
        Ok(())
    }

    #[test]
    fn sort_keys_keep_order() -> anyhow::Result<()> {
        let mut buf = Vec::new();
        parse_pipeline(r#"[{"$sort": [{"z": 1}, {"a": -1}]}]"#, &mut buf)?;
        let doc = DocumentRef::parse(&buf)?;
        let Some(Value::Array(a)) = doc.root().get("pipeline") else {
            anyhow::bail!("no pipeline");
        };
        let p = Pipeline::new(a)?;
        let Some(Stage::Sort(s)) = p.stages().first() else {
            anyhow::bail!("no sort");
        };
        let keys: Vec<(String, Direction)> = s
            .keys()
            .map(|(p, d)| (p.segments().collect::<Vec<_>>().join("."), d))
            .collect();
        ensure!(
            keys == [
                ("z".to_owned(), Direction::Asc),
                ("a".to_owned(), Direction::Desc)
            ],
            "{keys:?}"
        );
        Ok(())
    }

    fn expect_invalid(text: &str, want_path: &str, want_reason: &str) -> anyhow::Result<()> {
        match check(text) {
            Err(QueryError::InvalidPipeline { path, reason }) => {
                ensure!(
                    path == want_path && reason == want_reason,
                    "{text}: got ({path}, {reason}), want ({want_path}, {want_reason})"
                );
                Ok(())
            }
            other => anyhow::bail!("{text}: expected InvalidPipeline, got {other:?}"),
        }
    }

    #[test]
    fn invalid_pipelines() -> anyhow::Result<()> {
        let cases: [(&str, &str, &str); 23] = [
            (r#"{"$match": {}}"#, "", "a pipeline must be an array"),
            ("5", "", "a pipeline must be an array"),
            ("[1]", "0", "a stage must be an object"),
            ("[{}]", "0", "a stage needs exactly one key"),
            (
                r#"[{"$skip": 1, "$limit": 1}]"#,
                "0",
                "a stage needs exactly one key",
            ),
            (r#"[{"$nope": 1}]"#, "0.$nope", "unknown stage"),
            (r#"[{"$skip": -1}]"#, "0.$skip", "$skip must be >= 0"),
            (r#"[{"$skip": 1.5}]"#, "0.$skip", "$skip needs an int64"),
            (r#"[{"$limit": 0}]"#, "0.$limit", "$limit must be > 0"),
            (r#"[{"$limit": "x"}]"#, "0.$limit", "$limit needs an int64"),
            (r#"[{"$count": ""}]"#, "0.$count", "$count name is empty"),
            (
                r#"[{"$count": "$n"}]"#,
                "0.$count",
                "$count name starts with '$'",
            ),
            (
                r#"[{"$count": "a.b"}]"#,
                "0.$count",
                "$count name contains '.'",
            ),
            (r#"[{"$count": 1}]"#, "0.$count", "$count needs a string"),
            (
                r#"[{"$sort": {"a": 1, "b": 1}}]"#,
                "0.$sort",
                "several sort keys need the array form",
            ),
            (
                r#"[{"$sort": {}}]"#,
                "0.$sort",
                "$sort needs at least one key",
            ),
            (
                r#"[{"$sort": []}]"#,
                "0.$sort",
                "$sort needs at least one key",
            ),
            (
                r#"[{"$sort": 1}]"#,
                "0.$sort",
                "$sort needs an object or an array",
            ),
            (
                r#"[{"$sort": {"a": 2}}]"#,
                "0.$sort.a",
                "direction must be 1 or -1",
            ),
            (
                r#"[{"$sort": [{"a": 1}, {"b": 2}]}]"#,
                "0.$sort.b",
                "direction must be 1 or -1",
            ),
            (
                r#"[{"$sort": [{"a": 1}, {"a": -1}]}]"#,
                "0.$sort.a",
                "duplicate sort path",
            ),
            (
                r#"[{"$sort": [{"a": 1, "b": 1}]}]"#,
                "0.$sort.0",
                "a sort key object needs exactly one key",
            ),
            (
                r#"[{"$sort": {"$a": 1}}]"#,
                "0.$sort.$a",
                "path segment starts with '$'",
            ),
        ];
        for (text, path, reason) in cases {
            expect_invalid(text, path, reason)?;
        }
        Ok(())
    }

    #[test]
    fn valid_groups() -> anyhow::Result<()> {
        for text in [
            r#"[{"$group": {"_id": null}}]"#,
            r#"[{"$group": {"_id": 5}}]"#,
            r#"[{"$group": {"_id": "k"}}]"#,
            r#"[{"$group": {"_id": "$a.b", "n": {"$count": {}}}}]"#,
            r#"[{"$group": {"_id": {"x": "$a", "y": 1}, "t": {"$sum": 1}, "m": {"$min": "$b"}, "M": {"$max": "$b"}, "v": {"$avg": "$c"}}}]"#,
        ] {
            check(text).map_err(|e| anyhow::anyhow!("{text}: {e}"))?;
        }
        Ok(())
    }

    #[test]
    fn group_accessors() -> anyhow::Result<()> {
        let mut buf = Vec::new();
        parse_pipeline(
            r#"[{"$group": {"_id": {"x": "$a"}, "t": {"$sum": 1}, "c": {"$count": {}}}}]"#,
            &mut buf,
        )?;
        let doc = DocumentRef::parse(&buf)?;
        let Some(Value::Array(a)) = doc.root().get("pipeline") else {
            anyhow::bail!("no pipeline");
        };
        let p = Pipeline::new(a)?;
        let Some(Stage::Group(g)) = p.stages().first() else {
            anyhow::bail!("no group");
        };
        let Some(GroupId::Composite(id)) = g.id() else {
            anyhow::bail!("no composite id");
        };
        ensure!(GroupSpec::id_fields(id).count() == 1, "id fields");
        let outs: Vec<_> = g.outputs().map(|(n, k, e)| (n, k, e.is_some())).collect();
        ensure!(
            outs == [("c", AccKind::Count, false), ("t", AccKind::Sum, true)],
            "{outs:?}"
        );
        Ok(())
    }

    #[test]
    fn invalid_groups() -> anyhow::Result<()> {
        let cases: [(&str, &str, &str); 14] = [
            (r#"[{"$group": 1}]"#, "0.$group", "$group needs an object"),
            (r#"[{"$group": {}}]"#, "0.$group", "$group needs _id"),
            (
                r#"[{"$group": {"_id": null, "a.b": {"$sum": 1}}}]"#,
                "0.$group.a.b",
                "output name is invalid",
            ),
            (
                r#"[{"$group": {"_id": null, "$a": {"$sum": 1}}}]"#,
                "0.$group.$a",
                "output name is invalid",
            ),
            (
                r#"[{"$group": {"_id": null, "t": 1}}]"#,
                "0.$group.t",
                "an output must be an accumulator object",
            ),
            (
                r#"[{"$group": {"_id": null, "t": {"$sum": 1, "$avg": 1}}}]"#,
                "0.$group.t",
                "an accumulator needs exactly one key",
            ),
            (
                r#"[{"$group": {"_id": null, "t": {"$nope": 1}}}]"#,
                "0.$group.t",
                "unknown accumulator",
            ),
            (
                r#"[{"$group": {"_id": null, "t": {"$count": 1}}}]"#,
                "0.$group.t",
                "$count takes {}",
            ),
            (
                r#"[{"$group": {"_id": null, "t": {"$count": {"a": 1}}}}]"#,
                "0.$group.t",
                "$count takes {}",
            ),
            (
                r#"[{"$group": {"_id": null, "t": {"$sum": "$a..b"}}}]"#,
                "0.$group.t",
                "empty path segment",
            ),
            (
                r#"[{"$group": {"_id": "$"}}]"#,
                "0.$group._id",
                "empty path segment",
            ),
            (
                r#"[{"$group": {"_id": {"c": {"d": 1}}}}]"#,
                "0.$group._id.c",
                "composite _id cannot nest objects",
            ),
            (
                r#"[{"$group": {"_id": {"c.d": 1}}}]"#,
                "0.$group._id.c.d",
                "composite _id key is invalid",
            ),
            (
                r#"[{"$group": {"_id": {"$c": 1}}}]"#,
                "0.$group._id.$c",
                "composite _id key is invalid",
            ),
        ];
        for (text, path, reason) in cases {
            expect_invalid(text, path, reason)?;
        }
        Ok(())
    }

    #[test]
    fn group_output_limit() -> anyhow::Result<()> {
        let make = |n: usize| {
            let outs: Vec<String> = (0..n)
                .map(|i| format!(r#""f{i}": {{"$sum": 1}}"#))
                .collect();
            format!(r#"[{{"$group": {{"_id": null, {}}}}}]"#, outs.join(", "))
        };
        check(&make(MAX_GROUP_FIELDS))?;
        expect_invalid(
            &make(MAX_GROUP_FIELDS + 1),
            "0.$group",
            "too many output fields",
        )
    }

    #[test]
    fn limits() -> anyhow::Result<()> {
        let stages = |n: usize| format!("[{}]", vec![r#"{"$skip": 1}"#; n].join(","));
        ensure!(check(&stages(MAX_PIPELINE_STAGES))? == MAX_PIPELINE_STAGES);
        expect_invalid(
            &stages(MAX_PIPELINE_STAGES.saturating_add(1)),
            "",
            "too many stages",
        )?;
        let sort = |n: usize| {
            let keys: Vec<String> = (0..n).map(|k| format!(r#"{{"f{k}": 1}}"#)).collect();
            format!(r#"[{{"$sort": [{}]}}]"#, keys.join(","))
        };
        ensure!(check(&sort(MAX_SORT_KEYS))? == 1);
        expect_invalid(
            &sort(MAX_SORT_KEYS.saturating_add(1)),
            "0.$sort",
            "too many sort keys",
        )?;
        Ok(())
    }

    #[test]
    fn nested_errors_keep_their_kind() -> anyhow::Result<()> {
        ensure!(matches!(
            check(r#"[{"$match": {"a": {"$nope": 1}}}]"#),
            Err(QueryError::InvalidFilter { .. })
        ));
        ensure!(matches!(
            check(r#"[{"$project": {"a": 2}}]"#),
            Err(QueryError::InvalidProjection { .. })
        ));
        expect_invalid(r#"[{"$match": 1}]"#, "0.$match", "$match needs an object")?;
        expect_invalid(
            r#"[{"$project": 1}]"#,
            "0.$project",
            "$project needs an object",
        )?;
        Ok(())
    }

    #[test]
    fn malformed_json_is_a_document_error() {
        assert!(matches!(check("[{"), Err(QueryError::Document(_))));
    }
}
