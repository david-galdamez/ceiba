use std::borrow::Cow;
use std::collections::BTreeSet;

use clap::CommandFactory;
use clap::error::ErrorKind;

use super::*;

type TestResult = Result<(), CliError>;

/// Clippy denies `assert!` in functions that return `Result`, so tests
/// compare through this helper and propagate the failure with `?`.
fn check_eq<L, R>(left: &L, right: &R) -> TestResult
where
    L: PartialEq<R> + std::fmt::Debug + ?Sized,
    R: std::fmt::Debug + ?Sized,
{
    if left == right {
        Ok(())
    } else {
        Err(CliError::Input(format!("{left:?} != {right:?}")))
    }
}

fn c(text: &str) -> Cow<'_, str> {
    Cow::Borrowed(text)
}

fn words<'a>(list: &[&'a str]) -> Vec<Cow<'a, str>> {
    list.iter().copied().map(Cow::Borrowed).collect()
}

fn input_error(line: &str) -> Option<String> {
    match parse_line(line) {
        Err(CliError::Input(message)) => Some(message),
        _ => None,
    }
}

fn parse_kind(line: &str) -> Option<ErrorKind> {
    match parse_line(line) {
        Err(CliError::Parse(e)) => Some(e.kind()),
        _ => None,
    }
}

#[test]
fn commands_without_arguments() -> TestResult {
    check_eq(&parse_line("models")?, &ParsedCommand::Models)?;
    check_eq(&parse_line("verify")?, &ParsedCommand::Verify)?;
    check_eq(&parse_line("begin")?, &ParsedCommand::Begin)?;
    check_eq(&parse_line("begin-read")?, &ParsedCommand::BeginRead)?;
    check_eq(&parse_line("commit")?, &ParsedCommand::Commit)?;
    check_eq(&parse_line("abort")?, &ParsedCommand::Abort)?;
    check_eq(&parse_line("checkpoint")?, &ParsedCommand::Checkpoint)?;
    check_eq(&parse_line("stats")?, &ParsedCommand::Stats)?;
    check_eq(&parse_line("exit")?, &ParsedCommand::Exit)?;
    Ok(())
}

#[test]
fn commands_with_words_only() -> TestResult {
    let id = "00000000-0000-7000-8000-000000000000";
    check_eq(
        &parse_line("create-model users")?,
        &ParsedCommand::CreateModel {
            name: c("users"),
            schema: None,
        },
    )?;
    check_eq(
        &parse_line("drop-model users")?,
        &ParsedCommand::DropModel { name: c("users") },
    )?;
    check_eq(
        &parse_line(&format!("find users {id}"))?,
        &ParsedCommand::Find {
            model: c("users"),
            id: c(id),
        },
    )?;
    check_eq(
        &parse_line(&format!("delete users {id}"))?,
        &ParsedCommand::Delete {
            model: c("users"),
            id: c(id),
        },
    )?;
    check_eq(
        &parse_line("scan users")?,
        &ParsedCommand::Scan { model: c("users") },
    )?;
    check_eq(
        &parse_line("indexes users")?,
        &ParsedCommand::Indexes { model: c("users") },
    )?;
    check_eq(
        &parse_line("drop-index users by_age")?,
        &ParsedCommand::DropIndex {
            model: c("users"),
            name: c("by_age"),
        },
    )?;
    Ok(())
}

#[test]
fn raw_json_keeps_spaces_and_quotes() -> TestResult {
    check_eq(
        &parse_line("insert users { \"foo\" : \"a b\" }")?,
        &ParsedCommand::Insert {
            model: c("users"),
            json: c("{ \"foo\" : \"a b\" }"),
        },
    )?;
    check_eq(
        &parse_line("create-model users { \"type\" : \"object\" }")?,
        &ParsedCommand::CreateModel {
            name: c("users"),
            schema: Some(c("{ \"type\" : \"object\" }")),
        },
    )?;
    check_eq(
        &parse_line("replace m abc { \"a\" : 2 }")?,
        &ParsedCommand::Replace {
            model: c("m"),
            id: c("abc"),
            json: c("{ \"a\" : 2 }"),
        },
    )?;
    Ok(())
}

#[test]
fn raw_json_borrows_from_the_line() -> TestResult {
    let line = "insert m { \"a\" : 1 }";
    let ParsedCommand::Insert { model, json } = parse_line(line)? else {
        return Err(CliError::Input(String::from("not an insert")));
    };
    check_eq(&matches!(model, Cow::Borrowed(_)), &true)?;
    check_eq(&matches!(json, Cow::Borrowed(_)), &true)?;
    Ok(())
}

#[test]
fn quoted_json_is_unquoted() -> TestResult {
    check_eq(
        &parse_line("insert m '{\"a\":1}'")?,
        &ParsedCommand::Insert {
            model: c("m"),
            json: c("{\"a\":1}"),
        },
    )?;
    check_eq(
        &parse_line("create-model m '{\"type\":\"object\"}'")?,
        &ParsedCommand::CreateModel {
            name: c("m"),
            schema: Some(c("{\"type\":\"object\"}")),
        },
    )?;
    check_eq(
        &parse_line("replace m abc '{\"a\":3}'")?,
        &ParsedCommand::Replace {
            model: c("m"),
            id: c("abc"),
            json: c("{\"a\":3}"),
        },
    )?;
    Ok(())
}

#[test]
fn query_shapes() -> TestResult {
    let query = |filter, projection, w: &[&'static str]| ParsedCommand::Query {
        model: c("m"),
        filter,
        projection,
        words: words(w),
    };
    check_eq(&parse_line("query m")?, &query(None, None, &[]))?;
    check_eq(
        &parse_line("query m { \"a\" : { \"$gt\" : 2 } }")?,
        &query(Some(c("{ \"a\" : { \"$gt\" : 2 } }")), None, &[]),
    )?;
    check_eq(
        &parse_line("query m { \"a\" : 2 } { \"b\" : 1, \"_id\" : 0 }")?,
        &query(
            Some(c("{ \"a\" : 2 }")),
            Some(c("{ \"b\" : 1, \"_id\" : 0 }")),
            &[],
        ),
    )?;
    check_eq(
        &parse_line("query m {} reverse limit 2")?,
        &query(Some(c("{}")), None, &["reverse", "limit", "2"]),
    )?;
    check_eq(
        &parse_line("query m skip 1 limit 2")?,
        &query(None, None, &["skip", "1", "limit", "2"]),
    )?;
    check_eq(
        &parse_line("query m '{\"a\":4}' limit 5")?,
        &query(Some(c("{\"a\":4}")), None, &["limit", "5"]),
    )?;
    check_eq(
        &parse_line("query m '{\"a\":4}' '{\"b\":1}' skip 1")?,
        &query(Some(c("{\"a\":4}")), Some(c("{\"b\":1}")), &["skip", "1"]),
    )?;
    Ok(())
}

#[test]
fn query_option_words_are_not_checked_by_the_line_parser() -> TestResult {
    check_eq(
        &parse_line("query m bogus")?,
        &ParsedCommand::Query {
            model: c("m"),
            filter: None,
            projection: None,
            words: words(&["bogus"]),
        },
    )
}

#[test]
fn query_options_parse() -> TestResult {
    check_eq(&parse_query_options(&NO_WORDS)?, &QueryOptions::default())?;
    check_eq(
        &parse_query_options(&["reverse", "skip", "1", "limit", "2"])?,
        &QueryOptions {
            skip: 1,
            limit: Some(2),
            reverse: true,
        },
    )?;
    let message = |words: &[&str]| match parse_query_options(words) {
        Err(CliError::Input(m)) => m,
        _ => String::new(),
    };
    check_eq(&message(&["limit"]), &String::from("limit needs a number"))?;
    check_eq(
        &message(&["skip", "x"]),
        &String::from("skip needs a number"),
    )?;
    check_eq(
        &message(&["bogus"]),
        &String::from("unknown option 'bogus'"),
    )?;
    Ok(())
}

const NO_WORDS: [&str; 0] = [];

#[test]
fn count_and_explain() -> TestResult {
    check_eq(
        &parse_line("count m")?,
        &ParsedCommand::Count {
            model: c("m"),
            filter: None,
        },
    )?;
    check_eq(
        &parse_line("count m { \"a\" : { \"$lte\" : 2 } }")?,
        &ParsedCommand::Count {
            model: c("m"),
            filter: Some(c("{ \"a\" : { \"$lte\" : 2 } }")),
        },
    )?;
    check_eq(
        &parse_line("count m '{\"a\":1}'")?,
        &ParsedCommand::Count {
            model: c("m"),
            filter: Some(c("{\"a\":1}")),
        },
    )?;
    check_eq(
        &parse_line("explain m { \"a\" : 1 }")?,
        &ParsedCommand::Explain {
            model: c("m"),
            filter: c("{ \"a\" : 1 }"),
        },
    )?;
    check_eq(
        &parse_kind("explain m"),
        &Some(ErrorKind::MissingRequiredArgument),
    )?;
    Ok(())
}

#[test]
fn count_and_explain_reject_extra_arguments() -> TestResult {
    for (line, command) in [
        ("count m { \"a\" : 1 } { \"b\" : 1 }", "count"),
        ("count m { \"a\" : 1 } extra", "count"),
        ("explain m { \"a\" : 1 } { \"b\" : 1 }", "explain"),
        ("explain m { \"a\" : 1 } extra", "explain"),
    ] {
        check_eq(
            &input_error(line),
            &Some(format!("wrong arguments for {command}")),
        )?;
    }
    Ok(())
}

#[test]
fn aggregate_shapes() -> TestResult {
    let aggregate = |pipeline, explain| ParsedCommand::Aggregate {
        model: c("m"),
        pipeline,
        explain,
    };
    check_eq(
        &parse_line("aggregate m [ { \"$limit\" : 1 } ]")?,
        &aggregate(c("[ { \"$limit\" : 1 } ]"), false),
    )?;
    check_eq(
        &parse_line("aggregate m [{\"$limit\":1}] explain")?,
        &aggregate(c("[{\"$limit\":1}]"), true),
    )?;
    check_eq(
        &parse_line("aggregate m '[{\"$limit\":1}]'")?,
        &aggregate(c("[{\"$limit\":1}]"), false),
    )?;
    check_eq(
        &parse_line("aggregate m '[]' explain")?,
        &aggregate(c("[]"), true),
    )?;
    check_eq(
        &input_error("aggregate m '[]' nope"),
        &Some(String::from("wrong arguments for aggregate")),
    )?;
    Ok(())
}

#[test]
fn write_commands() -> TestResult {
    check_eq(
        &parse_line("update-many m { \"a\" : 1 } { \"$set\" : { \"a\" : 2 } }")?,
        &ParsedCommand::UpdateMany {
            model: c("m"),
            filter: c("{ \"a\" : 1 }"),
            update: c("{ \"$set\" : { \"a\" : 2 } }"),
        },
    )?;
    check_eq(
        &parse_line("update-one m { \"a\" : 1 } { \"$inc\" : { \"a\" : 1 } }")?,
        &ParsedCommand::UpdateOne {
            model: c("m"),
            filter: c("{ \"a\" : 1 }"),
            update: c("{ \"$inc\" : { \"a\" : 1 } }"),
        },
    )?;
    check_eq(
        &parse_line("update-many m '{\"a\":1}' '{\"$set\":{\"a\":9}}'")?,
        &ParsedCommand::UpdateMany {
            model: c("m"),
            filter: c("{\"a\":1}"),
            update: c("{\"$set\":{\"a\":9}}"),
        },
    )?;
    check_eq(
        &parse_line("delete-many m {}")?,
        &ParsedCommand::DeleteMany {
            model: c("m"),
            filter: c("{}"),
        },
    )?;
    check_eq(
        &parse_line("delete-many m '{\"a\":1}'")?,
        &ParsedCommand::DeleteMany {
            model: c("m"),
            filter: c("{\"a\":1}"),
        },
    )?;
    Ok(())
}

#[test]
fn write_commands_check_argument_count() -> TestResult {
    for (line, command) in [
        ("update-many m { \"a\" : 1 }", "update-many"),
        ("update-one m { \"a\" : 1 }", "update-one"),
        (
            "update-many m { \"a\" : 1 } { \"$set\" : { \"a\" : 2 } } { \"x\" : 1 }",
            "update-many",
        ),
        (
            "update-many m { \"a\" : 1 } { \"$set\" : { \"a\" : 2 } } extra",
            "update-many",
        ),
        ("delete-many m { \"a\" : 1 } { \"a\" : 2 }", "delete-many"),
        ("delete-many m { \"a\" : 1 } extra", "delete-many"),
    ] {
        check_eq(
            &input_error(line),
            &Some(format!("wrong arguments for {command}")),
        )?;
    }
    check_eq(
        &parse_kind("delete-many m"),
        &Some(ErrorKind::MissingRequiredArgument),
    )?;
    Ok(())
}

#[test]
fn index_commands() -> TestResult {
    check_eq(
        &parse_line("create-index m by_a '[\"a\"]'")?,
        &ParsedCommand::CreateIndex {
            model: c("m"),
            name: c("by_a"),
            fields: c("[\"a\"]"),
            unique: false,
        },
    )?;
    check_eq(
        &parse_line("create-index m by_a '[\"a\",\"b.c\"]' unique")?,
        &ParsedCommand::CreateIndex {
            model: c("m"),
            name: c("by_a"),
            fields: c("[\"a\",\"b.c\"]"),
            unique: true,
        },
    )?;
    check_eq(
        &input_error("create-index m by_a '[\"a\"]' maybe"),
        &Some(String::from("unknown option 'maybe', expected 'unique'")),
    )?;
    check_eq(&parse_index_fields("[\"a\",\"b.c\"]")?, &vec!["a", "b.c"])?;
    check_eq(&parse_index_fields("{}").is_err(), &true)?;
    Ok(())
}

#[test]
fn json_errors_in_raw_arguments() -> TestResult {
    check_eq(
        &input_error("query m { \"a\" : ").is_some_and(|m| m.starts_with("invalid JSON: ")),
        &true,
    )?;
    check_eq(
        &input_error("count m { \"a\" : 1 } 'open"),
        &Some(String::from("Invalid quoting")),
    )?;
    Ok(())
}

#[test]
fn missing_arguments_and_unknown_commands_are_parse_errors() -> TestResult {
    for line in [
        "create-model",
        "drop-model",
        "insert",
        "insert m",
        "replace",
        "replace m",
        "replace m 00000000-0000-7000-8000-000000000000",
        "find",
        "find m",
        "delete",
        "delete m",
        "scan",
        "foo",
        "get a",
        "set a 1",
    ] {
        check_eq(&parse_kind(line).is_some(), &true)?;
    }
    check_eq(&parse_kind("foo"), &Some(ErrorKind::InvalidSubcommand))?;
    Ok(())
}

#[test]
fn help_is_a_parse_error_that_displays_help() -> TestResult {
    check_eq(&parse_kind("help"), &Some(ErrorKind::DisplayHelp))?;
    check_eq(&parse_kind("--help"), &Some(ErrorKind::DisplayHelp))?;
    Ok(())
}

#[test]
fn unclosed_quote_is_input_error() -> TestResult {
    check_eq(
        &input_error("find m \"abc"),
        &Some(String::from("Invalid quoting")),
    )
}

#[test]
fn error_display_prefixes() -> TestResult {
    let input = CliError::Input(String::from("x"));
    check_eq(&input.to_string(), &String::from("InputError: x"))?;
    check_eq(
        &parse_line("foo")
            .err()
            .is_some_and(|e| e.to_string().starts_with("Parsing Error: ")),
        &true,
    )
}

#[test]
fn command_word_needs_a_separator() -> TestResult {
    // `insertx m {}` is not `insert`: it falls to the quoted syntax and is unknown.
    check_eq(
        &parse_kind("insertx m {}"),
        &Some(ErrorKind::InvalidSubcommand),
    )
}

/// Every command has a `### ` heading under `## Commands` in the reference, and
/// every such heading is a command.
#[test]
fn reference_lists_every_command() -> TestResult {
    const REFERENCE: &str = include_str!("../../docs/guides/reference.md");
    let headings = REFERENCE
        .lines()
        .skip_while(|line| line.trim_end() != "## Commands")
        .skip(1)
        .take_while(|line| !line.starts_with("## "))
        .filter_map(|line| line.strip_prefix("### "));
    let mut listed = BTreeSet::new();
    for heading in headings {
        let name = heading
            .trim_end()
            .strip_prefix('`')
            .and_then(|rest| rest.strip_suffix('`'))
            .ok_or_else(|| CliError::Input(format!("reference.md: bad heading {heading:?}")))?;
        if !listed.insert(name) {
            return Err(CliError::Input(format!(
                "reference.md: {name} is listed twice"
            )));
        }
    }
    let cmd = Cmd::command();
    let commands: BTreeSet<&str> = cmd.get_subcommands().map(clap::Command::get_name).collect();
    let missing: Vec<_> = commands.difference(&listed).collect();
    let unknown: Vec<_> = listed.difference(&commands).collect();
    if missing.is_empty() && unknown.is_empty() {
        Ok(())
    } else {
        Err(CliError::Input(format!(
            "reference.md: missing commands {missing:?}, unknown commands {unknown:?}"
        )))
    }
}
