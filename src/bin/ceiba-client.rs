//! `ceiba-client`: an interactive client for `ceiba-server` with the same commands
//! and the same output as the REPL (ADR 0017, ADR 0018).
//!
//! JSON text is turned into documents here, on the client, and the typed
//! methods of [`Client`] send them. The `_id` of an insert is generated here
//! (UUID v7), as the REPL does.
//!
//! Output matches the REPL line for line, with five differences:
//!
//! - `begin-read` (a read-only transaction over one snapshot, ADR 0019) exists
//!   only here. The REPL has no snapshot commands.
//! - An error that comes from the server prints as `Server error: <message>`.
//!   The REPL prefixes by the layer that failed (`Catalog error: `,
//!   `Query error: `, ...); the wire carries only the message.
//! - The server answers some transaction-state errors itself, so the wording
//!   differs from the REPL (for example `no transaction is open` where the
//!   REPL says `No transaction in progress`, ADR 0017).
//! - The hint line that tells to run `abort` follows a `TransactionAborted`
//!   error, as in the REPL (also after a `commit` that closed the doomed
//!   transaction), not every error of a doomed transaction.
//! - A lost connection or a server shutdown ends the client with an error
//!   message on stderr and a non-zero exit status.
//!
//! shortcut: the request building and the output formats repeat what
//! `src/cmd/repl.rs` does, because the REPL runs the engine directly and this
//! runs the client. A test (`tests/client_bin.rs`) compares both outputs.

use std::borrow::Cow;
use std::io::{BufRead, Write};

use anyhow::Context;
use ceiba::cli::{self, CliError, ParsedCommand};
use ceiba::client::{Client, ClientConfig, ClientError};
use ceiba::document::json::{self, JsonMode};
use ceiba::document::{DocumentBuilder, DocumentError, DocumentRef, Uuid, Value};
use ceiba::protocol::{ErrorCode, FindRequest, TxnState};
use ceiba::query::{self, QueryError};
use clap::Parser;

/// Command line of the client.
#[derive(Debug, Parser)]
#[command(name = "ceiba-client", version, about)]
struct Args {
    /// Address of the server.
    #[arg(long, default_value = "127.0.0.1:7878")]
    connect: String,
}

/// Why a command failed.
#[derive(Debug, thiserror::Error)]
enum Failure {
    /// Bad command syntax; printed as the REPL prints it.
    #[error("{0}")]
    Cli(CliError),
    /// The JSON text of an argument is not a valid document.
    #[error("Document error: {0}")]
    Document(#[from] DocumentError),
    /// The JSON text of a filter, projection, update or pipeline is invalid.
    #[error("Query error: {0}")]
    Query(#[from] QueryError),
    /// The server refused the statement; the connection goes on.
    #[error("Server error: {message}")]
    Server {
        /// Text of the server's error.
        message: String,
        /// Whether to hint `abort`: the error is `TransactionAborted`.
        doomed: bool,
        /// State of the transaction after the error.
        txn_state: TxnState,
    },
    /// The connection or the output is unusable: the client stops.
    #[error(transparent)]
    Fatal(anyhow::Error),
}

impl From<CliError> for Failure {
    fn from(error: CliError) -> Self {
        Self::Cli(error)
    }
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Self {
        Self::Fatal(anyhow::Error::new(error).context("cannot write the output"))
    }
}

impl From<ClientError> for Failure {
    fn from(error: ClientError) -> Self {
        match error {
            ClientError::Server {
                error_code,
                txn_state,
                message,
                ..
            } if error_code != Some(ErrorCode::ShuttingDown) => Self::Server {
                doomed: error_code == Some(ErrorCode::TransactionAborted),
                message,
                txn_state,
            },
            ClientError::Server { .. } => {
                Self::Fatal(anyhow::anyhow!("the server is shutting down"))
            }
            ClientError::ConnectionClosed => {
                Self::Fatal(anyhow::anyhow!("the server closed the connection"))
            }
            other => Self::Fatal(anyhow::Error::new(other).context("connection failed")),
        }
    }
}

type CmdResult<T> = Result<T, Failure>;

/// What a command did to the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    Continue,
    Exit,
}

/// Builds the document `{"_id": id, ...json}` (extended JSON, like the REPL).
fn document_with_id(id: Uuid, json: &str, buf: &mut Vec<u8>) -> Result<(), DocumentError> {
    let mut b = DocumentBuilder::new(buf);
    b.key("_id")?;
    b.uuid(id)?;
    json::parse_into_mode(json, &mut b, JsonMode::Extended)?;
    b.finish()?;
    Ok(())
}

/// Builds a model schema document (plain JSON: the catalog stays plain).
fn schema_document(json: &str, buf: &mut Vec<u8>) -> Result<(), DocumentError> {
    let mut b = DocumentBuilder::new(buf);
    json::parse_into_mode(json, &mut b, JsonMode::Plain)?;
    b.finish()?;
    Ok(())
}

/// Writes a document as the REPL does for `query` and `scan`.
fn print_document(out: &mut impl Write, doc: &DocumentRef<'_>) -> std::io::Result<()> {
    match doc.id() {
        Some(id) => writeln!(out, "{id} : {doc}"),
        None => writeln!(out, "{doc}"),
    }
}

/// The int64 field `key` of an `Info` reply.
fn info_int(doc: &DocumentRef<'_>, key: &str) -> CmdResult<i64> {
    match doc.root().get(key) {
        Some(Value::Int64(n)) => Ok(n),
        _ => Err(Failure::Fatal(anyhow::anyhow!(
            "the server reply has no int64 field '{key}'"
        ))),
    }
}

/// Runs `find` and prints every document, as `query` and `scan` do.
fn run_find(client: &mut Client, find: &FindRequest<'_>, out: &mut impl Write) -> CmdResult<()> {
    let mut cursor = client.find(find)?;
    while let Some(doc) = cursor.next_document()? {
        print_document(out, &doc)?;
    }
    Ok(())
}

/// Prints the models, one `name [schema]` line each.
fn run_models(client: &mut Client, out: &mut impl Write) -> CmdResult<()> {
    let mut cursor = client.list_models()?;
    while let Some(doc) = cursor.next_document()? {
        let root = doc.root();
        let Some(Value::String(name)) = root.get("name") else {
            return Err(Failure::Fatal(anyhow::anyhow!("a model has no name")));
        };
        match root.get("schema") {
            Some(schema) => writeln!(out, "{name} {schema}")?,
            None => writeln!(out, "{name}")?,
        }
    }
    Ok(())
}

/// Prints the indexes of `model`: name, fields and unique or non-unique.
fn run_indexes(client: &mut Client, model: &str, out: &mut impl Write) -> CmdResult<()> {
    let mut cursor = client.list_indexes(model)?;
    while let Some(doc) = cursor.next_document()? {
        let root = doc.root();
        let (Some(Value::String(name)), Some(Value::Array(fields)), Some(Value::Bool(unique))) =
            (root.get("name"), root.get("fields"), root.get("unique"))
        else {
            return Err(Failure::Fatal(anyhow::anyhow!("an index has a bad shape")));
        };
        let fields: Vec<&str> = fields
            .iter()
            .filter_map(|f| match f {
                Value::String(s) => Some(s),
                _ => None,
            })
            .collect();
        let fields = serde_json::to_string(&fields)
            .map_err(|e| Failure::Document(DocumentError::Json(e)))?;
        let kind = if unique { "unique" } else { "non-unique" };
        writeln!(out, "{name} {fields} {kind}")?;
    }
    Ok(())
}

/// Runs `create-model`, with the schema as a document when there is one.
fn create_model(
    client: &mut Client,
    name: &str,
    schema: Option<&str>,
    out: &mut impl Write,
) -> CmdResult<()> {
    let mut buf = Vec::new();
    let doc = match schema {
        Some(text) => {
            schema_document(text, &mut buf)?;
            Some(DocumentRef::parse(&buf)?)
        }
        None => None,
    };
    client.create_model(name, doc.as_ref())?;
    writeln!(out, "OK")?;
    Ok(())
}

/// Runs `insert` or `replace` (with an `_id` argument): builds the document
/// with its `_id` and sends it. `insert` prints the generated `_id`.
fn write_document(
    client: &mut Client,
    model: &str,
    id: Option<&str>,
    json: &str,
    out: &mut impl Write,
) -> CmdResult<()> {
    let mut buf = Vec::new();
    if let Some(id) = id {
        document_with_id(id.parse()?, json, &mut buf)?;
        client.replace(model, &DocumentRef::parse(&buf)?)?;
        writeln!(out, "OK")?;
    } else {
        document_with_id(Uuid::now_v7()?, json, &mut buf)?;
        let id = client.insert(model, &DocumentRef::parse(&buf)?)?;
        writeln!(out, "{id}")?;
    }
    Ok(())
}

/// Runs `find` (by `_id`) or `delete`.
fn by_id(
    client: &mut Client,
    model: &str,
    id: &str,
    delete: bool,
    out: &mut impl Write,
) -> CmdResult<()> {
    let id: Uuid = id.parse()?;
    if delete {
        let message = if client.delete_by_id(model, id)? {
            "(deleted)"
        } else {
            "(not found)"
        };
        writeln!(out, "{message}")?;
    } else {
        match client.find_by_id(model, id)? {
            Some(doc) => writeln!(out, "{doc}")?,
            None => writeln!(out, "(nil)")?,
        }
    }
    Ok(())
}

/// What `query`, `scan`, `count` and `explain` take from the line.
struct Selection<'a> {
    model: &'a str,
    filter: Option<&'a str>,
    projection: Option<&'a str>,
    words: &'a [Cow<'a, str>],
}

impl<'a> Selection<'a> {
    /// A selection with a filter only.
    const fn new(model: &'a str, filter: Option<&'a str>) -> Self {
        Self {
            model,
            filter,
            projection: None,
            words: &[],
        }
    }
}

/// Which read a [`Selection`] runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Read {
    /// `query` and `scan`.
    Query,
    Count,
    Explain,
}

/// Runs `query`, `scan`, `count` or `explain`.
fn select(
    client: &mut Client,
    read: Read,
    sel: &Selection<'_>,
    out: &mut impl Write,
) -> CmdResult<()> {
    let (mut filter_buf, mut proj_buf) = (Vec::new(), Vec::new());
    query::parse_json(sel.filter.unwrap_or("{}"), &mut filter_buf)?;
    let filter = DocumentRef::parse(&filter_buf)?;
    if read == Read::Count {
        writeln!(out, "{}", client.count(sel.model, Some(&filter))?)?;
        return Ok(());
    }
    let projection = match sel.projection {
        Some(text) => {
            query::parse_json(text, &mut proj_buf)?;
            Some(DocumentRef::parse(&proj_buf)?)
        }
        None => None,
    };
    let options = cli::parse_query_options(sel.words)?;
    let find = FindRequest {
        model: sel.model,
        filter,
        projection,
        skip: options.skip,
        limit: options.limit,
        reverse: options.reverse,
    };
    if read == Read::Explain {
        writeln!(out, "{}", client.explain(&find)?)?;
    } else {
        run_find(client, &find, out)?;
    }
    Ok(())
}

/// Runs `aggregate`: one line per output document, or the plan.
fn aggregate(
    client: &mut Client,
    model: &str,
    pipeline: &str,
    explain: bool,
    out: &mut impl Write,
) -> CmdResult<()> {
    let mut buf = Vec::new();
    query::parse_pipeline(pipeline, &mut buf)?;
    let pipeline = DocumentRef::parse(&buf)?;
    if explain {
        writeln!(out, "{}", client.explain_aggregate(model, &pipeline)?)?;
    } else {
        let mut cursor = client.aggregate(model, &pipeline)?;
        while let Some(doc) = cursor.next_document()? {
            writeln!(out, "{doc}")?;
        }
    }
    Ok(())
}

/// Runs `verify`, `checkpoint` or `stats`: one `OK key=value ...` line from
/// the int64 fields of the `Info` reply.
fn info_line(client: &mut Client, command: &str, out: &mut impl Write) -> CmdResult<()> {
    match command {
        "verify" => {
            let info = client.verify()?;
            writeln!(
                out,
                "OK height={} entries={} node_pages={} overflow_pages={}",
                info_int(&info, "height")?,
                info_int(&info, "entries")?,
                info_int(&info, "node_pages")?,
                info_int(&info, "overflow_pages")?,
            )?;
        }
        "checkpoint" => {
            let info = client.checkpoint()?;
            writeln!(
                out,
                "OK wal_bytes={}->{}",
                info_int(&info, "wal_before")?,
                info_int(&info, "wal_after")?,
            )?;
        }
        _ => {
            let info = client.stats()?;
            writeln!(
                out,
                "OK hits={} misses={} evictions={} write_backs={}",
                info_int(&info, "hits")?,
                info_int(&info, "misses")?,
                info_int(&info, "evictions")?,
                info_int(&info, "write_backs")?,
            )?;
        }
    }
    Ok(())
}

/// Runs `commit` or `abort`. Success or failure, the transaction is closed
/// afterwards (a doomed one is closed as an abort).
fn finish_transaction(
    client: &mut Client,
    commit: bool,
    in_txn: &mut bool,
    out: &mut impl Write,
) -> CmdResult<()> {
    *in_txn = false;
    if commit {
        client.commit()?;
    } else {
        client.abort()?;
    }
    writeln!(out, "OK")?;
    Ok(())
}

/// Parses and runs one line. Updates `in_txn`, which says whether the
/// connection has an open transaction.
fn response(
    line: &str,
    client: &mut Client,
    in_txn: &mut bool,
    out: &mut impl Write,
) -> CmdResult<Flow> {
    match cli::parse_line(line)? {
        ParsedCommand::CreateModel { name, schema } => {
            create_model(client, &name, schema.as_deref(), out)?;
        }
        ParsedCommand::DropModel { name } => {
            client.drop_model(&name)?;
            writeln!(out, "OK")?;
        }
        ParsedCommand::Models => run_models(client, out)?,
        ParsedCommand::Insert { model, json } => write_document(client, &model, None, &json, out)?,
        ParsedCommand::Replace { model, id, json } => {
            write_document(client, &model, Some(&id), &json, out)?;
        }
        ParsedCommand::Find { model, id } => by_id(client, &model, &id, false, out)?,
        ParsedCommand::Delete { model, id } => by_id(client, &model, &id, true, out)?,
        ParsedCommand::Scan { model } => {
            let sel = Selection::new(&model, None);
            select(client, Read::Query, &sel, out)?;
        }
        ParsedCommand::Query {
            model,
            filter,
            projection,
            words,
        } => {
            let sel = Selection {
                model: &model,
                filter: filter.as_deref(),
                projection: projection.as_deref(),
                words: &words,
            };
            select(client, Read::Query, &sel, out)?;
        }
        ParsedCommand::Count { model, filter } => {
            let sel = Selection::new(&model, filter.as_deref());
            select(client, Read::Count, &sel, out)?;
        }
        ParsedCommand::Explain { model, filter } => {
            let sel = Selection::new(&model, Some(&filter));
            select(client, Read::Explain, &sel, out)?;
        }
        ParsedCommand::Aggregate {
            model,
            pipeline,
            explain,
        } => aggregate(client, &model, &pipeline, explain, out)?,
        ParsedCommand::UpdateMany {
            model,
            filter,
            update,
        } => update_command(client, &model, &filter, &update, false, out)?,
        ParsedCommand::UpdateOne {
            model,
            filter,
            update,
        } => update_command(client, &model, &filter, &update, true, out)?,
        ParsedCommand::DeleteMany { model, filter } => {
            let mut buf = Vec::new();
            query::parse_json(&filter, &mut buf)?;
            let n = client.delete_many(&model, &DocumentRef::parse(&buf)?)?;
            writeln!(out, "deleted={n}")?;
        }
        ParsedCommand::CreateIndex {
            model,
            name,
            fields,
            unique,
        } => {
            let paths = cli::parse_index_fields(&fields)?;
            client.create_index(&model, &name, &paths, unique)?;
            writeln!(out, "OK")?;
        }
        ParsedCommand::DropIndex { model, name } => {
            client.drop_index(&model, &name)?;
            writeln!(out, "OK")?;
        }
        ParsedCommand::Indexes { model } => run_indexes(client, &model, out)?,
        ParsedCommand::Begin => {
            client.begin()?;
            *in_txn = true;
            writeln!(out, "OK")?;
        }
        ParsedCommand::BeginRead => {
            client.begin_read()?;
            *in_txn = true;
            writeln!(out, "OK")?;
        }
        ParsedCommand::Commit => finish_transaction(client, true, in_txn, out)?,
        ParsedCommand::Abort => finish_transaction(client, false, in_txn, out)?,
        ParsedCommand::Verify => info_line(client, "verify", out)?,
        ParsedCommand::Checkpoint => info_line(client, "checkpoint", out)?,
        ParsedCommand::Stats => info_line(client, "stats", out)?,
        ParsedCommand::Exit => return Ok(Flow::Exit),
    }
    Ok(Flow::Continue)
}

/// Runs `update-many` or `update-one` and prints the counts.
fn update_command(
    client: &mut Client,
    model: &str,
    filter: &str,
    update: &str,
    one: bool,
    out: &mut impl Write,
) -> CmdResult<()> {
    let (mut filter_buf, mut update_buf) = (Vec::new(), Vec::new());
    query::parse_json(filter, &mut filter_buf)?;
    query::parse_json(update, &mut update_buf)?;
    let (filter, update) = (
        DocumentRef::parse(&filter_buf)?,
        DocumentRef::parse(&update_buf)?,
    );
    let result = if one {
        client.update_one(model, &filter, &update)?
    } else {
        client.update_many(model, &filter, &update)?
    };
    writeln!(
        out,
        "matched={} modified={}",
        result.matched, result.modified
    )?;
    Ok(())
}

/// Prints the prompt and reads one line. `None` at the end of input; a line
/// that is not valid UTF-8 comes back as an inner error, so the loop goes on.
fn read_line() -> anyhow::Result<Option<Result<String, Failure>>> {
    let mut stdout = std::io::stdout();
    write!(stdout, "$ ")?;
    stdout.flush()?;
    let mut buffer = Vec::new();
    if std::io::stdin().lock().read_until(b'\n', &mut buffer)? == 0 {
        return Ok(None);
    }
    Ok(Some(String::from_utf8(buffer).map_err(|_| {
        Failure::Cli(CliError::Input(String::from("line is not valid UTF-8")))
    })))
}

/// Prints a failed command. Returns the error if it ends the session.
fn report(failure: Failure, out: &mut impl Write) -> anyhow::Result<()> {
    match failure {
        Failure::Fatal(e) => Err(e),
        Failure::Cli(CliError::Parse(e)) => Ok(e.print()?),
        other => {
            writeln!(out, "{other}")?;
            if matches!(other, Failure::Server { doomed: true, .. }) {
                writeln!(out, "the transaction is doomed: run `abort`")?;
            }
            Ok(out.flush()?)
        }
    }
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let mut client = Client::connect(args.connect.as_str(), &ClientConfig::default())
        .with_context(|| format!("cannot connect to {}", args.connect))?;
    let mut in_txn = false;
    while let Some(line) = read_line()? {
        let mut out = std::io::stdout().lock();
        let result = line.and_then(|line| {
            let line = line.trim();
            if line.is_empty() {
                return Ok(Flow::Continue);
            }
            let result = response(line, &mut client, &mut in_txn, &mut out);
            if let Err(Failure::Server { txn_state, .. }) = &result
                && !matches!(txn_state, TxnState::Open | TxnState::Doomed)
            {
                in_txn = false;
            }
            result
        });
        match result {
            Ok(Flow::Exit) => break,
            Ok(Flow::Continue) => {}
            Err(failure) => report(failure, &mut out)?,
        }
    }
    if in_txn {
        // The server aborts the transaction when the connection closes.
        let mut out = std::io::stdout().lock();
        writeln!(out, "transaction aborted")?;
        out.flush()?;
    }
    Ok(())
}
