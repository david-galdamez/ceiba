# Phase 9: Transactions

Status: done. All steps are closed on `feat/transactions`, and ADR 0015 is
accepted (step 8). Serializable transactions with `begin`, `commit` and `abort`
in the API and the REPL, a database-level lock across processes, and the doom
rule for a failed statement are in place. The implementation notes in ADR 0015
amendment 1 record the details fixed at close. The optional commit-time LSN
check was not added.

Goal: ACID, multi-document transactions. A caller opens a transaction, runs
reads, writes and DDL (`create_model`, `drop_model`, `create_index`,
`drop_index`), and then commits or aborts. A commit is one WAL record of full
page images (one `PageImages` record per transaction), so recovery restores
all of the transaction or none of it. Isolation is serializable by serial
execution: one transaction at a time, under a database-level exclusive lock.
The lock has two layers: `&mut Database` plus one open transaction per `Pager`
in process, and `File::try_lock` on the database file across processes.

The new work is in the pager (explicit transactions on top of the existing
operation machinery), the file lock in `Pager::create` and `Pager::open`, the
`Database` API and the REPL. The WAL format, recovery, the node format, the
document format, the file header and the `StorageEngine` trait do not change.
No new dependency, no `unsafe`.

Related decisions:

- [ADR 0015](../decisions/0015-transactions-and-concurrency-control.md)
  (transactions and concurrency control): the lock, the doom rule, the API and
  the WAL shape.
- [ADR 0006](../decisions/0006-wal-and-recovery.md) (WAL and recovery): one
  record per operation or per transaction, redo only, no-steal and no-force.
  Amendment 3 (explicit transactions) records the step 8 close.
- [ADR 0007](../decisions/0007-buffer-pool.md) (buffer pool): uncommitted
  pages stay in the op map, and the `RefCell` design. Amendment 1 records the
  MVCC follow-up for the `RefCell` design.
- [ADR 0014](../decisions/0014-secondary-indexes.md) (secondary indexes):
  `create_index` and `drop_model` are single atomic operations that now join a
  transaction.

Reading (_Database Internals_): Ch. 5 Transaction Processing and Recovery
(concurrency control, isolation levels, locks, deadlocks, MVCC, ARIES). Ch. 13
is about distributed transactions and is read only for Percolator, as an
example of snapshot isolation. Section names were cited from memory: verify
against the book.

## Decisions approved by the owner (2026-12-08)

1. **Isolation.** Serializable via serial execution (one transaction at a
   time). Readers get snapshot isolation later, with MVCC.
2. **Concurrency control.** A database-level exclusive lock, which is strict
   2PL in its degenerate form. In process: `&mut Database` plus one open
   transaction per `Pager` (`TransactionInProgress`). MVCC (page-level
   snapshot readers, a single writer, SQLite-WAL or LMDB style) is deferred
   until after Phase 11. Rejected: collection-level 2PL (page 0, the catalog
   and the allocator are shared), page-level 2PL, document-level MVCC, OCC.
3. **Cross-process lock.** `File::try_lock` (std) on the database file in
   `Pager::create` and `Pager::open`, before recovery. A held lock fails with
   `PagerError::Locked`.
4. **Deadlocks.** Impossible by design: one lock, `try_lock` never waits, no
   shared mode and no upgrades. Phase 11 adds lock-wait and transaction
   timeouts.
5. **Kind of lock.** `File::try_lock`. It is advisory on unix and mandatory on
   Windows (a note goes under the cross-platform open decision in CLAUDE.md
   section 10, at step 8). The OS releases it when the process dies.
6. **WAL record.** One `PageImages` record per transaction, written at commit.
   `begin` and `abort` write nothing.
7. **Abort and recovery.** No-steal keeps uncommitted pages in
   `OpState.dirty`. An abort drops `dirty` and restores `header_before`.
   Recovery and the WAL format do not change (no format ADR), and the
   scenarios S1 to S10 in `tests/crash.rs` stay valid. ADR 0006 amendment 3
   and ADR 0007 amendment 1 come in step 8. Optional commit-time check:
   `op.lsn == wal.next_lsn()`.
8. **Failed statement.** If a statement stages one or more pages and fails,
   the transaction is doomed. A statement boundary is the outermost joined
   `atomic`. `OpState` gains `explicit`, `in_statement`, `writes` and
   `doomed`. After that, reads, writes and `commit` return
   `TransactionAborted`, and `commit` closes the transaction as an abort. An
   error before any page is staged keeps the transaction usable. Savepoints
   are deferred.
9. **Size.** No new limit. `RecordTooLarge` (about 4 GiB) at commit closes the
   transaction as an abort.
10. **Threads.** Keep `RefCell<BufferPool>`. `Pager` and `Database` are `Send`
    and `!Sync`. A compile-time `assert_send::<Database>()` test guards it.
    Zero-copy frame guards are deferred with MVCC.
11. **API.** `Pager::{begin_transaction, commit_transaction,
    abort_transaction, in_transaction}`. `Database::{begin, commit, abort,
    in_transaction, transaction(closure)}`. No RAII guard. The
    `StorageEngine` trait is unchanged. `atomic` is reimplemented on
    `begin_op` / `commit_op` / `abort_op`. `Drop` aborts, then checkpoints.
12. **Allowed inside a transaction.** Reads, writes and DDL. `checkpoint`,
    `sync` and `set_pool_capacity` are refused with `OperationInProgress`.
13. **REPL.** `begin`, `commit`, `abort`. At exit or EOF with an open
    transaction, the REPL prints `transaction aborted`.
14. **Tests.** Extend `tests/crash_model.rs` with `Txn { ops, commit }`. New
    `tests/txn_crash.rs`. New `tests/catalog_transactions.rs`. Pager
    transaction tests.
15. **Deferred.** MVCC and concurrent readers, finer locks, savepoints, steal
    and undo, chunked `drop_model` and `create_index`, group commit,
    `max_transaction_pages`, a RAII guard, timeouts, and transactions on the
    `StorageEngine` trait.

## Design constraints

- A transaction is one WAL record. The pager must not write anything to the
  WAL or the database file before commit (no-steal).
- The LSN invariant (`lsn = base_lsn + WAL offset`) holds across a whole
  transaction. A commit that fails to append leaves the WAL tail unchanged.
- Nested `atomic` calls join the open operation. Inside an explicit
  transaction, the outermost statement is the doom boundary, and `commit_op`
  of a statement does not write the WAL.
- `abort` must restore the in-memory header (`header_before`) and drop every
  dirty page, so the pager equals its state at `begin`, including the page
  count and the free list head.
- The file lock is taken before recovery. A refused lock never touches the
  WAL.
- No panics, no unchecked arithmetic, no `as` casts (CLAUDE.md section 5.2).
- Every change to the WAL, recovery or write order adds crash tests
  (CLAUDE.md section 6).

## Steps

Each step is one commit, in order. Each commit passes `cargo fmt --check`,
`cargo clippy --all-targets -- -D warnings` and `cargo test`.

| # | Step | Goal | Reading | Status |
|---|---|---|---|---|
| 0 | ADR and roadmap | ADR 0015 (proposed), this file | Ch. 5 Transaction Processing (intro, ACID) | Done (`ecf0f08` docs: add phase 9 plan and ADR 0015) |
| 1 | Explicit pager transactions | `begin_transaction`, `commit_transaction`, `abort_transaction`, `in_transaction`; `atomic` on `begin_op` / `commit_op` / `abort_op`; refused `checkpoint`, `sync`, `set_pool_capacity` | Ch. 5 Recovery, Log Semantics | Done (`20718e9` feat(pager): add explicit multi-operation transactions) |
| 2 | Doom on failed statement | `OpState` gets `explicit`, `in_statement`, `writes`, `doomed`; `TransactionAborted` | Ch. 5 Concurrency Control | Done (`c8df782` feat(pager): abort transactions after a failed statement) |
| 3 | `crash_model` transactions | `Txn { ops, commit }` in `tests/crash_model.rs` | Ch. 5 Recovery, ARIES | Done (`7f16e57` test(wal): cover multi-operation transactions in the crash model) |
| 4 | Database API | `begin`, `commit`, `abort`, `in_transaction`, `transaction(closure)`; `assert_send::<Database>()` | Ch. 5 Isolation Levels | Done (`9998f84` feat(catalog): add multi-document transactions) |
| 5 | Transaction crash tests | `tests/txn_crash.rs`, `tests/catalog_transactions.rs` | Ch. 5 Recovery | Done (`8f12470` test(catalog): add crash tests for transactions) |
| 6 | File lock | `File::try_lock` in `Pager::create` and `Pager::open` before recovery; `PagerError::Locked`; fix tests that open a path twice | Ch. 5 Locks | Done (`4959868` feat(pager): lock the database file against other processes) |
| 7 | REPL | `begin`, `commit`, `abort`; `transaction aborted` at exit | — | Done (`0002fae` feat(repl): add begin, commit and abort commands) |
| 8 | Docs | ADR 0015 accepted; ADR 0006 amendment 3; ADR 0007 amendment 1; README roadmap row 9; CLAUDE.md sections 9 and 10 | — | Done (`7b99db0` docs: close phase 9 transactions) |

### Step 0: ADR and roadmap

- Files: `docs/decisions/0015-transactions-and-concurrency-control.md`
  (proposed), `docs/roadmap/phase-9-transactions.md` (this file).
- Docs only, no code.
- Commit: `docs: add phase 9 plan and ADR 0015`

### Step 1: Explicit pager transactions

- `src/storage/pager/`: `begin_transaction`, `commit_transaction`,
  `abort_transaction`, `in_transaction`. `atomic` is rewritten on
  `begin_op` / `commit_op` / `abort_op`, and joins an open transaction.
- A second `begin_transaction` returns `TransactionInProgress`. `checkpoint`,
  `sync` and `set_pool_capacity` return `OperationInProgress` while a
  transaction is open.
- Commit writes one `PageImages` record with every dirty page. Abort drops
  `dirty` and restores `header_before`. Optional check `op.lsn ==
  wal.next_lsn()`.
- Tests: commit makes all pages durable; abort leaves page count, free list
  and WAL end unchanged; reads inside see uncommitted pages; the refused
  operations; reopen after commit and after abort.
- Commit: `feat(pager): add explicit transactions`

### Step 2: Doom on failed statement

- `OpState` gains `explicit`, `in_statement`, `writes`, `doomed`. The outermost
  joined `atomic` is the statement boundary.
- A failed statement with `writes >= 1` sets `doomed`. Afterwards reads,
  writes and `commit_transaction` return `TransactionAborted`, and commit
  closes the transaction as an abort. A failure before any write keeps the
  transaction usable.
- Tests: a table of failing statements (before and after the first staged
  page); commit after doom; abort after doom; a usable transaction after a
  validation error.
- Commit: `feat(pager): abort transactions after a failed statement`

### Step 3: `crash_model` transactions

- `tests/crash_model.rs`: a `Txn { ops, commit }` step. The recovered state
  equals the model with all or none of the transaction applied.
- Commit: `test(wal): cover multi-operation transactions in the crash model`

### Step 4: Database API

- `Database::{begin, commit, abort, in_transaction, transaction}`. The
  closure helper commits on `Ok` and aborts on `Err`. `Drop` aborts an open
  transaction, then checkpoints.
- A compile-time `assert_send::<Database>()` test.
- Tests: inserts, updates and deletes across models in one transaction;
  `create_model`, `drop_model`, `create_index` and `drop_index` inside one;
  the closure helper on both outcomes; drop with an open transaction.
- Commit: `feat(catalog): add transaction API`

### Step 5: Transaction crash tests

- `tests/txn_crash.rs`: committed, aborted, doomed and DDL transactions; the
  WAL is cut at every record end, end + 1 and mid-record, and recovery must
  equal the snapshot of the last complete record.
  (`tests/catalog_transactions.rs` came with step 4.)
- Commit: `test(catalog): add crash tests for transactions`

### Step 6: File lock

- `Pager::create` and `Pager::open` call `File::try_lock` on the database file
  before recovery. A held lock returns `PagerError::Locked`.
- Fix the existing tests and tools that open one path twice at the same time.
- Tests: a second open fails with `Locked`; the lock is released on drop; a
  refused open leaves the WAL untouched.
- Commit: `feat(pager): lock the database file`

### Step 7: REPL

- `begin`, `commit`, `abort`. At exit or EOF with an open transaction, the REPL
  prints `transaction aborted`.
- Commit: `feat(repl): add begin, commit and abort commands`

### Step 8: Docs

- ADR 0015 accepted. ADR 0006 amendment 3 and ADR 0007 amendment 1. README
  roadmap row 9. CLAUDE.md section 9 (Transactions row) and section 10 (the
  Windows lock note under the cross-platform decision, and the concurrency
  control open decision updated).
- Commit: `docs: close phase 9 transactions`

## Known limits and follow-ups (expected)

- No concurrency. One transaction at a time, and a second process gets
  `PagerError::Locked`. MVCC with concurrent snapshot readers is deferred
  until after Phase 11.
- No savepoints. A failed statement that staged a page dooms the whole
  transaction.
- The whole transaction is in memory until commit (no-steal). There is no
  `max_transaction_pages`.
- A transaction is one WAL record, so it is limited to about 4 GiB
  (`RecordTooLarge` at commit closes it as an abort). `drop_model` and
  `create_index` have the same limit, and chunking them is deferred.
- No group commit. Each commit is its own WAL append and sync.
- No lock-wait or transaction timeouts (Phase 11).
- No RAII guard. A forgotten transaction is aborted by `Database::drop` or by
  the REPL at exit.
- No transactions on the `StorageEngine` trait.
- `Pager` and `Database` are `Send` and `!Sync`. Zero-copy frame guards come
  with MVCC.
- The file lock is advisory on unix, so a process that ignores it can still
  corrupt the file. It is mandatory on Windows.
- Risks to watch: the doom rule is subtle; the file lock breaks tests that
  open one path twice; the whole transaction lives in memory; there is zero
  concurrency; the LSN invariant must hold when a commit fails; and the
  `Drop` behaviour changes (abort, then checkpoint).
