//! Tests for `document::json` (phase 5, step 4): escapes, surrogates, int vs
//! float, depth, trailing garbage, output golden and proptests.

use std::fmt::Write as _;

use anyhow::{Context, bail, ensure};
use ceiba::document::json::{self, JsonMode};
use ceiba::document::{
    DocumentBuilder, DocumentError, DocumentRef, MAX_DEPTH, MAX_DOCUMENT_SIZE, Uuid, Value,
};
use proptest::prelude::*;
use serde_json::error::Category;

#[path = "support/doc_model.rs"]
mod doc_model;

use doc_model::{Model, feed, feed_members, model, same, same_members};

fn fail(e: impl std::fmt::Display) -> TestCaseError {
    TestCaseError::fail(e.to_string())
}

fn build(input: &str) -> Result<Vec<u8>, DocumentError> {
    let mut out = Vec::new();
    json::parse(input, &mut out)?;
    Ok(out)
}

/// The error of `input`, which must be a `Json` error.
fn json_err(input: &str) -> anyhow::Result<serde_json::Error> {
    match build(input) {
        Err(DocumentError::Json(e)) => Ok(e),
        other => bail!("{input:?}: expected a Json error, got {other:?}"),
    }
}

/// `input` must fail with a `Json` error of `category` whose text contains
/// `needle`.
fn expect_json(input: &str, category: Category, needle: &str) -> anyhow::Result<()> {
    let e = json_err(input)?;
    ensure!(
        e.classify() == category && e.to_string().contains(needle),
        "{input:?}: {:?} {e}",
        e.classify()
    );
    Ok(())
}

fn rejects(inputs: &[&str]) -> anyhow::Result<()> {
    for input in inputs {
        json_err(input)?;
    }
    Ok(())
}

/// Parses `{"k": <value>}` and runs `check` on the value of `k`.
fn with_value<T>(
    value_json: &str,
    check: impl FnOnce(Value<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let bytes = build(&format!("{{\"k\":{value_json}}}"))?;
    let doc = DocumentRef::parse(&bytes)?;
    check(doc.root().get("k").context("missing k")?)
}

fn string_of(value_json: &str) -> anyhow::Result<String> {
    with_value(value_json, |v| match v {
        Value::String(s) => Ok(s.to_owned()),
        other => bail!("not a string: {other:?}"),
    })
}

// ---- strings ----

#[test]
fn simple_escapes() -> anyhow::Result<()> {
    ensure!(string_of(r#""\" \\ \/ \b \f \n \r \t""#)? == "\" \\ / \u{8} \u{c} \n \r \t");
    ensure!(string_of(r#""é""#)? == "é");
    ensure!(string_of(r#""éA""#)? == "éA");
    ensure!(string_of("\"é😀\"")? == "é😀");
    ensure!(string_of(r#""a\u0000b""#)? == "a\0b");
    ensure!(string_of(r#""""#)?.is_empty());
    Ok(())
}

#[test]
fn escaped_and_nul_keys() -> anyhow::Result<()> {
    let bytes = build(r#"{"ab":1,"\u0000":2}"#)?;
    let doc = DocumentRef::parse(&bytes)?;
    ensure!(matches!(doc.root().get("ab"), Some(Value::Int64(1))));
    ensure!(matches!(doc.root().get("\0"), Some(Value::Int64(2))));
    Ok(())
}

#[test]
fn bad_escapes_and_controls() -> anyhow::Result<()> {
    rejects(&[
        r#"{"k":"\x"}"#,
        r#"{"k":"\u12"}"#,
        r#"{"k":"\u+123"}"#,
        r#"{"k":"\u12g4"}"#,
        "{\"k\":\"a\u{1}b\"}",
        "{\"k\":\"a\tb\"}",
        "{\"k\":\"a\nb\"}",
        "{\"\t\":1}",
        r#"{"k":"abc"#,
        r#"{"k":"abc\"#,
    ])
}

#[test]
fn surrogates() -> anyhow::Result<()> {
    ensure!(string_of(r#""😀""#)? == "😀");
    ensure!(string_of(r#""𐀀""#)? == "\u{10000}");
    ensure!(string_of(r#""􏿿""#)? == "\u{10FFFF}");
    for bad in [
        r#""\ud83d""#,
        r#""\ude00""#,
        r#""\ud83dx""#,
        r#""\ud83d\n""#,
        r#""\ud83dA""#,
        r#""\ud83dA""#,
        r#""\ude00\ud83d""#,
        r#""\ud83d\ud83d""#,
    ] {
        let e = json_err(&format!("{{\"k\":{bad}}}"))?;
        let text = e.to_string();
        ensure!(
            e.classify() == Category::Syntax && text.contains("hex escape"),
            "{bad}: {text}"
        );
    }
    Ok(())
}

// ---- numbers ----

#[test]
fn int_vs_float() -> anyhow::Result<()> {
    ensure!(with_value("1", |v| Ok(matches!(v, Value::Int64(1))))?);
    for f in ["1.0", "1e2", "1E+2", "1e-2", "0.5", "-1.5e3"] {
        ensure!(
            with_value(f, |v| Ok(matches!(v, Value::Float64(_))))?,
            "{f}"
        );
    }
    ensure!(with_value("1e2", |v| Ok(
        matches!(v, Value::Float64(x) if x.to_bits() == 100f64.to_bits())
    ))?);
    // serde_json reports `-0` as a float, so it keeps its sign.
    ensure!(with_value("-0", |v| Ok(
        matches!(v, Value::Float64(x) if x.to_bits() == (-0.0f64).to_bits())
    ))?);
    ensure!(with_value("-0.0", |v| Ok(
        matches!(v, Value::Float64(x) if x.to_bits() == (-0.0f64).to_bits())
    ))?);
    ensure!(with_value("9223372036854775807", |v| Ok(matches!(
        v,
        Value::Int64(i64::MAX)
    )))?);
    ensure!(with_value("-9223372036854775808", |v| Ok(matches!(
        v,
        Value::Int64(i64::MIN)
    )))?);
    // Beyond i64: lossy f64.
    ensure!(with_value("9223372036854775808", |v| Ok(
        matches!(v, Value::Float64(x) if x.to_bits() == 9.223_372_036_854_776e18_f64.to_bits())
    ))?);
    // Beyond i64 but inside u64, and just past u64: both lossy f64.
    let want = 1.844_674_407_370_955_2e19_f64.to_bits();
    for n in ["18446744073709551615", "18446744073709551616"] {
        ensure!(
            with_value(n, |v| Ok(
                matches!(v, Value::Float64(x) if x.to_bits() == want)
            ))?,
            "{n}"
        );
    }
    // Underflow goes to a signed zero.
    ensure!(with_value("1e-400", |v| Ok(
        matches!(v, Value::Float64(x) if x.to_bits() == 0.0f64.to_bits())
    ))?);
    ensure!(with_value("-1e-400", |v| Ok(
        matches!(v, Value::Float64(x) if x.to_bits() == (-0.0f64).to_bits())
    ))?);
    Ok(())
}

#[test]
fn bad_numbers() -> anyhow::Result<()> {
    for n in [
        "01",
        "+1",
        ".5",
        "1.",
        "1e",
        "1e+",
        "-",
        "-a",
        "NaN",
        "Infinity",
        "-Infinity",
        "0x10",
    ] {
        json_err(&format!("{{\"k\":{n}}}"))?;
    }
    let long_int = "9".repeat(400);
    for n in ["1e400", "-1e400", long_int.as_str()] {
        let e = json_err(&format!("{{\"k\":{n}}}"))?;
        ensure!(
            e.classify() == Category::Syntax
                && e.line() == 1
                && e.to_string().contains("number out of range"),
            "{n}: {e}"
        );
    }
    Ok(())
}

// ---- structure ----

#[test]
fn depth() -> anyhow::Result<()> {
    let nested = |n: usize| format!("{{\"a\":{}{}}}", "[".repeat(n), "]".repeat(n));
    let ok = build(&nested(MAX_DEPTH.saturating_sub(1)))?;
    DocumentRef::parse(&ok)?;
    ensure!(matches!(
        build(&nested(MAX_DEPTH)),
        Err(DocumentError::TooDeep)
    ));
    let hostile = format!("{{\"a\":{}", "[".repeat(1_000_000));
    ensure!(matches!(build(&hostile), Err(DocumentError::TooDeep)));
    let hostile = "{\"a\":".repeat(1_000_000);
    ensure!(matches!(build(&hostile), Err(DocumentError::TooDeep)));
    Ok(())
}

#[test]
fn top_level_and_trailing() -> anyhow::Result<()> {
    ensure!(DocumentRef::parse(&build("{}")?)?.root().is_empty());
    let bytes = build(" \t\r\n{ \"a\" : [ 1 , 2 ] , \"b\" : { } }\n ")?;
    ensure!(DocumentRef::parse(&bytes)?.root().len() == 2);
    for (input, category, needle) in [
        ("{} x", Category::Syntax, "trailing characters"),
        ("{}{}", Category::Syntax, "trailing characters"),
        ("[1]", Category::Data, "expected a JSON object"),
        ("1", Category::Data, "expected a JSON object"),
        ("\"x\"", Category::Data, "expected a JSON object"),
        ("", Category::Eof, "EOF"),
        ("   ", Category::Eof, "EOF"),
        ("{", Category::Eof, "EOF"),
        ("\u{feff}{}", Category::Syntax, "expected value"),
    ] {
        expect_json(input, category, needle)?;
    }
    rejects(&[
        r#"{"a":1,}"#,
        r#"{"a":[1,]}"#,
        r#"{"a":[,1]}"#,
        r#"{"a" 1}"#,
        "{ a:1}",
        "{ 1:1}",
        r#"{"a":tru}"#,
        r#"{"a":truex}"#,
        r#"{"a":1 "b":2}"#,
        r#"{"a":[1 2]}"#,
        r#"{"a"}"#,
        r#"{"a":}"#,
        r"{,}",
        r#"{"a":'x'}"#,
        r#"{"a":nul}"#,
        r#"{"a":[}"#,
        r#"{"a":{]}"#,
    ])?;
    // Literals.
    let bytes = build(r#"{"t":true,"f":false,"n":null}"#)?;
    let root = DocumentRef::parse(&bytes)?.root();
    ensure!(matches!(root.get("t"), Some(Value::Bool(true))));
    ensure!(matches!(root.get("f"), Some(Value::Bool(false))));
    ensure!(matches!(root.get("n"), Some(Value::Null)));
    Ok(())
}

#[test]
fn error_positions() -> anyhow::Result<()> {
    for (input, line, column, category) in [
        (r#"{"a":01}"#, 1, 7, Category::Syntax),
        (r#"{"a" 1}"#, 1, 6, Category::Syntax),
        ("{ a:1}", 1, 3, Category::Syntax),
        (r#"{"a":tru}"#, 1, 9, Category::Syntax),
        (r#"{"a":1,}"#, 1, 8, Category::Syntax),
        (r#"{"a":[1,]}"#, 1, 9, Category::Syntax),
        (r#"{"a":[1 2]}"#, 1, 9, Category::Syntax),
        ("{} x", 1, 4, Category::Syntax),
        ("", 1, 0, Category::Eof),
        ("{", 1, 1, Category::Eof),
        (r#"{"a":"x"#, 1, 7, Category::Eof),
        (r#"{"a":"\x"}"#, 1, 8, Category::Syntax),
        (r#"{"a":1.}"#, 1, 8, Category::Syntax),
        ("{\n  \"a\": 01\n}", 2, 9, Category::Syntax),
    ] {
        let e = json_err(input)?;
        let got = (e.line(), e.column(), e.classify());
        ensure!(got == (line, column, category), "{input:?}: {got:?} {e}");
    }
    Ok(())
}

#[test]
fn builder_errors_keep_their_type() -> anyhow::Result<()> {
    let nested = format!(
        "{{\"a\":{}{}}}",
        "[".repeat(MAX_DEPTH),
        "]".repeat(MAX_DEPTH)
    );
    ensure!(matches!(build(&nested), Err(DocumentError::TooDeep)));
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    ensure!(matches!(
        json::parse_into(r#"{"o":{"a":1,"a":2}}"#, &mut b),
        Err(DocumentError::DuplicateKey)
    ));
    let big = "x".repeat(MAX_DOCUMENT_SIZE);
    ensure!(matches!(
        build(&format!("{{\"k\":\"{big}\"}}")),
        Err(DocumentError::TooLarge)
    ));
    Ok(())
}

#[test]
fn duplicates() -> anyhow::Result<()> {
    ensure!(matches!(
        build(r#"{"a":1,"a":2}"#),
        Err(DocumentError::DuplicateKey)
    ));
    ensure!(matches!(
        build(r#"{"o":{"a":1,"a":2}}"#),
        Err(DocumentError::DuplicateKey)
    ));
    ensure!(matches!(
        build(r#"{"a":1,"a":2}"#),
        Err(DocumentError::DuplicateKey)
    ));
    // Nested duplicates surface from `parse_into` itself.
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    ensure!(matches!(
        json::parse_into(r#"{"o":[{"a":1,"a":2}]}"#, &mut b),
        Err(DocumentError::DuplicateKey)
    ));
    // The same key at different levels is fine.
    DocumentRef::parse(&build(r#"{"a":{"a":{"a":1}},"b":[{"a":1}]}"#)?)?;
    Ok(())
}

#[test]
fn id_contract() -> anyhow::Result<()> {
    let id = Uuid::from_bytes([7; 16]);
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("_id")?;
    b.uuid(id)?;
    json::parse_into(r#"{"x":1}"#, &mut b)?;
    b.finish()?;
    ensure!(DocumentRef::parse(&out)?.id() == Some(id));

    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("_id")?;
    b.uuid(id)?;
    json::parse_into(r#"{"_id":1}"#, &mut b)?;
    ensure!(matches!(b.finish(), Err(DocumentError::DuplicateKey)));

    // Without a pre-written `_id`, a JSON `_id` is accepted as is.
    let bytes = build(r#"{"_id":1}"#)?;
    ensure!(matches!(
        DocumentRef::parse(&bytes)?.root().get("_id"),
        Some(Value::Int64(1))
    ));
    Ok(())
}

#[test]
fn extended_forms_are_plain_objects_on_input() -> anyhow::Result<()> {
    let bytes = build(r#"{"x":{"$uuid":"01020304-0506-0708-090a-0b0c0d0e0f10"}}"#)?;
    let doc = DocumentRef::parse(&bytes)?;
    let Some(Value::Object(o)) = doc.root().get("x") else {
        bail!("x is not an object");
    };
    ensure!(matches!(
        o.get("$uuid"),
        Some(Value::String("01020304-0506-0708-090a-0b0c0d0e0f10"))
    ));
    Ok(())
}

fn build_ext(input: &str) -> Result<Vec<u8>, DocumentError> {
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    json::parse_into_mode(input, &mut b, JsonMode::Extended)?;
    b.finish()?;
    Ok(out)
}

/// Parses `{"k": <value_json>}` in Extended mode and checks the value of `k`.
fn ext_value<T>(
    value_json: &str,
    check: impl FnOnce(Value<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let bytes = build_ext(&format!(r#"{{"k":{value_json}}}"#))?;
    let doc = DocumentRef::parse(&bytes)?;
    check(doc.root().get("k").context("missing k")?)
}

fn ext_err(input: &str) -> anyhow::Result<()> {
    match build_ext(input) {
        Err(DocumentError::Extended(_)) => Ok(()),
        other => bail!("{input:?}: expected an Extended error, got {other:?}"),
    }
}

#[test]
fn extended_forms_parse() -> anyhow::Result<()> {
    let u = "01020304-0506-0708-090a-0b0c0d0e0f10";
    ext_value(&format!(r#"{{"$uuid":"{u}"}}"#), |v| {
        ensure!(matches!(v, Value::Uuid(x) if x.to_string() == u));
        Ok(())
    })?;
    ext_value(r#"{"$uuid":"01020304-0506-0708-090A-0B0C0D0E0F10"}"#, |v| {
        ensure!(matches!(v, Value::Uuid(_)));
        Ok(())
    })?;
    for (text, want) in [("0", 0), ("-5", -5), ("9223372036854775807", i64::MAX)] {
        ext_value(&format!(r#"{{"$date":{text}}}"#), |v| {
            ensure!(matches!(v, Value::Datetime(ms) if ms == want));
            Ok(())
        })?;
    }
    ext_value(r#"{"$date":-9223372036854775808}"#, |v| {
        ensure!(matches!(v, Value::Datetime(i64::MIN)));
        Ok(())
    })?;
    for (text, want) in [
        ("", &[][..]),
        ("00ff", &[0, 255][..]),
        ("aBcD", &[0xab, 0xcd][..]),
    ] {
        ext_value(&format!(r#"{{"$binary":"{text}"}}"#), |v| {
            ensure!(matches!(v, Value::Binary(b) if b == want));
            Ok(())
        })?;
    }
    ext_value(r#"{"$float":"NaN"}"#, |v| {
        ensure!(matches!(v, Value::Float64(f) if f.is_nan()));
        Ok(())
    })?;
    ext_value(r#"{"$float":"Infinity"}"#, |v| {
        ensure!(matches!(v, Value::Float64(f) if f == f64::INFINITY));
        Ok(())
    })?;
    ext_value(r#"{"$float":"-Infinity"}"#, |v| {
        ensure!(matches!(v, Value::Float64(f) if f == f64::NEG_INFINITY));
        Ok(())
    })?;
    // Inside arrays and nested objects, with whitespace and escaped markers.
    let bytes =
        build_ext(r#"{"a":[ { "$date" : 7 } , {"\u0024date":8}],"b":{"c":{"$binary":"01"}}}"#)?;
    let doc = DocumentRef::parse(&bytes)?;
    ensure!(doc.to_string() == r#"{"a":[{"$date":7},{"$date":8}],"b":{"c":{"$binary":"01"}}}"#);
    Ok(())
}

#[test]
fn extended_errors() -> anyhow::Result<()> {
    for input in [
        r#"{"k":{"$uuid":5}}"#,
        r#"{"k":{"$uuid":"nope"}}"#,
        r#"{"k":{"$uuid":"0102030405060708090a0b0c0d0e0f10"}}"#,
        r#"{"k":{"$uuid":"01020304-0506-0708-090a-0b0c0d0e0f1g"}}"#,
        r#"{"k":{"$uuid":"01020304-0506-0708-090a-0b0c0d0e0f10","a":1}}"#,
        r#"{"k":{"$uuid":"01020304-0506-0708-090a-0b0c0d0e0f10","$date":1}}"#,
        r#"{"k":{"$date":1.5}}"#,
        r#"{"k":{"$date":1e3}}"#,
        r#"{"k":{"$date":"1"}}"#,
        r#"{"k":{"$date":9223372036854775808}}"#,
        r#"{"k":{"$date":null}}"#,
        r#"{"k":{"$date":1,"a":2}}"#,
        r#"{"k":{"$binary":"abc"}}"#,
        r#"{"k":{"$binary":"zz"}}"#,
        r#"{"k":{"$binary":12}}"#,
        r#"{"k":{"$float":"x"}}"#,
        r#"{"k":{"$float":"nan"}}"#,
        r#"{"k":{"$float":1.0}}"#,
        r#"{"k":{"$float":[]}}"#,
        r#"{"k":{"$float":{}}}"#,
        r#"{"k":{"$float":true}}"#,
        r#"{"k":[{"$uuid":5}]}"#,
    ] {
        ext_err(input)?;
    }
    // Unterminated extended objects are still plain JSON errors.
    ensure!(matches!(
        build_ext(r#"{"k":{"$date":1"#),
        Err(DocumentError::Json(_))
    ));
    Ok(())
}

#[test]
fn other_dollar_keys_stay_objects() -> anyhow::Result<()> {
    let bytes =
        build_ext(r#"{"a":{"$foo":1},"b":{"x":1,"$uuid":"s"},"c":{},"d":{"$date":{"$date":3}}}"#);
    // `$date` with an object value is malformed, so only check the valid ones.
    ensure!(matches!(bytes, Err(DocumentError::Extended(_))));
    let bytes = build_ext(r#"{"a":{"$foo":1},"b":{"x":1,"$uuid":"s"},"c":{}}"#)?;
    let doc = DocumentRef::parse(&bytes)?;
    ensure!(doc.to_string() == r#"{"a":{"$foo":1},"b":{"$uuid":"s","x":1},"c":{}}"#);
    Ok(())
}

#[test]
fn root_object_is_never_an_extended_form() -> anyhow::Result<()> {
    let bytes = build_ext(r#"{"$date":1}"#)?;
    ensure!(DocumentRef::parse(&bytes)?.to_string() == r#"{"$date":1}"#);
    Ok(())
}

#[test]
fn plain_mode_leaves_extended_forms_as_objects() -> anyhow::Result<()> {
    let bytes = build(r#"{"k":{"$date":1},"j":{"$float":"x"}}"#)?;
    ensure!(DocumentRef::parse(&bytes)?.to_string() == r#"{"j":{"$float":"x"},"k":{"$date":1}}"#);
    Ok(())
}

#[test]
fn too_large() -> anyhow::Result<()> {
    let big = "x".repeat(MAX_DOCUMENT_SIZE);
    ensure!(matches!(
        build(&format!("{{\"k\":\"{big}\"}}")),
        Err(DocumentError::TooLarge)
    ));
    Ok(())
}

// ---- output ----

#[test]
fn display_golden() -> anyhow::Result<()> {
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("s")?;
    b.string("a\"b\\c\n\u{7f}é/\u{1}")?;
    b.key("i")?;
    b.int64(-5)?;
    b.key("f")?;
    b.float64(1.5)?;
    b.key("nan")?;
    b.float64(f64::NAN)?;
    b.key("inf")?;
    b.float64(f64::INFINITY)?;
    b.key("ninf")?;
    b.float64(f64::NEG_INFINITY)?;
    b.key("n")?;
    b.null()?;
    b.key("t")?;
    b.bool(true)?;
    b.key("u")?;
    b.uuid(Uuid::from_bytes([
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,
    ]))?;
    b.key("bin")?;
    b.binary(&[0, 255, 16])?;
    b.key("d")?;
    b.datetime(1_700_000_000_000)?;
    b.key("arr")?;
    b.begin_array()?;
    b.int64(1)?;
    b.string("x")?;
    b.begin_object()?;
    b.end()?;
    b.end()?;
    b.key("o")?;
    b.begin_object()?;
    b.key("k")?;
    b.bool(false)?;
    b.end()?;
    b.finish()?;
    let doc = DocumentRef::parse(&out)?;
    let want = concat!(
        r#"{"arr":[1,"x",{}],"bin":{"$binary":"00ff10"},"d":{"$date":1700000000000},"#,
        r#""f":1.5,"i":-5,"inf":{"$float":"Infinity"},"n":null,"nan":{"$float":"NaN"},"#,
        r#""ninf":{"$float":"-Infinity"},"o":{"k":false},"s":"a\"b\\c\n\u007fé/\u0001","t":true,"#,
        r#""u":{"$uuid":"01020304-0506-0708-090a-0b0c0d0e0f10"}}"#,
    );
    ensure!(doc.to_string() == want, "{doc}");
    let mut via_value = String::new();
    write!(via_value, "{}", Value::Object(doc.root()))?;
    ensure!(via_value == want);
    Ok(())
}

// ---- proptests ----

/// What a model becomes after a trip through our JSON output and input.
fn through_json(m: &Model) -> Model {
    let one = |k: &str, v: Model| Model::Object(vec![(k.to_owned(), v)]);
    match m {
        Model::Uuid(b) => one("$uuid", Model::String(Uuid::from_bytes(*b).to_string())),
        Model::Binary(bytes) => {
            let hex = bytes.iter().fold(String::new(), |mut s, b| {
                let _ = write!(s, "{b:02x}");
                s
            });
            one("$binary", Model::String(hex))
        }
        Model::Datetime(ms) => one("$date", Model::Int64(*ms)),
        Model::Float64(bits) => {
            let f = f64::from_bits(*bits);
            if f.is_nan() {
                one("$float", Model::String("NaN".into()))
            } else if f.is_infinite() {
                let s = if f > 0.0 { "Infinity" } else { "-Infinity" };
                one("$float", Model::String(s.into()))
            } else {
                m.clone()
            }
        }
        Model::Array(items) => Model::Array(items.iter().map(through_json).collect()),
        Model::Object(members) => Model::Object(through_members(members)),
        other => other.clone(),
    }
}

fn through_members(members: &[(String, Model)]) -> Vec<(String, Model)> {
    members
        .iter()
        .map(|(k, v)| (k.clone(), through_json(v)))
        .collect()
}

fn members_strategy() -> impl Strategy<Value = Vec<(String, Model)>> {
    prop::collection::btree_map(".{0,6}", model(), 0..6)
        .prop_map(|m| m.into_iter().collect::<Vec<_>>())
        .prop_shuffle()
}

/// Only the types JSON has, finite floats only.
fn native() -> impl Strategy<Value = Model> {
    let leaf = prop_oneof![
        Just(Model::Null),
        any::<bool>().prop_map(Model::Bool),
        any::<i64>().prop_map(Model::Int64),
        any::<f64>()
            .prop_filter("finite", |f| f.is_finite())
            .prop_map(|f| Model::Float64(f.to_bits())),
        ".{0,12}".prop_map(Model::String),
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

/// Test-side JSON writer with noise-driven whitespace and escaping.
struct Writer<'n> {
    noise: std::iter::Cycle<std::slice::Iter<'n, u8>>,
    out: String,
}

impl Writer<'_> {
    fn pick(&mut self, n: u8) -> u8 {
        self.noise
            .next()
            .copied()
            .unwrap_or(0)
            .checked_rem(n)
            .unwrap_or(0)
    }

    fn ws(&mut self) {
        let s = match self.pick(5) {
            0 => " ",
            1 => "\n",
            2 => "\t\r ",
            _ => "",
        };
        self.out.push_str(s);
    }

    fn string(&mut self, s: &str) {
        self.out.push('"');
        for c in s.chars() {
            let must = matches!(c, '"' | '\\') || u32::from(c) < 0x20;
            match (self.pick(4), c) {
                (1, _) => self.unicode(c),
                (2, '"') => self.out.push_str("\\\""),
                (2, '\\') => self.out.push_str("\\\\"),
                (2, '\n') => self.out.push_str("\\n"),
                (2, '\t') => self.out.push_str("\\t"),
                (2, '/') => self.out.push_str("\\/"),
                (_, _) if must => self.unicode(c),
                (_, _) => self.out.push(c),
            }
        }
        self.out.push('"');
    }

    fn unicode(&mut self, c: char) {
        let mut units = [0u16; 2];
        for u in c.encode_utf16(&mut units) {
            let _ = write!(self.out, "\\u{u:04x}");
        }
    }

    fn value(&mut self, m: &Model) {
        self.ws();
        match m {
            Model::Null => self.out.push_str("null"),
            Model::Bool(b) => self.out.push_str(if *b { "true" } else { "false" }),
            Model::Int64(n) => {
                let _ = write!(self.out, "{n}");
            }
            Model::Float64(bits) => {
                let _ = write!(self.out, "{:e}", f64::from_bits(*bits));
            }
            Model::String(s) => self.string(s),
            Model::Array(items) => {
                self.out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        self.out.push(',');
                    }
                    self.value(item);
                    self.ws();
                }
                self.out.push(']');
            }
            Model::Object(members) => self.object(members),
            Model::Binary(_) | Model::Uuid(_) | Model::Datetime(_) => {}
        }
    }

    fn object(&mut self, members: &[(String, Model)]) {
        self.out.push('{');
        for (i, (k, v)) in members.iter().enumerate() {
            if i > 0 {
                self.out.push(',');
            }
            self.ws();
            self.string(k);
            self.ws();
            self.out.push(':');
            self.value(v);
            self.ws();
        }
        self.out.push('}');
    }
}

fn mutate(text: &str, at: usize, op: u8, with: char) -> String {
    let mut chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return with.to_string();
    }
    let i = at.checked_rem(chars.len()).unwrap_or(0);
    match op % 3 {
        0 => chars.insert(i, with),
        1 => {
            chars.remove(i);
        }
        _ => {
            if let Some(c) = chars.get_mut(i) {
                *c = with;
            }
        }
    }
    chars.into_iter().collect()
}

/// If the input parses, the result must be a valid document.
fn parse_is_consistent(input: &str) -> Result<(), TestCaseError> {
    let mut out = Vec::new();
    if json::parse(input, &mut out).is_ok() {
        DocumentRef::parse(&out).map_err(fail)?;
    }
    Ok(())
}

/// The NaN sign and payload are not written, so a NaN comes back canonical.
fn canonical_nan(m: &Model) -> Model {
    match m {
        Model::Float64(bits) if f64::from_bits(*bits).is_nan() => {
            Model::Float64(f64::NAN.to_bits())
        }
        Model::Array(items) => Model::Array(items.iter().map(canonical_nan).collect()),
        Model::Object(members) => Model::Object(
            members
                .iter()
                .map(|(k, v)| (k.clone(), canonical_nan(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

proptest! {
    #[test]
    fn extended_mode_round_trips_display(members in members_strategy()) {
        let mut out = Vec::new();
        let mut b = DocumentBuilder::new(&mut out);
        feed_members(&mut b, &members).map_err(fail)?;
        b.finish().map_err(fail)?;
        let text = DocumentRef::parse(&out).map_err(fail)?.to_string();

        let out2 = build_ext(&text).map_err(fail)?;
        let doc2 = DocumentRef::parse(&out2).map_err(fail)?;
        let want = canonical_nan(&Model::Object(members));
        same(&want, Value::Object(doc2.root())).map_err(fail)?;
        prop_assert!(doc2.to_string() == text);
    }

    #[test]
    fn extended_arbitrary_text_never_panics(s in any::<String>()) {
        let _ = build_ext(&s);
    }

    #[test]
    fn extended_json_heavy_text_never_panics(
        s in r#"[{}\[\]:,"\\ \t\n$uidatebnryfloxN0-9.eE+-]{0,80}"#
    ) {
        let _ = build_ext(&s);
    }

    #[test]
    fn extended_mutated_forms_never_panic(
        at in any::<usize>(),
        op in any::<u8>(),
        with in any::<char>(),
        pick in 0usize..4,
    ) {
        let forms = [
            r#"{"a":{"$uuid":"01020304-0506-0708-090a-0b0c0d0e0f10"}}"#,
            r#"{"a":{"$date":-12}}"#,
            r#"{"a":[{"$binary":"00ff"}]}"#,
            r#"{"a":{"$float":"-Infinity"}}"#,
        ];
        let text = forms.get(pick).copied().unwrap_or("{}");
        let _ = build_ext(&mutate(text, at, op, with));
    }

    #[test]
    fn model_to_json_and_back(members in members_strategy()) {
        let mut out = Vec::new();
        let mut b = DocumentBuilder::new(&mut out);
        feed_members(&mut b, &members).map_err(fail)?;
        b.finish().map_err(fail)?;
        let text = DocumentRef::parse(&out).map_err(fail)?.to_string();

        let mut out2 = Vec::new();
        json::parse(&text, &mut out2).map_err(fail)?;
        let doc2 = DocumentRef::parse(&out2).map_err(fail)?;
        same_members(&through_members(&members), &doc2.root()).map_err(fail)?;
        prop_assert!(doc2.to_string() == text);
    }

    #[test]
    fn native_json_with_noise(
        members in prop::collection::btree_map(".{0,6}", native(), 0..6)
            .prop_map(|m| m.into_iter().collect::<Vec<_>>())
            .prop_shuffle(),
        noise in prop::collection::vec(any::<u8>(), 1..64),
    ) {
        let mut w = Writer { noise: noise.iter().cycle(), out: String::new() };
        w.ws();
        w.object(&members);
        w.ws();
        let mut out = Vec::new();
        json::parse(&w.out, &mut out).map_err(|e| fail(format!("{e}: {}", w.out)))?;
        let doc = DocumentRef::parse(&out).map_err(fail)?;
        same_members(&members, &doc.root()).map_err(fail)?;
    }

    #[test]
    fn arbitrary_text_never_panics(s in any::<String>()) {
        parse_is_consistent(&s)?;
    }

    #[test]
    fn json_heavy_text_never_panics(s in r#"[{}\[\]:,"\\ \t\nfalsetrunu0-9.eE+-]{0,80}"#) {
        parse_is_consistent(&s)?;
    }

    #[test]
    fn mutated_output_never_panics(
        members in members_strategy(),
        at in any::<usize>(),
        op in any::<u8>(),
        with in any::<char>(),
    ) {
        let mut out = Vec::new();
        let mut b = DocumentBuilder::new(&mut out);
        feed_members(&mut b, &members).map_err(fail)?;
        b.finish().map_err(fail)?;
        let text = DocumentRef::parse(&out).map_err(fail)?.to_string();
        parse_is_consistent(&mutate(&text, at, op, with))?;
    }
}

// One value through the builder, Display and the model comparison.
#[test]
fn single_value_round_trip() -> anyhow::Result<()> {
    let m = Model::Array(vec![Model::Int64(1), Model::String("x".into())]);
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("k")?;
    feed(&mut b, &m)?;
    b.finish()?;
    let text = DocumentRef::parse(&out)?.to_string();
    ensure!(text == r#"{"k":[1,"x"]}"#);
    with_value(r#"[1,"x"]"#, |v| same(&m, v))
}
