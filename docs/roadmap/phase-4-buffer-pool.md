# Phase 4: Buffer pool

Goal: a fixed-capacity page cache inside the pager. Reads are served from
memory on a hit. Committed pages stay in the pool as dirty frames and reach the
data file only when evicted or at a checkpoint, so no-force saves data writes
and not only fsyncs. The WAL format, recovery, the file format and the B+Tree
code do not change.

Related decisions: [ADR 0007](../decisions/0007-buffer-pool.md) (buffer pool),
which amends [ADR 0006](../decisions/0006-wal-and-recovery.md) (amendment 2:
commit installs dirty frames, checkpoint writes them back) and revisits
[ADR 0005](../decisions/0005-btree-node-format.md) (amendment 1: owned
separator, unchanged).

Out of scope: steal, undo and operations larger than memory, concurrency
(latches, per-frame locks, `Sync`: Phase 9), zero-copy read guards and pin
counts held across calls, a background writer, scan-resistant policies (LRU-K,
2Q, ARC) and read-ahead, direct I/O and aligned buffers, pooling the B+Tree
`page_buffer` allocations, sizing in bytes, persisting the pool size, removing
ADR 0005 amendment 1.

Reading (_Database Internals_): Ch. 5 Buffer Management (Caching Semantics,
Cache Eviction, Locking Pages in Cache, Page Replacement); Ch. 5 Recovery
(Steal and Force Policies, Checkpoints).

## Design constraints

- The pool lives inside the pager as `RefCell<BufferPool>`, used only through
  `try_borrow` and `try_borrow_mut`. A failed borrow is `PagerError::PoolBusy`.
  Reads stay `&self`. `Pager` stays `Send` and becomes `!Sync`.
- Frames are one contiguous arena plus per-frame metadata (`page`, `dirty`,
  `referenced`) plus a page table `PageId -> frame index`. The arena grows
  lazily up to the capacity.
- Eviction is CLOCK (second chance). A dirty victim is written back first.
- Read order: operation dirty map, zero-filled grown page, pool hit, file read
  with checksum check (inserted as a clean frame).
- The pages of an unfinished operation stay in `OpState.dirty`, outside the
  pool. No-steal holds structurally and the pool is never full of pinned pages.
- Invariant: every committed page version since the last checkpoint is in a
  dirty frame or in the data file, and also in the WAL. Reads never look in the
  WAL. A frame becomes dirty only after `Wal::append` fsynced (the WAL rule).
- Reads copy out into the caller's buffer. A frame is touched only inside one
  pager call, so it needs no pin count.
- Checksums are verified when a page is loaded from the file, not on a hit.
- Checkpoint writes back all dirty frames before the fsync and the WAL reset.
  A failure there or while installing frames in commit poisons the pager. A
  write-back that fails while evicting on the read path returns `Io`, keeps the
  frame dirty and does not poison.
- `Pager::set_pool_capacity(frames)` (default 1024). Capacity 0 means no cache:
  reads go to the file and commit writes through, as in Phase 3.
- No new dependency, no `unsafe`, no panics. The WAL and file formats do not
  change.

## How each step works

The agent implements each step following the approved plan, with tests, and
explains the change for review. The owner reviews the diff before the commit.
See [AGENTS.md](../../AGENTS.md) sections 3 and 4.

## Steps

| #  | Step                 | Goal                                                                                                         | Reading (_Database Internals_)                 | Status    |
| -- | -------------------- | ------------------------------------------------------------------------------------------------------------ | ---------------------------------------------- | --------- |
| 0  | ADR and roadmap      | ADR 0007 (proposed), notes in ADR 0005 and 0006, this file                                                   | Ch. 5 Buffer Management; Steal and Force       | Done      |
| 1  | `BufferPool` type    | `pager/pool.rs`: arena, page table, CLOCK, `get`, `insert` with a write-back closure, `write_back_all`, `clear`, `stats`; unit and property tests against a model | Ch. 5 Page Replacement | Done |
| 2  | Read cache           | `Pager.pool`, new read order, write-through commit refreshes frames, `set_pool_capacity`, `PoolBusy`, `btree_model` also with a 3-frame pool | Ch. 5 Caching Semantics | Done |
| 3  | Write-back           | Commit installs dirty frames, checkpoint writes them back (failure poisons), `tests/pager_pool.rs` (file unchanged after commit, eviction, checkpoint copy, poisoned reopen); adapt tests that read the data file | Ch. 5 Steal and Force; Checkpoints; WAL | Done |
| 4  | Stats and REPL       | `Pager::pool_stats()`, REPL `stats` command                                                                  | —                                              | Done      |
| 5  | Docs                 | ADR 0007 accepted, roadmap statuses, README, AGENTS.md section 9 row, inspect guide, known limits            | —                                              | Done      |

One commit per step on `feat/buffer-pool`. Extra commit `153d509` (not a plan
step) adds eviction to the crash model property test, after step 3.

## Known limits and follow-ups

- Stale reads are possible if a path changes the file or the operation without
  updating the pool. Mitigated by model tests with a tiny pool and a property
  test.
- If the WAL were reset before the write-back, committed pages would be lost.
  A checkpoint copy test guards it.
- Corruption of the data file under a live pager is detected only on a miss.
- At commit a page is held about three times for a moment: the operation map,
  the WAL buffer and the frame.
- Eviction does I/O on the read path: `get` can return `Io` because it wrote
  another page.
- A full scan floods CLOCK and evicts hot pages.
- Commit installs every image of the operation, so one large write can evict
  hot pages.
- `Pager` is `!Sync` until Phase 9.
- ADR 0005 amendment 1 and the per-call `page_buffer` allocations of the
  B+Tree stay until reads lend frame guards (Phase 9).
- A checkpoint is heavier because it writes the dirty pages; the threshold
  still bounds how many there are.
- The data file shows committed changes only after a checkpoint, an eviction,
  or a clean exit, or with capacity 0. The WAL holds them meanwhile.
- The small-pool property test in `tests/crash_model.rs` is not vacuous only
  because of the fixed-sequence test (`153d509`), which asserts that some
  snapshot mixes evicted and epoch-base pages.
- Torn pages on top of real snapshots are not covered by the crash tests.
- With `SyncMode::Off` a write-back can reach the file before the WAL is
  durable. Test-only, as today.
