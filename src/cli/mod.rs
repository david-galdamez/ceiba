//! Command syntax shared by the REPL and the client: it turns one input line
//! into a typed [`ParsedCommand`] that borrows its arguments from the line.
//!
//! This module does no I/O, owns no database and needs no runtime: executing a
//! command is up to the caller. Two syntaxes are accepted:
//!
//! - A raw syntax for commands that take JSON (`insert`, `replace`,
//!   `create-model`, `aggregate`, `query`, `count`, `explain`, `update-one`,
//!   `update-many`, `delete-many`): the JSON text is cut from the line as it
//!   is, so it keeps its spaces and quotes.
//! - A shell-style syntax (quotes and escapes by `shlex`, options by `clap`)
//!   for everything else, and as the fallback of the raw syntax.
//!
//! Arguments from the raw syntax are borrowed slices of the line; arguments
//! from the shell-style syntax are owned, because removing quotes creates new
//! text. [`Cow`] covers both (CLAUDE.md section 5.1, step 4).

use std::borrow::Cow;

use clap::Parser;

mod commands;
mod raw;

use commands::{Cmd, Command};
use raw::{raw_args, raw_args_open, raw_args2, split_explain, split_json};

/// Errors of command parsing. The `Display` text is what the REPL prints.
#[derive(thiserror::Error, Debug)]
pub enum CliError {
    /// The line is well formed text but not a valid command.
    #[error("InputError: {0}")]
    Input(String),
    /// `clap` refused the line (unknown command, missing argument, `help`).
    #[error("Parsing Error: {0}")]
    Parse(#[from] clap::Error),
}

/// One command of the REPL and the client, with its arguments unparsed:
/// JSON stays as text, ids stay as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedCommand<'a> {
    /// `create-model <name> [<schema>]`.
    CreateModel {
        /// Model name.
        name: Cow<'a, str>,
        /// Validation schema, a JSON object.
        schema: Option<Cow<'a, str>>,
    },
    /// `drop-model <name>`.
    DropModel {
        /// Model name.
        name: Cow<'a, str>,
    },
    /// `models`.
    Models,
    /// `insert <model> <json>`.
    Insert {
        /// Model name.
        model: Cow<'a, str>,
        /// The document, extended JSON.
        json: Cow<'a, str>,
    },
    /// `replace <model> <id> <json>`.
    Replace {
        /// Model name.
        model: Cow<'a, str>,
        /// `_id` of the document, as text.
        id: Cow<'a, str>,
        /// The new document, extended JSON.
        json: Cow<'a, str>,
    },
    /// `find <model> <id>`.
    Find {
        /// Model name.
        model: Cow<'a, str>,
        /// `_id` of the document, as text.
        id: Cow<'a, str>,
    },
    /// `delete <model> <id>`.
    Delete {
        /// Model name.
        model: Cow<'a, str>,
        /// `_id` of the document, as text.
        id: Cow<'a, str>,
    },
    /// `scan <model>`.
    Scan {
        /// Model name.
        model: Cow<'a, str>,
    },
    /// `query <model> [<filter>] [<projection>] [skip N] [limit N] [reverse]`.
    Query {
        /// Model name.
        model: Cow<'a, str>,
        /// Filter, a JSON object (all documents without one).
        filter: Option<Cow<'a, str>>,
        /// Projection, a JSON object.
        projection: Option<Cow<'a, str>>,
        /// The option words (`skip`, `limit`, `reverse` and their numbers),
        /// not checked yet: see [`parse_query_options`].
        words: Vec<Cow<'a, str>>,
    },
    /// `count <model> [<filter>]`.
    Count {
        /// Model name.
        model: Cow<'a, str>,
        /// Filter, a JSON object (all documents without one).
        filter: Option<Cow<'a, str>>,
    },
    /// `explain <model> <filter>`.
    Explain {
        /// Model name.
        model: Cow<'a, str>,
        /// Filter, a JSON object.
        filter: Cow<'a, str>,
    },
    /// `aggregate <model> <pipeline> [explain]`.
    Aggregate {
        /// Model name.
        model: Cow<'a, str>,
        /// The pipeline, a JSON array of stages.
        pipeline: Cow<'a, str>,
        /// Whether to print the plan instead of running the pipeline.
        explain: bool,
    },
    /// `update-many <model> <filter> <update>`.
    UpdateMany {
        /// Model name.
        model: Cow<'a, str>,
        /// Filter, a JSON object.
        filter: Cow<'a, str>,
        /// Update, a JSON object (`$set`, `$unset`, `$inc`).
        update: Cow<'a, str>,
    },
    /// `update-one <model> <filter> <update>`.
    UpdateOne {
        /// Model name.
        model: Cow<'a, str>,
        /// Filter, a JSON object.
        filter: Cow<'a, str>,
        /// Update, a JSON object (`$set`, `$unset`, `$inc`).
        update: Cow<'a, str>,
    },
    /// `delete-many <model> <filter>`.
    DeleteMany {
        /// Model name.
        model: Cow<'a, str>,
        /// Filter, a JSON object (`{}` matches all).
        filter: Cow<'a, str>,
    },
    /// `create-index <model> <name> <fields> [unique]`.
    CreateIndex {
        /// Model name.
        model: Cow<'a, str>,
        /// Index name.
        name: Cow<'a, str>,
        /// The field paths, a JSON array of strings: see [`parse_index_fields`].
        fields: Cow<'a, str>,
        /// Whether the index is unique.
        unique: bool,
    },
    /// `drop-index <model> <name>`.
    DropIndex {
        /// Model name.
        model: Cow<'a, str>,
        /// Index name.
        name: Cow<'a, str>,
    },
    /// `indexes <model>`.
    Indexes {
        /// Model name.
        model: Cow<'a, str>,
    },
    /// `verify`.
    Verify,
    /// `begin`.
    Begin,
    /// `begin-read`: a read-only transaction (the client only).
    BeginRead,
    /// `commit`.
    Commit,
    /// `abort`.
    Abort,
    /// `checkpoint`.
    Checkpoint,
    /// `stats`.
    Stats,
    /// `exit`.
    Exit,
}

/// The options of `query` after the JSON arguments.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueryOptions {
    /// Documents to skip.
    pub skip: u64,
    /// Most documents to return.
    pub limit: Option<u64>,
    /// Whether to walk the model backwards.
    pub reverse: bool,
}

/// Parses the option words of a `query` (`skip N`, `limit N`, `reverse`).
///
/// # Errors
///
/// [`CliError::Input`] if a word is not an option or `skip` or `limit` has no
/// number.
pub fn parse_query_options(words: &[impl AsRef<str>]) -> Result<QueryOptions, CliError> {
    let mut options = QueryOptions::default();
    let mut it = words.iter().map(AsRef::as_ref);
    while let Some(word) = it.next() {
        let mut number = || {
            it.next()
                .and_then(|n| n.parse::<u64>().ok())
                .ok_or_else(|| CliError::Input(format!("{word} needs a number")))
        };
        match word {
            "skip" => options.skip = number()?,
            "limit" => options.limit = Some(number()?),
            "reverse" => options.reverse = true,
            other => return Err(CliError::Input(format!("unknown option '{other}'"))),
        }
    }
    Ok(options)
}

/// Parses the field paths of `create-index`: a JSON array of strings.
///
/// # Errors
///
/// [`CliError::Input`] if `fields` is not a JSON array of strings.
pub fn parse_index_fields(fields: &str) -> Result<Vec<&str>, CliError> {
    serde_json::from_str(fields).map_err(|e| {
        CliError::Input(format!(
            "fields must be a JSON array of strings, like [\"a\",\"b.c\"]: {e}"
        ))
    })
}

/// Parses one input line (already trimmed) into a command.
///
/// # Errors
///
/// [`CliError::Input`] for bad quoting, invalid JSON in a raw argument or a
/// wrong argument count; [`CliError::Parse`] for what `clap` refuses (unknown
/// command, missing argument, `help`).
pub fn parse_line(line: &str) -> Result<ParsedCommand<'_>, CliError> {
    if let Some(command) = parse_raw(line)? {
        return Ok(command);
    }
    let args = shlex::split(line).ok_or_else(invalid_quoting)?;
    from_clap(Cmd::try_parse_from(args)?.command)
}

fn invalid_quoting() -> CliError {
    CliError::Input(String::from("Invalid quoting"))
}

fn wrong_arguments(command: &str) -> CliError {
    CliError::Input(format!("wrong arguments for {command}"))
}

/// Parses `line` if it is a command with raw JSON arguments; `None` if the
/// quoted syntax has to handle it.
fn parse_raw(line: &str) -> Result<Option<ParsedCommand<'_>>, CliError> {
    // Raw path: the JSON text is kept intact, unlike with shlex.
    if let Some((model, json)) = raw_args(line, "insert") {
        return Ok(Some(ParsedCommand::Insert {
            model: model.into(),
            json: json.into(),
        }));
    }
    if let Some((model, id, json)) = raw_args2(line, "replace") {
        return Ok(Some(ParsedCommand::Replace {
            model: model.into(),
            id: id.into(),
            json: json.into(),
        }));
    }
    if let Some((name, schema)) = raw_args(line, "create-model") {
        return Ok(Some(ParsedCommand::CreateModel {
            name: name.into(),
            schema: Some(schema.into()),
        }));
    }
    if let Some((model, rest)) = raw_args_open(line, "aggregate", '[') {
        let (pipeline, explain) = split_explain(rest);
        return Ok(Some(ParsedCommand::Aggregate {
            model: model.into(),
            pipeline: pipeline.into(),
            explain,
        }));
    }
    for command in ["query", "count", "explain"] {
        if let Some((model, rest)) = raw_args(line, command) {
            let (json, tail) = split_json(rest)?;
            let words = shlex::split(tail).ok_or_else(invalid_quoting)?;
            return raw_query(command, model, json, words).map(Some);
        }
    }
    for command in ["update-many", "update-one", "delete-many"] {
        if let Some((model, rest)) = raw_args(line, command) {
            let (json, tail) = split_json(rest)?;
            let words = shlex::split(tail).ok_or_else(invalid_quoting)?;
            return raw_write(command, model, json, words.len()).map(Some);
        }
    }
    Ok(None)
}

/// Builds `query`, `count` or `explain` from already split arguments.
fn raw_query<'l>(
    command: &str,
    model: &'l str,
    json: [Option<&'l str>; 2],
    words: Vec<String>,
) -> Result<ParsedCommand<'l>, CliError> {
    let model = Cow::Borrowed(model);
    let [filter, projection] = json;
    match command {
        "query" => Ok(ParsedCommand::Query {
            model,
            filter: filter.map(Cow::Borrowed),
            projection: projection.map(Cow::Borrowed),
            words: words.into_iter().map(Cow::Owned).collect(),
        }),
        "count" if projection.is_none() && words.is_empty() => Ok(ParsedCommand::Count {
            model,
            filter: filter.map(Cow::Borrowed),
        }),
        "explain" if projection.is_none() && words.is_empty() => filter
            .map(|filter| ParsedCommand::Explain {
                model,
                filter: Cow::Borrowed(filter),
            })
            .ok_or_else(|| wrong_arguments(command)),
        _ => Err(wrong_arguments(command)),
    }
}

/// Builds `update-many`, `update-one` or `delete-many` from already split
/// arguments. Updates need a filter and an update; `delete-many` only a filter.
fn raw_write<'l>(
    command: &str,
    model: &'l str,
    json: [Option<&'l str>; 2],
    extra: usize,
) -> Result<ParsedCommand<'l>, CliError> {
    let filter = json[0].ok_or_else(|| wrong_arguments(command))?;
    if extra != 0 || (command == "delete-many") != json[1].is_none() {
        return Err(wrong_arguments(command));
    }
    let (model, filter) = (Cow::Borrowed(model), Cow::Borrowed(filter));
    Ok(match (command, json[1]) {
        ("update-one", Some(update)) => ParsedCommand::UpdateOne {
            model,
            filter,
            update: Cow::Borrowed(update),
        },
        (_, Some(update)) => ParsedCommand::UpdateMany {
            model,
            filter,
            update: Cow::Borrowed(update),
        },
        (_, None) => ParsedCommand::DeleteMany { model, filter },
    })
}

/// Same split as [`split_json`] for words already cut by the shell-style
/// syntax: leading words that start with `{` are the JSON values.
fn leading_json(args: Vec<String>) -> ([Option<String>; 2], Vec<String>) {
    let n = args
        .iter()
        .take(2)
        .take_while(|a| a.starts_with('{'))
        .count();
    let mut it = args.into_iter();
    let mut found = [None, None];
    for slot in found.iter_mut().take(n) {
        *slot = it.next();
    }
    (found, it.collect())
}

/// [`from_clap`] for the commands that query or write documents by filter.
fn from_clap_query(command: Command) -> Result<ParsedCommand<'static>, CliError> {
    let own = Cow::Owned;
    Ok(match command {
        Command::Query { model, args } => {
            let ([filter, projection], words) = leading_json(args);
            ParsedCommand::Query {
                model: own(model),
                filter: filter.map(own),
                projection: projection.map(own),
                words: words.into_iter().map(own).collect(),
            }
        }
        Command::Count { model, filter } => ParsedCommand::Count {
            model: own(model),
            filter: filter.map(own),
        },
        Command::Explain { model, filter } => ParsedCommand::Explain {
            model: own(model),
            filter: own(filter),
        },
        Command::Aggregate {
            model,
            pipeline,
            explain,
        } => ParsedCommand::Aggregate {
            model: own(model),
            pipeline: own(pipeline),
            explain: match explain.as_deref() {
                None => false,
                Some("explain") => true,
                Some(_) => return Err(wrong_arguments("aggregate")),
            },
        },
        Command::UpdateMany {
            model,
            filter,
            update,
        } => ParsedCommand::UpdateMany {
            model: own(model),
            filter: own(filter),
            update: own(update),
        },
        Command::UpdateOne {
            model,
            filter,
            update,
        } => ParsedCommand::UpdateOne {
            model: own(model),
            filter: own(filter),
            update: own(update),
        },
        Command::DeleteMany { model, filter } => ParsedCommand::DeleteMany {
            model: own(model),
            filter: own(filter),
        },
        other => {
            return Err(CliError::Input(format!("not a query command: {other:?}")));
        }
    })
}

/// Turns what `clap` parsed into the typed command.
fn from_clap(command: Command) -> Result<ParsedCommand<'static>, CliError> {
    let own = Cow::Owned;
    Ok(match command {
        Command::CreateModel { name, schema } => ParsedCommand::CreateModel {
            name: own(name),
            schema: schema.map(own),
        },
        Command::DropModel { name } => ParsedCommand::DropModel { name: own(name) },
        Command::Models => ParsedCommand::Models,
        Command::Insert { model, json } => ParsedCommand::Insert {
            model: own(model),
            json: own(json),
        },
        Command::Replace { model, id, json } => ParsedCommand::Replace {
            model: own(model),
            id: own(id),
            json: own(json),
        },
        Command::Find { model, id } => ParsedCommand::Find {
            model: own(model),
            id: own(id),
        },
        Command::Delete { model, id } => ParsedCommand::Delete {
            model: own(model),
            id: own(id),
        },
        Command::Scan { model } => ParsedCommand::Scan { model: own(model) },
        query @ (Command::Query { .. }
        | Command::Count { .. }
        | Command::Explain { .. }
        | Command::Aggregate { .. }
        | Command::UpdateMany { .. }
        | Command::UpdateOne { .. }
        | Command::DeleteMany { .. }) => return from_clap_query(query),
        Command::CreateIndex {
            model,
            name,
            fields,
            unique,
        } => ParsedCommand::CreateIndex {
            model: own(model),
            name: own(name),
            fields: own(fields),
            unique: match unique.as_deref() {
                None => false,
                Some("unique") => true,
                Some(other) => {
                    return Err(CliError::Input(format!(
                        "unknown option '{other}', expected 'unique'"
                    )));
                }
            },
        },
        Command::DropIndex { model, name } => ParsedCommand::DropIndex {
            model: own(model),
            name: own(name),
        },
        Command::Indexes { model } => ParsedCommand::Indexes { model: own(model) },
        Command::Verify => ParsedCommand::Verify,
        Command::Begin => ParsedCommand::Begin,
        Command::BeginRead => ParsedCommand::BeginRead,
        Command::Commit => ParsedCommand::Commit,
        Command::Abort => ParsedCommand::Abort,
        Command::Checkpoint => ParsedCommand::Checkpoint,
        Command::Stats => ParsedCommand::Stats,
        Command::Exit => ParsedCommand::Exit,
    })
}

#[cfg(test)]
mod tests;
