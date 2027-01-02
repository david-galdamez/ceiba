//! Runs the REPL binary against a file and checks that data persists.

use std::io::{Read, Write};
use std::process::{Command, Stdio};

fn run_repl(db: &std::path::Path, input: impl AsRef<[u8]>) -> anyhow::Result<String> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ceiba-repl"))
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("no stdin"))?
        .write_all(input.as_ref())?;
    let output = child.wait_with_output()?;
    anyhow::ensure!(
        output.status.success(),
        "repl exited with {}",
        output.status
    );
    Ok(String::from_utf8(output.stdout)?)
}

#[test]
fn data_survives_restart_and_eof_ends_repl() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    run_repl(&db, "create-model m\ninsert m '{\"a\":1}'\nexit\n")?;
    // No `exit`: the process must end on EOF.
    let out = run_repl(&db, "scan m\n")?;
    anyhow::ensure!(out.contains("\"a\":1"), "unexpected output: {out:?}");
    Ok(())
}

#[test]
fn killed_repl_recovers_on_next_start() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    let mut child = Command::new(env!("CARGO_BIN_EXE_ceiba-repl"))
        .arg(&db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("no stdin"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("no stdout"))?;
    stdin.write_all(b"create-model m\ninsert m {\"a\":1}\n")?;
    stdin.flush()?;

    // Stdin stays open, so read until both replies arrived (prompts have no newline).
    let mut seen = String::new();
    let mut chunk = [0u8; 256];
    while !(seen.contains("OK\n")
        && seen
            .lines()
            .any(|l| l.contains('-') && l.trim_start_matches("$ ").len() == 36))
    {
        let n = stdout.read(&mut chunk)?;
        anyhow::ensure!(n != 0, "repl closed stdout early: {seen:?}");
        seen.push_str(&String::from_utf8_lossy(chunk.get(..n).unwrap_or_default()));
    }
    child.kill()?;
    child.wait()?;
    drop(stdin);

    let wal_len = std::fs::metadata(ceiba::storage::wal::log::wal_path(&db))?.len();
    anyhow::ensure!(
        wal_len > 32,
        "wal should hold the operations, len {wal_len}"
    );

    let out = run_repl(&db, "scan m\n")?;
    anyhow::ensure!(
        out.starts_with("recovered 2 operations"),
        "unexpected output: {out:?}"
    );
    anyhow::ensure!(out.contains("\"a\":1"), "missing document: {out:?}");
    Ok(())
}

#[test]
fn clean_exit_prints_no_recovery() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    run_repl(&db, "create-model m\ninsert m {\"a\":1}\nexit\n")?;
    let out = run_repl(&db, "scan m\n")?;
    anyhow::ensure!(!out.contains("recovered"), "unexpected output: {out:?}");
    Ok(())
}

#[test]
fn inserted_document_survives_restart() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    let out = run_repl(
        &db,
        "create-model people\ninsert people '{\"name\":\"ada\"}'\nexit\n",
    )?;
    // Output is "$ <uuid>\n"; the uuid is the 36-char token after the prompt.
    let id = out
        .lines()
        .flat_map(str::split_whitespace)
        .find(|t| t.len() == 36 && t.contains('-'))
        .ok_or_else(|| anyhow::anyhow!("no uuid in {out:?}"))?;
    let out = run_repl(&db, format!("find people {id}\n"))?;
    anyhow::ensure!(
        out.contains("\"name\":\"ada\""),
        "unexpected output: {out:?}"
    );
    Ok(())
}

#[test]
fn invalid_utf8_line_is_an_error_not_fatal() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    let out = run_repl(&db, b"insert m \xa8\ncreate-model m\nmodels\n")?;
    anyhow::ensure!(
        out.contains("not valid UTF-8"),
        "unexpected output: {out:?}"
    );
    anyhow::ensure!(out.contains("$ m\n"), "repl did not go on: {out:?}");
    Ok(())
}

#[test]
fn query_finds_persisted_documents_after_restart() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    run_repl(
        &db,
        "create-model m\ninsert m { \"a\" : 1 }\ninsert m { \"a\" : 2 }\nexit\n",
    )?;
    let out = run_repl(&db, "query m { \"a\" : { \"$gt\" : 1 } }\ncount m\n")?;
    anyhow::ensure!(out.contains("\"a\":2"), "unexpected output: {out:?}");
    anyhow::ensure!(!out.contains("\"a\":1"), "filter ignored: {out:?}");
    anyhow::ensure!(out.contains("2\n"), "missing count: {out:?}");
    Ok(())
}

#[test]
fn killed_after_update_many_keeps_the_update() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    run_repl(
        &db,
        "create-model m\ninsert m { \"a\" : 1 }\ninsert m { \"a\" : 2 }\nexit\n",
    )?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_ceiba-repl"))
        .arg(&db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("no stdin"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("no stdout"))?;
    stdin
        .write_all(b"update-many m { \"a\" : { \"$gte\" : 1 } } { \"$set\" : { \"z\" : 7 } }\n")?;
    stdin.flush()?;

    // Stdin stays open, so read until the result line arrived.
    let mut seen = String::new();
    let mut chunk = [0u8; 256];
    while !seen.contains("matched=2 modified=2\n") {
        let n = stdout.read(&mut chunk)?;
        anyhow::ensure!(n != 0, "repl closed stdout early: {seen:?}");
        seen.push_str(&String::from_utf8_lossy(chunk.get(..n).unwrap_or_default()));
    }
    child.kill()?;
    child.wait()?;
    drop(stdin);

    let out = run_repl(&db, "query m { \"z\" : 7 }\ncount m { \"z\" : 7 }\n")?;
    anyhow::ensure!(
        out.starts_with("recovered 1 operation "),
        "unexpected output: {out:?}"
    );
    anyhow::ensure!(out.matches("\"z\":7").count() == 2, "update lost: {out:?}");
    anyhow::ensure!(out.contains("2\n"), "missing count: {out:?}");
    Ok(())
}

#[test]
fn index_commands_round_trip() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    let out = run_repl(
        &db,
        "create-model m\n\
         create-index m by_a '[\"a\"]'\n\
         create-index m by_ab '[\"a\",\"b.c\"]' unique\n\
         indexes m\n\
         drop-index m by_a\n\
         indexes m\n\
         drop-index m by_a\n",
    )?;
    anyhow::ensure!(
        out.contains("by_a [\"a\"] non-unique\n"),
        "unexpected output: {out:?}"
    );
    anyhow::ensure!(
        out.contains("by_ab [\"a\",\"b.c\"] unique\n"),
        "unexpected output: {out:?}"
    );
    // The second listing no longer has by_a; the second drop fails.
    anyhow::ensure!(
        out.matches("by_a [").count() == 1,
        "by_a listed twice: {out:?}"
    );
    anyhow::ensure!(out.contains("Catalog error"), "no error: {out:?}");
    Ok(())
}

#[test]
fn unique_index_rejects_duplicates_and_verify_passes() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    let out = run_repl(
        &db,
        "create-model m\n\
         insert m {\"a\":1}\n\
         create-index m u '[\"a\"]' unique\n\
         insert m {\"a\":1}\n\
         insert m {\"a\":2}\n\
         update-many m {\"a\":2} {\"$set\":{\"a\":3}}\n\
         delete-many m {\"a\":1}\n\
         count m\n\
         verify\n",
    )?;
    anyhow::ensure!(out.contains("Catalog error"), "no unique error: {out:?}");
    anyhow::ensure!(out.contains("matched=1 modified=1"), "no update: {out:?}");
    anyhow::ensure!(out.contains("deleted=1"), "no delete: {out:?}");
    anyhow::ensure!(out.contains("OK height="), "verify failed: {out:?}");
    // Create-index on existing duplicates fails.
    let out = run_repl(
        &db,
        "insert m {\"a\":3}\ndrop-index m u\ncreate-index m u2 '[\"a\"]' unique\nverify\n",
    )?;
    anyhow::ensure!(out.contains("Catalog error"), "no backfill error: {out:?}");
    anyhow::ensure!(out.contains("OK height="), "verify failed: {out:?}");
    Ok(())
}

#[test]
fn explain_shows_index_id_and_scan_plans() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    let out = run_repl(
        &db,
        "create-model m\ncreate-index m by_a '[\"a\"]'\nexplain m {\"a\":1}\nexplain m {\"b\":1}\n\
         explain m {\"_id\":{\"$uuid\":\"01890000-0000-7000-8000-000000000000\"}}\n",
    )?;
    anyhow::ensure!(
        out.contains("IndexScan by_a lower "),
        "no IndexScan: {out:?}"
    );
    anyhow::ensure!(out.contains("CollectionScan"), "no CollectionScan: {out:?}");
    anyhow::ensure!(out.contains("IdLookup "), "no IdLookup: {out:?}");
    // Without the index the same filter is a collection scan.
    let out = run_repl(&db, "drop-index m by_a\nexplain m {\"a\":1}\n")?;
    anyhow::ensure!(!out.contains("IndexScan"), "index still used: {out:?}");
    Ok(())
}

#[test]
fn index_command_bad_arguments_are_input_errors() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    let out = run_repl(
        &db,
        "create-model m\n\
         create-index m x 'a'\n\
         create-index m x '[1]'\n\
         create-index m x '[\"a\"]' bogus\n\
         create-index m x\n\
         indexes nope\n",
    )?;
    anyhow::ensure!(
        out.matches("InputError: ").count() == 3,
        "expected 3 input errors: {out:?}"
    );
    anyhow::ensure!(out.contains("Catalog error"), "no unknown model: {out:?}");
    Ok(())
}

#[test]
fn indexes_persist_across_reopen() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    run_repl(
        &db,
        "create-model m\ninsert m {\"a\":1}\ncreate-index m by_a '[\"a\"]' unique\n",
    )?;
    let out = run_repl(
        &db,
        "indexes m\nexplain m {\"a\":1}\ninsert m {\"a\":1}\nverify\n",
    )?;
    anyhow::ensure!(out.contains("by_a [\"a\"] unique"), "lost index: {out:?}");
    anyhow::ensure!(out.contains("IndexScan by_a"), "lost plan: {out:?}");
    anyhow::ensure!(
        out.contains("Catalog error"),
        "unique not enforced: {out:?}"
    );
    anyhow::ensure!(out.contains("OK height="), "verify failed: {out:?}");
    Ok(())
}

/// Starts the REPL, sends `input` and waits until `until` shows in its output.
/// Returns the child (still running) and what it printed.
fn spawn_until(
    db: &std::path::Path,
    input: &[u8],
    until: &str,
) -> anyhow::Result<(
    std::process::Child,
    std::process::ChildStdin,
    std::process::ChildStdout,
)> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ceiba-repl"))
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("no stdin"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("no stdout"))?;
    stdin.write_all(input)?;
    stdin.flush()?;
    let mut seen = String::new();
    let mut chunk = [0u8; 256];
    while !seen.contains(until) {
        let n = stdout.read(&mut chunk)?;
        anyhow::ensure!(n != 0, "repl closed stdout early: {seen:?}");
        seen.push_str(&String::from_utf8_lossy(chunk.get(..n).unwrap_or_default()));
    }
    // The caller keeps `stdout` open: dropping it would make the REPL's next
    // write fail with a broken pipe and the process could exit early.
    Ok((child, stdin, stdout))
}

#[test]
fn committed_transaction_survives_restart() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    run_repl(
        &db,
        "create-model m\nbegin\ninsert m {\"a\":1}\ninsert m {\"a\":2}\ncommit\nexit\n",
    )?;
    let out = run_repl(&db, "count m\n")?;
    anyhow::ensure!(out.contains("2\n"), "unexpected output: {out:?}");
    Ok(())
}

#[test]
fn aborted_transaction_leaves_nothing() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    run_repl(
        &db,
        "create-model m\nbegin\ninsert m {\"a\":1}\nabort\nexit\n",
    )?;
    let out = run_repl(&db, "count m\n")?;
    anyhow::ensure!(out.contains("0\n"), "unexpected output: {out:?}");
    Ok(())
}

#[test]
fn killed_inside_a_transaction_loses_it() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    run_repl(&db, "create-model m\nexit\n")?;
    let (mut child, stdin, _stdout) =
        spawn_until(&db, b"begin\ninsert m {\"a\":1}\ncount m\n", "$ 1\n")?;
    child.kill()?;
    child.wait()?;
    drop(stdin);
    let out = run_repl(&db, "count m\n")?;
    anyhow::ensure!(out.contains("0\n"), "transaction leaked: {out:?}");
    Ok(())
}

#[test]
fn killed_after_commit_keeps_the_transaction() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    run_repl(&db, "create-model m\nexit\n")?;
    let (mut child, stdin, _stdout) = spawn_until(
        &db,
        b"begin\ninsert m {\"a\":1}\ncommit\ncount m\n",
        "$ 1\n",
    )?;
    child.kill()?;
    child.wait()?;
    drop(stdin);
    let out = run_repl(&db, "scan m\n")?;
    anyhow::ensure!(out.contains("\"a\":1"), "commit lost: {out:?}");
    Ok(())
}

#[test]
fn checkpoint_in_a_transaction_is_an_error_line() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    let out = run_repl(
        &db,
        "create-model m\nbegin\nbegin\ncheckpoint\ninsert m {\"a\":1}\ncommit\ncommit\ncount m\n",
    )?;
    anyhow::ensure!(out.contains("Pager error"), "no error lines: {out:?}");
    anyhow::ensure!(
        out.matches("Catalog error").count() >= 2,
        "begin twice and commit twice should both fail: {out:?}"
    );
    anyhow::ensure!(out.ends_with("1\n$ "), "repl did not go on: {out:?}");
    Ok(())
}

#[test]
fn doomed_transaction_hints_abort() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    let out = run_repl(
        &db,
        "create-model m\ncreate-index m u '[\"a\"]' unique\ninsert m {\"a\":1}\n\
         begin\ninsert m {\"a\":2}\ninsert m {\"a\":1}\ncount m\nabort\ncount m\n",
    )?;
    anyhow::ensure!(
        out.contains("run `abort`"),
        "no hint after the doomed read: {out:?}"
    );
    anyhow::ensure!(out.ends_with("1\n$ "), "abort did not recover: {out:?}");
    Ok(())
}

#[test]
fn exit_with_open_transaction_prints_aborted() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    for tail in ["exit\n", ""] {
        let out = run_repl(
            &db,
            format!("create-model m\nbegin\ninsert m {{\"a\":1}}\n{tail}"),
        )?;
        anyhow::ensure!(
            out.contains("transaction aborted"),
            "no message for {tail:?}: {out:?}"
        );
        let out = run_repl(&db, "count m\n")?;
        anyhow::ensure!(!out.contains("recovered"), "unexpected output: {out:?}");
        anyhow::ensure!(out.contains("0\n"), "transaction leaked: {out:?}");
        run_repl(&db, "drop-model m\n")?;
    }
    Ok(())
}

#[test]
fn second_repl_reports_database_in_use() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    let (mut first, stdin, _stdout) = spawn_until(&db, b"create-model m\n", "OK\n")?;
    let mut second = Command::new(env!("CARGO_BIN_EXE_ceiba-repl"))
        .arg(&db)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut err = String::new();
    second
        .stderr
        .take()
        .ok_or_else(|| anyhow::anyhow!("no stderr"))?
        .read_to_string(&mut err)?;
    let status = second.wait()?;
    first.kill()?;
    first.wait()?;
    drop(stdin);
    anyhow::ensure!(!status.success(), "second repl should fail");
    anyhow::ensure!(
        err.contains("database is in use by another process"),
        "unexpected stderr: {err:?}"
    );
    Ok(())
}

/// Runs the REPL with `args` and no input, and returns what it wrote to stderr.
/// It must fail.
fn run_repl_failing(args: &[&std::ffi::OsStr]) -> anyhow::Result<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_ceiba-repl"))
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    anyhow::ensure!(!output.status.success(), "repl should fail");
    anyhow::ensure!(output.stdout.is_empty(), "unexpected stdout: {output:?}");
    Ok(String::from_utf8(output.stderr)?)
}

#[test]
fn missing_wal_names_the_flag_and_creates_nothing() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    run_repl(&db, "create-model m\nexit\n")?;
    let wal = ceiba::storage::wal::log::wal_path(&db);
    std::fs::remove_file(&wal)?;

    let err = run_repl_failing(&[db.as_os_str()])?;
    anyhow::ensure!(
        err.contains("is missing") && err.contains("--recreate-wal") && err.contains("losing"),
        "unexpected stderr: {err:?}"
    );
    anyhow::ensure!(!wal.exists(), "a WAL was created");
    Ok(())
}

#[test]
fn recreate_wal_opens_the_checkpointed_data() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    // A clean exit checkpoints, so the document is in the database file.
    run_repl(&db, "create-model m\ninsert m {\"a\":1}\nexit\n")?;
    std::fs::remove_file(ceiba::storage::wal::log::wal_path(&db))?;

    let mut child = Command::new(env!("CARGO_BIN_EXE_ceiba-repl"))
        .arg("--recreate-wal")
        .arg(&db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("no stdin"))?
        .write_all(b"verify\nscan m\n")?;
    let output = child.wait_with_output()?;
    anyhow::ensure!(output.status.success(), "repl failed: {output:?}");
    let out = String::from_utf8(output.stdout)?;
    anyhow::ensure!(
        out.starts_with("warning: made a new empty WAL") && out.contains("commits may be lost"),
        "no warning: {out:?}"
    );
    anyhow::ensure!(out.contains("$ OK height="), "verify failed: {out:?}");
    anyhow::ensure!(out.contains("\"a\":1"), "missing document: {out:?}");
    Ok(())
}

#[test]
fn recreate_wal_refuses_an_existing_wal() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    run_repl(&db, "create-model m\nexit\n")?;
    let err = run_repl_failing(&[db.as_os_str(), "--recreate-wal".as_ref()])?;
    anyhow::ensure!(
        err.contains("already exists: start without --recreate-wal"),
        "unexpected stderr: {err:?}"
    );
    Ok(())
}

#[test]
fn recreate_wal_does_not_create_a_database() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    let err = run_repl_failing(&[db.as_os_str(), "--recreate-wal".as_ref()])?;
    anyhow::ensure!(err.contains("no database at"), "unexpected stderr: {err:?}");
    anyhow::ensure!(std::fs::read_dir(dir.path())?.next().is_none());
    Ok(())
}
