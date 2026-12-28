//! Tests for the database file header (`storage::pager::file_header`, step 5).
//!
//! The byte layout is documented in `src/storage/pager/file_header.rs` and in
//! ADR 0003 and ADR 0023. These tests check:
//!
//! - `encode` writes every field at its offset, zeroes the rest of the page
//!   from offset 4, and never touches the checksum.
//! - `decode` round-trips every valid header and works on a 48-byte prefix,
//!   because `Pager::open` reads only a 512-byte prefix before it knows the
//!   page size. It ignores the checksum, the LSN and the reserved bytes.
//! - `decode` returns the first failing check, in this order: length, magic,
//!   version, page size, page type, field rules. A file that is not a database
//!   says so before anything else, and no field after the version is trusted
//!   until the version is known.
//! - The only known flag bit is `WAL_REQUIRED` (bit 0). `decode` rejects
//!   every other bit.
//! - The field rules accept exactly the combinations ADR 0003 allows. A
//!   property test checks every small `(page_count, head, count)`.
//! - Random bytes never make `decode` panic.

use anyhow::{Context, ensure};
use ceiba::storage::pager::codec::{write_bytes, write_u8, write_u16, write_u32};
use ceiba::storage::pager::error::PageError;
use ceiba::storage::pager::file_header::{FILE_HEADER_END, FORMAT_VERSION, FileHeader, MAGIC};
use ceiba::storage::pager::page::{PageType, page_lsn, page_type, set_page_lsn};
use ceiba::storage::pager::types::{PageId, PageSize};
use proptest::prelude::*;

// Field offsets, written here independently of the implementation.
const OFF_PAGE_TYPE: usize = 4;
const OFF_MAGIC: usize = 16;
const OFF_VERSION: usize = 24;
const OFF_FLAGS: usize = 26;
const OFF_PAGE_SIZE: usize = 28;
const OFF_PAGE_COUNT: usize = 32;
const OFF_FREELIST_HEAD: usize = 36;
const OFF_FREELIST_COUNT: usize = 40;
const OFF_CATALOG_ROOT: usize = 44;

/// Page sizes allowed by ADR 0001 that the tests cover: smallest, default, largest.
const SIZES: [u32; 3] = [512, 4096, 65536];

/// A valid header with a non-empty free list: 7 pages, free list 5 -> ... (2 pages).
fn sample() -> anyhow::Result<FileHeader> {
    Ok(FileHeader {
        page_size: PageSize::new(4096)?,
        page_count: 7,
        freelist_head: Some(PageId::new(5)),
        freelist_count: 2,
        catalog_root: None,
        wal_required: false,
    })
}

/// Encodes `header` into a zeroed buffer as large as its page size.
fn encoded(header: &FileHeader) -> anyhow::Result<Vec<u8>> {
    let mut buf = vec![0u8; header.page_size.as_usize()];
    header.encode(&mut buf)?;
    Ok(buf)
}

/// Encodes `sample()` into a 4096-byte buffer.
fn sample_page() -> anyhow::Result<Vec<u8>> {
    encoded(&sample()?)
}

/// Decodes `buf` and checks that it fails with `CorruptHeader`.
fn assert_corrupt(buf: &[u8], case: &str) -> anyhow::Result<()> {
    let result = FileHeader::decode(buf);
    ensure!(
        matches!(result, Err(PageError::CorruptHeader { .. })),
        "{case}: expected CorruptHeader, got {result:?}"
    );
    Ok(())
}

/// Builds a page whose page count and free list fields hold raw values.
/// Everything else (magic, version, page size, type) is valid.
fn page_with_counts(page_count: u32, head: u32, count: u32) -> anyhow::Result<Vec<u8>> {
    let mut buf = sample_page()?;
    write_u32(&mut buf, OFF_PAGE_COUNT, page_count)?;
    write_u32(&mut buf, OFF_FREELIST_HEAD, head)?;
    write_u32(&mut buf, OFF_FREELIST_COUNT, count)?;
    Ok(buf)
}

// ---------------------------------------------------------------------------
// Constants and FileHeader::new
// ---------------------------------------------------------------------------

#[test]
fn constants_match_adr() {
    assert_eq!(&MAGIC, b"CEIBADB\0");
    assert_eq!(FORMAT_VERSION, 3);
    assert_eq!(FILE_HEADER_END, 48);
}

#[test]
fn new_header_describes_an_empty_database() -> anyhow::Result<()> {
    let page_size = PageSize::new(512)?;
    let header = FileHeader::new(page_size);
    ensure!(header.page_size == page_size, "page size changed");
    ensure!(header.page_count == 1, "only page 0 exists in a new file");
    ensure!(header.freelist_head.is_none(), "free list must be empty");
    ensure!(header.freelist_count == 0, "free list count must be 0");
    ensure!(header.catalog_root.is_none(), "a new file has no catalog");
    ensure!(!header.wal_required, "a new header does not require a WAL");
    Ok(())
}

// ---------------------------------------------------------------------------
// encode: exact bytes
// ---------------------------------------------------------------------------

#[test]
fn encode_writes_every_field_at_its_offset() -> anyhow::Result<()> {
    let buf = sample_page()?;
    let expect = |offset: usize, bytes: &[u8]| -> anyhow::Result<()> {
        let end = offset.checked_add(bytes.len()).context("offset overflow")?;
        let got = buf.get(offset..end).context("range outside buffer")?;
        ensure!(
            got == bytes,
            "at offset {offset}: got {got:02x?}, expected {bytes:02x?}"
        );
        Ok(())
    };
    expect(OFF_PAGE_TYPE, &[1])?; // FileHeader
    expect(5, &[0, 0, 0])?; // reserved
    expect(8, &[0; 8])?; // LSN
    expect(OFF_MAGIC, b"CEIBADB\0")?;
    expect(OFF_VERSION, &[0x03, 0x00])?;
    expect(OFF_FLAGS, &[0x00, 0x00])?;
    expect(OFF_PAGE_SIZE, &[0x00, 0x10, 0x00, 0x00])?; // 4096
    expect(OFF_PAGE_COUNT, &[0x07, 0x00, 0x00, 0x00])?;
    expect(OFF_FREELIST_HEAD, &[0x05, 0x00, 0x00, 0x00])?;
    expect(OFF_FREELIST_COUNT, &[0x02, 0x00, 0x00, 0x00])?;
    expect(OFF_CATALOG_ROOT, &[0x00, 0x00, 0x00, 0x00])?; // none
    Ok(())
}

#[test]
fn encode_writes_exact_bytes_with_the_flag_off_and_on() -> anyhow::Result<()> {
    for (wal_required, flag_byte) in [(false, 0x00), (true, 0x01)] {
        let header = FileHeader {
            wal_required,
            ..sample()?
        };
        // Start from garbage, so every byte below was written by encode.
        let mut buf = vec![0xAAu8; FILE_HEADER_END];
        header.encode(&mut buf)?;
        #[rustfmt::skip]
        let expected: [u8; FILE_HEADER_END] = [
            0xAA, 0xAA, 0xAA, 0xAA, // checksum, untouched
            1, 0, 0, 0,             // page type, reserved
            0, 0, 0, 0, 0, 0, 0, 0, // LSN
            b'C', b'E', b'I', b'B', b'A', b'D', b'B', 0, // magic
            3, 0,                   // format_version
            flag_byte, 0,           // flags
            0, 0x10, 0, 0,          // page_size
            7, 0, 0, 0,             // page_count
            5, 0, 0, 0,             // freelist_head
            2, 0, 0, 0,             // freelist_count
            0, 0, 0, 0,             // catalog_root
        ];
        ensure!(
            buf == expected,
            "wal_required {wal_required}: got {buf:02x?}"
        );
        let decoded = FileHeader::decode(&buf)?;
        ensure!(decoded == header, "got {decoded:?}");
    }
    Ok(())
}

#[test]
fn encode_writes_empty_free_list_as_zero() -> anyhow::Result<()> {
    let buf = encoded(&FileHeader::new(PageSize::new(512)?))?;
    let fields = buf.get(OFF_PAGE_COUNT..FILE_HEADER_END).context("fields")?;
    ensure!(
        fields == [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        "page_count 1, head 0, count 0, catalog 0 expected, got {fields:02x?}"
    );
    Ok(())
}

#[test]
fn encode_zeroes_everything_after_checksum_except_fields() -> anyhow::Result<()> {
    // Start from garbage: encode must not leave old bytes behind.
    let header = sample()?;
    let mut buf = vec![0xAAu8; header.page_size.as_usize()];
    header.encode(&mut buf)?;

    ensure!(page_lsn(&buf)? == 0, "the LSN must be zeroed");
    let tail = buf.get(FILE_HEADER_END..).context("tail")?;
    ensure!(
        tail.iter().all(|b| *b == 0),
        "bytes after the file header must be zero"
    );
    let flags = buf.get(OFF_FLAGS..OFF_PAGE_SIZE).context("flags")?;
    ensure!(
        flags == [0, 0],
        "no flag is set, so bytes 26..28 must be zero"
    );
    let common_reserved = buf.get(5..8).context("common reserved")?;
    ensure!(
        common_reserved == [0, 0, 0],
        "reserved bytes 5..8 must be zero"
    );
    Ok(())
}

#[test]
fn encode_leaves_checksum_untouched() -> anyhow::Result<()> {
    let header = sample()?;
    let mut buf = vec![0xAAu8; header.page_size.as_usize()];
    header.encode(&mut buf)?;
    let checksum = buf.get(0..4).context("checksum")?;
    ensure!(
        checksum == [0xAA; 4],
        "encode wrote the checksum: {checksum:02x?}"
    );
    Ok(())
}

#[test]
fn encode_sets_page_type() -> anyhow::Result<()> {
    let buf = sample_page()?;
    ensure!(page_type(&buf)? == PageType::FileHeader, "wrong page type");
    Ok(())
}

#[test]
fn encode_accepts_exactly_header_sized_buffer() -> anyhow::Result<()> {
    let header = sample()?;
    let mut buf = vec![0u8; FILE_HEADER_END];
    header.encode(&mut buf)?;
    ensure!(
        FileHeader::decode(&buf)? == header,
        "48-byte round trip failed"
    );
    Ok(())
}

#[test]
fn encode_rejects_short_buffers_without_writing() -> anyhow::Result<()> {
    let header = sample()?;
    for len in 0..FILE_HEADER_END {
        let mut buf = vec![0xAAu8; len];
        let result = header.encode(&mut buf);
        ensure!(
            matches!(result, Err(PageError::OutOfBounds { .. })),
            "len {len}: got {result:?}"
        );
        ensure!(
            buf.iter().all(|b| *b == 0xAA),
            "len {len}: a failed encode modified the buffer"
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// decode: round trip and prefixes
// ---------------------------------------------------------------------------

#[test]
fn round_trip_for_every_page_size() -> anyhow::Result<()> {
    for size in SIZES {
        let header = FileHeader::new(PageSize::new(size)?);
        let decoded = FileHeader::decode(&encoded(&header)?)?;
        ensure!(decoded == header, "size {size}: got {decoded:?}");
    }
    Ok(())
}

#[test]
fn decode_works_on_a_prefix() -> anyhow::Result<()> {
    // Pager::open reads 512 bytes before it knows the real page size.
    let header = FileHeader {
        page_size: PageSize::new(65536)?,
        ..sample()?
    };
    let buf = encoded(&header)?;
    for len in [512, FILE_HEADER_END] {
        let prefix = buf.get(..len).context("prefix")?;
        let decoded = FileHeader::decode(prefix)?;
        ensure!(decoded == header, "prefix of {len} bytes: got {decoded:?}");
    }
    Ok(())
}

#[test]
fn decode_rejects_buffers_shorter_than_header() -> anyhow::Result<()> {
    let buf = sample_page()?;
    for len in 0..FILE_HEADER_END {
        let prefix = buf.get(..len).context("prefix")?;
        let result = FileHeader::decode(prefix);
        ensure!(
            matches!(result, Err(PageError::OutOfBounds { .. })),
            "len {len}: got {result:?}"
        );
    }
    Ok(())
}

#[test]
fn decode_ignores_checksum_lsn_and_reserved_bytes() -> anyhow::Result<()> {
    let header = sample()?;
    let mut buf = encoded(&header)?;
    write_bytes(&mut buf, 0, &[0xDE, 0xAD, 0xBE, 0xEF])?; // never stamped
    set_page_lsn(&mut buf, 99)?;
    write_bytes(&mut buf, 5, &[0xFF; 3])?;
    write_u8(&mut buf, FILE_HEADER_END, 0xFF)?;
    let decoded = FileHeader::decode(&buf)?;
    ensure!(decoded == header, "got {decoded:?}");
    Ok(())
}

// ---------------------------------------------------------------------------
// decode: one test per error
// ---------------------------------------------------------------------------

#[test]
fn bad_magic_reports_bytes_found() -> anyhow::Result<()> {
    let cases: [[u8; 8]; 4] = [
        [0; 8],        // zero-filled file
        *b"CEIBADBX",  // last byte differs
        *b"ceibadb\0", // wrong case
        *b"SQLite f",  // another database's file
    ];
    for found in cases {
        let mut buf = sample_page()?;
        write_bytes(&mut buf, OFF_MAGIC, &found)?;
        let result = FileHeader::decode(&buf);
        ensure!(
            result == Err(PageError::BadMagic { found }),
            "magic {found:02x?}: got {result:?}"
        );
    }
    Ok(())
}

#[test]
fn unsupported_version_is_rejected() -> anyhow::Result<()> {
    for version in [0, 1, 2, 4, u16::MAX] {
        let mut buf = sample_page()?;
        write_u16(&mut buf, OFF_VERSION, version)?;
        let result = FileHeader::decode(&buf);
        ensure!(
            result == Err(PageError::UnsupportedVersion { version }),
            "version {version}: got {result:?}"
        );
    }
    Ok(())
}

#[test]
fn version_2_header_is_rejected() -> anyhow::Result<()> {
    // Version 2 had zeros at offset 26. Its layout is otherwise the same, and
    // it is still refused (ADR 0023).
    let mut buf = sample_page()?;
    write_u16(&mut buf, OFF_VERSION, 2)?;
    let result = FileHeader::decode(&buf);
    ensure!(
        result == Err(PageError::UnsupportedVersion { version: 2 }),
        "got {result:?}"
    );
    Ok(())
}

#[test]
fn unknown_flag_bits_are_rejected() -> anyhow::Result<()> {
    for bit in 1..u16::BITS {
        let unknown = 1u16.checked_shl(bit).context("shift overflow")?;
        for wal_required in [0, 1] {
            let flags = unknown | wal_required;
            let mut buf = sample_page()?;
            write_u16(&mut buf, OFF_FLAGS, flags)?;
            assert_corrupt(&buf, &format!("flags {flags:#06x}"))?;
        }
    }
    Ok(())
}

#[test]
fn invalid_page_size_is_rejected() -> anyhow::Result<()> {
    for size in [0, 256, 1000, 4095, 131_072, u32::MAX] {
        let mut buf = sample_page()?;
        write_u32(&mut buf, OFF_PAGE_SIZE, size)?;
        let result = FileHeader::decode(&buf);
        ensure!(
            result == Err(PageError::InvalidPageSize { size }),
            "page size {size}: got {result:?}"
        );
    }
    Ok(())
}

#[test]
fn unknown_page_type_is_rejected() -> anyhow::Result<()> {
    let mut buf = sample_page()?;
    write_u8(&mut buf, OFF_PAGE_TYPE, 0)?;
    let result = FileHeader::decode(&buf);
    ensure!(
        result == Err(PageError::UnknownPageType { value: 0 }),
        "got {result:?}"
    );
    Ok(())
}

#[test]
fn other_page_type_is_rejected() -> anyhow::Result<()> {
    let mut buf = sample_page()?;
    write_u8(&mut buf, OFF_PAGE_TYPE, u8::from(PageType::Free))?;
    let result = FileHeader::decode(&buf);
    ensure!(
        result
            == Err(PageError::UnexpectedPageType {
                expected: PageType::FileHeader,
                found: PageType::Free,
            }),
        "got {result:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// decode: rules between fields
// ---------------------------------------------------------------------------

#[test]
fn page_count_zero_is_corrupt() -> anyhow::Result<()> {
    // Page 0 always exists, so the count is at least 1.
    assert_corrupt(&page_with_counts(0, 0, 0)?, "page_count 0")
}

#[test]
fn freelist_head_out_of_range_is_corrupt() -> anyhow::Result<()> {
    assert_corrupt(&page_with_counts(7, 7, 1)?, "head == page_count")?;
    assert_corrupt(&page_with_counts(7, 8, 1)?, "head > page_count")?;
    assert_corrupt(&page_with_counts(7, u32::MAX, 1)?, "head u32::MAX")
}

#[test]
fn freelist_head_and_count_must_agree() -> anyhow::Result<()> {
    assert_corrupt(&page_with_counts(7, 3, 0)?, "head set, count 0")?;
    assert_corrupt(&page_with_counts(7, 0, 2)?, "head 0, count 2")
}

#[test]
fn freelist_count_cannot_exceed_free_pages() -> anyhow::Result<()> {
    // Page 0 is never free, so at most page_count - 1 pages are free.
    assert_corrupt(&page_with_counts(7, 3, 7)?, "count == page_count")?;
    assert_corrupt(&page_with_counts(7, 3, u32::MAX)?, "count u32::MAX")?;
    assert_corrupt(&page_with_counts(1, 0, 1)?, "only page 0, count 1")
}

#[test]
fn boundary_values_are_valid() -> anyhow::Result<()> {
    let cases = [
        (1, 0, 0), // only page 0
        (7, 6, 6), // every other page free, head is the last page
        (7, 1, 1), // smallest head
        (
            u32::MAX,
            u32::MAX.saturating_sub(1),
            u32::MAX.saturating_sub(1),
        ), // largest file
    ];
    for (page_count, head, count) in cases {
        let buf = page_with_counts(page_count, head, count)?;
        let decoded = FileHeader::decode(&buf)
            .with_context(|| format!("({page_count}, {head}, {count}) should be valid"))?;
        ensure!(decoded.page_count == page_count, "page_count changed");
        ensure!(
            decoded.freelist_head == PageId::from_disk(head),
            "freelist_head changed"
        );
        ensure!(decoded.freelist_count == count, "freelist_count changed");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// decode: catalog root
// ---------------------------------------------------------------------------

#[test]
fn catalog_root_round_trips() -> anyhow::Result<()> {
    let header = FileHeader {
        catalog_root: Some(PageId::new(6)),
        ..sample()?
    };
    let decoded = FileHeader::decode(&encoded(&header)?)?;
    ensure!(decoded == header, "got {decoded:?}");
    Ok(())
}

#[test]
fn catalog_root_is_stored_at_offset_44_little_endian() -> anyhow::Result<()> {
    let header = FileHeader {
        page_count: 0x0102_0305,
        freelist_head: None,
        freelist_count: 0,
        catalog_root: Some(PageId::new(0x0102_0304)),
        ..sample()?
    };
    let buf = encoded(&header)?;
    let field = buf
        .get(OFF_CATALOG_ROOT..FILE_HEADER_END)
        .context("field")?;
    ensure!(field == [0x04, 0x03, 0x02, 0x01], "got {field:02x?}");
    Ok(())
}

#[test]
fn reserved_bytes_start_at_48() -> anyhow::Result<()> {
    ensure!(
        FILE_HEADER_END == 48,
        "FILE_HEADER_END is {FILE_HEADER_END}"
    );
    let header = FileHeader {
        catalog_root: Some(PageId::new(6)),
        ..sample()?
    };
    let buf = encoded(&header)?;
    let reserved = buf.get(48..).context("reserved")?;
    ensure!(
        reserved.iter().all(|b| *b == 0),
        "bytes from 48 must be zero"
    );
    Ok(())
}

#[test]
fn catalog_root_zero_decodes_as_none() -> anyhow::Result<()> {
    let mut buf = encoded(&FileHeader {
        catalog_root: Some(PageId::new(6)),
        ..sample()?
    })?;
    write_u32(&mut buf, OFF_CATALOG_ROOT, 0)?;
    let decoded = FileHeader::decode(&buf)?;
    ensure!(decoded.catalog_root.is_none(), "got {decoded:?}");
    Ok(())
}

#[test]
fn catalog_root_past_the_end_is_corrupt() -> anyhow::Result<()> {
    // sample() has 7 pages, so the valid roots are 1..=6.
    for root in [7, 8, u32::MAX] {
        let mut buf = sample_page()?;
        write_u32(&mut buf, OFF_CATALOG_ROOT, root)?;
        let result = FileHeader::decode(&buf);
        ensure!(
            result
                == Err(PageError::CorruptHeader {
                    reason: "catalog_root is past the end of the file"
                }),
            "root {root}: got {result:?}"
        );
    }
    let mut buf = sample_page()?;
    write_u32(&mut buf, OFF_CATALOG_ROOT, 6)?;
    ensure!(FileHeader::decode(&buf).is_ok(), "root 6 must be valid");
    Ok(())
}

// ---------------------------------------------------------------------------
// decode: check order
// ---------------------------------------------------------------------------

#[test]
fn magic_is_checked_before_version() -> anyhow::Result<()> {
    let mut buf = sample_page()?;
    write_bytes(&mut buf, OFF_MAGIC, &[0; 8])?;
    write_u16(&mut buf, OFF_VERSION, 4)?;
    let result = FileHeader::decode(&buf);
    ensure!(
        matches!(result, Err(PageError::BadMagic { .. })),
        "got {result:?}"
    );
    Ok(())
}

#[test]
fn version_is_checked_before_page_size() -> anyhow::Result<()> {
    let mut buf = sample_page()?;
    write_u16(&mut buf, OFF_VERSION, 4)?;
    write_u32(&mut buf, OFF_PAGE_SIZE, 1000)?;
    let result = FileHeader::decode(&buf);
    ensure!(
        result == Err(PageError::UnsupportedVersion { version: 4 }),
        "got {result:?}"
    );
    Ok(())
}

#[test]
fn page_size_is_checked_before_page_type() -> anyhow::Result<()> {
    let mut buf = sample_page()?;
    write_u32(&mut buf, OFF_PAGE_SIZE, 1000)?;
    write_u8(&mut buf, OFF_PAGE_TYPE, 0)?;
    let result = FileHeader::decode(&buf);
    ensure!(
        result == Err(PageError::InvalidPageSize { size: 1000 }),
        "got {result:?}"
    );
    Ok(())
}

#[test]
fn page_type_is_checked_before_field_rules() -> anyhow::Result<()> {
    let mut buf = page_with_counts(0, 0, 0)?;
    write_u8(&mut buf, OFF_PAGE_TYPE, u8::from(PageType::Slotted))?;
    let result = FileHeader::decode(&buf);
    ensure!(
        matches!(result, Err(PageError::UnexpectedPageType { .. })),
        "got {result:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Property tests
// ---------------------------------------------------------------------------

/// Any valid header: a page size from `SIZES`, at least one page, and a free
/// list that is either empty or has a head and a count in range.
fn any_valid_header() -> impl Strategy<Value = FileHeader> {
    (
        prop::sample::select(SIZES.to_vec()),
        1u32..=u32::MAX,
        any::<bool>(),
        any::<u32>(),
        any::<u32>(),
        prop::option::of(any::<u32>()),
        any::<bool>(),
    )
        .prop_filter_map(
            "invalid page size",
            |(size, page_count, has_free, head_seed, count_seed, root_seed, wal_required)| {
                let page_size = PageSize::new(size).ok()?;
                // Pages 1..page_count can be free: there are page_count - 1 of them.
                let free_pages = page_count.saturating_sub(1);
                let (freelist_head, freelist_count) = if has_free && free_pages > 0 {
                    let head = head_seed.checked_rem(free_pages)?.saturating_add(1);
                    let count = count_seed.checked_rem(free_pages)?.saturating_add(1);
                    (Some(PageId::new(head)), count)
                } else {
                    (None, 0)
                };
                // The catalog root is either none or any page 1..page_count.
                let catalog_root = match root_seed {
                    Some(seed) if free_pages > 0 => {
                        Some(PageId::new(seed.checked_rem(free_pages)?.saturating_add(1)))
                    }
                    _ => None,
                };
                Some(FileHeader {
                    page_size,
                    page_count,
                    freelist_head,
                    freelist_count,
                    catalog_root,
                    wal_required,
                })
            },
        )
}

proptest! {
    #[test]
    fn any_valid_header_round_trips(header in any_valid_header()) {
        let mut buf = vec![0u8; header.page_size.as_usize()];
        header.encode(&mut buf)?;
        prop_assert_eq!(FileHeader::decode(&buf)?, header);
    }

    #[test]
    fn random_bytes_never_panic(buf in prop::collection::vec(any::<u8>(), 0..600)) {
        // Only checks that nothing panics; the result is ignored.
        let _ = FileHeader::decode(&buf);
    }

    #[test]
    fn random_fields_after_valid_magic_never_panic(
        mut buf in prop::collection::vec(any::<u8>(), FILE_HEADER_END..600),
        page_type in 0u8..=4,
    ) {
        // Gets past the magic and version checks so the later checks see
        // random values.
        write_bytes(&mut buf, OFF_MAGIC, &MAGIC)?;
        write_u16(&mut buf, OFF_VERSION, FORMAT_VERSION)?;
        write_u8(&mut buf, OFF_PAGE_TYPE, page_type)?;
        let _ = FileHeader::decode(&buf);
    }

    #[test]
    fn decode_accepts_only_consistent_counts(
        page_count in 0u32..10,
        head in 0u32..12,
        count in 0u32..12,
    ) {
        // Small ranges so that both valid and invalid combinations, and every
        // boundary between them, show up often.
        // The decoder accepts the fields exactly when the ADR 0003 rules hold.
        let valid = page_count >= 1
            && if head == 0 {
                count == 0
            } else {
                head < page_count && count >= 1 && count < page_count
            };
        let buf = page_with_counts(page_count, head, count)
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let result = FileHeader::decode(&buf);
        if valid {
            prop_assert!(result.is_ok(), "({}, {}, {}) rejected: {:?}", page_count, head, count, result);
        } else {
            prop_assert!(
                matches!(result, Err(PageError::CorruptHeader { .. })),
                "({}, {}, {}) accepted or wrong error: {:?}", page_count, head, count, result
            );
        }
    }
}
