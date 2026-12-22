//! Overwrites bytes of a file on every platform, without the pager. Used to
//! simulate corruption.
//!
//! Included with `#[path = "support/patch.rs"] mod patch;`.

use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

/// Overwrites the file at `path` with `bytes`, starting at `offset`.
///
/// To tamper with a database file, drop or sync the pager first: the WAL is then
/// empty, so recovery cannot repair the damage.
pub fn patch(path: &Path, offset: u64, bytes: &[u8]) -> anyhow::Result<()> {
    let mut file = OpenOptions::new().write(true).open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(bytes)?;
    Ok(())
}
