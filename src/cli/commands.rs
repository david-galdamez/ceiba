//! The quoted (shell-style) command syntax, parsed by clap.

use clap::{Parser, Subcommand};

/// Program for a document database
#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    name = "storage-engine",
    about,
    long_about = None,
    disable_version_flag = true
)]
pub struct Cmd {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a model, optionally with a validation schema (JSON object)
    CreateModel {
        name: String,
        schema: Option<String>,
    },
    /// Drop a model and all its documents
    DropModel { name: String },
    /// List the models with their schemas
    Models,
    /// Insert a JSON object into a model and print its generated _id
    Insert { model: String, json: String },
    /// Replace the document with the given _id by a new JSON object
    Replace {
        model: String,
        id: String,
        json: String,
    },
    /// Print the document with the given _id
    Find { model: String, id: String },
    /// Remove the document with the given _id
    Delete { model: String, id: String },
    /// Print every document of a model in _id order
    Scan { model: String },
    /// Print the documents that match a filter: `query <model> [<filter>]
    /// [<projection>] [skip N] [limit N] [reverse]` (JSON objects, extended input)
    Query {
        model: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Print how many documents match a filter (all of them without one)
    Count {
        model: String,
        filter: Option<String>,
    },
    /// Print the plan used to run a filter
    Explain { model: String, filter: String },
    /// Run an aggregation pipeline (a JSON array of stages) and print one
    /// document per line; add `explain` to print the plan instead
    Aggregate {
        model: String,
        pipeline: String,
        explain: Option<String>,
    },
    /// Update every document that matches a filter: `update-many <model>
    /// <filter> <update>` (JSON objects; `$set`, `$unset`, `$inc`)
    UpdateMany {
        model: String,
        filter: String,
        update: String,
    },
    /// Update the first document that matches a filter: `update-one <model>
    /// <filter> <update>`
    UpdateOne {
        model: String,
        filter: String,
        update: String,
    },
    /// Remove every document that matches a filter (`{}` removes all)
    DeleteMany { model: String, filter: String },
    /// Create an index: `create-index <model> <name> <json-array-of-paths>
    /// [unique]`, for example `create-index users by_age '["age"]' unique`
    CreateIndex {
        model: String,
        name: String,
        fields: String,
        unique: Option<String>,
    },
    /// Drop an index of a model
    DropIndex { model: String, name: String },
    /// List the indexes of a model: name, fields and unique or non-unique
    Indexes { model: String },
    /// Check the catalog and every model tree, and the page accounting
    Verify,
    /// Start a transaction: writes stay uncommitted until `commit`
    Begin,
    /// Start a read-only transaction that sees one snapshot until `commit` or
    /// `abort` (the client only)
    BeginRead,
    /// Commit the open transaction as one durable operation
    Commit,
    /// Discard the open transaction and every write made in it
    Abort,
    /// Write every logged operation to the database file and empty the WAL
    Checkpoint,
    /// Print the buffer pool counters
    Stats,
    /// Quit the REPL
    Exit,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(word: &str) -> Result<Command, clap::Error> {
        Cmd::try_parse_from([word]).map(|cmd| cmd.command)
    }

    #[test]
    fn transaction_commands_parse() {
        let parsed = ["begin", "commit", "abort"].map(|w| parse(w).ok());
        assert!(matches!(
            parsed,
            [
                Some(Command::Begin),
                Some(Command::Commit),
                Some(Command::Abort)
            ]
        ));
        assert!(matches!(parse("begin-read"), Ok(Command::BeginRead)));
    }

    #[test]
    fn transaction_commands_take_no_arguments() {
        for word in ["begin", "begin-read", "commit", "abort"] {
            assert!(Cmd::try_parse_from([word, "extra"]).is_err());
        }
    }
}
