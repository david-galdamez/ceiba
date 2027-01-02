//! Disk I/O: reading and writing pages at `page_id * page_size` offsets.

use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions, TryLockError},
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::storage::{
    file_io::{read_exact_at, write_all_at},
    pager::{
        error::{PageError, PagerError},
        file_header::{FileHeader, check_magic_and_version},
        freelist::{self, decode_free_page, encode_free_page},
        op::OpState,
        page::{set_page_lsn, stamp_checksum, verify_checksum},
        pool::{BufferPool, PoolStats},
        read::PageRead,
        readers::ReaderRegistry,
        snapshot::ReadHandle,
        types::{PageId, PageSize},
        wal_index::WalIndex,
    },
    wal::{
        error::WalError,
        format::{HEADER_SIZE, encode_record, image_offset},
        log::{SyncMode, Wal, wal_path},
        recovery::{RecoveryReport, recover},
    },
};

/// Default number of page frames in the buffer pool (4 MiB at 4 KiB pages).
const DEFAULT_POOL_CAPACITY: usize = 1024;

/// WAL length (4 MiB) above which a commit triggers a checkpoint (ADR 0006, D8).
const DEFAULT_CHECKPOINT_THRESHOLD: u64 = 4 * 1024 * 1024;

/// Options for creating a new database file with [`Pager::create`].
#[derive(Debug, Clone, Copy, Default)]
pub struct PagerOptions {
    /// Size of every page in the file. Fixed for the life of the file: it is
    /// stored in the file header (ADR 0001). Defaults to 4 KiB.
    pub page_size: PageSize,
}

/// The committed state published at the end of a commit (ADR 0019).
#[derive(Debug, Clone, Copy)]
pub struct Horizon {
    /// The file header as of the last commit (or as opened).
    pub header: FileHeader,
    /// LSN the next record gets: the end of the committed WAL. A snapshot pins
    /// this value.
    pub end_lsn: u64,
}

/// What the horizon lock protects (ADR 0019): the published commit and the
/// registry of pinned snapshots. They share one lock so a snapshot reads the
/// published `end_lsn` and pins it in one step, and so a checkpoint reads the
/// smallest pin against the same `end_lsn`.
#[derive(Debug)]
struct HorizonState {
    published: Horizon,
    readers: ReaderRegistry,
}

/// The committed state that readers share (ADR 0019): everything a read
/// needs, behind locks, owned through an `Arc` so a snapshot can outlive the
/// writer's borrow. The writer-only state stays in [`Pager`].
///
/// Lock order: pool, then index, then horizon (the horizon lock is a leaf: it
/// is never held while taking another lock). Only [`Shared::fill_if_latest`]
/// nests two: pool, then index.
/// No file I/O happens under the pool lock. A WAL read by a reader runs under
/// the index read lock, and the checkpoint resets the WAL under the index
/// write lock. A panic while a thread holds any of these locks poisons it; the accessors map
/// that to [`PagerError::Poisoned`] and set the `poisoned` flag, which also
/// stops later calls that never touch the lock.
#[derive(Debug)]
pub(super) struct Shared {
    /// The database file, open for reading and writing. Holds the file lock.
    file: File,
    /// Size of every page.
    page_size: PageSize,
    /// A duplicate of the WAL file descriptor, for positional image reads.
    wal_file: File,
    /// Page cache (ADR 0007): clean frames only.
    pool: Mutex<BufferPool>,
    /// Where the newest committed image of each page sits in the WAL. Filled
    /// at commit after the WAL fsync, cleared at checkpoint. Empty after
    /// `create` and `open`: recovery resets the WAL.
    wal_index: RwLock<WalIndex>,
    /// The last published commit.
    horizon: Mutex<HorizonState>,
    /// Set when a commit failed at or after the WAL fsync, or a lock was
    /// poisoned. Every later call fails with [`PagerError::Poisoned`].
    poisoned: AtomicBool,
}

impl Shared {
    fn new(
        file: File,
        wal: &Wal,
        page_size: PageSize,
        horizon: Horizon,
    ) -> Result<Self, PagerError> {
        Ok(Self {
            file,
            page_size,
            wal_file: wal.try_clone_file()?,
            pool: Mutex::new(BufferPool::new(page_size.as_usize(), DEFAULT_POOL_CAPACITY)),
            wal_index: RwLock::new(WalIndex::new()),
            horizon: Mutex::new(HorizonState {
                published: horizon,
                readers: ReaderRegistry::new(),
            }),
            poisoned: AtomicBool::new(false),
        })
    }

    pub(super) fn poison(&self) {
        self.poisoned.store(true, Ordering::SeqCst);
    }

    pub(super) fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::SeqCst)
    }

    /// Records a poisoned lock and returns the error to report.
    fn lock_poisoned(&self) -> PagerError {
        self.poison();
        PagerError::Poisoned
    }

    pub(super) fn pool(&self) -> Result<MutexGuard<'_, BufferPool>, PagerError> {
        self.pool.lock().map_err(|_| self.lock_poisoned())
    }

    fn index(&self) -> Result<RwLockReadGuard<'_, WalIndex>, PagerError> {
        self.wal_index.read().map_err(|_| self.lock_poisoned())
    }

    fn index_mut(&self) -> Result<RwLockWriteGuard<'_, WalIndex>, PagerError> {
        self.wal_index.write().map_err(|_| self.lock_poisoned())
    }

    fn horizon(&self) -> Result<MutexGuard<'_, HorizonState>, PagerError> {
        self.horizon.lock().map_err(|_| self.lock_poisoned())
    }

    /// Reads `buf.len()` bytes of the WAL at `offset` through the duplicated
    /// descriptor.
    fn read_wal(&self, buf: &mut [u8], offset: u64) -> Result<(), PagerError> {
        read_exact_at(&self.wal_file, buf, offset).map_err(|e| PagerError::Wal(WalError::Io(e)))
    }

    /// Reads the committed image of `page_id` that is not in the pool, into
    /// `buffer`, verifies its checksum and returns the LSN of the image (0 if
    /// it comes from the database file).
    ///
    /// With `snapshot` `None` it takes the newest committed WAL image
    /// (`latest`, the writer's view); with `Some(S)` the newest image with
    /// `lsn < S`. The WAL read runs under the index read lock, so a checkpoint
    /// (index write lock) cannot reset the WAL under it. A page with no WAL
    /// image is read from the database file, which holds the last checkpoint:
    /// a checkpoint never runs while a snapshot is behind the WAL end, so that
    /// is the version every snapshot sees for such a page.
    fn load(
        &self,
        page_id: PageId,
        snapshot: Option<u64>,
        buffer: &mut [u8],
    ) -> Result<u64, PagerError> {
        let from_wal = {
            let index = self.index()?;
            let entry =
                snapshot.map_or_else(|| index.latest(page_id), |lsn| index.lookup(page_id, lsn));
            let found = match entry {
                Some(entry) => {
                    self.read_wal(buffer, entry.offset)?;
                    Some(entry.lsn)
                }
                None => None,
            };
            drop(index);
            found
        };
        if from_wal.is_none()
            && let Err(e) = read_exact_at(&self.file, buffer, page_id.offset(self.page_size))
        {
            // A page allocated by a commit that no checkpoint has copied yet
            // lies past the end of the file: it reads as the zero page it
            // will become, so its checksum fails like any unwritten page.
            if e.kind() != std::io::ErrorKind::UnexpectedEof {
                return Err(e.into());
            }
            buffer.fill(0);
        }
        verify(page_id, buffer)?;
        Ok(from_wal.unwrap_or(0))
    }

    /// Reads `page_id` as of the snapshot `lsn` with `header` (ADR 0019): the
    /// pool frame if its image is visible at `lsn`, else the WAL image found
    /// through the index, else the database file. A read that misses the pool
    /// may fill it with a clean frame, only if it read the newest committed
    /// version of the page ([`Shared::fill_if_latest`]).
    pub(super) fn read_at_snapshot(
        &self,
        lsn: u64,
        header: &FileHeader,
        page_id: PageId,
        buffer: &mut [u8],
    ) -> Result<(), PagerError> {
        if self.is_poisoned() {
            return Err(PagerError::Poisoned);
        }
        if page_id.get() >= header.page_count {
            return Err(PagerError::PageOutOfBounds {
                page: page_id,
                page_count: header.page_count,
            });
        }
        if buffer.len() != self.page_size.as_usize() {
            return Err(PagerError::BufferSize {
                expected: self.page_size.as_usize(),
                actual: buffer.len(),
            });
        }
        {
            let mut pool = self.pool()?;
            if let Some(frame) = pool.get_visible(page_id, lsn) {
                buffer.copy_from_slice(frame);
                return Ok(());
            }
            drop(pool);
        }
        let version = self.load(page_id, Some(lsn), buffer)?;
        self.fill_if_latest(page_id, buffer, version)
    }

    /// Adds the page a snapshot read just loaded to the pool as a clean frame,
    /// but only if `version` (the LSN of the WAL image it read, or 0 for the
    /// database file) is the newest committed version of the page (ADR 0019,
    /// Q13). Otherwise it does nothing: the read was of an old version, and a
    /// frame holds one version that a newer snapshot or the writer must see.
    ///
    /// The checksum and all I/O happened in `load`, before this call. Here the
    /// pool lock is taken first and the index read lock second (the lock
    /// order), and the check and the insert happen under the pool lock, so no
    /// commit can install a frame between them: a commit installs its frames
    /// under the pool lock after it indexed its images.
    ///
    /// Why a frame filled here is never older than `latest(P)` for long:
    ///
    /// 1. A commit that indexes a newer image of `P` before the check makes
    ///    `latest(P).lsn != version`, so the insert is skipped. One that
    ///    indexes it after the insert is followed by `install_pool`, which
    ///    overwrites the frame of `P` unconditionally (`BufferPool::insert`),
    ///    and the snapshots that need the old image still read it from the
    ///    WAL (the frame is invisible to them: `frame.lsn >= S`). A commit
    ///    that has indexed `P` but not yet installed its frame leaves the old
    ///    frame in place or none; a reader sees `latest != version` and skips.
    /// 2. A checkpoint that cleared the index between the read and the check
    ///    leaves `latest(P)` `None`. For a WAL read (`version != 0`) that
    ///    differs from `version`, so the insert is skipped. For a file read
    ///    (`version == 0`) the file content of `P` cannot have changed: the
    ///    read found no entry for `P` below `S`. Newer entries for `P` would
    ///    mean `S` is below the WAL end, which blocks every checkpoint while
    ///    this snapshot is pinned. With no entries at all, the backfill does
    ///    not write `P`. So `latest(P)` `None` and a file read agree.
    /// 3. The writer reads and evicts under the same pool lock. Its own
    ///    `read_page` inserts the newest version, which is the only one a
    ///    reader can also have inserted, so the bytes are equal. Eviction
    ///    only drops clean frames. A frame already present is never replaced
    ///    here (`insert_if_absent`).
    fn fill_if_latest(
        &self,
        page_id: PageId,
        buffer: &[u8],
        version: u64,
    ) -> Result<(), PagerError> {
        let mut pool = self.pool()?;
        let index = self.index()?;
        let latest = index.latest(page_id).map_or(0, |entry| entry.lsn);
        drop(index);
        if latest == version {
            pool.insert_if_absent(page_id, buffer, version)?;
        }
        drop(pool);
        Ok(())
    }

    /// Pins a snapshot: reads the published horizon and registers its
    /// `end_lsn` in the reader registry under one horizon lock, so a checkpoint
    /// either sees the pin or ran entirely before it. Returns the pinned LSN
    /// and the header as of it.
    pub(super) fn pin_snapshot(&self) -> Result<(u64, FileHeader), PagerError> {
        if self.is_poisoned() {
            return Err(PagerError::Poisoned);
        }
        let mut horizon = self.horizon()?;
        let lsn = horizon.published.end_lsn;
        let header = horizon.published.header;
        horizon.readers.register(lsn);
        drop(horizon);
        Ok((lsn, header))
    }

    /// Releases a pin. Best-effort, for `Drop`: a poisoned lock is ignored
    /// (the pager is already unusable) and nothing panics.
    pub(super) fn unpin_snapshot(&self, lsn: u64) {
        if let Ok(mut horizon) = self.horizon.lock() {
            horizon.readers.unregister(lsn);
            drop(horizon);
        }
    }

    /// Whether a checkpoint may reset the WAL: no snapshot is pinned below
    /// the WAL end. Read under the horizon lock. The writer is the caller and
    /// commits nothing meanwhile, so `end_lsn` cannot move and no snapshot
    /// older than it can be pinned after this returns `true`: a new pin takes
    /// `end_lsn`, which is not behind it.
    fn readers_allow_checkpoint(&self) -> Result<bool, PagerError> {
        let horizon = self.horizon()?;
        let allowed = horizon
            .readers
            .min()
            .is_none_or(|pinned| pinned >= horizon.published.end_lsn);
        drop(horizon);
        Ok(allowed)
    }
}

/// Owns one database file and reads and writes it one fixed-size page at a time.
///
/// Page N lives at byte offset `N * page_size`. Page 0 holds the file header
/// and is managed by the pager itself. The pager stamps the checksum of every
/// page it writes and verifies it on every page it reads (when a page is loaded
/// from the WAL or the file; a cached page is trusted, ADR 0007). Pages are
/// kept in a fixed-size buffer pool with CLOCK eviction. The pool is a read
/// cache (ADR 0019): commit makes an operation durable in the WAL, indexes its
/// images and installs them as clean frames. The WAL is the write-back store:
/// the data file is written only at a checkpoint and by recovery (and page 0 by
/// `create` and `open`, ADR 0023), never on eviction and never at commit,
/// whatever the pool capacity. A read that misses the pool takes the newest
/// committed image from the WAL through the WAL index, else the file.
///
/// The committed state (file, pool, WAL index, horizon) lives in an
/// `Arc<Shared>` behind `std::sync` locks, so `Pager` is `Send + Sync`. A panic
/// under one of those locks poisons the pager ([`PagerError::Poisoned`]).
///
/// Every change runs inside an atomic operation (ADR 0006): the changed pages
/// are held in memory and, at commit, written to the WAL as one record. The
/// database file gets them at a later checkpoint. Public writers called outside
/// [`Pager::atomic`] run as their own one-call operation (autocommit).
#[derive(Debug)]
pub struct Pager {
    /// The committed state shared with readers (ADR 0019).
    shared: Arc<Shared>,
    /// The writer's copy of the file header: the last commit plus the changes
    /// of the open operation. Page 0 of the database file can be older until a
    /// checkpoint or recovery.
    file_header: FileHeader,
    /// One page of reusable memory: it encodes page 0, so updating the header
    /// does not allocate, and it holds each image a checkpoint copies.
    scratch: Box<[u8]>,
    /// The write-ahead log (ADR 0006). Holds the records since the last
    /// checkpoint.
    wal: Wal,
    /// Whether fsyncs happen. `Full` unless [`Pager::set_sync_mode`] changed it.
    sync_mode: SyncMode,
    /// A commit that leaves the WAL longer than this many bytes triggers a
    /// checkpoint. `u64::MAX` disables it.
    checkpoint_threshold: u64,
    /// What recovery did when this pager was opened.
    recovery: RecoveryReport,
    /// The operation in progress, if any.
    op: Option<OpState>,
    /// Buffer for the encoded WAL record, reused across operations.
    wal_buf: Vec<u8>,
}

impl Pager {
    /// Creates a new database file at `path` that holds only page 0 (the file
    /// header), and its WAL.
    ///
    /// The writes run in this order, and the database is durable when this
    /// returns (ADR 0023, "Creating a database"):
    ///
    /// 1. Page 0 without the `WAL_REQUIRED` flag, and an fsync.
    /// 2. The WAL and an fsync of it, then an fsync of the directory (not on
    ///    Windows).
    /// 3. Page 0 with the flag, and an fsync.
    ///
    /// So the flag is never on disk before the WAL is, and no commit can exist
    /// while it is not set. A crash before step 3 ends leaves a creation that
    /// [`Pager::open`] finishes (a WAL shorter than its header is the known
    /// exception: it is refused as corrupt).
    ///
    /// # Errors
    ///
    /// - [`PagerError::Io`] if the file already exists
    ///   ([`std::io::ErrorKind::AlreadyExists`]), or if creating it, writing
    ///   page 0, or syncing fails (the files stay on disk). Also
    ///   [`std::io::ErrorKind::AlreadyExists`] if a `-wal` file is already
    ///   there: a stale log must never be replayed into a new database, so it
    ///   is refused before anything is created.
    /// - [`PagerError::Wal`] if creating the WAL fails.
    ///
    /// The new file is locked exclusively (see [`PagerError::Locked`]); it
    /// cannot already be held by someone else because it did not exist.
    pub fn create(path: &Path, pager_option: PagerOptions) -> Result<Self, PagerError> {
        let wal_file = wal_path(path);
        if wal_file.try_exists()? {
            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
        }
        let file = File::create_new(path)?;
        lock_exclusive(&file)?;
        let sync_mode = SyncMode::Full;

        let mut file_header = FileHeader::new(pager_option.page_size);

        // Page 0, then the WAL, then the directory so both new entries survive
        // a crash, then the flag that says the WAL must be there (ADR 0023).
        let mut scratch = vec![0u8; pager_option.page_size.as_usize()].into_boxed_slice();
        write_page_zero(&file, &file_header, &mut scratch)?;

        let wal = Wal::create(&wal_file, pager_option.page_size, sync_mode)?;
        sync_parent_dir(path)?;

        file_header.wal_required = true;
        write_page_zero(&file, &file_header, &mut scratch)?;

        let horizon = Horizon {
            header: file_header,
            end_lsn: wal.next_lsn(),
        };
        let shared = Arc::new(Shared::new(file, &wal, pager_option.page_size, horizon)?);

        Ok(Self {
            shared,
            file_header,
            scratch,
            wal,
            sync_mode,
            checkpoint_threshold: DEFAULT_CHECKPOINT_THRESHOLD,
            recovery: RecoveryReport::default(),
            op: None,
            wal_buf: Vec::new(),
        })
    }

    /// Opens an existing database file at `path` and validates it: the file
    /// header, the file length, and the checksum of page 0. The page size
    /// comes from the file header, not from the caller.
    ///
    /// A missing WAL is an error if the `WAL_REQUIRED` flag is set. If it is
    /// not set, the creation of the database did not finish: this creates the
    /// WAL if it is missing and, after recovery and every check below, fsyncs
    /// the directory, writes page 0 with the flag and fsyncs it (ADR 0023).
    /// With the flag set, opening adds no write and no fsync to recovery.
    ///
    /// # Errors
    ///
    /// The file is locked exclusively first, before the WAL is touched. The
    /// checks then run in this order, and the first one that fails is returned:
    ///
    /// - [`PagerError::Io`] if the file does not exist, cannot be opened for
    ///   reading and writing, or (at any later step) a read fails.
    /// - [`PagerError::Locked`] if another pager or process holds the lock.
    /// - [`PagerError::Corrupted`] with page 0 and
    ///   [`PageError::UnsupportedVersion`] if the magic number matches but the
    ///   format version does not. Checked before recovery, so neither the file
    ///   nor its WAL is changed or created.
    /// - Only if the WAL is missing, and then nothing is created or changed:
    ///   - [`PagerError::FileTooSmall`] if the file is shorter than 512 bytes.
    ///   - [`PagerError::Corrupted`] with page 0 if the file header does not
    ///     decode.
    ///   - [`PagerError::MissingWal`] if the `WAL_REQUIRED` flag is set:
    ///     committed changes may be lost.
    ///   - [`PagerError::FileSizeMismatch`] if the file is shorter than one
    ///     page.
    ///   - [`PagerError::Corrupted`] with page 0 and
    ///     [`PageError::ChecksumMismatch`] if the checksum of the whole page 0
    ///     is wrong.
    /// - [`PagerError::Wal`] if the WAL header is corrupt or its page size
    ///   differs from the database's. Checked during recovery.
    /// - [`PagerError::FileTooSmall`] if the file is shorter than 512 bytes.
    /// - [`PagerError::Corrupted`] with page 0 if the file header does not
    ///   decode (bad magic, invalid page size, or contradictory fields).
    /// - [`PagerError::FileSizeMismatch`] if the file length is not
    ///   `page_count * page_size`.
    /// - [`PagerError::Corrupted`] with page 0 and
    ///   [`PageError::ChecksumMismatch`] if the checksum of the whole page 0 is
    ///   wrong.
    /// - [`PagerError::Io`] if the flag was not set and the directory fsync or
    ///   the write of page 0 fails.
    pub fn open(path: &Path) -> Result<Self, PagerError> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        lock_exclusive(&file)?;
        let sync_mode = SyncMode::Full;

        // Before anything touches the WAL: replaying it into a file of another
        // format would damage both.
        reject_unsupported_version(&file)?;

        // Recovery runs before the checks below: replay may repair a torn
        // page 0 or fix the file length (ADR 0006, "Recovery").
        let mut wal = open_or_create_wal(&file, path, sync_mode)?;
        let mut wal_buf = Vec::new();
        let recovery = recover(&file, &mut wal, sync_mode, &mut wal_buf)?;

        let (mut file_header, mut scratch) = check_database_file(&file)?;

        // The creation did not finish (ADR 0023). The crash may have come
        // before the directory fsync, so it runs again before the flag says
        // that the WAL must be there.
        if !file_header.wal_required {
            sync_parent_dir(path)?;
            file_header.wal_required = true;
            write_page_zero(&file, &file_header, &mut scratch)?;
        }

        let horizon = Horizon {
            header: file_header,
            end_lsn: wal.next_lsn(),
        };
        let shared = Arc::new(Shared::new(file, &wal, file_header.page_size, horizon)?);

        Ok(Self {
            shared,
            file_header,
            scratch,
            wal,
            sync_mode,
            checkpoint_threshold: DEFAULT_CHECKPOINT_THRESHOLD,
            recovery,
            op: None,
            wal_buf: Vec::new(),
        })
    }

    /// Creates an empty WAL for the database at `path`, which lost it, and
    /// **accepts that commits may be lost** (ADR 0023, "Recreating the WAL by
    /// hand"). The database file is not written and not created. Call
    /// [`Pager::open`] afterwards, as usual.
    ///
    /// Lost: every commit that was only in the old WAL, that is, every commit
    /// after the last checkpoint. If the WAL was lost in the middle of a
    /// checkpoint, the file can also hold a mix of old and new pages, so the
    /// caller should verify the database after opening it.
    ///
    /// # Errors
    ///
    /// Nothing is created or changed on any of these, checked in this order:
    ///
    /// - [`PagerError::Io`] with [`std::io::ErrorKind::NotFound`] if the
    ///   database file does not exist.
    /// - [`PagerError::Locked`] if another pager or process holds the lock.
    /// - [`PagerError::Corrupted`] with
    ///   [`PageError::UnsupportedVersion`] for another format version.
    /// - [`PagerError::Io`] with [`std::io::ErrorKind::AlreadyExists`] if the
    ///   WAL is there.
    /// - The errors [`Pager::open`] returns for a database file it cannot open:
    ///   [`PagerError::FileTooSmall`], [`PagerError::Corrupted`] for a header
    ///   that does not decode, [`PagerError::FileSizeMismatch`], and
    ///   [`PagerError::Corrupted`] for a wrong checksum of page 0.
    ///
    /// After those checks, [`PagerError::Wal`] if creating the WAL fails, or
    /// [`PagerError::Io`] if the directory fsync fails.
    pub fn recreate_wal(path: &Path) -> Result<(), PagerError> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        lock_exclusive(&file)?;
        reject_unsupported_version(&file)?;

        let wal_file = wal_path(path);
        if wal_file.try_exists()? {
            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
        }
        // A file that cannot be opened anyway does not get a WAL.
        let (header, _) = check_database_file(&file)?;
        Wal::create(&wal_file, header.page_size, SyncMode::Full)?;
        sync_parent_dir(path)?;
        Ok(())
    }

    /// What recovery did when this pager was opened (all zero after `create`).
    #[must_use]
    pub const fn recovery_report(&self) -> RecoveryReport {
        self.recovery
    }

    /// The write-ahead log of this database (read-only view).
    #[must_use]
    pub const fn wal(&self) -> &Wal {
        &self.wal
    }

    /// Returns the size of every page in the file.
    #[must_use]
    pub const fn page_size(&self) -> PageSize {
        self.file_header.page_size
    }

    /// Returns the number of pages in the file, including page 0. Valid page
    /// ids are `0..page_count`.
    #[must_use]
    pub const fn page_count(&self) -> u32 {
        self.file_header.page_count
    }

    /// Returns the root page of the catalog tree (`catalog_root` in the file
    /// header), or `None` if the database has no catalog yet.
    #[must_use]
    pub const fn catalog_root(&self) -> Option<PageId> {
        self.file_header.catalog_root
    }

    /// Sets the root page of the catalog tree in the file header, or clears
    /// it with `None`.
    ///
    /// Does not check the type of the page: the tree layer owns that. Does
    /// not sync. Runs as its own operation unless called inside
    /// [`Pager::atomic`].
    ///
    /// # Errors
    ///
    /// - [`PagerError::ReservedPage`] if `root` is page 0 (the file header).
    /// - [`PagerError::PageOutOfBounds`] if `root` is not below `page_count`.
    ///   In both cases nothing is written.
    /// - [`PagerError::Poisoned`] if an earlier commit failed.
    /// - [`PagerError::Wal`] or [`PagerError::Io`] if the commit fails; see
    ///   [`Pager::atomic`].
    pub fn set_catalog_root(&mut self, root: Option<PageId>) -> Result<(), PagerError> {
        self.atomic(|p| p.set_catalog_root_inner(root))
    }

    fn set_catalog_root_inner(&mut self, root: Option<PageId>) -> Result<(), PagerError> {
        if let Some(page) = root {
            if page.get() == 0 {
                return Err(PagerError::ReservedPage { page });
            }

            if page.get() >= self.page_count() {
                return Err(PagerError::PageOutOfBounds {
                    page,
                    page_count: self.page_count(),
                });
            }
        }

        let mut file_header = self.file_header;
        file_header.catalog_root = root;

        self.write_header(&file_header)?;
        self.file_header = file_header;

        Ok(())
    }

    /// Reads page `page_id` into `buffer` and verifies its checksum. Page 0
    /// can be read.
    ///
    /// # Errors
    ///
    /// - [`PagerError::PageOutOfBounds`] if `page_id` is not below
    ///   `page_count`.
    /// - [`PagerError::BufferSize`] if `buffer` is not exactly one page long.
    /// - [`PagerError::Io`] if the read fails.
    /// - [`PagerError::Corrupted`] with `page_id` if the checksum is wrong. A
    ///   page that was allocated but never written always fails here.
    /// - [`PagerError::Poisoned`] if an earlier commit failed.
    /// - [`PagerError::TransactionAborted`] if the open transaction is doomed.
    ///
    /// Inside an operation, a page changed earlier in the same operation is
    /// read from memory (read-your-writes).
    pub fn read_page(&self, page_id: PageId, buffer: &mut [u8]) -> Result<(), PagerError> {
        self.check_poisoned()?;
        if page_id.get() >= self.file_header.page_count {
            return Err(PagerError::PageOutOfBounds {
                page: page_id,
                page_count: self.file_header.page_count,
            });
        }

        if buffer.len() != self.page_size().as_usize() {
            return Err(PagerError::BufferSize {
                expected: self.page_size().as_usize(),
                actual: buffer.len(),
            });
        }

        if let Some(op) = &self.op {
            if op.doomed {
                return Err(PagerError::TransactionAborted);
            }
            if let Some(image) = op.dirty.get(&page_id) {
                buffer.copy_from_slice(image);
                return verify(page_id, buffer);
            } else if page_id.get() >= op.header_before.page_count {
                // Grown in this operation: the file has no bytes there yet.
                // Behave like the zero-filled page it will become.
                buffer.fill(0);
                return verify(page_id, buffer);
            }
        }

        // Writer's read order (ADR 0019): any pool frame (the newest committed
        // image), else the newest WAL image from the index, else the database
        // file. The pool lock ends before any I/O. A snapshot uses `lookup` at
        // its LSN instead (`Shared::read_at_snapshot`).
        {
            let mut pool = self.shared.pool()?;
            if let Some(frame) = pool.get(page_id) {
                buffer.copy_from_slice(frame);
                return Ok(());
            }
            drop(pool);
        }
        let lsn = self.shared.load(page_id, None, buffer)?;
        let mut pool = self.shared.pool()?;
        pool.insert(page_id, buffer, lsn)?;
        drop(pool);
        Ok(())
    }

    /// Stamps the page LSN and the checksum into `buffer`, then writes it as
    /// page `page_id`.
    ///
    /// The page must already exist. Outside [`Pager::atomic`] the write is its
    /// own operation and is durable (in the WAL) when this returns; inside one
    /// it is held in memory until the operation commits.
    ///
    /// # Errors
    ///
    /// - [`PagerError::BufferSize`] if `buffer` is not exactly one page long.
    /// - [`PagerError::ReservedPage`] if `page_id` is 0 (the file header).
    /// - [`PagerError::PageOutOfBounds`] if `page_id` is not below
    ///   `page_count`. Call [`Pager::allocate_page`] first.
    /// - [`PagerError::Poisoned`] if an earlier commit failed.
    /// - [`PagerError::Wal`] or [`PagerError::Io`] if the commit fails; see
    ///   [`Pager::atomic`]. The LSN and checksum are already stamped into
    ///   `buffer` at that point.
    pub fn write_page(&mut self, page_id: PageId, buffer: &mut [u8]) -> Result<(), PagerError> {
        self.atomic(|p| p.write_page_inner(page_id, buffer))
    }

    fn write_page_inner(&mut self, page_id: PageId, buffer: &mut [u8]) -> Result<(), PagerError> {
        if buffer.len() != self.page_size().as_usize() {
            return Err(PagerError::BufferSize {
                expected: self.page_size().as_usize(),
                actual: buffer.len(),
            });
        }

        if page_id.get() == 0 {
            return Err(PagerError::ReservedPage { page: page_id });
        }

        if page_id.get() >= self.file_header.page_count {
            return Err(PagerError::PageOutOfBounds {
                page: page_id,
                page_count: self.file_header.page_count,
            });
        }

        let op = self.op.as_mut().ok_or(PagerError::NoActiveOperation)?;
        set_page_lsn(buffer, op.lsn)?;
        stamp_checksum(buffer)?;
        stage_image(op, page_id, buffer);

        Ok(())
    }

    /// Returns the id of a page the caller can write.
    ///
    /// If the free list is not empty, pops its head: reads the head page,
    /// takes its `next_free` link as the new head, and writes the file header
    /// with `freelist_count - 1`. The file does not grow. The returned page
    /// still holds the old free page until the caller writes it.
    ///
    /// If the free list is empty, raises `page_count` by one and writes the
    /// file header. The database file itself grows at a later checkpoint. Until
    /// its first [`Pager::write_page`] the new page reads as zeros, so reading
    /// it fails the checksum.
    ///
    /// Does not sync. Runs as its own operation unless called inside
    /// [`Pager::atomic`].
    ///
    /// # Errors
    ///
    /// When popping the free list, the file and the pager are left unchanged
    /// on every error (the commit errors of [`Pager::atomic`] and
    /// [`PagerError::Poisoned`] also apply to every case):
    ///
    /// - [`PagerError::Corrupted`] with the head page if its checksum is
    ///   wrong.
    /// - [`PagerError::FreelistCorrupted`] with the head page if it is not a
    ///   free page, if its `next_free` is not below `page_count`, or if
    ///   `next_free` does not agree with the new `freelist_count` (set when
    ///   the count reaches 0, or missing when it does not).
    /// - [`PagerError::Io`] if reading the head or writing the file header
    ///   fails.
    ///
    /// When growing the file:
    ///
    /// - [`PagerError::DatabaseFull`] if `page_count` is already `u32::MAX`.
    pub fn allocate_page(&mut self) -> Result<PageId, PagerError> {
        self.atomic(Self::allocate_page_inner)
    }

    fn allocate_page_inner(&mut self) -> Result<PageId, PagerError> {
        if self.file_header.freelist_count != 0
            && let Some(head) = self.file_header.freelist_head
        {
            let mut buffer = vec![0u8; self.page_size().as_usize()];
            self.read_page(head, &mut buffer)?;

            let next_free_page_id =
                decode_free_page(&buffer).map_err(|_| PagerError::FreelistCorrupted {
                    page: head,
                    reason: "page is not a free_page",
                })?;
            let new_count = self.file_header.freelist_count.saturating_sub(1);
            if let Some(page_id) = next_free_page_id {
                if page_id.get() >= self.file_header.page_count {
                    return Err(PagerError::FreelistCorrupted {
                        page: head,
                        reason: "page_id is greater than page_count",
                    });
                }

                if new_count == 0 {
                    return Err(PagerError::FreelistCorrupted {
                        page: head,
                        reason: "free_list_count is 0 but head is set",
                    });
                }
            }

            if next_free_page_id.is_none() && new_count > 0 {
                return Err(PagerError::FreelistCorrupted {
                    page: head,
                    reason: "page_id is none and new_count is greater than 0",
                });
            }

            let mut file_header = self.file_header;
            file_header.freelist_head = next_free_page_id;
            file_header.freelist_count = new_count;

            self.write_header(&file_header)?;

            self.file_header = file_header;

            return Ok(head);
        }

        let page_id = PageId::new(self.file_header.page_count);
        let mut file_header = self.file_header;
        file_header.page_count = self
            .file_header
            .page_count
            .checked_add(1)
            .ok_or(PagerError::DatabaseFull)?;

        self.write_header(&file_header)?;

        self.file_header = file_header;

        Ok(page_id)
    }

    /// Walks the free list from the head and checks that it matches the file
    /// header: exactly `freelist_count` pages, each one below `page_count`
    /// and a valid free page, with no page twice. Changes nothing.
    ///
    /// Follows at most `freelist_count` links, so it never loops forever: a
    /// cycle (for example from freeing the same page twice) never reaches the
    /// end of the list and is reported as a list longer than the count.
    ///
    /// # Errors
    ///
    /// - [`PagerError::Corrupted`] with the page whose checksum is wrong.
    /// - [`PagerError::FreelistCorrupted`] if a page is not a free page
    ///   (`page` is that page), a link points past the end of the file
    ///   (`page` is the page that holds the link, or 0 for the file header),
    ///   or the list is shorter or longer than `freelist_count`.
    /// - [`PagerError::Io`] if a read fails.
    pub fn verify_freelist(&self) -> Result<(), PagerError> {
        self.check_poisoned()?;
        freelist::verify_freelist(self)
    }

    /// Moves the committed writes into the database file and empties the WAL
    /// when no snapshot blocks it (see [`Pager::checkpoint`]); kept so call
    /// sites stay.
    ///
    /// Unlike [`Pager::checkpoint`] it never returns
    /// [`PagerError::CheckpointBusy`]: while a snapshot is behind the WAL end
    /// the checkpoint is deferred and `sync` returns `Ok`. That is safe
    /// because every commit is already durable in the WAL (fsynced at commit),
    /// so deferring costs only a longer WAL and a longer recovery.
    ///
    /// # Errors
    ///
    /// The errors of [`Pager::checkpoint`] except `CheckpointBusy`.
    pub fn sync(&mut self) -> Result<(), PagerError> {
        self.check_poisoned()?;
        if self.op.is_some() {
            return Err(PagerError::OperationInProgress);
        }
        self.checkpoint_inner().map(|_| ())
    }

    /// Checkpoint (ADR 0006, D8; ADR 0019; _Database Internals_, Ch. 5): with
    /// recovery, the only place that copies committed pages into the database
    /// file.
    ///
    /// Runs only when no snapshot is pinned below the WAL end (the smallest
    /// pinned LSN is at or beyond it): the file would otherwise show a reader
    /// pages newer than its snapshot. Then it sets the file length from the
    /// committed header, copies the newest WAL image of every indexed page into
    /// the file (verifying each checksum), fsyncs the file, resets the WAL under
    /// the index write lock (header rewritten with a raised `base_lsn`, fsync,
    /// truncate to the header, so LSNs keep increasing), clears the index and
    /// republishes the horizon. All of the WAL or none of it: there is no
    /// partial backfill.
    ///
    /// Does nothing when the WAL holds no records: pages reach the database
    /// file only through a checkpoint or recovery, so an empty WAL means the
    /// file is already complete and synced.
    ///
    /// # Errors
    ///
    /// - [`PagerError::CheckpointBusy`] if a snapshot is pinned below the WAL
    ///   end. Retryable; nothing was changed. The automatic checkpoints (WAL
    ///   threshold, [`Pager::sync`], drop) defer silently instead.
    /// - [`PagerError::Poisoned`] if an earlier commit failed.
    /// - [`PagerError::OperationInProgress`] if called inside
    ///   [`Pager::atomic`]. The pager is left as it was.
    /// - [`PagerError::Io`] if a read or write of the backfill or the database
    ///   fsync fails, [`PagerError::Wal`] if reading an image or the WAL reset
    ///   fails, or [`PagerError::Corrupted`] if a WAL image fails its
    ///   checksum. All poison the pager: a failed fsync cannot be retried, and
    ///   a half-done reset would let a later append write a record that
    ///   recovery rejects. The WAL is never truncated before the database file
    ///   is synced, so reopening replays it and recovers everything.
    pub fn checkpoint(&mut self) -> Result<(), PagerError> {
        self.check_poisoned()?;
        if self.op.is_some() {
            return Err(PagerError::OperationInProgress);
        }
        if self.checkpoint_inner()? {
            Ok(())
        } else {
            Err(PagerError::CheckpointBusy)
        }
    }

    /// Runs a checkpoint if the WAL has records and no snapshot blocks it.
    /// Returns `false`, changing nothing, when a snapshot blocks it.
    ///
    /// Why a reader cannot see a truncated WAL (ADR 0019): the reader check is
    /// made first, under the horizon lock, and only then does the backfill
    /// write the file. The writer is the caller and commits nothing meanwhile,
    /// so `end_lsn` is fixed and every snapshot pinned from now on has
    /// `S == end_lsn`, for which the file after the backfill is the right
    /// version. A reader reads WAL images only under the index read lock, and
    /// the reset runs under the index write lock, so it waits for a running
    /// `pread` and later readers find an empty index and read the file.
    fn checkpoint_inner(&mut self) -> Result<bool, PagerError> {
        if self.wal.end() <= u64::try_from(HEADER_SIZE).unwrap_or(u64::MAX) {
            return Ok(true);
        }
        if !self.shared.readers_allow_checkpoint()? {
            return Ok(false);
        }
        let written = match self.backfill() {
            Ok(written) => written,
            Err(e) => {
                self.shared.poison();
                return Err(e);
            }
        };
        {
            let mut pool = self.shared.pool()?;
            pool.count_write_backs(written);
            drop(pool);
        }
        {
            // The index write lock covers the reset and the clear: no reader is
            // inside a WAL `pread`, and none starts until the index is empty.
            let mut index = self.shared.index_mut()?;
            if let Err(e) = self.wal.reset(self.sync_mode) {
                drop(index);
                self.shared.poison();
                return Err(e.into());
            }
            index.clear();
            drop(index);
        }
        // LSNs stay monotonic across the reset (`lsn = base_lsn + offset`, and
        // `reset` sets `base_lsn` to the old `next_lsn`), so a pin taken before
        // it still compares correctly. The WAL end moved up by one header, so
        // republish it: a new snapshot then pins the real WAL end.
        self.publish_horizon()?;
        Ok(true)
    }

    /// Copies the newest WAL image of every indexed page into the database
    /// file, sets the file length, and fsyncs. Returns the pages written. The
    /// WAL is untouched, so a crash anywhere in here is repaired by replaying
    /// it at the next open.
    fn backfill(&mut self) -> Result<u64, PagerError> {
        let page_size = self.page_size();
        let len = u64::from(self.file_header.page_count)
            .checked_mul(u64::from(page_size.get()))
            .ok_or(PagerError::DatabaseFull)?;
        self.shared.file.set_len(len)?;
        let mut written = 0u64;
        let index = self.shared.index()?;
        for (id, entry) in index.latest_entries() {
            self.wal.read_at(&mut self.scratch, entry.offset)?;
            verify(id, &self.scratch)?;
            write_all_at(&self.shared.file, &self.scratch, id.offset(page_size))?;
            written = written.saturating_add(1);
        }
        drop(index);
        if self.sync_mode == SyncMode::Full {
            self.shared.file.sync_all()?;
        }
        Ok(written)
    }

    /// Sets the WAL length (in bytes) above which a successful commit runs a
    /// checkpoint. The default is 4 MiB; `u64::MAX` means never.
    pub const fn set_checkpoint_threshold(&mut self, bytes: u64) {
        self.checkpoint_threshold = bytes;
    }

    /// Chooses whether the pager fsyncs. [`SyncMode::Off`] keeps the write
    /// order but gives up durability: it is for tests only.
    pub const fn set_sync_mode(&mut self, mode: SyncMode) {
        self.sync_mode = mode;
    }

    /// The current sync mode.
    #[must_use]
    pub const fn sync_mode(&self) -> SyncMode {
        self.sync_mode
    }

    /// Pushes `page` onto the free list so a later [`Pager::allocate_page`]
    /// can reuse it.
    ///
    /// Writes the page first, as a free page linked to the current head, and
    /// then the file header with `page` as the new head and
    /// `freelist_count + 1` (ADR 0003). Does not read the page, so it cannot
    /// detect a double free: freeing a page twice links it to itself, and
    /// [`Pager::verify_freelist`] reports the cycle. Does not sync.
    ///
    /// Both writes belong to one operation, so a crash leaves both or neither.
    /// Runs as its own operation unless called inside [`Pager::atomic`].
    ///
    /// # Errors
    ///
    /// - [`PagerError::ReservedPage`] if `page` is 0 (the file header).
    /// - [`PagerError::PageOutOfBounds`] if `page` is not below `page_count`.
    ///   In both cases nothing is written.
    /// - [`PagerError::Poisoned`] if an earlier commit failed.
    /// - [`PagerError::Wal`] or [`PagerError::Io`] if the commit fails; see
    ///   [`Pager::atomic`].
    pub fn free_page(&mut self, page: PageId) -> Result<(), PagerError> {
        self.atomic(|p| p.free_page_inner(page))
    }

    fn free_page_inner(&mut self, page: PageId) -> Result<(), PagerError> {
        let page_id = page.get();
        if page_id == 0 {
            return Err(PagerError::ReservedPage { page });
        }

        if page_id >= self.page_count() {
            return Err(PagerError::PageOutOfBounds {
                page,
                page_count: self.page_count(),
            });
        }

        let mut file_header = self.file_header;
        let mut buffer = vec![0u8; self.page_size().as_usize()];

        encode_free_page(&mut buffer, self.file_header.freelist_head)?;
        self.write_page_inner(page, &mut buffer)?;

        let free_list_cont = self.file_header.freelist_count.saturating_add(1);
        file_header.freelist_count = free_list_cont;
        file_header.freelist_head = Some(page);

        self.write_header(&file_header)?;
        self.file_header = file_header;

        Ok(())
    }

    /// Returns the number of pages in the free list (`freelist_count` in the
    /// file header).
    #[must_use]
    pub const fn free_page_count(&self) -> u32 {
        self.file_header.freelist_count
    }

    /// Encodes `header` into the scratch buffer, stamps its LSN and checksum,
    /// and stages it as page 0 of the current operation. Does not update
    /// `self.file_header`: the caller does that once this succeeds.
    fn write_header(&mut self, header: &FileHeader) -> Result<(), PagerError> {
        let op = self.op.as_mut().ok_or(PagerError::NoActiveOperation)?;
        header.encode(&mut self.scratch)?;
        set_page_lsn(&mut self.scratch, op.lsn)?;
        stamp_checksum(&mut self.scratch)?;
        stage_image(op, PageId::HEADER, &self.scratch);

        Ok(())
    }

    /// Runs `f` as one atomic operation (ADR 0006, D4): all of its writes
    /// reach the database, or none do.
    ///
    /// Outside an operation this begins one, runs `f`, and commits if `f`
    /// returns `Ok` or aborts if it returns `Err`. Abort drops every change
    /// and restores the in-memory file header, `page_count` included; nothing
    /// reached either file. Inside an operation `f` simply runs as part of the
    /// outer one: an `Err` from a nested call only aborts if the caller
    /// propagates it out of the outer closure.
    ///
    /// Commit (D5; ADR 0019) encodes one WAL record with every changed page,
    /// appends and fsyncs it, then updates the WAL index, the buffer pool and
    /// the horizon. It does not write the database file: a checkpoint does. An
    /// operation that changed nothing writes no record. This is the "no-steal,
    /// no-force" policy of _Database Internals_, Ch. 5.
    ///
    /// # Errors
    ///
    /// Whatever `f` returns, or a [`PagerError`] converted into `E`:
    ///
    /// - [`PagerError::Poisoned`] if an earlier commit failed.
    /// - [`PagerError::Wal`] if the record cannot be encoded (the operation is
    ///   discarded and the pager stays usable) or cannot be appended or
    ///   fsynced (the pager is poisoned).
    /// - Any other [`PagerError`] if updating the WAL index, the buffer pool or
    ///   the horizon fails after the fsync (the pager is poisoned; reopen to
    ///   recover).
    /// - [`PagerError::Io`] or [`PagerError::Wal`] if the automatic checkpoint
    ///   after the commit fails. The operation is already durable in the WAL;
    ///   the pager is poisoned and reopening recovers it.
    pub fn atomic<T, E: From<PagerError>>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        self.check_poisoned()?;
        if let Some(op) = &mut self.op {
            if op.doomed {
                return Err(PagerError::TransactionAborted.into());
            }
            if !op.explicit || op.in_statement {
                return f(self);
            }
            // Statement boundary of an explicit transaction (ADR 0015): a
            // failure after staging a page dooms it; one before keeps it usable.
            op.in_statement = true;
            let writes_before = op.writes;
            let result = f(self);
            if let Some(op) = &mut self.op {
                op.in_statement = false;
                if result.is_err() && op.writes != writes_before {
                    op.doomed = true;
                }
            }
            return result;
        }

        self.begin_op(false);

        match f(self) {
            Ok(value) => {
                self.commit_op()?;
                Ok(value)
            }
            Err(e) => {
                self.abort_op();
                Err(e)
            }
        }
    }

    /// Starts an explicit transaction: every [`Pager::atomic`] call (and so
    /// every B+Tree or catalog call) joins it, and nothing reaches the WAL
    /// until [`Pager::commit_transaction`] writes one record with all the
    /// changed pages (ADR 0015; _Database Internals_, Ch. 5, "Recovery").
    ///
    /// # Errors
    ///
    /// - [`PagerError::Poisoned`] if an earlier commit failed.
    /// - [`PagerError::TransactionInProgress`] if an operation or a
    ///   transaction is already open.
    pub fn begin_transaction(&mut self) -> Result<(), PagerError> {
        self.check_poisoned()?;
        if self.op.is_some() {
            return Err(PagerError::TransactionInProgress);
        }
        self.begin_op(true);
        Ok(())
    }

    /// Commits the open transaction as one WAL record, like the commit of an
    /// atomic operation (see [`Pager::atomic`] for the failure modes). If the
    /// record cannot be encoded the transaction is closed as an abort and
    /// the pager stays usable.
    ///
    /// # Errors
    ///
    /// - [`PagerError::Poisoned`] if an earlier commit failed.
    /// - [`PagerError::NoTransaction`] if no explicit transaction is open.
    /// - [`PagerError::TransactionAborted`] if a statement failed after
    ///   staging a page; the transaction is closed as an abort.
    /// - The commit errors of [`Pager::atomic`].
    pub fn commit_transaction(&mut self) -> Result<(), PagerError> {
        self.check_poisoned()?;
        if !self.in_transaction() {
            return Err(PagerError::NoTransaction);
        }
        if matches!(&self.op, Some(op) if op.doomed) {
            self.abort_op();
            return Err(PagerError::TransactionAborted);
        }
        self.commit_op()
    }

    /// Aborts the open transaction (doomed or not): drops its pages and
    /// restores the file header. Nothing was written to the WAL or the
    /// database file (no-steal).
    ///
    /// # Errors
    ///
    /// - [`PagerError::Poisoned`] if an earlier commit failed.
    /// - [`PagerError::NoTransaction`] if no explicit transaction is open.
    pub fn abort_transaction(&mut self) -> Result<(), PagerError> {
        self.check_poisoned()?;
        if !self.in_transaction() {
            return Err(PagerError::NoTransaction);
        }
        self.abort_op();
        Ok(())
    }

    /// Whether an explicit transaction is open.
    #[must_use]
    pub const fn in_transaction(&self) -> bool {
        matches!(&self.op, Some(op) if op.explicit)
    }

    /// Opens the operation state shared by `atomic` and transactions.
    fn begin_op(&mut self, explicit: bool) {
        self.op = Some(OpState {
            dirty: BTreeMap::new(),
            header_before: self.file_header,
            lsn: self.wal.next_lsn(),
            explicit,
            in_statement: false,
            writes: 0,
            doomed: false,
        });
    }

    fn check_poisoned(&self) -> Result<(), PagerError> {
        if self.shared.is_poisoned() {
            Err(PagerError::Poisoned)
        } else {
            Ok(())
        }
    }

    /// Drops the current operation and restores the in-memory header.
    fn abort_op(&mut self) {
        if let Some(op) = self.op.take() {
            self.file_header = op.header_before;
        }
    }

    /// Makes the current operation durable (ADR 0006, D5).
    fn commit_op(&mut self) -> Result<(), PagerError> {
        let Some(op) = self.op.take() else {
            return Ok(());
        };
        if op.dirty.is_empty() {
            return Ok(());
        }

        let encoded = encode_record(
            &mut self.wal_buf,
            op.lsn,
            self.file_header.page_size,
            op.dirty.iter().map(|(id, image)| (*id, image.as_slice())),
        );
        if let Err(e) = encoded {
            self.file_header = op.header_before;
            return Err(e.into());
        }

        // The append writes and fsyncs in one call, so a failure here may be
        // either; it poisons to be safe (a failed fsync cannot be retried).
        let record_offset = self.wal.end();
        let lsn = match self.wal.append(&self.wal_buf, self.sync_mode) {
            Ok(lsn) => lsn,
            Err(e) => {
                // Nothing was indexed: the index changes only after the fsync.
                self.shared.poison();
                return Err(e.into());
            }
        };

        // Commit order (ADR 0019): WAL append + fsync, index entries, clean
        // pool frames, then the horizon. The database file is not touched (not
        // even its length): only a checkpoint writes it.
        if let Err(e) = self
            .index_images(&op, record_offset, lsn)
            .and_then(|()| self.install_pool(&op, lsn))
            .and_then(|()| self.publish_horizon())
        {
            self.shared.poison();
            return Err(e);
        }

        // The operation is durable now. If this checkpoint fails the error is
        // still returned (the pager is poisoned by then); the caller must
        // reopen, and recovery shows the operation was committed.
        // A snapshot behind the WAL end defers the checkpoint silently: the
        // next commit past the threshold tries again.
        if self.wal.end() > self.checkpoint_threshold {
            self.checkpoint_inner()?;
        }

        Ok(())
    }

    /// Adds one index entry per image of the record just appended at
    /// `record_offset` with `lsn`, in the order `encode_record` wrote them
    /// (the order of `op.dirty`).
    fn index_images(&self, op: &OpState, record_offset: u64, lsn: u64) -> Result<(), PagerError> {
        let page_size = self.page_size();
        let mut index = self.shared.index_mut()?;
        for (i, id) in op.dirty.keys().enumerate() {
            let offset = image_offset(record_offset, i, page_size)
                .ok_or(PagerError::Wal(WalError::RecordTooLarge))?;
            index.insert(*id, lsn, offset)?;
        }
        drop(index);
        Ok(())
    }

    /// Installs every committed image as a clean frame, so no cached page is
    /// stale. The WAL and the index hold the image, so a frame is dropped
    /// without a write when evicted. With capacity 0 nothing is cached.
    fn install_pool(&self, op: &OpState, lsn: u64) -> Result<(), PagerError> {
        let mut pool = self.shared.pool()?;
        for (id, image) in &op.dirty {
            pool.insert(*id, image, lsn)?;
        }
        drop(pool);
        Ok(())
    }

    /// Publishes the committed header and WAL end as the new horizon. The last
    /// step of a commit (ADR 0019): a reader that starts after it sees the
    /// whole commit.
    fn publish_horizon(&self) -> Result<(), PagerError> {
        let mut horizon = self.shared.horizon()?;
        horizon.published.header = self.file_header;
        horizon.published.end_lsn = self.wal.next_lsn();
        drop(horizon);
        Ok(())
    }

    /// The last published commit: the committed header and the WAL end LSN.
    ///
    /// # Errors
    ///
    /// - [`PagerError::Poisoned`] if a lock was poisoned.
    pub fn horizon(&self) -> Result<Horizon, PagerError> {
        Ok(self.shared.horizon()?.published)
    }

    /// Returns a handle that takes snapshots of the committed state from any
    /// thread, without the writer (ADR 0019). Cheap; it keeps the database file
    /// open and locked while it or any of its snapshots lives, even after this
    /// pager is dropped.
    #[must_use]
    pub fn read_handle(&self) -> ReadHandle {
        ReadHandle::new(Arc::clone(&self.shared))
    }

    /// Number of snapshots pinned right now (duplicates counted).
    ///
    /// # Errors
    ///
    /// - [`PagerError::Poisoned`] if a lock was poisoned.
    pub fn pinned_snapshots(&self) -> Result<usize, PagerError> {
        Ok(self.shared.horizon()?.readers.len())
    }

    /// Number of page images in the WAL index: committed images in the WAL
    /// since the last checkpoint. Zero after `open` and after a checkpoint.
    ///
    /// # Errors
    ///
    /// - [`PagerError::Poisoned`] if a lock was poisoned.
    pub fn wal_index_len(&self) -> Result<usize, PagerError> {
        Ok(self.shared.index()?.len())
    }

    /// The LSN of the pool frame that holds `page_id` (0 for an image from the
    /// database file), or `None` if it is not cached. An inspector for tests:
    /// it does not touch the pool statistics.
    ///
    /// # Errors
    ///
    /// - [`PagerError::Poisoned`] if a lock was poisoned.
    #[doc(hidden)]
    pub fn pool_frame_lsn(&self, page_id: PageId) -> Result<Option<u64>, PagerError> {
        Ok(self.shared.pool()?.frame_lsn(page_id))
    }

    /// The LSN of the newest committed WAL image of `page_id`, or `None` if
    /// the WAL index has none (the page lives in the database file). An
    /// inspector for tests.
    ///
    /// # Errors
    ///
    /// - [`PagerError::Poisoned`] if a lock was poisoned.
    #[doc(hidden)]
    pub fn wal_latest_lsn(&self, page_id: PageId) -> Result<Option<u64>, PagerError> {
        Ok(self.shared.index()?.latest(page_id).map(|entry| entry.lsn))
    }

    /// Reads `buf.len()` bytes of the database file at `offset`, through the
    /// pager's own file handle. It bypasses the buffer pool and the WAL, so it
    /// shows what the file holds, not what a reader would see. It does not
    /// touch the pool statistics and does not check for poison. An inspector
    /// for tests: on Windows the file lock is mandatory (ADR 0021), so no other
    /// handle can read the file while the pager is open.
    ///
    /// # Errors
    ///
    /// - [`PagerError::Io`] if the read fails, or with `UnexpectedEof` if the
    ///   file is shorter than `offset + buf.len()`.
    #[doc(hidden)]
    pub fn read_file_at(&self, buf: &mut [u8], offset: u64) -> Result<(), PagerError> {
        Ok(read_exact_at(&self.shared.file, buf, offset)?)
    }

    /// Returns a copy of the buffer pool counters.
    ///
    /// # Errors
    ///
    /// - [`PagerError::Poisoned`] if a lock was poisoned.
    pub fn pool_stats(&self) -> Result<PoolStats, PagerError> {
        Ok(self.shared.pool()?.stats())
    }

    /// Sets the number of page frames of the buffer pool. Empties the pool
    /// (every frame is clean, so nothing is written) and applies the new
    /// capacity. 0 turns caching off: every read goes to the WAL or the file.
    ///
    /// # Errors
    ///
    /// - [`PagerError::Poisoned`] if an earlier commit failed.
    /// - [`PagerError::OperationInProgress`] if called inside
    ///   [`Pager::atomic`].
    pub fn set_pool_capacity(&mut self, frames: usize) -> Result<(), PagerError> {
        self.check_poisoned()?;
        if self.op.is_some() {
            return Err(PagerError::OperationInProgress);
        }
        let page_size = self.page_size();
        let mut pool = self.shared.pool()?;
        *pool = BufferPool::new(page_size.as_usize(), frames);
        drop(pool);
        Ok(())
    }
}

/// Verifies the checksum of a page just read, naming `page` on failure.
fn verify(page: PageId, buffer: &[u8]) -> Result<(), PagerError> {
    verify_checksum(buffer).map_err(|e| PagerError::Corrupted { page, source: e })
}

impl Drop for Pager {
    /// Aborts an open operation or transaction, then runs a best-effort
    /// checkpoint (skipped when the pager is poisoned). The error is ignored
    /// on purpose: a failed checkpoint never truncates the WAL before the
    /// database file is synced, so the next open recovers by replaying it.
    fn drop(&mut self) {
        self.abort_op();
        if !self.shared.is_poisoned() {
            let _ = self.checkpoint_inner();
        }
    }
}

/// Copies `image` into the operation's dirty map, reusing the entry's buffer.
fn stage_image(op: &mut OpState, id: PageId, image: &[u8]) {
    op.writes = op.writes.saturating_add(1);
    if let Some(slot) = op.dirty.get_mut(&id) {
        slot.clear();
        slot.extend_from_slice(image);
    } else {
        op.dirty.insert(id, image.to_vec());
    }
}

/// Takes a non-blocking exclusive lock on the database file. The lock lives
/// as long as the `File` does (closing it releases it), so there is no unlock.
///
/// shortcut: advisory on unix (only cooperating lockers are stopped, raw
/// reads still work), mandatory on Windows (it would block raw reads of the
/// file). See ADR 0015 (section 4) and ADR 0021.
fn lock_exclusive(file: &File) -> Result<(), PagerError> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => Err(PagerError::Locked),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Fails if `file` is a database of another format version. Every other state
/// of page 0 passes, including a short file, a bad magic number, and torn
/// fields: recovery may repair those, and the checks after it report the rest.
fn reject_unsupported_version(file: &File) -> Result<(), PagerError> {
    let mut prefix = [0u8; 512];
    match read_exact_at(file, &mut prefix, 0) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
        Err(e) => return Err(e.into()),
    }
    match check_magic_and_version(&prefix) {
        Err(source @ PageError::UnsupportedVersion { .. }) => Err(PagerError::Corrupted {
            page: PageId::new(0),
            source,
        }),
        _ => Ok(()),
    }
}

/// Reads the file header from the first 512 bytes of a file of `len` bytes,
/// the smallest page size. The checksum of page 0 is not checked.
fn read_header_prefix(file: &File, len: u64) -> Result<FileHeader, PagerError> {
    if len < u64::from(PageSize::MIN) {
        return Err(PagerError::FileTooSmall { len });
    }
    let mut prefix = [0u8; 512];
    read_exact_at(file, &mut prefix, 0)?;
    FileHeader::decode(&prefix).map_err(|source| PagerError::Corrupted {
        page: PageId::new(0),
        source,
    })
}

/// Reads the whole page 0, described by `header`, and verifies its checksum.
fn read_page_zero(file: &File, header: &FileHeader) -> Result<Box<[u8]>, PagerError> {
    let mut page = vec![0u8; header.page_size.as_usize()].into_boxed_slice();
    read_exact_at(file, &mut page, 0)?;
    verify(PageId::new(0), &page)?;
    Ok(page)
}

/// The checks of a database file whose WAL is replayed (or empty): the header
/// decodes, the file is `page_count * page_size` long, and page 0 is whole.
/// Returns the header and page 0. Reads only.
fn check_database_file(file: &File) -> Result<(FileHeader, Box<[u8]>), PagerError> {
    let file_len = file.metadata()?.len();
    let header = read_header_prefix(file, file_len)?;

    let page_count = u64::from(header.page_count);
    let page_size = u64::from(header.page_size.get());
    let expected_file_size = page_count.saturating_mul(page_size);

    if file_len != expected_file_size {
        return Err(PagerError::FileSizeMismatch {
            expected: expected_file_size,
            actual: file_len,
        });
    }

    let page = read_page_zero(file, &header)?;
    Ok((header, page))
}

/// Encodes `header` as page 0 in `scratch` (one page long), writes it at
/// offset 0 of `file` and fsyncs. It bypasses the WAL, so it is only for the
/// creation of a database (ADR 0023), when there is no commit that it could
/// overwrite. The page LSN is 0.
fn write_page_zero(file: &File, header: &FileHeader, scratch: &mut [u8]) -> Result<(), PagerError> {
    header.encode(scratch)?;
    stamp_checksum(scratch)?;
    write_all_at(file, scratch, 0)?;
    file.sync_all()?;
    Ok(())
}

/// Opens the WAL next to `path`. A missing WAL is created with `base_lsn = 0`
/// only if the creation of the database did not finish
/// ([`check_unfinished_creation`]).
fn open_or_create_wal(file: &File, path: &Path, sync: SyncMode) -> Result<Wal, PagerError> {
    let wal_file = wal_path(path);
    match Wal::open(&wal_file) {
        Err(WalError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            let header = check_unfinished_creation(file, &wal_file)?;
            let wal = Wal::create(&wal_file, header.page_size, sync)?;
            sync_parent_dir(path)?;
            Ok(wal)
        }
        other => Ok(other?),
    }
}

/// For a database whose WAL is missing: returns the header if page 0 is whole
/// and does not require the WAL, so a new one may be created (ADR 0023).
/// Reads only.
fn check_unfinished_creation(file: &File, wal_file: &Path) -> Result<FileHeader, PagerError> {
    let len = file.metadata()?.len();
    let header = read_header_prefix(file, len)?;
    if header.wal_required {
        return Err(PagerError::MissingWal {
            wal: wal_file.to_path_buf(),
        });
    }

    // The flag is only trusted on a whole page: damage could have cleared it.
    let page_size = u64::from(header.page_size.get());
    if len < page_size {
        return Err(PagerError::FileSizeMismatch {
            expected: u64::from(header.page_count).saturating_mul(page_size),
            actual: len,
        });
    }
    read_page_zero(file, &header)?;
    Ok(header)
}

/// fsyncs the directory that holds `path` (`.` when the path has no parent), so
/// that the name of a new file survives a power cut.
///
/// On Windows it does nothing: `File::open` cannot open a directory there. A
/// power cut can then lose the name of a new WAL file (ADR 0021).
/// [`Pager::open`] reports that as [`PagerError::MissingWal`] once the
/// database requires its WAL (ADR 0023).
fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    // shortcut: no directory fsync on Windows, so the name of a new WAL can
    // still be lost; `open` then reports it instead of losing commits silently
    if cfg!(windows) {
        return Ok(());
    }
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    File::open(dir)?.sync_all()
}

impl PageRead for Pager {
    fn read_page(&self, page_id: PageId, buffer: &mut [u8]) -> Result<(), PagerError> {
        Self::read_page(self, page_id, buffer)
    }

    fn page_size(&self) -> PageSize {
        Self::page_size(self)
    }

    fn header(&self) -> FileHeader {
        self.file_header
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Result, ensure};

    /// Poisoning cannot be triggered from outside (it needs a failing fsync),
    /// so the test sets the flag and checks that every public entry point
    /// refuses to run.
    #[test]
    fn poisoned_pager_rejects_every_call() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut pager = Pager::create(&dir.path().join("p.db"), PagerOptions::default())?;
        pager.shared.poison();

        let mut buf = vec![0u8; pager.page_size().as_usize()];
        let id = PageId::new(1);
        ensure!(matches!(
            pager.read_page(PageId::HEADER, &mut buf),
            Err(PagerError::Poisoned)
        ));
        ensure!(matches!(
            pager.write_page(id, &mut buf),
            Err(PagerError::Poisoned)
        ));
        ensure!(matches!(pager.allocate_page(), Err(PagerError::Poisoned)));
        ensure!(matches!(pager.free_page(id), Err(PagerError::Poisoned)));
        ensure!(matches!(
            pager.set_catalog_root(None),
            Err(PagerError::Poisoned)
        ));
        ensure!(matches!(pager.sync(), Err(PagerError::Poisoned)));
        ensure!(matches!(pager.checkpoint(), Err(PagerError::Poisoned)));
        ensure!(matches!(pager.verify_freelist(), Err(PagerError::Poisoned)));
        Ok(())
    }

    const fn assert_send_sync<T: Send + Sync>() {}

    /// `Pager` must be shareable between threads (ADR 0019): a compile-time check.
    #[test]
    const fn pager_is_send_and_sync() {
        assert_send_sync::<Pager>();
    }

    /// A panic while a thread holds the pool lock poisons the mutex. The next
    /// pager call must report `Poisoned`, and so must every later one.
    #[test]
    fn panic_under_the_pool_lock_poisons_the_pager() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut pager = Pager::create(&dir.path().join("p.db"), PagerOptions::default())?;
        let id = pager.allocate_page()?;
        let mut page = vec![5u8; pager.page_size().as_usize()];
        pager.write_page(id, &mut page)?;

        let shared = Arc::clone(&pager.shared);
        let joined = std::thread::spawn(move || {
            let _guard = shared.pool.lock();
            // `resume_unwind` unwinds like a panic (and poisons the mutex)
            // without running the panic hook.
            std::panic::resume_unwind(Box::new("panic under the pool lock"));
        })
        .join();
        ensure!(joined.is_err(), "the thread must have panicked");

        let mut buf = vec![0u8; pager.page_size().as_usize()];
        ensure!(matches!(
            pager.read_page(id, &mut buf),
            Err(PagerError::Poisoned)
        ));
        ensure!(pager.shared.is_poisoned());
        ensure!(matches!(
            pager.write_page(id, &mut page),
            Err(PagerError::Poisoned)
        ));
        ensure!(matches!(pager.pool_stats(), Err(PagerError::Poisoned)));
        ensure!(matches!(pager.checkpoint(), Err(PagerError::Poisoned)));
        Ok(())
    }

    /// A panic under the index lock is reported the same way.
    #[test]
    fn panic_under_the_index_lock_poisons_the_pager() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pager = Pager::create(&dir.path().join("p.db"), PagerOptions::default())?;
        let shared = Arc::clone(&pager.shared);
        let joined = std::thread::spawn(move || {
            let _guard = shared.wal_index.write();
            std::panic::resume_unwind(Box::new("panic under the index lock"));
        })
        .join();
        ensure!(joined.is_err());
        ensure!(matches!(pager.wal_index_len(), Err(PagerError::Poisoned)));
        ensure!(pager.shared.is_poisoned());
        Ok(())
    }

    /// The horizon follows the commits: header and WAL end LSN.
    #[test]
    fn horizon_is_published_at_commit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut pager = Pager::create(&dir.path().join("p.db"), PagerOptions::default())?;
        pager.set_checkpoint_threshold(u64::MAX);
        let before = pager.horizon()?;
        ensure!(before.end_lsn == pager.wal().next_lsn());
        let id = pager.allocate_page()?;
        let after = pager.horizon()?;
        ensure!(after.end_lsn == pager.wal().next_lsn());
        ensure!(after.end_lsn > before.end_lsn);
        ensure!(after.header.page_count == pager.page_count());
        ensure!(id.get() < after.header.page_count);
        Ok(())
    }

    /// `read_file_at` shows the database file itself: the old bytes after a
    /// commit, the new bytes after a checkpoint, and no pool traffic.
    #[test]
    fn read_file_at_sees_the_file_not_the_wal() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut pager = Pager::create(&dir.path().join("p.db"), PagerOptions::default())?;
        pager.set_checkpoint_threshold(u64::MAX);
        let id = pager.allocate_page()?;
        let size = pager.page_size().as_usize();
        let mut old = vec![7u8; size];
        pager.write_page(id, &mut old)?;
        pager.checkpoint()?;
        let offset = id.offset(pager.page_size());
        let mut got = vec![0u8; size];
        pager.read_file_at(&mut got, offset)?;
        ensure!(got == old);

        let mut new = vec![8u8; size];
        pager.write_page(id, &mut new)?;
        let stats = pager.pool_stats()?;
        pager.read_file_at(&mut got, offset)?;
        ensure!(got == old, "the commit is still only in the WAL");
        ensure!(pager.pool_stats()? == stats, "the pool was not touched");

        pager.checkpoint()?;
        let stats = pager.pool_stats()?;
        pager.read_file_at(&mut got, offset)?;
        ensure!(got == new, "the checkpoint moved the page to the file");
        ensure!(pager.pool_stats()? == stats, "the pool was not touched");
        Ok(())
    }

    /// Reading past the end of the file is `UnexpectedEof`.
    #[test]
    fn read_file_at_past_the_end_is_unexpected_eof() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("p.db");
        let pager = Pager::create(&path, PagerOptions::default())?;
        let len = std::fs::metadata(&path)?.len();
        let mut buf = [0u8; 8];
        let result = pager.read_file_at(&mut buf, len);
        ensure!(matches!(
            result,
            Err(PagerError::Io(ref e)) if e.kind() == std::io::ErrorKind::UnexpectedEof
        ));
        Ok(())
    }

    /// A poisoned pager must not checkpoint when dropped: its WAL may hold
    /// commits that never reached the database file.
    #[test]
    fn poisoned_drop_does_not_checkpoint() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("p.db");
        let wal = wal_path(&path);
        let mut pager = Pager::create(&path, PagerOptions::default())?;
        pager.set_checkpoint_threshold(u64::MAX);
        pager.allocate_page()?;
        let len = std::fs::metadata(&wal)?.len();
        ensure!(len > 32);
        pager.shared.poison();
        drop(pager);
        ensure!(std::fs::metadata(&wal)?.len() == len);
        Ok(())
    }

    /// A poisoned pager must not write its committed pages to the database file
    /// when dropped (the WAL covers them), and reopening recovers every commit.
    #[test]
    fn poisoned_drop_keeps_dirty_frames_off_the_file_and_recovers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("p.db");
        let mut pager = Pager::create(&path, PagerOptions::default())?;
        pager.set_checkpoint_threshold(u64::MAX);
        let id = pager.allocate_page()?;
        let mut page = vec![9u8; pager.page_size().as_usize()];
        pager.write_page(id, &mut page)?;
        let mut file_before = vec![0u8; usize::try_from(std::fs::metadata(&path)?.len())?];
        pager.read_file_at(&mut file_before, 0)?;
        pager.shared.poison();
        drop(pager);
        ensure!(
            std::fs::read(&path)? == file_before,
            "no write-back on drop"
        );

        let pager = Pager::open(&path)?;
        let mut got = vec![0u8; pager.page_size().as_usize()];
        pager.read_page(id, &mut got)?;
        ensure!(got == page);
        Ok(())
    }

    /// The B+Tree operations run through `Pager::atomic`, so a poisoned pager
    /// must refuse every one of them with `PagerError::Poisoned`.
    #[test]
    fn poisoned_pager_rejects_btree_ops() -> Result<()> {
        use crate::storage::btree::{BTree, error::BTreeError};

        let dir = tempfile::tempdir()?;
        let mut pager = Pager::create(&dir.path().join("p.db"), PagerOptions::default())?;
        let tree = BTree::create(&mut pager)?;
        tree.put(&mut pager, b"key", b"value")?;
        pager.shared.poison();

        ensure!(matches!(
            BTree::create(&mut pager),
            Err(BTreeError::Pager(PagerError::Poisoned))
        ));
        ensure!(matches!(
            tree.put(&mut pager, b"other", b"value"),
            Err(BTreeError::Pager(PagerError::Poisoned))
        ));
        ensure!(matches!(
            tree.delete(&mut pager, b"key"),
            Err(BTreeError::Pager(PagerError::Poisoned))
        ));
        let mut out = Vec::new();
        ensure!(matches!(
            tree.get(&pager, b"key", &mut out),
            Err(BTreeError::Pager(PagerError::Poisoned))
        ));
        Ok(())
    }

    // ---- snapshots (ADR 0019) ----

    const PS: usize = 512;

    fn small_pager(dir: &tempfile::TempDir, frames: usize) -> Result<Pager> {
        let mut pager = Pager::create(
            &dir.path().join("s.db"),
            PagerOptions {
                page_size: PageSize::new(u32::try_from(PS)?)?,
            },
        )?;
        pager.set_sync_mode(SyncMode::Off);
        pager.set_checkpoint_threshold(u64::MAX);
        pager.set_pool_capacity(frames)?;
        Ok(pager)
    }

    fn put(pager: &mut Pager, id: PageId, fill: u8) -> Result<()> {
        pager.write_page(id, &mut vec![fill; PS])?;
        Ok(())
    }

    fn first_byte(view: &dyn PageRead, id: PageId) -> Result<u8> {
        let mut buf = vec![0u8; PS];
        view.read_page(id, &mut buf)?;
        buf.get(100)
            .copied()
            .ok_or_else(|| anyhow::anyhow!("short page"))
    }

    const fn assert_send_sync_types() {
        assert_send_sync::<ReadHandle>();
        assert_send_sync::<crate::storage::pager::snapshot::DbSnapshot>();
    }

    #[test]
    const fn handles_and_snapshots_are_send_and_sync() {
        assert_send_sync_types();
    }

    #[test]
    fn snapshots_pin_and_unpin() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pager = small_pager(&dir, 4)?;
        let handle = pager.read_handle();
        ensure!(pager.pinned_snapshots()? == 0);
        let a = handle.snapshot()?;
        let other = handle.clone();
        drop(handle);
        let b = other.snapshot()?;
        ensure!(pager.pinned_snapshots()? == 2);
        ensure!(a.lsn() == b.lsn());
        drop(a);
        ensure!(pager.pinned_snapshots()? == 1);
        drop(b);
        ensure!(pager.pinned_snapshots()? == 0);
        Ok(())
    }

    #[test]
    fn the_snapshot_lsn_is_the_wal_end_at_snapshot_time() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut pager = small_pager(&dir, 4)?;
        let handle = pager.read_handle();
        let before = handle.snapshot()?;
        ensure!(before.lsn() == pager.wal().next_lsn());
        let id = pager.allocate_page()?;
        put(&mut pager, id, 1)?;
        let after = handle.snapshot()?;
        ensure!(after.lsn() == pager.wal().next_lsn());
        ensure!(after.lsn() > before.lsn());
        ensure!(after.header().page_count == pager.page_count());
        ensure!(before.header().page_count == 1);
        Ok(())
    }

    #[test]
    fn a_snapshot_does_not_see_a_later_commit() -> Result<()> {
        for frames in [0, 1, 4, 1024] {
            let dir = tempfile::tempdir()?;
            let mut pager = small_pager(&dir, frames)?;
            let id = pager.allocate_page()?;
            put(&mut pager, id, 1)?;
            let old = pager.read_handle().snapshot()?;
            put(&mut pager, id, 2)?;
            let new = pager.read_handle().snapshot()?;
            put(&mut pager, id, 3)?;
            // Old image from the WAL, whatever the pool holds.
            ensure!(first_byte(&old, id)? == 1, "frames {frames}");
            ensure!(first_byte(&new, id)? == 2, "frames {frames}");
            ensure!(first_byte(&pager, id)? == 3, "frames {frames}");
        }
        Ok(())
    }

    #[test]
    fn an_old_snapshot_reads_the_file_when_the_wal_has_no_older_image() -> Result<()> {
        for frames in [0, 1, 1024] {
            let dir = tempfile::tempdir()?;
            let mut pager = small_pager(&dir, frames)?;
            let id = pager.allocate_page()?;
            put(&mut pager, id, 1)?;
            pager.checkpoint()?;
            let old = pager.read_handle().snapshot()?;
            put(&mut pager, id, 2)?;
            // The only WAL image of `id` is newer than the snapshot, so the
            // snapshot falls through to the file, which holds the checkpoint.
            ensure!(first_byte(&old, id)? == 1, "frames {frames}");
            ensure!(first_byte(&pager, id)? == 2, "frames {frames}");
        }
        Ok(())
    }

    #[test]
    fn a_frame_loaded_from_the_file_is_visible_to_a_snapshot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut pager = small_pager(&dir, 8)?;
        let id = pager.allocate_page()?;
        put(&mut pager, id, 4)?;
        pager.checkpoint()?;
        pager.set_pool_capacity(8)?;
        // The writer loads the page from the file: a frame with lsn 0.
        ensure!(first_byte(&pager, id)? == 4);
        let snap = pager.read_handle().snapshot()?;
        let hits = pager.pool_stats()?.hits;
        ensure!(first_byte(&snap, id)? == 4);
        ensure!(pager.pool_stats()?.hits == hits + 1, "served by the frame");
        Ok(())
    }

    #[test]
    fn a_snapshot_reads_the_page_count_as_of_its_lsn() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut pager = small_pager(&dir, 4)?;
        let snap = pager.read_handle().snapshot()?;
        let id = pager.allocate_page()?;
        put(&mut pager, id, 9)?;
        let mut buf = vec![0u8; PS];
        ensure!(matches!(
            snap.read_page(id, &mut buf),
            Err(PagerError::PageOutOfBounds { page_count: 1, .. })
        ));
        ensure!(snap.header().page_count == 1);
        ensure!(snap.read_page(PageId::HEADER, &mut buf).is_ok());
        Ok(())
    }

    #[test]
    fn a_snapshot_never_sees_uncommitted_pages() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut pager = small_pager(&dir, 4)?;
        let id = pager.allocate_page()?;
        put(&mut pager, id, 1)?;
        pager.begin_transaction()?;
        put(&mut pager, id, 2)?;
        let snap = pager.read_handle().snapshot()?;
        ensure!(first_byte(&pager, id)? == 2, "the writer sees its own page");
        ensure!(first_byte(&snap, id)? == 1);
        pager.commit_transaction()?;
        ensure!(first_byte(&snap, id)? == 1, "and not after the commit");
        Ok(())
    }

    #[test]
    fn explicit_checkpoint_is_busy_while_a_snapshot_is_behind() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut pager = small_pager(&dir, 4)?;
        let id = pager.allocate_page()?;
        put(&mut pager, id, 1)?;
        let wal = wal_path(&dir.path().join("s.db"));

        // A snapshot at the WAL end does not block.
        let at_end = pager.read_handle().snapshot()?;
        pager.checkpoint()?;
        ensure!(std::fs::metadata(&wal)?.len() == 32);

        put(&mut pager, id, 2)?;
        let len = std::fs::metadata(&wal)?.len();
        ensure!(matches!(
            pager.checkpoint(),
            Err(PagerError::CheckpointBusy)
        ));
        // `sync` defers silently and changes nothing.
        pager.sync()?;
        ensure!(std::fs::metadata(&wal)?.len() == len);
        ensure!(first_byte(&at_end, id)? == 1);
        drop(at_end);
        pager.checkpoint()?;
        ensure!(std::fs::metadata(&wal)?.len() == 32);
        ensure!(first_byte(&pager, id)? == 2);
        Ok(())
    }

    /// LSNs keep growing across a WAL reset, so a pin from before it still
    /// compares correctly with the records written after it.
    #[test]
    fn a_pin_from_before_a_reset_still_orders_correctly() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut pager = small_pager(&dir, 4)?;
        let id = pager.allocate_page()?;
        put(&mut pager, id, 1)?;
        let s1 = pager.read_handle().snapshot()?;
        pager.checkpoint()?;
        let after_reset = pager.horizon()?.end_lsn;
        ensure!(after_reset >= s1.lsn());
        ensure!(after_reset == pager.wal().next_lsn());
        put(&mut pager, id, 2)?;
        let s2 = pager.read_handle().snapshot()?;
        ensure!(s2.lsn() > s1.lsn());
        ensure!(first_byte(&s1, id)? == 1);
        ensure!(first_byte(&s2, id)? == 2);
        ensure!(matches!(
            pager.checkpoint(),
            Err(PagerError::CheckpointBusy)
        ));
        drop(s1);
        // `s2` is pinned at the WAL end, so it does not block.
        pager.checkpoint()?;
        ensure!(first_byte(&s2, id)? == 2);
        Ok(())
    }

    #[test]
    fn the_threshold_checkpoint_defers_then_runs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut pager = small_pager(&dir, 4)?;
        let wal = wal_path(&dir.path().join("s.db"));
        let id = pager.allocate_page()?;
        put(&mut pager, id, 1)?;
        pager.set_checkpoint_threshold(1000);
        let snap = pager.read_handle().snapshot()?;
        for fill in 2..8 {
            put(&mut pager, id, fill)?;
        }
        ensure!(std::fs::metadata(&wal)?.len() > 1000, "deferred: WAL grew");
        ensure!(first_byte(&snap, id)? == 1);
        drop(snap);
        put(&mut pager, id, 9)?;
        ensure!(std::fs::metadata(&wal)?.len() == 32, "ran after the unpin");
        ensure!(first_byte(&pager, id)? == 9);
        Ok(())
    }

    #[test]
    fn a_snapshot_outlives_the_pager() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("s.db");
        let mut pager = small_pager(&dir, 4)?;
        let id = pager.allocate_page()?;
        put(&mut pager, id, 1)?;
        let snap = pager.read_handle().snapshot()?;
        put(&mut pager, id, 2)?;
        drop(pager);
        // The dropped pager's checkpoint was blocked by the snapshot, so the
        // WAL is intact and the snapshot still reads through it.
        ensure!(std::fs::metadata(wal_path(&path))?.len() > 32);
        ensure!(first_byte(&snap, id)? == 1);
        // The file lock lingers while the snapshot lives.
        ensure!(matches!(Pager::open(&path), Err(PagerError::Locked)));
        drop(snap);
        let reopened = Pager::open(&path)?;
        ensure!(first_byte(&reopened, id)? == 2);
        Ok(())
    }

    #[test]
    fn a_snapshot_of_a_poisoned_pager_is_refused() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pager = small_pager(&dir, 4)?;
        let handle = pager.read_handle();
        let snap = handle.snapshot()?;
        pager.shared.poison();
        ensure!(matches!(handle.snapshot(), Err(PagerError::Poisoned)));
        let mut buf = vec![0u8; PS];
        ensure!(matches!(
            snap.read_page(PageId::HEADER, &mut buf),
            Err(PagerError::Poisoned)
        ));
        Ok(())
    }

    // ---- buffer pool: reads that must reach the file ----
    //
    // These tests flip a byte of a page while the pager is open, so they use
    // the pager's own file handle. On Windows no other handle may write the
    // file of an open database (ADR 0021).

    /// A new pager with 512-byte pages and no fsync.
    fn pool_pager(dir: &tempfile::TempDir) -> Result<Pager> {
        let mut pager = Pager::create(
            &dir.path().join("p.db"),
            PagerOptions {
                page_size: PageSize::new(u32::try_from(PS)?)?,
            },
        )?;
        pager.set_sync_mode(SyncMode::Off);
        Ok(pager)
    }

    /// Allocates a page and writes `fill` bytes into it.
    fn new_page(pager: &mut Pager, fill: u8) -> Result<PageId> {
        let id = pager.allocate_page()?;
        put(pager, id, fill)?;
        Ok(id)
    }

    fn read(pager: &Pager, id: PageId) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; PS];
        pager.read_page(id, &mut buf)?;
        Ok(buf)
    }

    /// Flips the bits of one byte of the data file, at `offset` bytes into
    /// page `id`, through the pager's own file handle.
    fn flip_file_byte(pager: &Pager, id: PageId, offset: u64) -> Result<()> {
        let at = id
            .offset(pager.page_size())
            .checked_add(offset)
            .ok_or_else(|| anyhow::anyhow!("offset overflow"))?;
        let mut byte = [0u8; 1];
        read_exact_at(&pager.shared.file, &mut byte, at)?;
        let [value] = byte;
        write_all_at(&pager.shared.file, &[value ^ 0xFF], at)?;
        Ok(())
    }

    #[test]
    fn a_cached_page_is_served_without_touching_the_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut pager = pool_pager(&dir)?;
        let id = new_page(&mut pager, 7)?;
        let before = read(&pager, id)?;
        pager.checkpoint()?; // write-back: the file only has the page after this
        flip_file_byte(&pager, id, 300)?;
        ensure!(read(&pager, id)? == before, "hit must not read the file");
        Ok(())
    }

    #[test]
    fn capacity_zero_reads_the_file_every_time() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut pager = pool_pager(&dir)?;
        pager.set_pool_capacity(0)?;
        let id = new_page(&mut pager, 7)?;
        read(&pager, id)?;
        pager.checkpoint()?; // reads prefer the WAL image (ADR 0019); make the file the source
        flip_file_byte(&pager, id, 300)?;
        ensure!(matches!(
            read(&pager, id),
            Err(e) if e.downcast_ref::<PagerError>().is_some_and(|p| matches!(p, PagerError::Corrupted { .. }))
        ));
        Ok(())
    }

    #[test]
    fn set_pool_capacity_empties_the_pool() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut pager = pool_pager(&dir)?;
        let id = new_page(&mut pager, 7)?;
        read(&pager, id)?;
        pager.checkpoint()?; // write-back: the file only has the page after this
        flip_file_byte(&pager, id, 300)?;
        pager.set_pool_capacity(8)?;
        ensure!(read(&pager, id).is_err(), "pool must be empty after resize");
        Ok(())
    }
}
