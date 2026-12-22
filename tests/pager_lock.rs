//! File lock (ADR 0015): one pager per database file.

#[path = "support/db.rs"]
mod db;

use std::fs;

use anyhow::{Result, ensure};
use ceiba::storage::{
    pager::{
        disk::{Pager, PagerOptions},
        error::PagerError,
    },
    wal::log::wal_path,
};
use db::{new_pager, page_size, temp_db};

#[test]
fn second_open_is_locked_until_the_first_is_dropped() -> Result<()> {
    let (_dir, path) = temp_db()?;
    drop(new_pager(&path)?);

    let first = Pager::open(&path)?;
    ensure!(matches!(Pager::open(&path), Err(PagerError::Locked)));
    drop(first);
    drop(Pager::open(&path)?);
    Ok(())
}

#[test]
fn create_on_a_held_path_fails_with_already_exists() -> Result<()> {
    let (_dir, path) = temp_db()?;
    let _held = new_pager(&path)?;

    // The WAL and the file already exist, so `create` refuses with
    // AlreadyExists before it could reach the lock.
    let options = PagerOptions {
        page_size: page_size()?,
    };
    match Pager::create(&path, options) {
        Err(PagerError::Io(e)) => ensure!(e.kind() == std::io::ErrorKind::AlreadyExists),
        _ => ensure!(false, "expected AlreadyExists"),
    }
    Ok(())
}

#[test]
fn refused_open_leaves_the_wal_untouched() -> Result<()> {
    let (_dir, path) = temp_db()?;
    drop(new_pager(&path)?);

    let _first = Pager::open(&path)?;
    let wal = wal_path(&path);
    let before = fs::read(&wal)?;
    ensure!(matches!(Pager::open(&path), Err(PagerError::Locked)));
    ensure!(fs::read(&wal)? == before);
    Ok(())
}
