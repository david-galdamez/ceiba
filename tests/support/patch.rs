//! Overwrites bytes of a file on every platform, without the pager. Used to
//! simulate corruption.
//!
//! Included with `#[path = "support/patch.rs"] mod patch;`.

use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

/// Overwrites the file at `path` with `bytes`, starting at `offset`.
///
/// To tamper with a database file, drop the pager first. On Windows the open
/// file is locked, so no other handle can write it (ADR 0021). The drop also
/// checkpoints, so the WAL is empty and recovery cannot repair the damage.
pub fn patch(path: &Path, offset: u64, bytes: &[u8]) -> anyhow::Result<()> {
    let mut file = OpenOptions::new().write(true).open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(bytes)?;
    Ok(())
}
