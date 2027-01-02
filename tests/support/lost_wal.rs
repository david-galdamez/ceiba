//! A database file without its WAL (ADR 0023): `open` must refuse it.
//!
//! Included with `#[path = "support/lost_wal.rs"] mod lost_wal;`.

use std::fs;
use std::path::Path;

use anyhow::{Result, ensure};
use ceiba::storage::pager::disk::Pager;
use ceiba::storage::pager::error::PagerError;
use ceiba::storage::pager::file_header::FileHeader;
use ceiba::storage::pager::types::PageId;
use ceiba::storage::wal::log::wal_path;

/// Writes `db` alone at `path` (which has no WAL next to it) and checks that
/// `open` fails, creates no WAL and leaves the bytes unchanged.
///
/// The error is `MissingWal`. The one exception is a page 0 torn inside its
/// fields: `open` decodes them before it can read the flag, so it reports page
/// 0 as corrupted. That is accepted only if `db` really does not decode.
pub fn ensure_refused_alone(path: &Path, db: &[u8]) -> Result<()> {
    fs::write(path, db)?;
    // `err` drops a pager opened by mistake, and its lock, before the reads.
    let error = Pager::open(path).err();
    match FileHeader::decode(db) {
        Ok(header) => {
            ensure!(header.wal_required, "page 0 does not require the WAL");
            ensure!(
                matches!(&error, Some(PagerError::MissingWal { wal }) if *wal == wal_path(path)),
                "without the WAL: expected MissingWal, got {error:?}"
            );
        }
        Err(_) => ensure!(
            matches!(
                &error,
                Some(PagerError::Corrupted {
                    page: PageId::HEADER,
                    ..
                })
            ),
            "without the WAL: expected a corrupted page 0, got {error:?}"
        ),
    }
    ensure!(!wal_path(path).exists(), "a WAL was created");
    ensure!(fs::read(path)? == db, "the database file changed");
    Ok(())
}
