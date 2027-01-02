//! `ceiba-server` with a lost WAL (ADR 0023): the refusal and `--recreate-wal`.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use ceiba::catalog::Database;
use ceiba::storage::pager::disk::PagerOptions;
use ceiba::storage::wal::log::wal_path;

const TIMEOUT: Duration = Duration::from_secs(30);

/// A server process that is killed and reaped when dropped.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn(db: &Path, recreate: bool) -> anyhow::Result<Server> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ceiba-server"));
    command
        .args(["--listen", "127.0.0.1:0", "--db"])
        .arg(db)
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if recreate {
        command.arg("--recreate-wal");
    }
    Ok(Server(command.spawn()?))
}

/// Runs a server that must exit by itself with an error; returns its stderr.
fn run_failing(db: &Path, recreate: bool) -> anyhow::Result<String> {
    let mut server = spawn(db, recreate)?;
    let deadline = Instant::now();
    let status = loop {
        if let Some(status) = server.0.try_wait()? {
            break status;
        }
        ensure!(deadline.elapsed() < TIMEOUT, "the server did not exit");
        std::thread::sleep(Duration::from_millis(20));
    };
    ensure!(!status.success(), "the server should fail");
    let mut err = String::new();
    server
        .0
        .stderr
        .take()
        .context("no stderr")?
        .read_to_string(&mut err)?;
    Ok(err)
}

/// A closed database, checkpointed by the drop.
fn new_db(path: &Path) -> anyhow::Result<()> {
    let mut db = Database::create(path, PagerOptions::default())?;
    db.create_model("m", None)?;
    Ok(())
}

#[test]
fn missing_wal_names_the_flag_and_creates_nothing() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    new_db(&path)?;
    std::fs::remove_file(wal_path(&path))?;

    let err = run_failing(&path, false)?;
    ensure!(
        err.contains("is missing") && err.contains("--recreate-wal") && err.contains("losing"),
        "unexpected stderr: {err:?}"
    );
    ensure!(!wal_path(&path).exists(), "a WAL was created");
    Ok(())
}

#[test]
fn recreate_wal_refuses_an_existing_wal() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    new_db(&path)?;
    let err = run_failing(&path, true)?;
    ensure!(
        err.contains("already exists: start without --recreate-wal"),
        "unexpected stderr: {err:?}"
    );
    Ok(())
}

#[test]
fn recreate_wal_does_not_create_a_database() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    let err = run_failing(&path, true)?;
    ensure!(err.contains("no database at"), "unexpected stderr: {err:?}");
    ensure!(std::fs::read_dir(dir.path())?.next().is_none());
    Ok(())
}

#[test]
fn recreate_wal_warns_and_starts() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    new_db(&path)?;
    std::fs::remove_file(wal_path(&path))?;

    let mut server = spawn(&path, true)?;
    let stdout = server.0.stdout.take().context("no stdout")?;
    let (lines, received) = mpsc::channel();
    // Ends at EOF, which the kill in `Server::drop` brings.
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let mut seen = String::new();
    loop {
        let Ok(line) = received.recv_timeout(TIMEOUT) else {
            bail!("no ready line: {seen:?}");
        };
        seen.push_str(&line);
        seen.push('\n');
        if line.contains("ready") {
            break;
        }
    }
    ensure!(
        seen.contains("WARN") && seen.contains("commits may be lost") && seen.contains("verify"),
        "no warning: {seen:?}"
    );
    drop(server);
    ensure!(wal_path(&path).exists());
    Ok(())
}
