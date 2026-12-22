# 0007. Buffer pool

- Status: accepted (Phase 4, step 5, 2026-11-30)
- Date: 2026-11-30

## Context

After Phase 3 the pager has no cache:

- `Pager::read_page(&self, id, &mut [u8])` copies the page into a caller buffer.
  The read order is: the open operation's dirty map, then a zero-filled page
  if the file grew in this operation, then a `pread` of the data file, then
  the checksum check. Every read of a hot page (page 0, the B+Tree root)
  goes to the OS.
- A commit appends one record to the WAL and fsyncs it, then `apply` writes
  every image to the data file with `pwrite` and runs `set_len`. The data
  file always has the latest committed version of every page. No-force only
  saves fsyncs, not writes.
- `checkpoint_inner` fsyncs the data file and resets the WAL. It returns
  early when the WAL holds no records. `Drop` runs it best effort.
- Reads must stay `&self`: `StorageEngine::get` and `scan`, `Cursor<'a>`
  (which holds `&'a Pager`) and the `verify_*` functions all read through a
  shared reference.

Goal of this phase: a fixed-capacity page cache inside the pager. Reads are
served from memory on a hit. Committed pages stay in the pool as **dirty
frames** and reach the data file only when evicted or at a checkpoint. The
WAL format, the file format, recovery, the no-steal rule and the B+Tree code
do not change.

Constraints:

- No new dependency, no `unsafe`, no panics (AGENTS.md 5.2, 5.3).
- Concurrency (latches, per-frame locks, `Sync`) is Phase 9. The design must
  not block it.
- Reads stay `&self`.

Reading (_Database Internals_): Ch. 5 Buffer Management (Caching Semantics,
Cache Eviction, Locking Pages in Cache, Page Replacement); Ch. 5 Recovery
(Steal and Force Policies, Checkpoints).

## Options considered

### 1. Write-through or write-back (Q1)

- **Write-through read cache.** Commit still writes every image to the data
  file and also refreshes the cached frame. Frames are never dirty. Tiny, but
  it teaches nothing about dirty pages or the WAL rule, and hot pages (page 0,
  the root) are still written on every operation.
- **Write-back.** Commit installs the images in the pool as dirty frames. The
  data file is written on eviction or at a checkpoint. It saves data writes,
  not only fsyncs, and it is the design the book describes.

**Chosen:** write-back, built in two steps: write-through first (step 2),
then write-back (step 3), so each diff stays reviewable.

### 2. Where the pages of an unfinished operation live (Q2)

- **Pinned pool frames.** The operation writes into the pool and the frames
  are pinned until commit. Under write-back this breaks abort: the frame that
  was overwritten may be the only in-memory copy of the latest committed
  version, so abort needs a before image. A big `put` with an overflow chain
  could also pin every frame, which needs a "pool full" error and a minimum
  pool size.
- **Keep them in `OpState.dirty`, outside the pool.** The operation's map is
  unchanged.

**Chosen:** `OpState.dirty` stays. No-steal then holds structurally: nothing
uncommitted can reach the pool or the file. The pool is never full of
pinned or uncommitted pages, and every committed dirty frame can always be
evicted (write it back, reuse the frame).

### 3. Eviction policy (Q3)

- **Exact LRU.** Needs a linked list of indices, or an O(n) scan for the
  oldest frame.
- **CLOCK (second chance).** One `referenced` bit per frame and a hand. O(1)
  amortized, no allocation, simple safe Rust. It approximates LRU.
- **LFU, LRU-K, 2Q, ARC.** Scan resistant, but more state and tuning.

**Chosen:** plain CLOCK. A dirty victim is written back before its frame is
reused. Scan-resistant policies are noted for later.

### 4. How reads hand out pages (Q4)

- **Guards** (`PageRef<'a>`) or page-id handles. A guard held across calls
  (for example the cursor's current leaf) conflicts with a later miss that
  needs `borrow_mut`. It needs per-frame pins and per-frame cells, which is
  the Phase 9 latch design.
- **Copy-out, no pin counts.** `read_page` keeps copying into the caller's
  buffer. A frame is touched only inside one pager call, so it is implicitly
  pinned for that call.

**Chosen:** copy-out. This is the entry point for Phase 9 ("Locking Pages in
Cache" in Ch. 5 is deferred until then).

### 5. How `&self` reads reach a mutable pool (Q5)

- **`&mut self` reads.** Breaks `StorageEngine::get`/`scan`, `Cursor<'a>` and
  `verify_*`, about 69 call sites.
- **`RefCell<BufferPool>`** with `try_borrow` and `try_borrow_mut` only, never
  `borrow` (which can panic). A failed `try_borrow_mut` returns the new
  `PagerError::PoolBusy`. It is unreachable without re-entrancy, and it keeps
  the no-panic rule. `Pager` stays `Send` and becomes `!Sync`.
- **`Cell::take` and put back.** Forgetting the put-back silently drops dirty
  frames. Rejected.

**Chosen:** `RefCell`.

### 6. Pool size (Q6)

- **In `PagerOptions`.** `open` takes no options, and the size is not stored
  in the file.
- **`Pager::set_pool_capacity(frames: usize) -> Result<(), PagerError>`**,
  like `set_sync_mode` and `set_checkpoint_threshold`. It writes back all
  dirty frames, clears the pool and sets the capacity.

**Chosen:** the setter. Default 1024 frames (4 MiB at 4 KiB pages); the arena
grows lazily. Capacity 0 means no caching: reads go to the file and commit
writes through, which is exactly the Phase 3 behaviour. Tests that inspect or
corrupt the file under a live pager use it.

### 7. Checksum on hit (Q7)

- **Verify on every read.** A CRC32 per hit costs about as much as the copy.
- **Verify when a page is loaded from the file only.** A hit trusts the
  frame.

**Chosen:** verify on load only. Consequence: corruption of the file under a
live pager is not detected while the page is cached.

### 8. Frame storage (AGENTS.md 5.1)

The pool owns page bytes, which is the owned-data case that ADR 0006 and ADR
0005 amendment 1 deferred to this phase. The alternatives, in order:

1. Restructure or borrow: the frames must outlive every operation and every
   call, so no caller buffer can be borrowed.
2. Borrowed views into caller buffers: the owner of the bytes is gone after
   the call.
3. **Indices into one buffer.** Yes: frames are slices of one arena, and the
   page table maps `PageId` to a frame index.
4. `Cow`: every cached page needs the owned form.
5. **Arena.** Yes: the pool is the arena, one `Vec<u8>` of
   `frames * page_size` bytes, grown lazily up to the capacity.
6. Owned `Vec` per page: not needed. No `Rc` or `Arc`.

**Chosen:** one contiguous arena plus `Vec<FrameMeta { page, dirty,
referenced }>` plus `HashMap<PageId, usize>`. Commit copies the operation's
images into frames, one `memcpy` per page. The pool is the owner that
ADR 0006 pointed to; the operation's own map stays (option 2 above).

## Decision

### Invariant

Every committed page version since the last checkpoint is in a dirty frame or
in the data file, **and also in the WAL**. Therefore:

- Reads never look in the WAL (recovery runs before the pool exists).
- The pool has dirty frames only while the WAL has records, so the early
  return of `checkpoint_inner` (empty WAL) stays correct.
- The WAL rule holds by construction (Ch. 5: a page with `page_lsn` L may be
  written to the data file only after the WAL is durable past L). A frame
  becomes dirty only after `Wal::append` returned, so its record is fsynced.
  With `SyncMode::Off` a write-back can reach the file before the WAL is
  durable. That mode is for tests only, and today's `apply` already behaves
  like that.

### Read path

`read_page(&self, ...)` order: the open operation's dirty map, then the
zero-filled grown page, then a pool hit (sets `referenced`), then a file read
with checksum verification, then insert the page as a clean frame.

If the insert evicts a dirty frame, it is written back first. A failing
write-back during a read returns `PagerError::Io`, leaves the frame dirty and
does **not** poison the pager: the WAL still has the data, and nothing was
lost.

### Commit

1. Encode, `Wal::append` (fsync). Unchanged.
2. `set_len(page_count * page_size)` stays in commit, so the file length
   equals `page_count * page_size` while the pager runs and the checks of
   ADR 0003 amendment b keep working.
3. Install every image of the operation in the pool as a dirty frame (copy
   into the frame; evictions may write back other dirty frames). Capacity 0
   writes the images straight to the file, as `apply` does today.
4. Checkpoint if the WAL passed the threshold.

A failure in step 2 or 3 poisons the pager, the same rule as today's `apply`.
Abort does not touch the pool.

Build order: step 2 of the phase keeps `apply` and only refreshes cached
frames as clean (write-through). Step 3 replaces the `pwrite` by installing
dirty frames.

### Checkpoint

Step 0 is new: **write back every dirty frame** (mark them clean), then the
steps of ADR 0006 (fsync the data file, only under `SyncMode::Full`; reset the
WAL). The checkpoint does nothing when the WAL is empty. A failure in step 0
poisons the pager, like a failed fsync, because the WAL is the only copy of
the unwritten frames and must not be reset. Reopening recovers them.

`set_pool_capacity` writes back all dirty frames before it clears the pool.
It is refused inside an operation (`OperationInProgress`) and on a poisoned
pager. Clearing the pool resets its statistics. `Drop` runs the checkpoint as
before, so it writes back too (best effort, skipped when poisoned). A poisoned
pager that is dropped keeps its WAL, and recovery replays it on the next open.

### CLOCK

`insert` looks for a free frame first. When the arena is full, the hand
advances: a frame with `referenced` set gets the bit cleared; the first frame
without it is the victim. Hits set the bit. Every frame is evictable (no
pins, Q2), so the hand always finishes within two turns.

### The pool module

`src/storage/pager/pool.rs`, private to the pager, pure (no `File`):
`BufferPool::new(page_size, capacity)`, `get(&mut self, id) -> Option<&[u8]>`,
`insert(&mut self, id, data, dirty, write_back)` where `write_back` is an
`FnMut(PageId, &[u8]) -> io::Result<()>` supplied by the pager,
`write_back_all`, `clear` and `stats() -> PoolStats { hits, misses,
evictions, write_backs }`. Keeping file I/O out of the pool makes it testable
against a model. Inserting a page that is already cached overwrites its bytes
in place and ORs `dirty` into the frame, so a clean refresh never hides an
unwritten change.

Observability: `Pager::pool_stats()` returns a copy of the counters, the REPL
`stats` command prints `OK hits=N misses=N evictions=N write_backs=N`, and
`PoolStats` is re-exported from `storage::pager`.

## Consequences

- Hot pages are read from memory, and a page changed many times between
  checkpoints is written to the data file once.
- The checkpoint is heavier: it now writes the dirty pages before the fsync.
  The threshold (4 MiB of WAL) still bounds how many there are.
- Write-back during eviction does I/O on the read path: `read_page` can return
  `Io` because it wrote another page.
- Corruption of the file is detected only on a miss (Q7).
- At commit a page is briefly held three times: the operation map, the WAL
  buffer and the frame.
- A full scan floods CLOCK and evicts hot pages. Scan-resistant policies and
  read-ahead are out of scope.
- `Pager` becomes `!Sync` (still `Send`) until Phase 9.
- The B+Tree still copies pages out of the pool and allocates its own
  `page_buffer`s. ADR 0005 amendment 1 (owned separator) stays until reads
  lend frame guards (Phase 9).
- The data file shows committed changes only after a checkpoint or exit, or
  with capacity 0. Tools and tests that read the file under a live pager must
  checkpoint first or use capacity 0.
- Crash tests stay valid: the WAL bytes do not depend on the pool, and every
  crash state reachable now was reachable before (the data file is only ever
  behind the WAL, which recovery already handles).
- Risks: a stale read if some path changes the file or the operation without
  updating the pool (mitigated by model tests with a tiny pool and a
  property test); lost commits if the WAL were reset before the write-back
  (covered by a checkpoint copy test).
- Out of scope: steal, undo and operations larger than memory; concurrency
  (latches, per-frame locks, `Sync`); zero-copy read guards and pins across
  calls; a background writer; LRU-K, 2Q, ARC and read-ahead; direct I/O and
  aligned buffers; pooling the B+Tree `page_buffer` allocations; sizing in
  bytes; persisting the pool size; removing ADR 0005 amendment 1.
- Amends ADR 0006 (commit apply step, checkpoint step 0) and revisits ADR
  0005 amendment 1. No new dependency, no `unsafe`, no format change.

## Amendment 1 (2026-12-09): concurrency deferred with MVCC

Phase 9 (ADR 0015) keeps `RefCell<BufferPool>`. `Pager` and `Database` are
`Send` and `!Sync`, guarded by a compile-time `assert_send::<Database>()`
test. The pool stays a single-threaded structure, and the out-of-scope list
above ("concurrency", "zero-copy read guards") stays open.

The change is deferred to the MVCC follow-up (after Phase 11). When concurrent
readers arrive, the pager splits into:

- shared committed state (the data file and the committed pool frames), which
  readers use through latches or a lock; and
- per-session transaction state (the op map, `header_before` and the
  transaction flags), owned by one writer at a time.

Frames then move behind latches. Zero-copy frame guards, which would let the
B+Tree read a page without copying it out of the pool, are deferred with them.
Until then, reads copy out as before (ADR 0005 amendment 1 stays).

## Amendment 2 (2026-12-22): MVCC readers (Phase 12)

ADR 0019 (MVCC readers) changes the pool. This amendment reverses the
invariant above and changes the read path, the commit and the write-back.

- **The invariant is reversed.** Reads may look in the WAL. A snapshot read takes
  the pool frame if its image is visible to the snapshot, else the newest WAL
  image visible to it (found through the WAL index), else the database file.
  "Reads never look in the WAL" no longer holds.
- **Every frame is clean.** The pool holds no dirty frames. Eviction drops a
  victim and never writes. Only checkpoint and recovery write the database
  file. `PoolStats::write_backs` counts the page writes of checkpoints. Uncommitted
  pages still live in the operation's map (no-steal, unchanged).
- **Frames carry an LSN.** A frame stores the LSN of the WAL record that holds
  its image, or 0 for an image read from the file. A frame is visible to a
  snapshot `S` if its LSN is below `S`. A frame holds one version, so an older
  snapshot misses it and reads the WAL.
- **Readers fill the pool (Q13).** A reader adds a clean frame only if the
  version it read is `index.latest(P)`. The check runs under the pool lock, with
  the WAL index read lock taken second. The insert never replaces a frame that
  is already there (`insert_if_absent`), so a reader cannot put back an old
  version.
- **Capacity 0 has no write-through.** Commit writes nothing to the file, so
  tests that read the raw file checkpoint first (ADR 0019, Q9).
- **Shared state.** `RefCell` becomes `std::sync::Mutex` inside `Arc<Shared>`,
  so the pager is `Send + Sync`. A poisoned lock is reported as
  `PagerError::Poisoned`.
- **Commit installs frames after indexing.** A commit adds its WAL index entries
  first, then installs its clean frames under the pool lock, then publishes the
  horizon (ADR 0019, commit order).

The read copy-out rule (amendment 1 above) stays.
