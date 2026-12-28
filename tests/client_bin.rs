//! Parity of `ceiba-client` with the REPL (phase 11, step 11): the same script
//! runs through the REPL on its own database and through `ceiba-client` against
//! an in-process server, and the transcripts must match after a minimal
//! normalisation.
//!
//! Scripts are sent one line at a time and the driver waits for the next
//! prompt, so a line can use `{id}`: the last UUID printed so far.
//!
//! Normalisation (the only differences that are legitimate):
//! - every UUID becomes `<uuid>` (the ids are random);
//! - the layer prefix of an error line (`Catalog error: `, `Query error: `,
//!   ...) and the client's `Server error: ` both become `error: `, because
//!   the wire carries the message but not the layer (see `ceiba-client.rs`);
//! - the numbers of `stats` and `checkpoint` lines (counters and WAL sizes
//!   depend on the history of the process).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use ceiba::catalog::Database;
use ceiba::server::{Server, ServerConfig, ServerHandle};
use ceiba::storage::pager::disk::PagerOptions;
use tempfile::TempDir;

/// A server on a temporary database and a loopback port chosen by the OS.
struct TestServer {
    rt: tokio::runtime::Runtime,
    handle: Option<ServerHandle>,
    _dir: TempDir,
}

impl TestServer {
    fn start() -> anyhow::Result<Self> {
        let dir = tempfile::tempdir()?;
        let db = Database::create(&dir.path().join("t.db"), PagerOptions::default())?;
        let rt = tokio::runtime::Runtime::new()?;
        let config = ServerConfig::new(SocketAddr::from(([127, 0, 0, 1], 0)));
        // `start` returns once the listener is bound, so the address accepts
        // connections.
        let handle = rt.block_on(Server::start(config, db))?;
        Ok(Self {
            rt,
            handle: Some(handle),
            _dir: dir,
        })
    }

    fn addr(&self) -> anyhow::Result<SocketAddr> {
        Ok(self.handle.as_ref().context("stopped")?.addr())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        let handle = self.handle.take().context("already stopped")?;
        self.rt.block_on(handle.shutdown())?;
        Ok(())
    }
}

/// In a script line, stands for the last UUID printed so far.
const ID_PLACEHOLDER: &str = concat!("{", "id", "}");

/// A child process driven line by line.
struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
}

impl Session {
    fn spawn(mut command: Command) -> anyhow::Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;
        Ok(Self {
            child,
            stdin: Some(stdin),
            stdout,
        })
    }

    /// Reads until the output ends with a prompt: the process is waiting for
    /// the next line.
    fn read_to_prompt(&mut self) -> anyhow::Result<String> {
        let mut seen = Vec::new();
        let mut chunk = [0u8; 4096];
        while !seen.ends_with(b"$ ") {
            let n = self.stdout.read(&mut chunk)?;
            ensure!(n != 0, "process closed stdout early: {seen:?}");
            seen.extend_from_slice(chunk.get(..n).unwrap_or_default());
        }
        Ok(String::from_utf8(seen)?)
    }

    /// Runs `lines` and returns the whole transcript.
    fn run(mut self, lines: &[&str]) -> anyhow::Result<String> {
        let mut transcript = self.read_to_prompt()?;
        let mut last_id = String::new();
        for line in lines {
            // UUID v7 ids of the same millisecond are not ordered: wait for
            // the clock to tick so scan order is insertion order.
            std::thread::sleep(Duration::from_millis(2));
            let line = line.replace(ID_PLACEHOLDER, &last_id);
            let stdin = self.stdin.as_mut().context("stdin closed")?;
            stdin.write_all(line.as_bytes())?;
            stdin.write_all(b"\n")?;
            stdin.flush()?;
            if line == "exit" {
                break;
            }
            let reply = self.read_to_prompt()?;
            if let Some(id) = last_uuid(&reply) {
                last_id = id;
            }
            transcript.push_str(&reply);
        }
        drop(self.stdin.take());
        let mut rest = String::new();
        self.stdout.read_to_string(&mut rest)?;
        transcript.push_str(&rest);
        let status = self.child.wait()?;
        ensure!(status.success(), "process exited with {status}");
        Ok(transcript)
    }
}

fn is_uuid(bytes: &[u8]) -> bool {
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

/// Calls `f` with each UUID-shaped token and each other character.
fn scan_uuids(text: &str, mut f: impl FnMut(Result<&str, char>)) {
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        match rest.get(..36) {
            Some(head) if is_uuid(head.as_bytes()) => {
                f(Ok(head));
                rest = rest.get(36..).unwrap_or_default();
            }
            _ => {
                f(Err(c));
                rest = rest.get(c.len_utf8()..).unwrap_or_default();
            }
        }
    }
}

fn last_uuid(text: &str) -> Option<String> {
    let mut last = None;
    scan_uuids(text, |t| {
        if let Ok(id) = t {
            last = Some(id.to_owned());
        }
    });
    last
}

/// The normalisation described in the module comment.
fn normalise(transcript: &str) -> String {
    let mut text = String::new();
    scan_uuids(transcript, |t| match t {
        Ok(_) => text.push_str("<uuid>"),
        Err(c) => text.push(c),
    });
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        let mut prompts = String::new();
        let mut body = line;
        while let Some(rest) = body.strip_prefix("$ ") {
            prompts.push_str("$ ");
            body = rest;
        }
        out.push_str(&prompts);
        if let Some(rest) = [
            "Catalog error: ",
            "Query error: ",
            "Pager error: ",
            "Engine error: ",
            "Document error: ",
            "Server error: ",
        ]
        .iter()
        .find_map(|p| body.strip_prefix(p))
        {
            out.push_str("error: ");
            // The server answers `commit` and `abort` without a transaction
            // itself (`conn.rs`), not with the pager's `Display` text.
            out.push_str(if rest == "no transaction is open\n" {
                "No transaction in progress\n"
            } else {
                rest
            });
        } else if body.starts_with("OK hits=") {
            out.push_str("OK stats\n");
        } else if body.starts_with("OK wal_bytes=") {
            out.push_str("OK checkpoint\n");
        } else {
            out.push_str(body);
        }
    }
    out
}

fn repl(db: &std::path::Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_ceiba-repl"));
    c.arg(db);
    c
}

fn client(addr: SocketAddr) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_ceiba-client"));
    c.arg("--connect").arg(addr.to_string());
    c
}

/// Runs `lines` through both programs and compares the normalised output.
/// Returns the client's normalised transcript for extra checks.
fn parity(lines: &[&str]) -> anyhow::Result<String> {
    let dir = tempfile::tempdir()?;
    let repl_out = Session::spawn(repl(&dir.path().join("repl.db")))?.run(lines)?;
    let server = TestServer::start()?;
    let client_out = Session::spawn(client(server.addr()?))?.run(lines)?;
    let (a, b) = (normalise(&repl_out), normalise(&client_out));
    if a != b {
        bail!("outputs differ\nscript: {lines:#?}\n--- repl ---\n{a}\n--- client ---\n{b}");
    }
    Ok(b)
}

/// Seeds model `m` with a=1..=4 (`b` is a string with a space).
const SEED: [&str; 5] = [
    "create-model m",
    "insert m { \"a\" : 1, \"b\" : \"x y\" }",
    "insert m { \"a\" : 2, \"b\" : \"x y\" }",
    "insert m { \"a\" : 3, \"b\" : \"z\" }",
    "insert m { \"a\" : 4, \"b\" : \"z\" }",
];

fn with_seed(rest: &[&'static str]) -> Vec<&'static str> {
    SEED.iter().chain(rest).copied().collect()
}

#[test]
fn documents_round_trip() -> anyhow::Result<()> {
    let out = parity(&[
        "create-model users { \"type\" : \"object\", \"required\" : [\"name\"] }",
        "create-model plain",
        "create-model plain",
        "models",
        "insert users { \"a\" : 1 }",
        "insert users { \"name\" : \"ada\", \"tags\" : [1, 2.5, null, true] }",
        "find users {id}",
        "replace users {id} { \"name\" : \"grace\", \"when\" : { \"$date\" : \"2024-01-02T03:04:05Z\" } }",
        "find users {id}",
        "replace users {id} { \"a\" : 1 }",
        "delete users {id}",
        "delete users {id}",
        "find users {id}",
        "replace users {id} { \"name\" : \"x\" }",
        "find users not-a-uuid",
        "find nope {id}",
        "scan users",
        "scan nope",
        "drop-model plain",
        "drop-model plain",
        "models",
        "exit",
    ])?;
    ensure!(out.contains("(nil)") && out.contains("(deleted)") && out.contains("(not found)"));
    Ok(())
}

#[test]
fn queries_with_options() -> anyhow::Result<()> {
    let out = parity(&with_seed(&[
        "scan m",
        "query m",
        "query m { \"a\" : { \"$gt\" : 1 } }",
        "query m { \"b\" : \"x y\" } { \"a\" : 1, \"_id\" : 0 }",
        "query m {} { \"a\" : 1 } skip 1 limit 2",
        "query m {} {\"a\":1,\"_id\":0} reverse",
        "query m {} reverse limit 1",
        "query m { \"$or\" : [ { \"a\" : 1 }, { \"a\" : 4 } ] }",
        "query m {} skip",
        "query m {} bogus",
        "query m { \"a\" : ",
        "query m { \"a\" : { \"$nope\" : 1 } }",
        "query nope",
        "count m",
        "count m { \"b\" : \"z\" }",
        "count m { \"b\" : { \"$bad\" : 1 } }",
        "explain m { \"a\" : 1 }",
        "explain m { \"_id\" : { \"$uuid\" : \"01890000-0000-7000-8000-000000000000\" } }",
        "explain m {}",
        "explain nope {}",
    ]))?;
    ensure!(out.contains("CollectionScan") && out.contains("IdLookup"));
    Ok(())
}

#[test]
fn updates_and_deletes() -> anyhow::Result<()> {
    let out = parity(&with_seed(&[
        "update-one m { \"a\" : 1 } { \"$set\" : { \"z\" : 7 } }",
        "update-many m { \"b\" : \"z\" } { \"$inc\" : { \"a\" : 10 } }",
        "update-many m { \"a\" : 99 } { \"$set\" : { \"z\" : 1 } }",
        "update-many m {} { \"$unset\" : { \"z\" : 1 } }",
        "update-many m {} { \"$set\" : { \"_id\" : 1 } }",
        "update-many m {} { \"$bogus\" : { \"a\" : 1 } }",
        "update-many m {} { \"$inc\" : { \"b\" : 1 } }",
        "update-many m {}",
        "update-many nope {} { \"$set\" : { \"a\" : 1 } }",
        "scan m",
        "delete-many m { \"a\" : { \"$gt\" : 10 } }",
        "delete-many m {}",
        "delete-many m",
        "count m",
    ]))?;
    ensure!(out.contains("matched=") && out.contains("deleted="));
    Ok(())
}

#[test]
fn indexes_and_unique_violations() -> anyhow::Result<()> {
    let out = parity(&with_seed(&[
        "create-index m by_a '[\"a\"]'",
        "create-index m by_ab '[\"a\",\"b\"]' unique",
        "create-index m by_ab '[\"a\"]'",
        "create-index m x a",
        "create-index m x '[1]'",
        "create-index m x '[\"a\"]' bogus",
        "create-index m x",
        "create-index nope x '[\"a\"]'",
        "indexes m",
        "indexes nope",
        "explain m { \"a\" : 2 }",
        "query m { \"a\" : { \"$gte\" : 3 } }",
        "insert m { \"a\" : 1, \"b\" : \"x y\" }",
        "create-index m u_b '[\"b\"]' unique",
        "verify",
        "drop-index m by_a",
        "drop-index m by_a",
        "indexes m",
        "explain m { \"a\" : 2 }",
        "verify",
    ]))?;
    ensure!(
        out.contains("non-unique") && out.contains("unique\n"),
        "{out}"
    );
    Ok(())
}

#[test]
fn aggregation() -> anyhow::Result<()> {
    let out = parity(&with_seed(&[
        "aggregate m [ { \"$match\" : { \"a\" : { \"$gt\" : 1 } } }, { \"$sort\" : { \"a\" : -1 } }, { \"$project\" : { \"a\" : 1, \"_id\" : 0 } } ]",
        "aggregate m '[{\"$group\":{\"_id\":\"$b\",\"n\":{\"$count\":{}},\"s\":{\"$sum\":\"$a\"}}},{\"$sort\":{\"_id\":1}}]'",
        "aggregate m [{\"$skip\":1},{\"$limit\":2},{\"$project\":{\"a\":1,\"_id\":0}}]",
        "aggregate m [{\"$count\":\"n\"}]",
        "aggregate m [{\"$limit\":1}] explain",
        "create-index m by_a '[\"a\"]'",
        "aggregate m [{\"$sort\":{\"a\":1}}] explain",
        "aggregate m [{\"$sort\":{\"a\":1}},{\"$project\":{\"a\":1,\"_id\":0}}]",
        "aggregate m [{\"$bogus\":1}]",
        "aggregate m '{\"a\":1}'",
        "aggregate nope [{\"$limit\":1}]",
    ]))?;
    ensure!(
        out.contains("IndexScan by_a") && out.contains("CollectionScan"),
        "{out}"
    );
    Ok(())
}

#[test]
fn transactions() -> anyhow::Result<()> {
    let out = parity(&[
        "create-model m",
        "create-index m u '[\"a\"]' unique",
        "insert m {\"a\":1}",
        "begin",
        "begin",
        "insert m {\"a\":2}",
        "count m",
        "commit",
        "commit",
        "abort",
        "begin",
        "insert m {\"a\":3}",
        "abort",
        "count m",
        "begin",
        "insert m {\"a\":2}",
        "count m",
        "scan m",
        "commit",
        "begin",
        "update-many m {\"a\":1} {\"$set\":{\"b\":1}}",
        "checkpoint",
        "stats",
        "verify",
        "create-model other",
        "drop-model other",
        "commit",
        "begin",
        "insert m {\"a\":9}",
    ])?;
    ensure!(out.contains("run `abort`") && out.ends_with("transaction aborted\n"));
    Ok(())
}

#[test]
fn doomed_transaction_hints_abort() -> anyhow::Result<()> {
    let out = parity(&[
        "create-model m",
        "create-index m u '[\"a\"]' unique",
        "insert m {\"a\":1}",
        "begin",
        "insert m {\"a\":2}",
        "insert m {\"a\":1}",
        "count m",
        "abort",
        "count m",
        "exit",
    ])?;
    ensure!(out.matches("run `abort`").count() == 1, "{out}");
    Ok(())
}

#[test]
fn info_commands_and_syntax_errors() -> anyhow::Result<()> {
    parity(&with_seed(&[
        "checkpoint",
        "stats",
        "verify",
        "",
        "   ",
        "bogus",
        "insert m",
        "insert m 'not json'",
        "insert m { \"a\" : ",
        "insert m \"unterminated",
        "begin extra",
        "help",
        "scan m",
        "exit",
    ]))?;
    Ok(())
}

#[test]
fn connection_refused_exits_non_zero() -> anyhow::Result<()> {
    // Bind and drop a listener: the port is free and nothing listens on it.
    let addr = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let output = client(addr)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;
    ensure!(!output.status.success());
    ensure!(output.stdout.is_empty());
    let err = String::from_utf8(output.stderr)?;
    ensure!(err.contains("cannot connect to"), "stderr: {err:?}");
    Ok(())
}

#[test]
fn server_shutdown_ends_the_client_with_a_message() -> anyhow::Result<()> {
    let mut server = TestServer::start()?;
    let mut child = client(server.addr()?)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().context("no stdin")?;
    let mut stdout = child.stdout.take().context("no stdout")?;
    stdin.write_all(b"create-model m\n")?;
    stdin.flush()?;
    // The reply and the next prompt prove the client is connected.
    let mut seen = Vec::new();
    let mut chunk = [0u8; 64];
    while !seen.ends_with(b"OK\n$ ") {
        let n = stdout.read(&mut chunk)?;
        ensure!(n != 0, "client closed stdout early: {seen:?}");
        seen.extend_from_slice(chunk.get(..n).unwrap_or_default());
    }
    server.stop()?;
    stdin.write_all(b"count m\n")?;
    stdin.flush()?;
    drop(stdin);
    let mut err = String::new();
    child
        .stderr
        .take()
        .context("no stderr")?
        .read_to_string(&mut err)?;
    let status = child.wait()?;
    ensure!(!status.success(), "client should fail after the shutdown");
    ensure!(!err.is_empty(), "no message on stderr");
    Ok(())
}

#[test]
fn begin_read_holds_a_snapshot_and_refuses_writes() -> anyhow::Result<()> {
    // `begin-read` exists only in the client (the REPL has no snapshot
    // commands), so this script has no parity run.
    let server = TestServer::start()?;
    let out = Session::spawn(client(server.addr()?))?.run(&[
        "create-model m",
        "insert m {\"a\":1}",
        "begin-read",
        "count m",
        "insert m {\"a\":2}",
        "begin-read",
        "commit",
        "count m",
        "begin-read",
        "abort",
        "begin-read",
    ])?;
    // begin-read, count, refused insert, nested begin-read, commit, count
    // (the refused insert did not happen), begin-read, abort, begin-read.
    let want = "$ OK\n$ 1\n$ error: the transaction is read-only\n\
                $ error: a transaction is already open\n$ OK\n$ 1\n$ OK\n$ OK\n$ OK\n\
                $ transaction aborted\n";
    let out = normalise(&out);
    ensure!(out.ends_with(want), "{out}");
    Ok(())
}

/// `{"a":{"a":...{}}}` with `levels` objects.
fn nested_objects(levels: usize) -> String {
    let inner = levels.saturating_sub(1);
    format!("{}{{}}{}", "{\"a\":".repeat(inner), "}".repeat(inner))
}

/// `[[...[]]]` with `levels` arrays.
fn nested_arrays(levels: usize) -> String {
    format!("{}{}", "[".repeat(levels), "]".repeat(levels))
}

#[test]
fn documents_at_the_depth_limit_match() -> anyhow::Result<()> {
    // The root object is depth 1, so `d` holds `MAX_DEPTH - 1` levels and the
    // whole document is at the limit.
    let levels = ceiba::document::MAX_DEPTH.saturating_sub(1);
    let object = nested_objects(levels);
    let array = nested_arrays(levels);
    // A schema of depth 99, the deepest the descriptor allows.
    let schema = format!(
        "{{\"type\":\"object\",\"properties\":{{\"d\":{}{{\"type\":\"object\"}}{}}}}}",
        "{\"type\":\"object\",\"properties\":{\"a\":".repeat(48),
        "}}".repeat(48)
    );
    // 24 `$and`/`$or` levels around `n` with a chain of `$not`: depth 100 for
    // 50 of them, which keeps `$gt: 0`; 49 flip it.
    let logic = |nots: usize| {
        let mut open = String::new();
        let mut close = String::new();
        for level in 0..24 {
            open.push_str(if level % 2 == 0 {
                "{\"$and\":["
            } else {
                "{\"$or\":["
            });
            close.push_str("]}");
        }
        format!(
            "{open}{{\"n\":{}{{\"$gt\":0}}{}}}{close}",
            "{\"$not\":".repeat(nots),
            "}".repeat(nots)
        )
    };
    let lines = [
        "create-model plain".to_owned(),
        format!("create-model deep {schema}"),
        format!("insert plain {{\"d\":{object},\"n\":5}}"),
        format!("insert plain {{\"d\":{array},\"n\":-5}}"),
        format!("insert deep {{\"d\":{object},\"n\":5}}"),
        // Refused by the schema: `d` must be an object.
        format!("insert deep {{\"d\":{array},\"n\":-5}}"),
        "scan plain".to_owned(),
        "scan deep".to_owned(),
        format!("query plain {{\"d\":{object}}}"),
        format!("query plain {{\"d\":{array}}}"),
        format!("count deep {{\"d\":{object}}}"),
        format!("count plain {}", logic(50)),
        format!("query plain {}", logic(49)),
        "exit".to_owned(),
    ];
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let out = parity(&refs)?;
    // Both programs print the deep documents, not just something.
    for (d, n) in [(&object, 5), (&array, -5)] {
        let doc = format!("\"d\":{d},\"n\":{n}}}");
        ensure!(out.contains(&doc), "the output has no deep document");
    }
    ensure!(
        out.matches(&format!("\"d\":{object},\"n\":5}}")).count() == 3,
        "the object document: scan of `plain`, scan of `deep`, query of `plain`\n{out}"
    );
    ensure!(out.contains("does not match the schema at 'd'"), "{out}");
    // The array document: scan and equality query of `plain`, and the query
    // with the odd `$not` chain (the only one with a negative `n`).
    ensure!(
        out.matches(&format!("\"d\":{array},\"n\":-5}}")).count() == 3,
        "the array document\n{out}"
    );
    Ok(())
}
