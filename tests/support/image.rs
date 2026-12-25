//! Reads the whole database file through the pager's own handle. On Windows the
//! file lock is mandatory (ADR 0021), so while a pager is open no other handle
//! can read the file.
//!
//! Included with `#[path = "support/image.rs"] mod image;`.

use ceiba::storage::pager::disk::Pager;
use std::path::Path;

/// Returns the bytes of the database file at `path`, read through `pager`, which
/// must have the file open. The WAL and the pool are not part of the image.
pub fn image(pager: &Pager, path: &Path) -> anyhow::Result<Vec<u8>> {
    let mut bytes = vec![0u8; usize::try_from(std::fs::metadata(path)?.len())?];
    pager.read_file_at(&mut bytes, 0)?;
    Ok(bytes)
}
