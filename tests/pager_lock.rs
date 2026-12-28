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

/// What the lock blocks (ADR 0021). On Windows the lock is mandatory, so a
/// second handle cannot read the contents of the database file while the
/// pager is open. On unix it is advisory, and the read works. The WAL file is
/// never locked, and the database file is readable again after the drop.
#[test]
fn the_lock_blocks_content_reads_of_the_database_file_on_windows_only() -> Result<()> {
    // `ERROR_LOCK_VIOLATION`, the error `LockFileEx` gives to a read of a
    // locked range. Any other error must fail the test.
    const ERROR_LOCK_VIOLATION: i32 = 33;

    let (_dir, path) = temp_db()?;
    drop(new_pager(&path)?);

    let pager = Pager::open(&path)?;
    match fs::read(&path) {
        Ok(bytes) => {
            ensure!(!cfg!(windows), "the lock should block the read on Windows");
            ensure!(!bytes.is_empty(), "the database file is empty");
        }
        Err(e) => {
            ensure!(cfg!(windows), "the read must work on unix: {e}");
            ensure!(
                e.raw_os_error() == Some(ERROR_LOCK_VIOLATION),
                "expected ERROR_LOCK_VIOLATION, got {e}"
            );
        }
    }
    ensure!(
        fs::read(wal_path(&path)).is_ok(),
        "the WAL file is not locked"
    );

    drop(pager);
    ensure!(!fs::read(&path)?.is_empty());
    Ok(())
}
