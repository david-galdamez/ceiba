//! Tests for the free list (`storage::pager::freelist` and the free-list
//! parts of `storage::pager::disk`, step 7).
//!
//! The byte layout is documented in `src/storage/pager/freelist.rs` and in
//! ADR 0003. These tests check:
//!
//! - `encode_free_page` and `decode_free_page` round-trip every `next_free`
//!   for every page size, write the ADR layout, never touch the checksum, and
//!   reject short buffers and pages that are not free.
//! - `free_page` writes the free page first and the file header second, and
//!   rejects page 0 and pages past the end without writing anything.
//! - `allocate_page` reuses freed pages in LIFO order before it grows the
//!   file, and the file does not grow while the list has pages.
//! - The free list survives closing and reopening the file.
//! - `allocate_page` rejects a corrupted list (bad checksum, wrong page type,
//!   `next_free` past the end, list shorter or longer than the count) and
//!   leaves the file and the pager unchanged.
//! - `verify_freelist` accepts every valid list and reports each kind of
//!   corruption with the page that holds it. A double free (a cycle) is
//!   reported, never an infinite loop.
//! - A property test checks any sequence of frees and allocations against a
//!   simple stack model.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, ensure};
use ceiba::storage::pager::crc32::crc32;
use ceiba::storage::pager::disk::{Pager, PagerOptions};
use ceiba::storage::pager::error::{PageError, PagerError};
use ceiba::storage::pager::file_header::FileHeader;
use ceiba::storage::pager::freelist::{decode_free_page, encode_free_page};
use ceiba::storage::pager::page::{PageType, page_lsn, page_type, set_page_lsn, set_page_type};
use ceiba::storage::pager::types::{PageId, PageSize};
use proptest::prelude::*;
use proptest::sample::Index;
use tempfile::TempDir;

#[path = "support/image.rs"]
mod image;
#[path = "support/patch.rs"]
mod patch;
use image::image;
use patch::patch;

/// Page sizes allowed by ADR 0001 that the tests cover: smallest, default, largest.
const SIZES: [u32; 3] = [512, 4096, 65536];

// Offsets written here independently of the code (ADR 0003).
const OFF_FREELIST_COUNT: usize = 40;
const OFF_NEXT_FREE: usize = 16;
/// Smallest buffer that holds a free page: common header plus `next_free`.
const FREE_PAGE_END: usize = 20;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A temporary directory and the path of a database file inside it. The file
/// does not exist yet. Keep the `TempDir` alive: dropping it deletes the
/// directory.
fn temp_db() -> anyhow::Result<(TempDir, PathBuf)> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("test.db");
    Ok((dir, path))
}

/// Creates a database with 512-byte pages and allocates `extra` pages, so
/// `page_count` is `extra + 1`.
fn create_with_pages(path: &Path, extra: u32) -> anyhow::Result<Pager> {
    let mut pager = Pager::create(
        path,
        PagerOptions {
            page_size: PageSize::new(512)?,
        },
    )?;
    for _ in 0..extra {
        pager.allocate_page()?;
    }
    Ok(pager)
}

/// Frees each page in `ids`, in order.
fn free_all(pager: &mut Pager, ids: &[u32]) -> anyhow::Result<()> {
    for &id in ids {
        pager.free_page(PageId::new(id))?;
    }
    Ok(())
}

/// A 512-byte page of type Slotted with a body derived from `seed`.
fn slotted_page(seed: u8) -> anyhow::Result<Vec<u8>> {
    let mut buf: Vec<u8> = (0..512usize)
        .map(|i| {
            let [low, ..] = i.to_le_bytes();
            low ^ seed
        })
        .collect();
    set_page_type(&mut buf, PageType::Slotted)?;
    set_page_lsn(&mut buf, 0)?;
    Ok(buf)
}

/// Length of the file at `path` in bytes.
fn file_len(path: &Path) -> anyhow::Result<u64> {
    Ok(fs::metadata(path)?.len())
}

/// Byte offset of `offset` inside 512-byte page `id`.
fn file_offset(id: u32, offset: usize) -> anyhow::Result<u64> {
    u64::from(id)
        .checked_mul(512)
        .and_then(|start| start.checked_add(u64::try_from(offset).ok()?))
        .context("offset overflow")
}

/// Cuts 512-byte page `id` out of a file image.
fn page_of(data: &[u8], id: u32) -> anyhow::Result<Vec<u8>> {
    let start = usize::try_from(file_offset(id, 0)?)?;
    let end = start.checked_add(512).context("offset overflow")?;
    Ok(data
        .get(start..end)
        .context("page past end of file")?
        .to_vec())
}

/// Reads 512-byte page `id` straight from a closed file, without the pager.
fn raw_page(path: &Path, id: u32) -> anyhow::Result<Vec<u8>> {
    page_of(&fs::read(path)?, id)
}

/// Checks that the stored checksum of a raw page is the CRC32 of `[4, len)`.
fn raw_checksum_ok(page: &[u8]) -> anyhow::Result<bool> {
    let stored = u32::from_le_bytes(page.get(0..4).context("checksum")?.try_into()?);
    Ok(stored == crc32(page.get(4..).context("body")?))
}

/// Writes `value` as a little-endian u32 at `offset` inside page `id`, then
/// recomputes the page checksum so that only the field looks wrong.
fn set_u32_and_restamp(path: &Path, id: u32, offset: usize, value: u32) -> anyhow::Result<()> {
    patch(path, file_offset(id, offset)?, &value.to_le_bytes())?;
    let page = raw_page(path, id)?;
    let crc = crc32(page.get(4..).context("body")?);
    patch(path, file_offset(id, 0)?, &crc.to_le_bytes())
}

/// Decodes the file header from page 0 of a file image.
fn header_on_disk(data: &[u8]) -> anyhow::Result<FileHeader> {
    Ok(FileHeader::decode(&page_of(data, 0)?)?)
}

/// Allocates and returns the error, failing the test if `allocate_page` succeeds.
fn allocate_err(pager: &mut Pager) -> anyhow::Result<PagerError> {
    pager
        .allocate_page()
        .err()
        .context("allocate succeeded but an error was expected")
}

/// Verifies the free list and returns the error, failing the test if it passes.
fn verify_err(pager: &Pager) -> anyhow::Result<PagerError> {
    pager
        .verify_freelist()
        .err()
        .context("verify_freelist succeeded but an error was expected")
}

// ---------------------------------------------------------------------------
// encode_free_page and decode_free_page
// ---------------------------------------------------------------------------

#[test]
fn free_page_round_trips_for_every_size() -> anyhow::Result<()> {
    for size in SIZES {
        let len = usize::try_from(size)?;
        for next in [None, Some(PageId::new(1)), Some(PageId::new(u32::MAX))] {
            let mut buf = vec![0xAAu8; len];
            encode_free_page(&mut buf, next)?;
            ensure!(
                decode_free_page(&buf)? == next,
                "size {size}, next {next:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn encode_writes_the_adr_layout() -> anyhow::Result<()> {
    let mut buf = vec![0xAAu8; 512];
    encode_free_page(&mut buf, Some(PageId::new(0x0102_0304)))?;
    ensure!(
        buf.get(0..4) == Some(&[0xAA; 4][..]),
        "the checksum bytes changed"
    );
    ensure!(buf.get(4) == Some(&2), "page type byte is not 2 (Free)");
    ensure!(page_lsn(&buf)? == 0, "LSN is not 0");
    ensure!(
        buf.get(OFF_NEXT_FREE..FREE_PAGE_END) == Some(&[0x04, 0x03, 0x02, 0x01][..]),
        "next_free is not little-endian at offset 16"
    );
    let reserved = buf
        .get(5..8)
        .context("reserved")?
        .iter()
        .chain(buf.get(FREE_PAGE_END..).context("body")?);
    ensure!(
        reserved.into_iter().all(|&b| b == 0),
        "reserved bytes and the rest of the page must be zero"
    );
    Ok(())
}

#[test]
fn encode_writes_0_for_the_end_of_the_list() -> anyhow::Result<()> {
    let mut buf = vec![0xAAu8; 512];
    encode_free_page(&mut buf, None)?;
    ensure!(
        buf.get(OFF_NEXT_FREE..FREE_PAGE_END) == Some(&[0u8; 4][..]),
        "None must be stored as 0"
    );
    Ok(())
}

#[test]
fn decode_rejects_pages_that_are_not_free() -> anyhow::Result<()> {
    let slotted = slotted_page(1)?;
    let err = decode_free_page(&slotted)
        .err()
        .context("a slotted page decoded as free")?;
    ensure!(
        err == PageError::UnexpectedPageType {
            expected: PageType::Free,
            found: PageType::Slotted,
        },
        "got {err:?}"
    );

    let zeros = vec![0u8; 512];
    let err = decode_free_page(&zeros)
        .err()
        .context("a zero page decoded as free")?;
    ensure!(
        err == PageError::UnknownPageType { value: 0 },
        "got {err:?}"
    );
    Ok(())
}

#[test]
fn short_buffers_are_out_of_bounds() -> anyhow::Result<()> {
    let short = FREE_PAGE_END.checked_sub(1).context("underflow")?;

    let mut buf = vec![0xAAu8; short];
    let err = encode_free_page(&mut buf, Some(PageId::new(3)))
        .err()
        .context("encode into 19 bytes succeeded")?;
    ensure!(
        matches!(err, PageError::OutOfBounds { .. }),
        "encode: got {err:?}"
    );
    ensure!(buf.iter().all(|&b| b == 0xAA), "encode modified the buffer");

    let mut buf = vec![0u8; short];
    set_page_type(&mut buf, PageType::Free)?;
    let err = decode_free_page(&buf)
        .err()
        .context("decode of 19 bytes succeeded")?;
    ensure!(
        matches!(err, PageError::OutOfBounds { .. }),
        "decode: got {err:?}"
    );

    // Exactly 20 bytes is enough.
    let mut buf = vec![0u8; FREE_PAGE_END];
    encode_free_page(&mut buf, Some(PageId::new(3)))?;
    ensure!(
        decode_free_page(&buf)? == Some(PageId::new(3)),
        "20-byte round trip"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// free_page and allocate_page
// ---------------------------------------------------------------------------

#[test]
fn a_new_database_has_an_empty_free_list() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let pager = create_with_pages(&path, 0)?;
    ensure!(pager.free_page_count() == 0, "free_page_count");
    pager.verify_freelist()?;
    Ok(())
}

#[test]
fn a_freed_page_is_reused_and_the_file_does_not_grow() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 3)?;
    pager.free_page(PageId::new(2))?;
    ensure!(pager.free_page_count() == 1, "free_page_count after free");
    ensure!(pager.page_count() == 4, "free changed page_count");

    let id = pager.allocate_page()?;
    ensure!(id == PageId::new(2), "allocate returned page {id}, not 2");
    ensure!(
        pager.free_page_count() == 0,
        "free_page_count after allocate"
    );
    ensure!(pager.page_count() == 4, "allocate grew page_count");
    pager.checkpoint()?; // the file is written at a checkpoint only (ADR 0019)
    ensure!(file_len(&path)? == 2048, "the file grew");

    // The reused page works like any other page.
    let mut written = slotted_page(7)?;
    pager.write_page(id, &mut written)?;
    let mut read = vec![0u8; 512];
    pager.read_page(id, &mut read)?;
    ensure!(read == written, "reused page round trip");
    Ok(())
}

#[test]
fn allocation_is_lifo_and_then_grows_the_file() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 8)?;
    free_all(&mut pager, &[3, 5, 7])?;
    ensure!(pager.free_page_count() == 3, "free_page_count");

    for expected in [7, 5, 3] {
        let id = pager.allocate_page()?;
        ensure!(
            id == PageId::new(expected),
            "got page {id}, expected {expected}"
        );
    }
    pager.checkpoint()?; // the file is written at a checkpoint only (ADR 0019)
    ensure!(file_len(&path)? == 9 * 512, "reusing pages grew the file");

    let id = pager.allocate_page()?;
    ensure!(
        id == PageId::new(9),
        "empty list must grow the file, got {id}"
    );
    ensure!(pager.page_count() == 10, "page_count after growing");
    Ok(())
}

#[test]
fn free_writes_the_free_page_and_the_header_to_disk() -> anyhow::Result<()> {
    // No reopen (a checkpoint writes back the pool): both writes must already be in the file.
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 4)?;
    free_all(&mut pager, &[2, 4])?;
    pager.checkpoint()?; // write-back: dirty frames reach the file at a checkpoint

    let disk = image(&pager, &path)?;
    let header = header_on_disk(&disk)?;
    ensure!(
        header.freelist_head == Some(PageId::new(4)),
        "head on disk: {:?}",
        header.freelist_head
    );
    ensure!(header.freelist_count == 2, "count on disk");
    ensure!(header.page_count == 5, "page_count on disk");

    let page_4 = page_of(&disk, 4)?;
    ensure!(raw_checksum_ok(&page_4)?, "page 4 checksum not stamped");
    ensure!(
        decode_free_page(&page_4)? == Some(PageId::new(2)),
        "page 4 must link to page 2"
    );
    let page_2 = page_of(&disk, 2)?;
    ensure!(raw_checksum_ok(&page_2)?, "page 2 checksum not stamped");
    ensure!(
        decode_free_page(&page_2)?.is_none(),
        "page 2 is the end of the list"
    );
    ensure!(
        page_2
            .get(FREE_PAGE_END..)
            .context("body")?
            .iter()
            .all(|&b| b == 0),
        "a free page must not keep its old contents"
    );
    Ok(())
}

#[test]
fn a_freed_page_can_be_read_as_a_free_page() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 2)?;
    pager.write_page(PageId::new(1), &mut slotted_page(1)?)?;
    pager.free_page(PageId::new(1))?;
    let mut buf = vec![0u8; 512];
    pager.read_page(PageId::new(1), &mut buf)?;
    ensure!(page_type(&buf)? == PageType::Free, "page type after free");
    Ok(())
}

#[test]
fn the_free_list_persists_after_reopen() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 5)?;
    free_all(&mut pager, &[2, 4])?;
    pager.sync()?;
    drop(pager);

    let mut pager = Pager::open(&path)?;
    ensure!(pager.free_page_count() == 2, "free_page_count after reopen");
    pager.verify_freelist()?;
    for expected in [4, 2, 6] {
        let id = pager.allocate_page()?;
        ensure!(
            id == PageId::new(expected),
            "got page {id}, expected {expected}"
        );
    }
    Ok(())
}

#[test]
fn freeing_page_0_is_rejected() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 2)?;
    let before = image(&pager, &path)?;
    let err = pager
        .free_page(PageId::HEADER)
        .err()
        .context("freeing page 0 succeeded")?;
    ensure!(
        matches!(err, PagerError::ReservedPage { page } if page == PageId::HEADER),
        "got {err:?}"
    );
    ensure!(image(&pager, &path)? == before, "the file changed");
    ensure!(pager.free_page_count() == 0, "free_page_count changed");
    Ok(())
}

#[test]
fn freeing_a_page_past_the_end_is_rejected() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 2)?;
    let before = image(&pager, &path)?;
    for raw in [3, 4, u32::MAX] {
        let id = PageId::new(raw);
        let err = pager
            .free_page(id)
            .err()
            .context("freeing a page past the end succeeded")?;
        ensure!(
            matches!(err, PagerError::PageOutOfBounds { page, page_count: 3 } if page == id),
            "free {raw}: got {err:?}"
        );
    }
    ensure!(image(&pager, &path)? == before, "the file changed");
    ensure!(pager.free_page_count() == 0, "free_page_count changed");
    Ok(())
}

// ---------------------------------------------------------------------------
// allocate_page with a corrupted free list
// ---------------------------------------------------------------------------

#[test]
fn allocate_rejects_a_head_that_is_not_a_free_page() -> anyhow::Result<()> {
    // Use after free: the caller writes a page it already freed.
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 3)?;
    pager.free_page(PageId::new(3))?;
    pager.write_page(PageId::new(3), &mut slotted_page(1)?)?;
    let before = image(&pager, &path)?;

    let err = allocate_err(&mut pager)?;
    ensure!(
        matches!(err, PagerError::FreelistCorrupted { page, .. } if page == PageId::new(3)),
        "got {err:?}"
    );
    ensure!(image(&pager, &path)? == before, "the file changed");
    ensure!(pager.free_page_count() == 1, "free_page_count changed");
    ensure!(pager.page_count() == 4, "page_count changed");

    // The pager state did not move: a second try fails the same way.
    let again = allocate_err(&mut pager)?;
    ensure!(
        matches!(again, PagerError::FreelistCorrupted { page, .. } if page == PageId::new(3)),
        "second try: got {again:?}"
    );
    Ok(())
}

#[test]
fn allocate_reports_a_head_with_a_bad_checksum() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 3)?;
    pager.free_page(PageId::new(3))?;
    // Checkpoint so the file has the page, then drop the pager: an open file
    // cannot be written through a second handle on Windows (ADR 0021). The
    // explicit checkpoint keeps a failure visible, because drop ignores it.
    pager.checkpoint()?;
    drop(pager);
    patch(&path, file_offset(3, 100)?, &[0xFF])?;
    // A new pager has an empty pool and an empty WAL, so reads go to the file.
    let mut pager = Pager::open(&path)?;
    let before = image(&pager, &path)?;

    let err = allocate_err(&mut pager)?;
    ensure!(
        matches!(
            err,
            PagerError::Corrupted {
                page,
                source: PageError::ChecksumMismatch { .. }
            } if page == PageId::new(3)
        ),
        "got {err:?}"
    );
    ensure!(image(&pager, &path)? == before, "the file changed");
    ensure!(pager.free_page_count() == 1, "free_page_count changed");
    Ok(())
}

#[test]
fn allocate_rejects_a_next_page_past_the_end() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 3)?;
    free_all(&mut pager, &[2, 3])?;
    // Checkpoint so the file has the pages, then drop the pager: an open file
    // cannot be written through a second handle on Windows (ADR 0021). The
    // explicit checkpoint keeps a failure visible, because drop ignores it.
    pager.checkpoint()?;
    drop(pager);
    set_u32_and_restamp(&path, 3, OFF_NEXT_FREE, 99)?;
    // A new pager has an empty pool and an empty WAL, so reads go to the file.
    let mut pager = Pager::open(&path)?;
    let before = image(&pager, &path)?;

    let err = allocate_err(&mut pager)?;
    ensure!(
        matches!(err, PagerError::FreelistCorrupted { page, .. } if page == PageId::new(3)),
        "got {err:?}"
    );
    ensure!(image(&pager, &path)? == before, "the file changed");
    ensure!(pager.free_page_count() == 2, "free_page_count changed");
    Ok(())
}

#[test]
fn allocate_rejects_a_list_longer_than_the_count() -> anyhow::Result<()> {
    // List 3 -> 2, but the header says 1 page: popping 3 would leave count 0
    // with a head of 2, a header that `open` rejects.
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 3)?;
    free_all(&mut pager, &[2, 3])?;
    drop(pager);
    set_u32_and_restamp(&path, 0, OFF_FREELIST_COUNT, 1)?;

    let mut pager = Pager::open(&path)?;
    let err = allocate_err(&mut pager)?;
    ensure!(
        matches!(err, PagerError::FreelistCorrupted { page, .. } if page == PageId::new(3)),
        "got {err:?}"
    );
    Ok(())
}

#[test]
fn allocate_rejects_a_list_shorter_than_the_count() -> anyhow::Result<()> {
    // List 3 -> 2, but the header says 3 pages: popping 2 would leave count 1
    // with an empty list.
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 4)?;
    free_all(&mut pager, &[2, 3])?;
    drop(pager);
    set_u32_and_restamp(&path, 0, OFF_FREELIST_COUNT, 3)?;

    let mut pager = Pager::open(&path)?;
    ensure!(
        pager.allocate_page()? == PageId::new(3),
        "first pop is still valid"
    );
    let err = allocate_err(&mut pager)?;
    ensure!(
        matches!(err, PagerError::FreelistCorrupted { page, .. } if page == PageId::new(2)),
        "got {err:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// verify_freelist
// ---------------------------------------------------------------------------

#[test]
fn verify_accepts_a_valid_list() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 8)?;
    free_all(&mut pager, &[1, 4, 8, 2])?;
    pager.verify_freelist()?;
    pager.allocate_page()?;
    pager.verify_freelist()?;
    Ok(())
}

#[test]
fn verify_detects_a_double_free_without_looping_forever() -> anyhow::Result<()> {
    // Freeing 3 twice links it to itself: 3 -> 3, count 2.
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 3)?;
    free_all(&mut pager, &[3, 3])?;

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        // If the receiver already gave up there is nobody left to tell.
        let _ = tx.send(pager.verify_freelist());
    });
    let result = rx
        .recv_timeout(Duration::from_secs(5))
        .context("verify_freelist did not return within 5 s: it loops on a cycle")?;
    let err = result.err().context("verify_freelist accepted a cycle")?;
    ensure!(
        matches!(err, PagerError::FreelistCorrupted { .. }),
        "got {err:?}"
    );
    Ok(())
}

#[test]
fn verify_detects_a_page_that_is_not_free() -> anyhow::Result<()> {
    // List 4 -> 3 -> 2, then page 3 is overwritten.
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 4)?;
    free_all(&mut pager, &[2, 3, 4])?;
    pager.write_page(PageId::new(3), &mut slotted_page(1)?)?;

    let err = verify_err(&pager)?;
    ensure!(
        matches!(err, PagerError::FreelistCorrupted { page, .. } if page == PageId::new(3)),
        "got {err:?}"
    );
    Ok(())
}

#[test]
fn verify_detects_a_next_page_past_the_end() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 4)?;
    free_all(&mut pager, &[2, 3, 4])?;
    drop(pager);
    set_u32_and_restamp(&path, 3, OFF_NEXT_FREE, 99)?;

    let pager = Pager::open(&path)?;
    let err = verify_err(&pager)?;
    ensure!(
        matches!(err, PagerError::FreelistCorrupted { page, .. } if page == PageId::new(3)),
        "got {err:?}"
    );
    Ok(())
}

#[test]
fn verify_reports_a_page_with_a_bad_checksum() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 4)?;
    free_all(&mut pager, &[2, 3, 4])?;
    // Checkpoint so the file has the pages, then drop the pager: an open file
    // cannot be written through a second handle on Windows (ADR 0021). The
    // explicit checkpoint keeps a failure visible, because drop ignores it.
    pager.checkpoint()?;
    drop(pager);
    patch(&path, file_offset(3, 100)?, &[0xFF])?;
    // A new pager has an empty pool and an empty WAL, so reads go to the file.
    let pager = Pager::open(&path)?;

    let err = verify_err(&pager)?;
    ensure!(
        matches!(
            err,
            PagerError::Corrupted {
                page,
                source: PageError::ChecksumMismatch { .. }
            } if page == PageId::new(3)
        ),
        "got {err:?}"
    );
    Ok(())
}

#[test]
fn verify_detects_a_list_longer_than_the_count() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 3)?;
    free_all(&mut pager, &[2, 3])?;
    drop(pager);
    set_u32_and_restamp(&path, 0, OFF_FREELIST_COUNT, 1)?;

    let pager = Pager::open(&path)?;
    let err = verify_err(&pager)?;
    ensure!(
        matches!(err, PagerError::FreelistCorrupted { .. }),
        "got {err:?}"
    );
    Ok(())
}

#[test]
fn verify_detects_a_list_shorter_than_the_count() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 4)?;
    free_all(&mut pager, &[2, 3])?;
    drop(pager);
    set_u32_and_restamp(&path, 0, OFF_FREELIST_COUNT, 3)?;

    let pager = Pager::open(&path)?;
    let err = verify_err(&pager)?;
    ensure!(
        matches!(err, PagerError::FreelistCorrupted { .. }),
        "got {err:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Property tests
// ---------------------------------------------------------------------------

/// One step of a random workload: allocate a page, or free one of the pages
/// that are in use (chosen by the index).
#[derive(Debug, Clone)]
enum Op {
    Allocate,
    Free(Index),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![Just(Op::Allocate), any::<Index>().prop_map(Op::Free)]
}

/// Runs `ops` against a pager and a simple model (a stack of free ids and the
/// next id past the end of the file), then checks that both agree, before and
/// after a reopen.
fn run_against_model(ops: &[Op]) -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut pager = create_with_pages(&path, 0)?;
    let mut free: Vec<u32> = Vec::new();
    let mut in_use: Vec<u32> = Vec::new();
    let mut next_new: u32 = 1;

    for op in ops {
        match op {
            Op::Allocate => {
                let expected = if let Some(id) = free.pop() {
                    id
                } else {
                    let id = next_new;
                    next_new = next_new.checked_add(1).context("overflow")?;
                    id
                };
                let id = pager.allocate_page()?;
                ensure!(
                    id == PageId::new(expected),
                    "allocate: got {id}, expected {expected}"
                );
                in_use.push(expected);
            }
            Op::Free(index) => {
                if in_use.is_empty() {
                    continue;
                }
                let id = in_use.swap_remove(index.index(in_use.len()));
                pager.free_page(PageId::new(id))?;
                free.push(id);
            }
        }
    }

    let free_count = u32::try_from(free.len())?;
    ensure!(pager.page_count() == next_new, "page_count");
    ensure!(pager.free_page_count() == free_count, "free_page_count");
    pager.verify_freelist()?;
    pager.checkpoint()?; // the file is written at a checkpoint only (ADR 0019)
    ensure!(
        file_len(&path)? == u64::from(next_new).checked_mul(512).context("overflow")?,
        "file length"
    );
    drop(pager);

    let mut pager = Pager::open(&path)?;
    ensure!(
        pager.free_page_count() == free_count,
        "free_page_count after reopen"
    );
    pager.verify_freelist()?;
    while let Some(expected) = free.pop() {
        let id = pager.allocate_page()?;
        ensure!(
            id == PageId::new(expected),
            "drain: got {id}, expected {expected}"
        );
    }
    ensure!(
        pager.free_page_count() == 0,
        "free list not empty after draining"
    );
    ensure!(pager.page_count() == next_new, "draining grew the file");
    Ok(())
}

proptest! {
    // Each case creates a file, so keep the number of cases small.
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn free_and_allocate_match_a_stack_model(ops in prop::collection::vec(op(), 1..40)) {
        run_against_model(&ops).map_err(|e| TestCaseError::fail(format!("{e:#}")))?;
    }
}
