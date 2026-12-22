//! Page-level helpers for the crash tests: read a page of a database image,
//! overwrite one (growing the image like a `pwrite` past the end) and build a
//! torn page.
//!
//! Included with `#[path = "support/pages.rs"] mod pages;`. Every binary that
//! includes it must use all of it, or `dead_code` fires. It needs the `db`
//! module (`#[path = "support/db.rs"] mod db;`) in the same crate root.

use anyhow::Context;
use ceiba::storage::pager::types::PageId;

use crate::db::{PAGE_SIZE, page_size};

/// Page `id` of `db`, or zeros when the file does not reach it.
pub fn page_at(db: &[u8], id: PageId) -> anyhow::Result<Vec<u8>> {
    let start = usize::try_from(id.offset(page_size()?))?;
    let end = start.checked_add(PAGE_SIZE).context("overflow")?;
    Ok(db
        .get(start..end)
        .map_or_else(|| vec![0; PAGE_SIZE], <[u8]>::to_vec))
}

/// Writes `bytes` as page `id`, growing the file with zeros like a `pwrite`
/// past the end.
pub fn overlay(db: &mut Vec<u8>, id: PageId, bytes: &[u8]) -> anyhow::Result<()> {
    let start = usize::try_from(id.offset(page_size()?))?;
    let end = start.checked_add(PAGE_SIZE).context("overflow")?;
    if db.len() < end {
        db.resize(end, 0);
    }
    db.get_mut(start..end)
        .context("page range")?
        .copy_from_slice(bytes);
    Ok(())
}

/// A page torn at `point`: the first bytes of `new` and the rest of `old`, or
/// the reverse. `None` when the result equals one of them (it would be valid).
pub fn torn(
    old: &[u8],
    new: &[u8],
    new_first: bool,
    point: usize,
) -> anyhow::Result<Option<Vec<u8>>> {
    let (head, tail) = if new_first { (new, old) } else { (old, new) };
    let mut out = head.get(..point).context("point")?.to_vec();
    out.extend_from_slice(tail.get(point..).context("point")?);
    Ok((out != old && out != new).then_some(out))
}
