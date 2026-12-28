# 0015. Transactions and concurrency control

- Status: accepted (Phase 9, step 8, 2026-12-09)
- Date: 2026-12-08

## Context

Until Phase 9, the only unit of atomicity is one operation. `Pager::atomic`
(ADR 0006) turns one B+Tree call, or one catalog call such as `write_model`,
`drop_model` or `create_index`, into one WAL record of full page images.
Nested `atomic` calls join the outer operation, so one record can cover
several trees. CLAUDE.md section 9 requires "ACID, multi-document"
transactions. Phase 9 lets a caller group many operations (inserts, updates,
deletes, DDL) into one atomic, durable, isolated unit.

Six facts from earlier phases shape the design.

- WAL and recovery are redo only, no-steal and no-force (ADR 0006). Pages of
  an open operation stay in `OpState.dirty` and are never written to the
  database file before commit. So an abort is just "drop the dirty pages",
  and there is no undo log.
- The buffer pool keeps uncommitted pages in the op map, not in the CLOCK
  frames (ADR 0007). Reads inside an operation see the op's own dirty pages
  first.
- The pager is `RefCell`-based and single-threaded today (ADR 0007). Writers
  take `&mut`, and `Database` owns one `Pager`.
- `lsn = base_lsn + WAL offset`. A commit appends one record and the pager
  checks that the LSN it expects matches the WAL tail.
- Page 0 (file header), the catalog root at page 1 and the free list are
  shared by every model. Any write that allocates or frees a page touches
  them.
- Two processes can open the same database path today. Nothing stops them.
  With a WAL this corrupts the file.

Phase 9 therefore has to answer two questions: how a transaction maps onto
the existing operation machinery, and how concurrent users are kept apart.
This is the material of _Database Internals_ Ch. 5 (Transaction Processing and
Recovery): concurrency control, isolation levels, locks, deadlocks, MVCC and
ARIES. Section names are cited from memory; verify against the book.

## Options considered

### 1. Isolation level

- **Read committed or snapshot isolation for everyone.** Needs versioned
  pages or document versions, which the engine does not have.
- **Serializable by serial execution.** One transaction runs at a time, so
  every history is trivially equal to a serial one. No anomalies (dirty read,
  lost update, write skew, phantom). Readers wait for, or are refused by,
  the writer.

**Chosen:** serializable via serial execution. Readers get snapshot isolation
later, together with MVCC (option 2). Until then there are no concurrent
readers at all.

### 2. Concurrency control

- **Collection-level strict 2PL.** Rejected. Page 0, the catalog and the
  allocator are shared by all models, so two "independent" transactions still
  conflict on them. The lock manager would need an ordering for those shared
  resources, and a false sense of parallelism would result.
- **Page-level strict 2PL.** Rejected. The B+Tree root and the free list are
  hot pages that every write touches, so the parallelism is small, and the
  cost is a lock manager, shared/exclusive modes, upgrades and deadlock
  handling.
- **Document-level MVCC.** Rejected. The document is not the unit of storage
  and the unit of recovery. Versions would have to live inside B+Tree leaves
  and index entries, and the garbage collector has no home yet.
- **Optimistic concurrency control (OCC).** Rejected. Validation needs read
  and write sets per transaction, and a conflict wastes the work. The workload
  has no concurrency to justify it.
- **MVCC with page-level snapshot readers and a single writer** (SQLite WAL
  and LMDB style). The best long-term fit, but it needs zero-copy frame
  guards, a reader registry and WAL-index lookups. **Deferred** until after
  Phase 11 (server).
- **Database-level exclusive lock.** One lock for the whole database, held
  from `begin` to `commit` or `abort`. It is strict 2PL in its degenerate
  form: one lock, exclusive mode only, released at the end.

**Chosen:** the database-level exclusive lock. It has two layers.

- **In process.** `Database` methods take `&mut self`, and the `Pager` allows
  one open transaction at a time. A second `begin` fails with
  `TransactionInProgress`. The borrow checker enforces most of this at
  compile time.
- **Across processes.** `Pager::create` and `Pager::open` take an exclusive
  `File::try_lock` (std) on the database file, before recovery runs. If the
  lock is held, they fail with `PagerError::Locked`.

### 3. Deadlocks

- **Detect them** (wait-for graph) or **prevent them** (lock ordering,
  timeouts).
- **Impossible by design.** There is one lock, `try_lock` never waits, and
  there are no shared modes and no upgrades. A transaction can only fail to
  start, and it never blocks while it holds something.

**Chosen:** impossible by design. Phase 11 adds lock-wait and transaction
timeouts when a server can have many clients.

### 4. Kind of file lock

- **A lock file next to the database** (`<db>-lock`). Needs cleanup after a
  crash, and a stale lock is ambiguous.
- **`File::try_lock` on the database file itself** (std, no dependency). The
  operating system releases it when the process dies, so there are no stale
  locks. It is advisory on unix (only cooperating processes are stopped) and
  mandatory on Windows (other handles cannot read or write the locked file).
  The Windows behaviour goes under the cross-platform open decision in
  CLAUDE.md section 10.

**Chosen:** `File::try_lock` on the database file. The lock is taken before
recovery, so two processes never recover the same WAL.

### 5. WAL record shape

- **Write records at `begin` and for each statement**, then a commit mark.
  This needs new record types, a recovery rule for open transactions and
  undo (steal).
- **One `PageImages` record per transaction, written at commit.** Begin and
  abort write nothing. The record is the same type that one operation writes
  today, with more pages in it.

**Chosen:** one record per transaction, at commit. With no-steal, uncommitted
pages stay in `OpState.dirty`, and an abort is "drop `dirty` and restore
`header_before`". Recovery and the WAL format do not change, so there is no
format ADR, and the crash scenarios S1 to S10 in `tests/crash.rs` stay valid.
A commit-time check `op.lsn == wal.next_lsn()` is optional, as a guard for the
LSN invariant. ADR 0006 amendment 3 and ADR 0007 amendment 1 are written in
step 8 of the roadmap, not now.

### 6. What a failed statement does inside a transaction

A statement is one outermost joined `atomic` call (for example one
`insert`, or one `update_many`). When it returns an error, the pages it
staged are already in `OpState.dirty` and cannot be separated from the
earlier statements, because there are no savepoints.

- **Roll back only that statement.** Needs savepoints or an undo log.
  Deferred.
- **Keep the partial changes and let the caller go on.** Unsafe: a half
  applied `update_many` or a half built index would be committed.
- **Doom the transaction if the statement staged at least one page.** After
  that, reads, writes and `commit` return `TransactionAborted`. `commit`
  closes the transaction as an abort. A statement that fails before staging
  any page (a validation error, a duplicate `_id` found before a write,
  `NotFound`) leaves the transaction usable.

**Chosen:** doom the transaction when the failed statement staged one or more
pages. `OpState` gains `explicit` (opened by `begin_transaction`),
`in_statement` (an outermost statement is running), `writes` (pages staged by
the current statement) and `doomed`. The rule is subtle, so it gets its own
tests. Savepoints are deferred.

### 7. Size of a transaction

- **A new limit** (`max_transaction_pages`) with a typed error.
- **No new limit.** The whole transaction is in memory (no-steal), and it ends
  as one WAL record. The record's length field limits it to about 4 GiB, the
  same limit as `drop_model` and `create_index` (ADR 0014). A transaction that
  reaches `RecordTooLarge` at commit closes as an abort.

**Chosen:** no new limit. `max_transaction_pages` is deferred. Memory use is
proportional to the pages a transaction touches.

### 8. Threads and the buffer pool

- **Replace `RefCell<BufferPool>` with a lock** and make `Pager` `Sync`.
  Needed only for concurrent readers, which do not exist yet.
- **Keep `RefCell`.** `Pager` and `Database` stay `Send` and `!Sync`. They can
  move to another thread but cannot be shared. A compile-time test,
  `assert_send::<Database>()`, protects the `Send` part from regressions.
  Zero-copy frame guards come with MVCC.

**Chosen:** keep `RefCell`, add the `assert_send` test.

### 9. API shape

- **A RAII guard** (`Transaction<'a>`) that aborts on drop. Nicer to use, but
  it borrows `&mut Database`, so every `Database` method would need a twin on
  the guard, or a deref. Deferred.
- **Explicit methods and a closure helper.**
  - `Pager::{begin_transaction, commit_transaction, abort_transaction,
    in_transaction}`.
  - `Database::{begin, commit, abort, in_transaction, transaction(closure)}`.
    `transaction` begins, runs the closure, commits on `Ok` and aborts on
    `Err`.
  - `StorageEngine` (the trait) is unchanged.
  - `Pager::atomic` is reimplemented on `begin_op` / `commit_op` /
    `abort_op`. Inside an explicit transaction, `atomic` joins the open
    operation and `commit_op` does not write.

**Chosen:** explicit methods and the closure helper, with no RAII guard.
`Database::drop` aborts an open transaction first, then checkpoints. This is a
behaviour change from today and is in the risks.

### 10. What is allowed inside a transaction

- **Reads, writes and DDL** (`create_model`, `drop_model`, `create_index`,
  `drop_index`) all join the transaction. DDL is already one atomic operation,
  so it composes.
- **`checkpoint`, `sync` and `set_pool_capacity`** are refused with
  `OperationInProgress`. A checkpoint would write committed pages and
  truncate the WAL while uncommitted pages are pending, and a pool resize
  could drop frames that hold state the operation relies on.

**Chosen:** the split above.

### 11. REPL

- **No transaction commands.** The REPL could not test the feature by hand.
- **`begin`, `commit`, `abort`.** If the REPL exits or reaches EOF while a
  transaction is open, it prints `transaction aborted`.

**Chosen:** the three commands. The REPL is throwaway tooling, so this needs
no extra decision.

### 12. Tests

- Extend the model-based crash test `tests/crash_model.rs` with a
  `Txn { ops, commit }` step, so a crash can land inside a multi-operation
  transaction, and the recovered state must equal the model with either all
  or none of it.
- A new `tests/txn_crash.rs` for targeted crash points: crash before commit,
  during the record write, after the record and before the checkpoint.
- A new `tests/catalog_transactions.rs` for models, indexes and DDL inside
  transactions.
- Pager unit tests for begin, commit, abort, `TransactionInProgress`,
  doom, and the refused operations.

**Chosen:** all four.

## Decision

- Isolation is serializable by serial execution (option 1). Readers get
  snapshot isolation later with MVCC.
- Concurrency control is one database-level exclusive lock (option 2):
  `&mut Database` plus one open transaction per `Pager` in process, and
  `File::try_lock` on the database file across processes
  (`PagerError::Locked`, taken before recovery). MVCC with page-level
  snapshot readers and one writer is deferred until after Phase 11.
- Deadlocks cannot happen (option 3). Lock-wait and transaction timeouts
  come in Phase 11.
- The file lock is advisory on unix and mandatory on Windows (option 4).
- One `PageImages` WAL record per transaction, written at commit. Begin and
  abort write nothing. The WAL format and recovery do not change (option 5).
- A statement that fails after staging one or more pages dooms the
  transaction (option 6).
- No new size limit. `RecordTooLarge` at commit closes as an abort
  (option 7).
- `RefCell<BufferPool>` stays. `Pager` and `Database` are `Send` and
  `!Sync` (option 8).
- API as in option 9. The `StorageEngine` trait is unchanged. There is no
  RAII guard.
- Reads, writes and DDL are allowed in a transaction. `checkpoint`, `sync` and
  `set_pool_capacity` are refused with `OperationInProgress` (option 10).
- REPL commands `begin`, `commit`, `abort` (option 11).
- Tests as in option 12.
- No new dependencies, no `unsafe`, and no change to the WAL format, the
  recovery algorithm, the node format, the document format or the file header.

## Consequences

- There is no concurrency. One transaction at a time, and a second process
  that opens the same file gets `PagerError::Locked`. This is the price of the
  simple isolation story.
- The whole transaction is held in memory until commit (no-steal), and it ends
  as one WAL record of about 4 GiB at most. Large bulk loads must be split by
  the caller.
- A failed statement can doom the transaction. The caller must abort and
  retry. The error is `TransactionAborted`. Savepoints would lift this.
- The file lock makes any test that opens one path twice at the same time
  fail with `Locked`. Those tests must close the first handle, or use a copy.
- `Database::drop` now aborts an open transaction before the checkpoint. A
  caller that relied on drop to commit pending work (there was none, since an
  operation is atomic) sees no change, but the order is new.
- The lock is advisory on unix. A process that ignores it can still corrupt
  the file. It is mandatory on Windows, where it also blocks reads from other
  handles (for example a backup tool).
- The LSN invariant (`lsn = base_lsn + WAL offset`) now spans a whole
  transaction. A transaction that stages pages and then fails to append must
  leave the WAL tail untouched, or later records get the wrong LSN.
- Crash safety is unchanged in kind: a crash before the commit record loses
  the transaction, a crash after it keeps all of it. Torn records are already
  handled by the CRC check.
- Not in scope (see the Phase 9 roadmap): MVCC and concurrent readers, finer
  locks, savepoints, steal and undo, chunked `drop_model` and `create_index`,
  group commit, `max_transaction_pages`, a RAII guard, timeouts and
  transactions on the `StorageEngine` trait.

## Amendments

Recorded at step 8 (2026-12-09), from the code as built. The decisions above
stand. These notes record where the implementation differs from the plan.

### Amendment 1: implementation notes (Phase 9)

- A read on a doomed transaction through the B+Tree arrives as
  `CatalogError::Engine(BTreeError::Pager(PagerError::TransactionAborted))`,
  not as a bare `PagerError`, because the B+Tree wraps pager errors. The
  behaviour is the one the decisions describe (reads, writes and `commit`
  return `TransactionAborted`). Callers that match on the error must unwrap
  the layers.
- `Pager::create` on a path whose `<db>-wal` already exists returns
  `Io(AlreadyExists)` before the file lock is taken (ADR 0006 amendment 1).
  A refused create therefore never reports `Locked`.
- The optional commit-time check `op.lsn == wal.next_lsn()` was not added.
  The LSN invariant is kept by construction (a failed append leaves the WAL
  tail unchanged), and the transaction crash tests cover it. A cheap
  assertion can be added later if a bug needs it.
- The REPL maps a refused lock to `ReplError::InUse(PathBuf)`, so the user
  sees which database is in use. Other catalog errors are reported as before.
- The file lock is taken through `File::try_lock` in `lock_exclusive`
  (`src/storage/pager/disk.rs`). `WouldBlock` becomes `PagerError::Locked`,
  and any other error stays an I/O error. The lock is advisory on unix and
  mandatory on Windows (CLAUDE.md section 10).

### Amendment 2: the file lock while snapshots live (Phase 12)

ADR 0019 adds snapshots. The decisions above stand. Two points change.

- **The file lock lasts as long as a snapshot does.** The lock of section 4 is
  taken on the database `File`. That `File` lives in `Arc<Shared>`, and every
  `ReadHandle` and `DbSnapshot` holds that `Arc`. So a snapshot that outlives
  the writer keeps the file open and locked. `Pager::open` on the same path then
  returns `PagerError::Locked`, in the same process too. The test
  `a_snapshot_outlives_the_pager` checks this.
- **Reads leave the database lock.** Idle reads and streams in the server run on
  snapshots and take no database lock (ADR 0017, amendment 2). Writes, DDL,
  `Begin` and `Checkpoint` still take it, as section 2 and section 9 say.
  `Verify` runs on a snapshot (ADR 0019, Q14).

### Amendment 3: the file lock on Windows (2026-12-25, Phase 13)

The decisions above stand. The lock of section 4 now works on every platform.

- **Tested on Windows.** The standard library maps `File::try_lock` to
  `LockFileEx` on Windows. `tests/pager_lock.rs` checks that another handle that
  reads the open database file gets error 33 (`ERROR_LOCK_VIOLATION`), and that
  the WAL file can still be read. CI runs the test on Windows.
- **The open decision is closed.** Section 4 pointed to the cross-platform open
  decision in AGENTS.md section 10. That decision is closed by ADR 0021, which
  keeps the lock on the whole file.
