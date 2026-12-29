//! Recovery on open (ADR 0006, "Recovery"): hand-built WALs replayed by
//! `Pager::open`.

use std::{fs, path::Path};

use anyhow::{Result, ensure};
use ceiba::storage::{
    pager::{
        disk::{Pager, PagerOptions},
        error::{PageError, PagerError},
        file_header::{FORMAT_VERSION, FileHeader},
        page::{set_page_lsn, stamp_checksum},
        types::{PageId, PageSize},
    },
    wal::{
        error::WalError,
        format::{HEADER_SIZE, WalHeader, encode_record},
        log::{SyncMode, Wal, wal_path},
        recovery::RecoveryReport,
    },
};

#[path = "support/patch.rs"]
mod patch;
use patch::patch;

const PS: usize = 512;
const _: () = assert!(HEADER_SIZE == 32);

fn ps() -> Result<PageSize> {
    Ok(PageSize::new(512)?)
}

fn new_db(path: &Path) -> Result<()> {
    Pager::create(path, PagerOptions { page_size: ps()? })?;
    Ok(())
}

/// A page image stamped with `lsn` and a valid checksum.
fn image(lsn: u64, fill: u8) -> Result<Vec<u8>> {
    let mut img = vec![fill; PS];
    set_page_lsn(&mut img, lsn)?;
    stamp_checksum(&mut img)?;
    Ok(img)
}

/// A page-0 image with `page_count` pages.
fn header_image(lsn: u64, page_count: u32) -> Result<Vec<u8>> {
    let mut img = vec![0u8; PS];
    let mut h = FileHeader::new(ps()?);
    h.page_count = page_count;
    // Every committed image of page 0 carries the flag (ADR 0023).
    h.wal_required = true;
    h.encode(&mut img)?;
    set_page_lsn(&mut img, lsn)?;
    stamp_checksum(&mut img)?;
    Ok(img)
}

/// Appends one record with the given `(page id, builder(lsn))` images.
type Builder = Box<dyn Fn(u64) -> Result<Vec<u8>>>;

fn append(path: &Path, pages: &[(u32, Builder)]) -> Result<()> {
    let mut wal = Wal::open(&wal_path(path))?;
    let lsn = wal.next_lsn();
    let imgs = pages
        .iter()
        .map(|(id, f)| Ok((PageId::new(*id), f(lsn)?)))
        .collect::<Result<Vec<_>>>()?;
    let mut rec = Vec::new();
    encode_record(
        &mut rec,
        lsn,
        ps()?,
        imgs.iter().map(|(id, i)| (*id, i.as_slice())),
    )?;
    wal.append(&rec, SyncMode::Off)?;
    Ok(())
}

fn fill(b: u8) -> Builder {
    Box::new(move |lsn| image(lsn, b))
}

fn hdr(count: u32) -> Builder {
    Box::new(move |lsn| header_image(lsn, count))
}

fn wal_len(path: &Path) -> Result<u64> {
    Ok(fs::metadata(wal_path(path))?.len())
}

#[test]
fn replays_records_and_grows_the_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    new_db(&path)?;
    // Growth: page 0 says 3 pages, images for pages 1 and 2. Second record
    // overwrites page 1.
    append(&path, &[(0, hdr(3)), (1, fill(1)), (2, fill(2))])?;
    append(&path, &[(1, fill(9))])?;

    let pager = Pager::open(&path)?;
    ensure!(
        pager.recovery_report()
            == RecoveryReport {
                records: 2,
                pages: 4
            }
    );
    ensure!(pager.page_count() == 3);
    ensure!(fs::metadata(&path)?.len() == 1536);
    let mut buf = vec![0u8; PS];
    pager.read_page(PageId::new(1), &mut buf)?;
    ensure!(buf.get(100) == Some(&9));
    pager.read_page(PageId::new(2), &mut buf)?;
    ensure!(buf.get(100) == Some(&2));
    // WAL reset to the header, base_lsn advanced.
    ensure!(wal_len(&path)? == 32);
    ensure!(pager.wal().header().base_lsn > 0);
    drop(pager);

    // Second open: nothing left to replay.
    let pager = Pager::open(&path)?;
    ensure!(pager.recovery_report() == RecoveryReport::default());
    Ok(())
}

#[test]
fn torn_page_zero_is_repaired_from_its_image() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    new_db(&path)?;
    append(&path, &[(0, hdr(1))])?;
    patch(&path, 0, &[0xAB; 200])?;
    ensure!(Pager::open(&path).is_ok());
    Ok(())
}

/// Gives the closed database at `path` another format version, with a valid
/// checksum, and returns that version.
fn set_other_version(path: &Path) -> Result<u16> {
    let version = FORMAT_VERSION.wrapping_add(1);
    let mut page = fs::read(path)?
        .get(..PS)
        .ok_or_else(|| anyhow::anyhow!("short file"))?
        .to_vec();
    page.get_mut(24..26)
        .ok_or_else(|| anyhow::anyhow!("short page"))?
        .copy_from_slice(&version.to_le_bytes());
    stamp_checksum(&mut page)?;
    patch(path, 0, &page)?;
    Ok(version)
}

fn ensure_unsupported_version(path: &Path, expected: u16) -> Result<()> {
    let result = Pager::open(path);
    ensure!(
        matches!(
            &result,
            Err(PagerError::Corrupted {
                page,
                source: PageError::UnsupportedVersion { version },
            }) if *page == PageId::HEADER && *version == expected
        ),
        "got {:?}",
        result.err()
    );
    Ok(())
}

#[test]
fn unsupported_version_leaves_the_file_and_wal_untouched() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    new_db(&path)?;
    append(&path, &[(0, hdr(3)), (1, fill(1)), (2, fill(2))])?;
    drop(Pager::open(&path)?);
    let version = set_other_version(&path)?;
    // A committed record that does not touch page 0, so replaying it would
    // not restore the version.
    append(&path, &[(1, fill(7))])?;
    let db = fs::read(&path)?;
    let wal = fs::read(wal_path(&path))?;
    ensure!(wal.len() > HEADER_SIZE);

    ensure_unsupported_version(&path, version)?;
    ensure!(fs::read(&path)? == db, "the database file changed");
    ensure!(fs::read(wal_path(&path))? == wal, "the WAL changed");
    Ok(())
}

#[test]
fn unsupported_version_does_not_create_a_wal() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    new_db(&path)?;
    let version = set_other_version(&path)?;
    fs::remove_file(wal_path(&path))?;
    let db = fs::read(&path)?;

    ensure_unsupported_version(&path, version)?;
    ensure!(fs::read(&path)? == db, "the database file changed");
    ensure!(!wal_path(&path).exists(), "a WAL was created");
    Ok(())
}

#[test]
fn corrupt_wal_header_refuses_to_open() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    new_db(&path)?;
    patch(&wal_path(&path), 12, &[0xFF; 4])?;
    ensure!(matches!(
        Pager::open(&path),
        Err(PagerError::Wal(WalError::CorruptHeader))
    ));
    Ok(())
}

#[test]
fn wal_page_size_mismatch_is_reported() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    new_db(&path)?;
    let mut buf = [0u8; HEADER_SIZE];
    WalHeader {
        page_size: PageSize::new(1024)?,
        base_lsn: 0,
    }
    .encode(&mut buf)?;
    patch(&wal_path(&path), 0, &buf)?;
    ensure!(matches!(
        Pager::open(&path),
        Err(PagerError::Wal(WalError::PageSizeMismatch {
            wal: 1024,
            database: 512
        }))
    ));
    Ok(())
}

/// Removes the WAL of the closed database at `path`, then checks that `open`
/// refuses it with `MissingWal` and neither changes nor creates a file.
fn ensure_refused_without_wal(path: &Path) -> Result<()> {
    fs::remove_file(wal_path(path))?;
    let db = fs::read(path)?;
    let result = Pager::open(path);
    ensure!(
        matches!(&result, Err(PagerError::MissingWal { wal }) if *wal == wal_path(path)),
        "got {:?}",
        result.err()
    );
    ensure!(fs::read(path)? == db, "the database file changed");
    ensure!(!wal_path(path).exists(), "a WAL was created");
    Ok(())
}

#[test]
fn finished_database_without_its_wal_is_refused() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    new_db(&path)?;
    ensure_refused_without_wal(&path)
}

#[test]
fn database_with_commits_only_in_the_wal_is_refused_without_it() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    new_db(&path)?;
    append(&path, &[(0, hdr(3)), (1, fill(1)), (2, fill(2))])?;
    ensure!(
        fs::metadata(&path)?.len() == 512,
        "the commit is in the file"
    );
    ensure_refused_without_wal(&path)
}

/// Writes `db` as a database without a WAL, then checks that `open` fails with
/// `expected` and neither changes nor creates a file.
fn ensure_no_wal_is_created(
    path: &Path,
    db: &[u8],
    expected: fn(&PagerError) -> bool,
) -> Result<()> {
    fs::write(path, db)?;
    let result = Pager::open(path);
    ensure!(
        matches!(&result, Err(e) if expected(e)),
        "got {:?}",
        result.err()
    );
    ensure!(fs::read(path)? == db, "the database file changed");
    ensure!(!wal_path(path).exists(), "a WAL was created");
    Ok(())
}

fn is_bad_page_zero_checksum(e: &PagerError) -> bool {
    matches!(
        e,
        PagerError::Corrupted {
            page: PageId::HEADER,
            source: PageError::ChecksumMismatch { .. },
        }
    )
}

#[test]
fn damaged_unflagged_page_zero_does_not_create_a_wal() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");

    // An unfinished creation whose page 0 is damaged past the header fields.
    let mut page = vec![0u8; PS];
    FileHeader::new(ps()?).encode(&mut page)?;
    stamp_checksum(&mut page)?;
    *page
        .get_mut(PS - 1)
        .ok_or_else(|| anyhow::anyhow!("short page"))? ^= 0xFF;
    ensure_no_wal_is_created(&path, &page, is_bad_page_zero_checksum)?;

    // A finished database where the damage cleared the flag.
    let other = dir.path().join("u.db");
    new_db(&other)?;
    fs::remove_file(wal_path(&other))?;
    let mut page = fs::read(&other)?;
    *page
        .get_mut(26)
        .ok_or_else(|| anyhow::anyhow!("short page"))? = 0;
    ensure_no_wal_is_created(&other, &page, is_bad_page_zero_checksum)
}

#[test]
fn unflagged_file_shorter_than_a_page_does_not_create_a_wal() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    let mut page = vec![0u8; 1024];
    FileHeader::new(PageSize::new(1024)?).encode(&mut page)?;
    stamp_checksum(&mut page)?;
    page.truncate(PS);
    ensure_no_wal_is_created(&path, &page, |e| {
        matches!(
            e,
            PagerError::FileSizeMismatch {
                expected: 1024,
                actual: 512
            }
        )
    })
}

#[test]
fn create_makes_a_wal_and_refuses_a_stale_one() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    new_db(&path)?;
    ensure!(wal_len(&path)? == 32);

    let other = dir.path().join("u.db");
    fs::write(wal_path(&other), b"stale")?;
    ensure!(matches!(
        Pager::create(&other, PagerOptions::default()),
        Err(PagerError::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists
    ));
    ensure!(
        !other.exists(),
        "nothing may be created next to a stale WAL"
    );
    Ok(())
}

#[test]
fn torn_page_zero_does_not_truncate_the_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    new_db(&path)?;
    append(&path, &[(0, hdr(3)), (1, fill(1)), (2, fill(2))])?;
    drop(Pager::open(&path)?);
    ensure!(fs::metadata(&path)?.len() == 1536);

    // A record that does not touch page 0, then a torn page 0 whose prefix
    // still decodes but says 1 page.
    append(&path, &[(1, fill(7))])?;
    let mut torn = header_image(0, 1)?;
    *torn
        .get_mut(PS - 1)
        .ok_or_else(|| anyhow::anyhow!("short page"))? ^= 0xFF;
    patch(&path, 0, &torn)?;

    ensure!(Pager::open(&path).is_err());
    ensure!(
        fs::metadata(&path)?.len() == 1536,
        "live pages were truncated"
    );
    Ok(())
}

#[test]
fn crashed_checkpoint_reset_replays_nothing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    new_db(&path)?;
    append(&path, &[(0, hdr(2)), (1, fill(5))])?;

    // The reset rewrote the header with a higher base LSN, then crashed
    // before truncating: the old record is still in the file but stale.
    let wal = Wal::open(&wal_path(&path))?;
    let mut buf = [0u8; HEADER_SIZE];
    WalHeader {
        page_size: ps()?,
        base_lsn: wal.next_lsn(),
    }
    .encode(&mut buf)?;
    drop(wal);
    patch(&wal_path(&path), 0, &buf)?;

    let pager = Pager::open(&path)?;
    ensure!(pager.recovery_report() == RecoveryReport::default());
    ensure!(pager.page_count() == 1);
    ensure!(fs::metadata(&path)?.len() == 512);
    ensure!(wal_len(&path)? == 32);
    Ok(())
}

/// The 512-byte pager at `path` holds page 1 filled with `fill`, checkpointed,
/// and then loses its WAL.
fn checkpointed_db_without_wal(path: &Path, fill: u8) -> Result<()> {
    let mut pager = Pager::create(path, PagerOptions { page_size: ps()? })?;
    let id = pager.allocate_page()?;
    let mut page = vec![fill; PS];
    pager.write_page(id, &mut page)?;
    pager.checkpoint()?;
    drop(pager);
    fs::remove_file(wal_path(path))?;
    Ok(())
}

#[test]
fn recreated_wal_opens_the_last_checkpoint_and_takes_new_commits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    checkpointed_db_without_wal(&path, 7)?;
    let db = fs::read(&path)?;

    Pager::recreate_wal(&path)?;
    ensure!(fs::read(&path)? == db, "the database file changed");
    ensure!(wal_len(&path)? == 32);

    let mut pager = Pager::open(&path)?;
    let mut buf = vec![0u8; PS];
    pager.read_page(PageId::new(1), &mut buf)?;
    ensure!(buf.get(100) == Some(&7));
    let id = pager.allocate_page()?;
    let mut page = vec![9u8; PS];
    pager.write_page(id, &mut page)?;
    drop(pager);

    let pager = Pager::open(&path)?;
    pager.read_page(id, &mut buf)?;
    ensure!(buf.get(100) == Some(&9));
    Ok(())
}

#[test]
fn recreate_refuses_an_existing_wal() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    new_db(&path)?;
    append(&path, &[(0, hdr(2)), (1, fill(1))])?;
    let db = fs::read(&path)?;
    let wal = fs::read(wal_path(&path))?;

    ensure!(matches!(
        Pager::recreate_wal(&path),
        Err(PagerError::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists
    ));
    ensure!(fs::read(&path)? == db, "the database file changed");
    ensure!(fs::read(wal_path(&path))? == wal, "the WAL changed");
    Ok(())
}

#[test]
fn recreate_does_not_create_a_database() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    ensure!(matches!(
        Pager::recreate_wal(&path),
        Err(PagerError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound
    ));
    ensure!(!path.exists());
    ensure!(!wal_path(&path).exists());
    Ok(())
}

/// Writes `db` without a WAL and checks that `recreate_wal` fails with the
/// error that `open` gives for the same file next to an empty WAL, and that
/// it neither changes nor creates a file.
fn ensure_recreate_fails_like_open(path: &Path, db: &[u8]) -> Result<()> {
    fs::write(path, db)?;
    drop(Wal::create(&wal_path(path), ps()?, SyncMode::Off)?);
    let expected = match Pager::open(path) {
        Err(e) => format!("{e:?}"),
        Ok(_) => anyhow::bail!("open accepted the file"),
    };
    fs::remove_file(wal_path(path))?;

    let result = Pager::recreate_wal(path);
    ensure!(
        matches!(&result, Err(e) if format!("{e:?}") == expected),
        "expected {expected}, got {result:?}"
    );
    ensure!(fs::read(path)? == db, "the database file changed");
    ensure!(!wal_path(path).exists(), "a WAL was created");
    Ok(())
}

#[test]
fn recreate_refuses_a_file_that_open_refuses() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    checkpointed_db_without_wal(&path, 7)?;
    let good = fs::read(&path)?;

    // Damaged page 0, past the header fields.
    let mut damaged = good.clone();
    *damaged
        .get_mut(PS - 1)
        .ok_or_else(|| anyhow::anyhow!("short file"))? ^= 0xFF;
    ensure_recreate_fails_like_open(&path, &damaged)?;

    // A page too few, extra bytes, and less than the header prefix.
    let short = good
        .get(..PS)
        .ok_or_else(|| anyhow::anyhow!("short file"))?;
    ensure_recreate_fails_like_open(&path, short)?;
    let mut long = good.clone();
    long.push(0);
    ensure_recreate_fails_like_open(&path, &long)?;
    let tiny = good
        .get(..100)
        .ok_or_else(|| anyhow::anyhow!("short file"))?;
    ensure_recreate_fails_like_open(&path, tiny)?;

    fs::write(&path, &good)?;
    set_other_version(&path)?;
    let other = fs::read(&path)?;
    ensure_recreate_fails_like_open(&path, &other)
}

#[test]
fn recreate_refuses_a_locked_database() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("t.db");
    let pager = Pager::create(&path, PagerOptions { page_size: ps()? })?;
    ensure!(matches!(
        Pager::recreate_wal(&path),
        Err(PagerError::Locked)
    ));
    drop(pager);
    Ok(())
}
