# 0019. MVCC readers

- Status: accepted (Phase 12, step 12, 2026-12-22)
- Date: 2026-12-15

## Context

After Phase 11 every statement, stream and transaction holds the one
database-level lock (ADR 0015, ADR 0017). A slow reader, a long stream or an
open transaction stalls every other connection, readers included. Phase 12
lets readers run while the single writer works, and lets the writer run while
readers hold older views. The writer stays single, so the history stays
serializable.

Facts from earlier phases that shape the design.

- Every read path already takes `&Pager` or `&Database`. The B+Tree, the catalog
  and the query layer only read.
- Pages are copied out of the buffer pool (copy-out reads, ADR 0007), so no
  borrow of a pool frame outlives a call. A reader that owns its pages has no
  lifetime problem.
- Every WAL record holds full page images, and `lsn = base_lsn + WAL offset`
  (ADR 0006). The WAL already contains every committed version of every page
  since the last checkpoint.
- The blocker is the buffer pool. On eviction, a committed page is written back
  into the database file (ADR 0007). The file then holds the newest version of
  a page, which a reader with an older view must not see. With pool capacity 0
  the pager writes through on every commit, which has the same effect.

The design must keep these properties:

- No on-disk format change (WAL format version 1, file format version 2) and no
  wire version change (ADR 0018 allows new opcodes and error codes).
- No `unsafe` (CLAUDE.md section 5.3) and no new dependency (CLAUDE.md section
  7).
- A reader sees a consistent snapshot: every page of one commit or none of it.
- The writer never waits for a reader, and a reader never waits for the writer
  except for the short publish step.

Non-goals: multiple writers, serializable snapshot isolation (SSI), readers in
other processes, zero-copy frame guards, `getMore` cursors, partial checkpoints,
group commit and vacuum. Phase 12 is about readers in one process.

## Options considered

### A. SQLite WAL mode with a shared-memory wal-index across processes

SQLite keeps a `-shm` file that maps `(page, lsn)` to WAL frames. Several
processes map it with `mmap` and coordinate with byte-range locks.

- **Pro:** readers work across processes, and the design is proven.
- **Con:** it needs `mmap`, so `unsafe` (CLAUDE.md section 5.3), and it needs
  byte-range locks, which are platform-specific (section 10). It also adds a
  `-shm` on-disk format that must be versioned.
- **Con:** cross-process readers are not a goal (Q2).

**Rejected for now.** The same algorithm can run in one process without any of
this. The cross-process version can come later, on top of the in-process one.

### B. LMDB-style copy-on-write B+Tree with a root swap

Every write copies the path from the leaf to the root, and a commit swaps the
root pointer. Readers keep the old root.

- **Pro:** readers need no log lookups, and recovery is simple.
- **Con:** it breaks stable root page ids (ADR 0005), the right-only leaf links,
  the free list (ADR 0003) and the WAL record format (ADR 0006). It is a rewrite
  of the storage engine, not a change to the pager.

**Rejected.** The cost is too high for the benefit.

### C. In-memory page-version map over the existing WAL (SQLite WAL mode in one process)

Keep an in-memory index `WalIndex: PageId -> [(lsn, WAL image offset)]`. Each
commit appends its page images to the WAL (as now), then adds one index entry
per page. A reader pins a snapshot `S`, the WAL end LSN at the time it starts,
and reads each page at `S`:

1. the buffer pool frame, if the frame's `page_lsn < S`;
2. otherwise, the newest index entry with `lsn < S`, read with `pread` from the
   WAL;
3. otherwise, the database file.

The database file is written only by checkpoint and recovery. Pool frames are
always clean, so eviction just drops them and write-back is gone. A checkpoint
copies the newest image of each page from the WAL into the database file, calls
`fsync`, resets the WAL and clears the index. It runs only when the smallest
registered reader snapshot is at or beyond the WAL end. Otherwise it is
deferred.

- **Pro:** it needs no `unsafe`, no `mmap`, no byte-range lock and no new
  format. It reuses the WAL, whose records already hold full page images.
- **Pro:** the lock order is simple (pool, then index), and no file I/O happens
  under the pool lock.
- **Con:** the index lives in memory, so a reader after a restart reads the
  WAL. Recovery reads the whole WAL.
- **Con:** checkpoints can be starved while readers hold old snapshots, so the
  WAL grows. Snapshot age is bounded in the server (Q5).

**Chosen.**

### D. Undo-style before-image store

Keep the old version of each page in a separate store when a writer overwrites
it. Readers that need an older version read the store.

- **Pro:** the database file stays the newest version, so the write path changes
  little.
- **Con:** the store duplicates data the WAL already holds. Its memory use is
  unbounded unless it is spilled to disk, and that is a second format to design.

**Rejected as the first choice.** It stays as the fallback if option C fails.

### Read path and ownership

Readers live on other threads (tokio `spawn_blocking`). A `spawn_blocking`
closure must be `'static`. Scoped threads do not fit tokio. Indices and arenas
do not help either, because the shared state (the index, the pool, the file)
must outlive the writer's borrow. So the committed state moves behind `Arc`.
This is the step 6 case of CLAUDE.md section 5.1. It needs no `unsafe` and it
is not a copy of the data.

- `Pager` splits into `Arc<Shared>` and writer state. `Shared` holds the
  database `File`, a duplicated WAL file descriptor, `Mutex<BufferPool>`,
  `RwLock<WalIndex>`, `Mutex<Horizon { header, end_lsn, readers }>` and an
  `AtomicBool` for poisoning. `RefCell` becomes `std::sync::Mutex`, so `Pager`
  is `Send + Sync`.
- A poisoned mutex is reported as `PagerError::Poisoned`. This closes the
  ADR 0017 gap where a panic under the pool lock could leave a stale pool (Q16).
- `Database::read_handle()` returns a `ReadHandle` (`Clone + Send + Sync`, owns
  `Arc<Shared>`). `snapshot()` returns an owned `DbSnapshot` (`'static`). Its
  `Drop` unregisters the reader.
- A `PageRead` trait (`read_page`, `page_size`, `header`) is implemented by
  `Pager` and by the snapshot. The read paths take `&dyn PageRead` (Q8).

### Commit order and publish

1. Append the page images to the WAL and `fsync`.
2. Add the index entries.
3. Install the clean frames in the buffer pool.
4. Publish the new `Horizon` (header and end LSN).

A reader that starts after step 4 sees the whole commit. A reader that started
before step 4 keeps its older `S`, so it sees none of the commit.

### Checkpoint policy

- Runs only when the minimum registered snapshot is at or beyond the WAL end.
- A threshold checkpoint (WAL past 4 MiB) runs silently and defers if needed.
- The explicit `checkpoint()` call returns `PagerError::CheckpointBusy`, which
  is retryable (Q3). `CheckpointBusy` maps to protocol code 409.
- No passive backfill (Q4). A checkpoint copies everything or nothing.
- `Drop` runs a checkpoint on a best-effort basis (ADR 0006).

### Spike results

A spike on branch `feat/mvcc-readers` (not committed) checked the design before
this ADR was written.

- `&dyn PageRead` keeps the `compile_fail` doctests with E0502. The same snippet
  fails with E0502 on the cursor's shared borrow of the pager, so the
  doctests still test the right rule.
- `cargo clippy` passes.
- Friction: a `const fn` that calls trait methods loses `const`
  (`Cursor::count_leaf`). `PageRead` needs `Debug` as a supertrait. `page_count`
  is read through `header()`.
- With `std::sync::Mutex` for the pool, nursery's
  `significant_drop_tightening` needs an explicit `drop(guard)`. `PoolBusy`
  becomes unreachable and is removed.
- `cargo test --release`, median of several runs: about 20.4 s before and about
  19.9 s after. No regression. The repository has no benchmarks, so this is a
  rough check only.
- Caveat: the spike's `read_page` holds the pool lock across the file read, the
  checksum and the eviction write-back. The real design reads the file outside
  the lock.

## Decision

- Use option C. Readers pin a WAL-end snapshot and read through an in-memory
  `WalIndex` over the existing WAL. The database file is written only by
  checkpoint and recovery. Pool frames are always clean.
- Split `Pager` into `Arc<Shared>` and writer state. Use `std::sync::Mutex` and
  `RwLock`. Lock order is pool, then index. No file I/O under the pool lock.
  A reader's WAL `pread` runs under the index read lock.
- Public API: `Database::read_handle()`, `ReadHandle::snapshot()`,
  `DbSnapshot`, and the `PageRead` trait.
- Server: `ReadHandle` sits next to `Arc<Mutex<Database>>`. Idle session reads
  (`FindById`, `Count`, `Explain`, `Stats`, `Verify`) and streams (`Find`,
  `Aggregate`, `ListModels`, `ListIndexes`) run on a fresh snapshot in
  `spawn_blocking`, without the mutex. Inside a write transaction they use the
  guard. `lock_wait` applies only to writes and `Begin`.
- Snapshot age: `max_snapshot_age` 60 s. An older snapshot gets
  `SnapshotTooOld` (407, retryable). This limit is in the server only (Q5).
- Read-only transactions: `BeginRead` holds a snapshot. It has the state
  `Open`, an idle timeout of 30 s (then `TxnLost`), and a write inside it gets
  `ReadOnlyTransaction` (408). `Begin` stays a write transaction (Q6, Q15).
- Errors and codes: `CheckpointBusy` (409, retryable), `SnapshotTooOld` (407),
  `ReadOnlyTransaction` (408). All of them are in protocol version 1, which ADR
  0018 allows.
- Autocommit reads take one snapshot per statement (Q7).
- Capacity 0 (no buffer pool) no longer writes through. Tests that read the raw
  database file must checkpoint first (Q9).
- The `write_backs` statistic key stays. It counts checkpoint page writes (Q10).
- No REPL snapshot commands (Q11).
- The file header stays at format version 2. A header v3 is deferred to its own
  ADR (Q12).
- Readers fill the buffer pool as a separate step, only when the version read
  equals `index.latest(P)`, checked under the pool lock (Q13).
- `Verify` runs on a snapshot (Q14).
- ADR amendments are written in step 12: ADR 0006 amendment 4, ADR 0007
  amendment 2, ADR 0015 amendment 2, ADR 0017 amendment 2, ADR 0018 amendment 2.
  This ADR is not edited for them.
- Ordering of work: see `docs/roadmap/phase-12-mvcc-readers.md`.

## Consequences

- **Write order changes.** The database file changes only at checkpoint and
  recovery. The crash tests need new cases: `tests/mvcc_crash.rs`, the
  `crash_model` generator with pool capacity, and a check that the database file
  equals the checkpoint state byte for byte.
- **Reverses an ADR 0007 invariant.** "Reads never look in the WAL" no longer
  holds. Readers with an old snapshot read the WAL.
- **Checkpoint starvation.** A long reader keeps the WAL from being reset. The
  WAL grows until the reader ends. `max_snapshot_age` bounds this in the server.
  The library has no bound, so a library user can hold a snapshot forever.
- **Recovery reads the whole WAL** (bounded by the checkpoint threshold and the
  snapshot age).
- **The file lock lingers.** The database file lock (ADR 0015) is held while a
  snapshot outlives the writer, because the snapshot's `Arc<Shared>` keeps the
  file open.
- **Missing `-wal` risk is higher.** A database file without its WAL is more
  likely to be stale, because the file now lags the WAL. The `StaleWal` check
  (ADR 0006) stays. A file header v3 with a checkpoint marker is deferred (Q12).
- **Capacity 0 is slower to write** in exchange for no write-through. Five tests
  need an explicit checkpoint before they read the raw file: `pager_disk`,
  `pager_pool`, and three in `pager_freelist`.
- **Memory.** The `WalIndex` grows with the number of committed page images
  since the last checkpoint. The checkpoint threshold bounds it.
- **Concurrency.** Readers and the writer run together. Serializability holds,
  because there is one writer. The stress test in the server tests still checks
  the transfer invariant with readers in parallel.
- **Platform.** The new code uses only `std` and the existing unix positional
  I/O (`FileExt`). It adds no platform-specific code. The cross-platform open
  decision in CLAUDE.md section 10 still applies.

## Amendments

### Amendment 1: implementation notes (2026-12-22)

The decisions above stand. This amendment records how the code differs from
the plan in `docs/roadmap/phase-12-mvcc-readers.md`, or adds detail that the
plan did not give. It was checked against `src/storage/pager/`, `src/catalog/`,
`src/server/`, `src/protocol/` and `src/cmd/`, `src/bin/` at commit `265f263`,
the last code commit of Phase 12.

a. **Test files (step 3).** The new proptest is `tests/pager_wal_model.rs`.
   `tests/pager_model.rs` already existed and changed in step 4. The five Q9 tests
   (`pager_disk`, `pager_pool`, and three in `pager_freelist`) got their
   checkpoint in step 3, not step 4. Step 4 added more checkpoints in
   `pager_atomic` and `pager_pool`.
b. **Eviction (step 4).** Write-back on eviction is removed. Eviction drops a
   clean frame and never writes. `PoolStats::write_backs` keeps its name and
   counts the page writes made by checkpoints (Q10).
c. **Horizon (steps 5 and 6).** The public type is `Horizon { header, end_lsn }`,
   which is `Copy`. The registry does not sit in it. A private `HorizonState`
   holds the published `Horizon` and the `ReaderRegistry` under one `Mutex`, so
   a pin and a checkpoint see the same `end_lsn`. The ADR wrote
   `Horizon.readers`. `Pager::horizon()` is the accessor. `PoolBusy` is removed.
d. **Pool frames and LSNs (step 6).** A pool frame carries the LSN of its image.
   A frame is visible to a snapshot `S` if its LSN is below `S`. A frame read
   from the database file has LSN 0.
e. **Checkpoint per trigger (step 6).** The explicit `checkpoint()` returns
   `CheckpointBusy` while a snapshot is pinned below the WAL end. The threshold
   check after a commit defers silently. `sync()` defers and returns `Ok`.
   `Drop` runs it on a best-effort basis. The checkpoint holds the index write
   lock across the WAL reset and the index clear. It republishes the horizon
   after the reset.
f. **Read views (step 7).** `ReadView<'p>` and the `ReadSource` trait live in
   `src/catalog/view.rs`. The query functions take `&impl ReadSource`, which
   `ReadView`, `DbSnapshot` and `Database` implement. `verify_freelist` is a
   free function over `&dyn PageRead`. `PageRead` itself is unchanged. `Stats`
   reads the pool counters through `ReadHandle::pool_stats()`.
g. **Filling the pool (step 8).** A reader inserts a page only if
   `index.latest(P)` equals the LSN of the version it read. Zero means "no WAL
   image". The insert uses `insert_if_absent`, so a frame that is already there
   is never replaced by a reader. The test inspectors `pool_frame_lsn` and
   `wal_latest_lsn` are `#[doc(hidden)]`.
h. **Server reads (step 9).** A read outside a write transaction no longer waits
   for the writer. `FaultHook::on_read` runs for reads served from a snapshot.
   On shutdown the final checkpoint polls for up to 5 s for readers to leave.
   If a reader is still pinned, the server skips the checkpoint and reports
   `checkpointed: false`. Nothing is lost, because the WAL is durable and the
   next open recovers it.
i. **Snapshot age (step 10).** The age is checked at the end of a point read.
   The check includes the time the scan took. So a point read that runs longer
   than `max_snapshot_age` always gets `SnapshotTooOld` (407). The owner
   accepted this (option A). Streams check the age before each batch. The
   comparison is `>=`, so the limit is inclusive. A snapshot stream drops its
   snapshot before it sends its last batch and `Done`.
j. **Read-only transactions (step 11).** The opcode is `BEGIN_READ` = `0x43`.
   Code 408 `ReadOnlyTransaction` is not retryable. Code 409 `CheckpointBusy`
   is retryable. When the snapshot age expires inside a read-only transaction,
   the request gets 407 with `txn_state` `Lost`, and every later request gets
   406 until `Abort`. `Checkpoint` inside a read-only transaction goes through
   the writer and gets 409. The transaction stays open. A nested `Begin` or
   `BeginRead` gets 402. `Commit` and `Abort` both end the transaction. The
   REPL refuses `begin-read`, and only `se-client` has it.
k. **References.** The chapter and section names of _Database Internals_ in this
   ADR and in the plan were cited from memory. They were not checked against
   the book.
