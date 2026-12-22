# Phase 12: MVCC readers

Status: done. ADR 0019 (MVCC readers) is accepted, with implementation notes of
2026-12-22. Amendments of 2026-12-22 to ADR 0006 (am. 4), 0007 (am. 2), 0015
(am. 2), 0017 (am. 2) and 0018 (am. 2). The steps below were each one commit on
`feat/mvcc-readers`, in order. Owner decisions Q1 to Q16 are approved (see
below).

Goal: readers do not block the single writer, and the writer does not block
readers. Reads run on a snapshot. Autocommit reads take one snapshot per
statement. A read-only transaction can hold a snapshot across requests. The
server no longer holds the database lock for reads, streams or `Verify`.

The new work is in the pager (a WAL index, a reader registry, snapshots, a
checkpoint that waits for readers), a `PageRead` trait used by the read paths,
a `ReadHandle` and `DbSnapshot` in the database layer, and the server and
protocol changes for reads. The write path keeps its WAL format, its record
layout and its commit rules. No change to the WAL format (version 1), the file
header (format version 2), the document format, the node format or the wire
protocol version (1). The new dependencies are none. No `unsafe`.

## Goals

- **Readers and the writer run together.** A read never waits for a write
  except for the short publish step. A write never waits for a read, except
  when a checkpoint is due and readers still hold an old snapshot.
- **Snapshot isolation for reads.** A snapshot sees every page of one commit or
  none of it. Autocommit reads see the database as of the start of the
  statement.
- **Still serializable.** There is still one writer (ADR 0015), so the history
  of writes stays serializable. Snapshot isolation is used only for reads.
- **Streams and `Verify` leave the lock.** A long `Find` or `Aggregate` stream no
  longer stalls other connections. `Verify` runs on a snapshot.
- **No format change.** WAL format version 1, file format version 2 and protocol
  version 1 stay as they are.

## Non-goals

- No multiple writers, and no serializable snapshot isolation (SSI).
- No readers in other processes. The `-shm` style wal-index of SQLite is not
  built (ADR 0019, option A). Cross-process readers stay on the file lock of
  ADR 0015 for now (Q2).
- No zero-copy frame guards. Reads copy pages out (ADR 0007).
- No `getMore` cursors. Streams still send batches from one snapshot.
- No partial checkpoints and no passive backfill (Q4).
- No group commit and no vacuum.
- No REPL snapshot commands (Q11).
- No file header v3 (Q12). It is deferred to its own ADR.

## Decisions approved by the owner

All recommended answers were approved.

1. **Option C.** An in-memory page-version map (`WalIndex`) over the existing
   WAL, in SQLite WAL mode inside one process. Options A (`-shm` across
   processes), B (copy-on-write root swap) and D (before-image store) are
   rejected or kept as fallback. See ADR 0019.
2. **No cross-process readers.** Readers are in-process threads and tasks.
3. **`CheckpointBusy`.** The explicit `checkpoint()` call returns
   `PagerError::CheckpointBusy` while a reader is behind the WAL end. The error
   is retryable and maps to protocol code 409.
4. **No passive backfill.** A checkpoint copies all of the WAL or none of it.
5. **Snapshot age only in the server.** `max_snapshot_age` is 60 s. An older
   snapshot gets `SnapshotTooOld` (407, retryable). The library has no limit.
6. **`BeginRead`.** A read-only transaction that holds a snapshot across
   requests. Its state is `Open`, its idle timeout is 30 s (then `TxnLost`), and
   a write inside it gets `ReadOnlyTransaction` (408).
7. **Snapshot per autocommit statement.** Each autocommit read takes one
   snapshot for the whole statement.
8. **`&dyn PageRead`.** The read paths take `&dyn PageRead`. The spike showed
   that `compile_fail` doctests still fail with E0502 for the right reason.
9. **Capacity 0 has no write-through.** Five tests read the raw database file
   and must checkpoint first: `tests/pager_disk.rs`, `tests/pager_pool.rs`, and
   three tests in `tests/pager_freelist.rs`.
10. **`write_backs` stays.** The statistic key keeps its name. It now counts the
    page writes made by checkpoints.
11. **No REPL snapshot commands.** The REPL stays as it is.
12. **Header v3 deferred.** The file header stays at format version 2. A header
    v3 with a checkpoint marker gets its own ADR.
13. **Readers fill the pool as their own step** (step 8). A reader adds a page to
    the pool only when the version it read is `index.latest(P)`, checked under
    the pool lock.
14. **`Verify` on a snapshot.** `Verify` no longer takes the database lock.
15. **`Begin` stays a write lock.** `Begin` takes the database lock, as a write
    transaction. `BeginRead` is the read-only one.
16. **Close the poisoned-pager gap.** A panic under a lock poisons the
    `std::sync::Mutex`, and the pager reports `PagerError::Poisoned`. This closes
    the gap that Phase 11 left open (see "Known limits" in the Phase 11 file).

## Architecture

```
 readers (spawn_blocking, no DB lock)          writer (Arc<Mutex<Database>>)
 ┌──────────────────────────────┐              ┌──────────────────────────────┐
 │ DbSnapshot (pins S = WAL end)│              │ Database (writer state)      │
 │   read_page(P) at S          │              │   commit: WAL append + fsync │
 └──────────────┬───────────────┘              └──────────────┬───────────────┘
                │ ReadHandle (Arc<Shared>)                    │
                ▼                                             ▼
 ┌────────────────────────────────────────────────────────────────────────────┐
 │ Arc<Shared>: db File · WAL fd (dup) · Mutex<BufferPool> ·                  │
 │              RwLock<WalIndex> · Mutex<Horizon{header,end_lsn,readers}> ·   │
 │              AtomicBool poisoned                                           │
 └────────────────────────────────────────────────────────────────────────────┘
```

Read order for a page `P` at snapshot `S`:

1. The buffer pool frame, if the frame's `page_lsn < S`.
2. Else the newest `WalIndex` entry for `P` with `lsn < S`, read with `pread`
   from the WAL.
3. Else the database file.

Lock order: pool, then index. No file I/O under the pool lock. A reader's WAL
`pread` runs under the index read lock.

Commit order: WAL append and `fsync`, then the index entries, then the clean
frames installed in the pool, then the `Horizon` published.

Checkpoint: copy the newest image of each page from the WAL into the database
file, `fsync`, reset the WAL, clear the index. Runs only when the smallest
registered snapshot `S` is at or beyond the WAL end.

## Limits and timeouts

| Limit | Value | Enforced by |
|---|---|---|
| Snapshot age (server) | 60 s, `SnapshotTooOld` (407, retryable) | the server, per snapshot |
| Read-only transaction idle | 30 s, then `TxnLost` until `Abort` | the connection state |
| Lock wait | 5 s, `LockTimeout` (retryable), writes and `Begin` only | `lock_owned` under `timeout` |
| Checkpoint busy | `CheckpointBusy` (409, retryable), explicit call only | the checkpoint |
| WAL threshold | 4 MiB, silent deferral | the commit path |

The other limits of Phase 11 stay as they are (ADR 0017).

## Steps

Each step is one commit on `feat/mvcc-readers`, in order. Each commit passes
`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and
`cargo test`.

| # | Step | Goal | Reading | Status |
|---|---|---|---|---|
| 0 | ADR and roadmap | ADR 0019 (proposed), this file, README row 12, spike | Ch. 5 (concurrency control, MVCC) | Done |
| 1 | Read through a trait | `PageRead` trait; read paths take `&dyn PageRead`; `refactor(btree): read pages through a PageRead trait` | Ch. 5 (MVCC) | Done |
| 2 | WAL index and reader registry | `wal_index.rs`, `readers.rs`, `wal::format::image_offset`; proptests against a naive model; `feat(pager): add the WAL index and the reader registry` | Ch. 5 (MVCC), Ch. 6 | Done |
| 3 | Index committed images | Commit indexes each image; reads go through the index; write-back stays; `feat(pager): index committed images and read through the index` | Ch. 5 (MVCC) | Done |
| 4 | WAL as write-back store | Eviction drops clean frames; checkpoint writes the database file; `feat(pager): make the WAL the write-back store` | Ch. 5 (checkpoints, buffer management) | Done |
| 5 | Shared committed state | `Arc<Shared>`, `std::sync::Mutex`, `Send + Sync`; panic under the pool lock gives `Poisoned`; `refactor(pager): share committed state behind locks` | Ch. 5 (buffer management) | Done |
| 6 | Snapshots and deferred checkpoints | `ReadHandle`, `DbSnapshot`, reader registry, `CheckpointBusy`; `feat(pager): add snapshots and defer checkpoints for readers` | Ch. 5 (MVCC, checkpoints) | Done |
| 7 | Catalog on snapshots | Catalog reads take a snapshot; `feat(catalog): read the database through snapshots` | Ch. 5 (MVCC) | Done |
| 8 | Readers fill the pool | Readers add clean frames only when the version read is `index.latest(P)`; `perf(pager): let readers fill the buffer pool` | Ch. 5 (buffer management) | Done |
| 9 | Server reads on snapshots | Idle reads and streams run on snapshots without the mutex; `feat(server): serve reads and streams from snapshots` | Ch. 5 (isolation levels) | Done |
| 10 | Snapshot age | `max_snapshot_age` 60 s, `SnapshotTooOld`; `feat(server): bound snapshot age` | Ch. 5 (checkpoints) | Done |
| 11 | Read-only transactions | `BeginRead`, `ReadOnlyTransaction` (408), `CheckpointBusy` (409), client `begin_read`, `se-client begin-read`; `feat(protocol): add read-only transactions` | Ch. 5 (isolation levels) | Done |
| 12 | Docs | ADR 0019 accepted; amendments to ADR 0006 (am. 4), 0007 (am. 2), 0015 (am. 2), 0017 (am. 2), 0018 (am. 2); README and the wire protocol guide; `docs: close phase 12 MVCC readers` | n/a | Done |

### Step 0: ADR and roadmap

- Files: `docs/decisions/0019-mvcc-readers.md` (proposed),
  `docs/roadmap/phase-12-mvcc-readers.md` (this file), README row 12.
- Docs only. ADR 0018 is not edited here. Its amendment 2 is written in step 12.
- The spike (not committed) checked the `&dyn PageRead` design, the lint
  behaviour and the timing. Its results are in ADR 0019.
- Commit: `docs: add phase 12 plan and ADR 0019`

### Step 1: Read through a trait

- Adds `PageRead` (`read_page`, `page_size`, `header`), with `Debug` as a
  supertrait. The B+Tree, cursor and catalog read paths take `&dyn PageRead`.
- Implemented by `Pager` for now. `page_count` is read through `header()`.
- Friction to handle: a `const fn` that calls trait methods loses `const`
  (`Cursor::count_leaf`). Make it a normal `fn`.
- Tests: the existing suite passes unchanged. The `compile_fail` doctests still
  fail with E0502.

### Step 2: WAL index and reader registry

- `src/storage/pager/wal_index.rs`: `WalIndex` maps `PageId` to a list of
  `(lsn, WAL image offset)`, ordered by LSN. Lookup is "newest entry with
  `lsn < S`".
- `src/storage/pager/readers.rs`: a registry of pinned snapshots (a multiset of
  `S`), with the minimum queryable in O(1) or O(log n).
- `wal::format::image_offset`: the offset of a page image inside a record.
- Tests: proptests of `WalIndex` against a naive model (a `Vec` scanned
  linearly); unit tests for the registry; no change to the pager yet.

### Step 3: Index committed images

- Commit adds one index entry per page image, after the WAL `fsync`.
- Reads go through the index: pool, then index, then the file. Write-back on
  eviction stays, so the file still gets pages.
- Tests: `tests/pager_model.rs` (proptest) with pool capacity in `{0, 1, 4, 1024}`
  against a model. The crash suites (`tests/crash.rs`, `tests/crash_model.rs`)
  still pass.

### Step 4: WAL as write-back store

- The riskiest step. Eviction drops clean frames and never writes. Only
  checkpoint and recovery write the database file.
- Capacity 0 has no write-through. The five tests in Q9 checkpoint before they
  read the raw file.
- Tests:
  - the database file equals the checkpoint state byte for byte, while the
    pager is alive, with pool capacity 1;
  - a crash in the middle of a backfill recovers to the same state;
  - `crash_model` generates pool capacity as a parameter;
  - `tests/mvcc_crash.rs` is started here (WAL-only write order).

### Step 5: Shared committed state

- `Arc<Shared>` holds the file, the duplicated WAL fd, `Mutex<BufferPool>`,
  `RwLock<WalIndex>`, `Mutex<Horizon>` and `AtomicBool` poisoned. `RefCell` goes.
- `Pager` is `Send + Sync`. A compile-time `assert_send_sync` test checks it.
- A panic under the pool lock poisons the mutex, and the pager returns
  `PagerError::Poisoned`. A test forces the panic (Q16).
- The `significant_drop_tightening` lint needs an explicit `drop(guard)` in the
  pool code. The spike showed this.
- `PoolBusy` is unreachable and is removed.

### Step 6: Snapshots and deferred checkpoints

- `Database::read_handle()` returns a `ReadHandle`. `ReadHandle::snapshot()`
  returns `DbSnapshot`, which pins `S` and unregisters on `Drop`.
- `PageRead` is implemented by `DbSnapshot`.
- A checkpoint waits for the smallest pinned `S` to reach the WAL end.
  The explicit call returns `CheckpointBusy` (Q3). The threshold call defers
  silently. `Drop` is best-effort.
- Tests:
  - unit tests for snapshot pinning, unpinning and the checkpoint rule;
  - `tests/pager_mvcc_model.rs` (proptest): random interleavings of writes,
    snapshots and checkpoints against a model of versions;
  - `tests/pager_mvcc_stress.rs`: a writer commits transfers while readers
    take snapshots; every snapshot sees a whole total;
  - `tests/mvcc_crash.rs`: a crash with a snapshot open and a checkpoint
    deferred.

### Step 7: Catalog on snapshots

- The catalog and query read paths take a `DbSnapshot` when the caller asks for
  one. Writes still use the writer.
- Tests: `tests/catalog_snapshots.rs`: a model created or dropped after a
  snapshot is not seen by that snapshot, and a document inserted later is not
  seen either.

### Step 8: Readers fill the pool

- A reader that reads a page from the WAL or the file may put it in the pool as
  a clean frame. It does so only when the version it read is `index.latest(P)`,
  checked under the pool lock (Q13).
- Tests: an interleaving test with a writer and a reader on the same page. The
  pool never holds a page whose version is older than the latest committed one.

### Step 9: Server reads on snapshots

- The server keeps `ReadHandle` next to `Arc<Mutex<Database>>`.
- Idle session reads (`FindById`, `Count`, `Explain`, `Stats`, `Verify`) and
  streams (`Find`, `Aggregate`, `ListModels`, `ListIndexes`) take a fresh
  snapshot and run in `spawn_blocking` without the mutex.
- Inside a write transaction, they use the guard.
- Tests: existing server and transaction tests pass; a stream does not block a
  write from another connection; the serializability stress test (transfers)
  still holds with readers in parallel.

### Step 10: Snapshot age

- `ServerConfig::max_snapshot_age`, 60 s by default. A stream or read that
  outlives it gets `SnapshotTooOld` (407, retryable) at its next batch or
  request.
- Tests: a short test-only age gives `SnapshotTooOld`; a new request after it
  works.

### Step 11: Read-only transactions

- `BeginRead` holds a snapshot in the connection state, with `txn_state` `Open`.
  Idle 30 s gives `TxnLost` until `Abort`. A write inside gets
  `ReadOnlyTransaction` (408).
- `CheckpointBusy` (409, retryable) is reported over the wire for `Checkpoint`.
- Client: `begin_read`. `se-client`: `begin-read`.
- ADR 0018 allows new opcodes and codes in version 1. The version stays at 1.
- Tests: a read-only transaction sees a stable view across two commits by
  another connection; a write inside it fails with 408; idle timeout gives
  `TxnLost`; `Checkpoint` during a read-only transaction gives 409 and succeeds
  after `Abort`.

### Step 12: Docs

- ADR 0019 accepted, with a note on what differed from the plan.
- Amendments: ADR 0006 (am. 4, checkpoint and write order), ADR 0007 (am. 2, the
  reads-never-look-in-the-WAL invariant is reversed), ADR 0015 (am. 2, file lock
  while snapshots live), ADR 0017 (am. 2, the server read path and the poisoned
  gap closed), ADR 0018 (am. 2, the new opcodes and codes).
- `docs/guides/wire-protocol.md` gets the new opcodes and codes.
- README: row 12 "Done", and the server section mentions snapshot reads.
- CLAUDE.md section 9 is updated (MVCC readers, decision C).

## Design constraints

- Borrow first (CLAUDE.md section 5.1). `Arc<Shared>` is the justified owned
  case, and it is in ADR 0019.
- No `unsafe`. No new dependency.
- No panics in library code (CLAUDE.md section 5.2).
- The database file changes only at checkpoint and recovery.
- Lock order: pool, then index. No file I/O under the pool lock.
- Every reader releases its snapshot on `Drop`.
- No change to the WAL format, the file header, the document format, the node
  format or the protocol version.

## Known limits

- **Checkpoint starvation.** A reader that holds an old snapshot keeps the WAL
  from being reset, so the WAL grows. The server bounds this with
  `max_snapshot_age` (60 s). The library has no bound: a `DbSnapshot` lives as
  long as its owner keeps it.
- **Whole-WAL replay.** Recovery replays the whole WAL. The WAL index is empty
  after `open`, and a checkpoint copies all of the WAL or none of it (Q4).
- **No cross-process readers.** Readers are threads and tasks in one process.
  A second process still uses the file lock of ADR 0015, and it gets `Locked`.
- **The file lock lingers.** A snapshot keeps the database file open, and so
  locked, after the writer is gone (ADR 0015, amendment 2).
- **Long point reads get 407.** A point read or `Verify` that takes longer than
  `max_snapshot_age` gets `SnapshotTooOld`, because the check includes the scan
  (ADR 0019, step 10). A long stream gets it before its next batch.
- **Shutdown can skip the checkpoint.** If a reader still holds a snapshot after
  5 s, the final checkpoint is skipped and `checkpointed` is `false`. Nothing is
  lost (ADR 0017, amendment 2).
- **Shared pool counters.** `Stats` and `write_backs` count the writer and every
  reader together.

## Risks to watch

- **Write order.** The database file lags the WAL. Every crash test that reads
  the file must now recover or checkpoint first. Step 4 is the riskiest step.
- **Checkpoint starvation.** A long reader keeps the WAL from being reset, and
  the WAL grows. The server bounds this with `max_snapshot_age`. The library
  does not.
- **Whole-WAL read at recovery.** Recovery reads the full WAL, which the
  checkpoint threshold and the snapshot age bound.
- **File lock lingers.** A snapshot keeps `Arc<Shared>` alive, so the database
  file stays locked after the writer is gone.
- **Missing `-wal` risk.** The file lags the WAL more often, so a missing WAL
  leaves a more stale file. `StaleWal` (ADR 0006) guards it. Header v3 is
  deferred (Q12).
- **Capacity 0 is slower to write.** No write-through. A single-page write
  still needs the WAL `fsync`, as before.
- **Pool contention.** The pool lock is a `std` mutex. Readers and the writer
  share it. The spike ran with it, and the timing did not regress. There are no
  benchmarks in the repository, so the check is rough.
- **Lock held over a read.** The spike's `read_page` held the pool lock across
  the file read, the checksum and the eviction write-back. Step 3 and later
  read outside the lock.
- **Poisoned pager.** A panic under a lock now poisons the pager. The server
  stops, as in Phase 11 (ADR 0017).

## Out of scope

- Multiple writers, SSI, and any change to the write lock.
- Cross-process readers and the `-shm` file (ADR 0019, option A).
- The file header v3 (Q12).
- `getMore` and cursors.
- Partial checkpoints and passive backfill.
- Group commit, vacuum and compaction.
- Vector tables (README roadmap row 13).

## Database Internals references

Reading for this phase (_Database Internals_, Alex Petrov):

- Ch. 5 Transaction Processing and Recovery: concurrency control, isolation
  levels, read and write anomalies, multiversion concurrency control (MVCC),
  checkpoints and buffer management. Basis for snapshots, the WAL index and the
  checkpoint rule.
- Ch. 6 Copy-on-Write B-Trees: the root-swap alternative (option B), and why it
  was rejected.
- SQLite `wal.c`: the header comment describes the WAL index, the readers' marks
  and the checkpoint. The design of option C follows it, inside one process.

Chapter and section names were cited from memory. They were not checked against
the book.

Related decisions:

- [ADR 0019](../decisions/0019-mvcc-readers.md) (MVCC readers): the design of
  this phase.
- [ADR 0015](../decisions/0015-transactions-and-concurrency-control.md)
  (transactions): one writer, the database-level lock and the file lock.
- [ADR 0007](../decisions/0007-buffer-pool.md) (buffer pool): copy-out reads and
  write-back, which this phase changes.
- [ADR 0006](../decisions/0006-wal-and-recovery.md) (WAL and recovery): the WAL
  format, the checkpoint and `StaleWal`.
- [ADR 0005](../decisions/0005-btree-node-format.md) (B+Tree node format): stable
  root ids, which option B would have broken.
- [ADR 0017](../decisions/0017-server-architecture.md) (server architecture): the
  lock, the timeouts and the poisoned pager.
- [ADR 0018](../decisions/0018-wire-protocol.md) (wire protocol): the new
  opcodes and codes in version 1.
