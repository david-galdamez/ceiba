# AGENTS.md

Guidelines for AI agents (Claude Code and others) working on this repository.
Read this whole file before doing any work.

## 1. Project context

This is a document database written from scratch in Rust (see
[README.md](README.md)). It starts as a key-value storage engine and grows into
a MongoDB-style document database with models (collections), validation,
indexes, ACID transactions, a binary TCP protocol, and later vector tables.

**The owner is learning.** They are reading *Database Internals*. Agents write
the code and explain it; the owner reviews every change and learns from it.
See section 3.

## 2. Language

Everything is in **English**: code, identifiers, comments, docs, commit
messages, ADRs, and PR descriptions. (Chat with the owner can be in Spanish.)

## 3. Ownership: who writes what

### Core database code: agents write it, the owner reviews it

Core areas:

- Storage engine: pager, page layout, B+Tree, buffer pool, WAL, recovery
- Document binary format and encoding/decoding
- Catalog, models, and validation
- Query engine, filters, aggregations
- Indexes
- Transactions and concurrency control
- Wire protocol and server internals
- Vector tables and the ANN index

For these areas, agents:

- Implement only what an approved plan covers, one plan step per commit.
- Keep each change small enough for the owner to review in one sitting.
- Write the tests together with the code.
- Explain each change for review: what it does, why, the trade-offs, and
  references to *Database Internals* chapters when possible.

The owner reviews every change before it is committed and may take over any
step to write it themselves.

### Supporting code: agents may write it (after plan approval)

- CI configuration, tooling, scripts
- Test harnesses, benchmarks, fixtures
- The throwaway test REPL and CLI plumbing
- Documentation

## 4. Agent workflow

Work is always done through **sub-agents**, each with a fixed role:

| Step | Role                       | Model      | Output                                    |
|------|----------------------------|------------|-------------------------------------------|
| 1    | Planning / design          | **Opus**   | Written plan: files, steps, trade-offs    |
| 2    | **Owner approves the plan**| Owner      | Approved, changed, or rejected plan       |
| 3    | Implementation             | **Sonnet** | Code changes that follow the approved plan|
| 4    | Verification               | Sonnet     | `fmt`, `clippy`, and `test` all passing   |
| 5    | Documentation + commit msg | **Haiku**  | Updated docs and a proposed commit message|
| 6    | **Owner approves commit**  | Owner      | Commit is created only after approval     |

Rules:

- **Never start implementation without an approved plan.**
- **Never commit, push, or open a PR without the owner's explicit approval.**
  Show the diff summary and the proposed message, then wait.
- If the implementation must leave the approved plan, stop and go back to step 2.
- For core components (section 3), step 6 includes the owner's code review.
  Present a short review guide with the diff: what changed, why, and what to
  check.

## 5. Rust rules

### 5.1 References and slices first

Always prefer borrowing: `&T`, `&mut T`, `&[T]`, `&str`, and lifetimes on
structs that view into buffers (for example a `DocumentRef<'a>` over a page
slice).

When borrowing seems impossible, **study the case before giving up**. Try, in
this order:

1. Restructure ownership or scope (split borrows, shorter borrows, reorder code).
2. Explicit lifetimes and borrowed views into existing buffers.
3. Indices or offsets into a buffer instead of references.
4. `Cow<'a, T>` when only some paths need ownership.
5. Arena or slab allocation.
6. Only then: owned data (`clone`, `to_owned`, `String`, `Vec`) or shared
   ownership (`Rc`/`Arc`).

If step 6 is needed, **write an ADR** (section 7) explaining which alternatives
were tried and why they failed. Get the owner's approval before merging.

### 5.2 No panics

`Cargo.toml` enforces strict Clippy lints (`pedantic`, `nursery`, and denies
`unwrap`, `expect`, `panic`, indexing, unchecked arithmetic, `as` casts, and more).

- Use `Result` and typed errors (`thiserror`) for library code. `anyhow` is
  only for binaries.
- Use `.get()`, `checked_*`/`saturating_*`/`wrapping_*`, `try_from`/`try_into`.
- Never weaken lints in `Cargo.toml`.
- `#[allow]` is forbidden. If a lint must be suppressed, use
  `#[expect(lint, reason = "...")]` at the narrowest scope, and only with the
  owner's approval.

### 5.3 `unsafe`

`unsafe` is allowed **only** with:

1. An ADR justifying why safe code is not enough (performance, mmap, aligned
   buffers, etc.).
2. The owner's explicit approval.
3. A `// SAFETY:` comment on every `unsafe` block, explaining the invariants.
4. Tests that exercise the unsafe code paths.

Keep `unsafe` in small, isolated modules with safe public APIs.

### 5.4 Style

- `cargo fmt` formatting.
- Small modules with clear responsibilities, following the layers in the README.
- Public items have doc comments (`///`).
- Async code uses `tokio`. The storage layer stays runtime-agnostic where
  practical.

## 6. Tests and CI

Tests are mandatory, and all checks must pass before every commit:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

- Unit tests next to the code (`#[cfg(test)]`), integration tests in `tests/`.
- Property-based tests (`proptest`) for encoders/decoders, page layouts, and
  B+Tree invariants.
- Crash/recovery tests for the WAL (`tests/crash.rs`, `tests/crash_model.rs`)
  with every change to the WAL, recovery or write order.
- The CI pipeline in the git repository runs the same checks. A red CI is never
  merged.

## 7. Architecture Decision Records (ADRs)

Significant decisions go in `docs/decisions/NNNN-short-title.md`:

```markdown
# NNNN. Title

- Status: proposed | accepted | superseded by NNNN
- Date: YYYY-MM-DD

## Context
## Options considered
## Decision
## Consequences
```

ADRs are required for: owned data instead of references (5.1), any `unsafe`
(5.3), lint suppressions, new dependencies, and on-disk or wire format changes.

## 8. Commits

- [Conventional Commits](https://www.conventionalcommits.org/): `feat`, `fix`,
  `refactor`, `docs`, `test`, `perf`, `chore`, `ci`.
- One logical change per commit, with an imperative subject of 72 characters or less.
- Haiku drafts the message; the owner approves it before the commit is created.
- No AI attribution: never add `Co-Authored-By` trailers for Claude or any
  other AI to commits or PRs.

## 9. Decisions already made

| Topic                 | Decision                                              |
|-----------------------|-------------------------------------------------------|
| Storage structure     | B+Tree, behind a `StorageEngine` trait                |
| Files                 | One file per database, fixed-size pages               |
| Durability            | WAL + crash recovery                                  |
| Data model            | Database → Models (collections) → Documents           |
| Catalog | Catalog B+Tree at page 1 (`catalog_root`) maps model names to descriptors (root page, optional schema); one B+Tree per model (ADR 0010) |
| Validation            | Per-model JSON Schema subset (ten type names), checked on insert and replace, fixed at creation (ADR 0011) |
| Document format       | Custom binary format, in-place field access           |
| Document `_id`        | UUID                                                  |
| Query language | JSON filters (MongoDB-style) over borrowed documents, planner over `_id` and secondary indexes, push executor; aggregation pipeline (`$match`, `$project`, `$skip`, `$limit`, `$sort`, `$count`, `$group`) with blocking stages capped at 100 MiB and index-backed `$sort` (ADRs 0012, 0016); `$set`/`$unset`/`$inc` rebuild-on-write, one atomic per multi-document write (ADR 0013) |
| Indexes | Index descriptors inside the model descriptor, one B+Tree per index with key `enc(fields) ++ _id` and empty value; order-preserving encoding equal to `order::compare`; single-field, compound, unique (prefix probe); maintained in the same atomic operation as the document; arrays rejected; planner picks index scans; REPL `create-index`, `drop-index`, `indexes` (ADR 0014) |
| Transactions | ACID, multi-document. Serializable through a database-level exclusive lock: `&mut Database` in process and `File::try_lock` on the database file across processes (`PagerError::Locked`); one `PageImages` WAL record per transaction, written at commit; a failed statement that staged a page dooms the transaction (`TransactionAborted`); DDL inside transactions; reads run on snapshots and never wait for the writer (ADR 0015, ADR 0019) |
| Concurrency control | MVCC readers (ADR 0019, option C): an in-process WAL index over the existing WAL, one snapshot per autocommit read, read-only transactions (`BeginRead`), one writer. No cross-process readers and no `-shm` file (option A, rejected for now) |
| Networking            | Async `tokio` server (128 connections, writes in `spawn_blocking` over `Arc<tokio::sync::Mutex<Database>>`, reads on snapshots without it), custom binary protocol v1, blocking `std::net` client (ADR 0017, ADR 0018, ADR 0019) |
| Server                | Connection-scoped transactions (disconnect aborts, idle 30 s then `TxnLost`), lock wait 5 s for writes and `Begin` (`LockTimeout`, retryable), streams and reads on snapshots, snapshot age 60 s (`SnapshotTooOld`, retryable), stop with a final checkpoint (skipped after 5 s if a reader holds a snapshot), fatal `Poisoned` (ADR 0017, ADR 0019) |
| Wire protocol         | Version 1 frozen (ADR 0018; amendment 2 adds `BeginRead` `0x43` and codes 407 to 409 within it): 12-byte LE header with `request_id` and `MORE`, `body_len` checked before allocating, positional typed bodies with ADR 0008 documents, stable `u16` error codes by category, `txn_state` in every `Error`; driver guide in `docs/guides/wire-protocol.md` |
| Binaries              | `se-server` and `se-client` in `src/bin` (placeholder names, ADR 0017); the REPL (`storage-engine-rs`) stays as a test tool |
| Vectors               | Dedicated vector tables (future)                      |
| Page size             | 4 KiB default, stored in file header (ADR 0001)       |
| Pager file format | Common page header, file header on page 0, slotted pages with positional slots (ADR 0003) |
| Free pages | LIFO linked free list through the free pages (ADR 0003) |
| Compaction | Live cells copied to a scratch buffer, then rewritten in logical order (ADR 0004) |
| B+Tree node format | Leaf/internal/overflow page types over the slotted layout, stable root page id, right leaf links only, whole values in overflow chains, file header v2 with `catalog_root` (ADR 0005) |
| WAL and recovery | Separate `<db>-wal` file, one record of full page images per operation or per transaction (`Pager::atomic`; B+Tree `create`/`put`/`delete` are one operation each; ADR 0015), redo only, no-steal/no-force, `lsn = base_lsn + WAL offset`, checkpoint past 4 MiB, on `sync()`, after recovery and on drop, deferred while a snapshot is behind the WAL end; the database file changes only at checkpoint and recovery, and a checkpoint copies from the WAL and resets it after the database fsync (ADR 0006 amendment 4, ADR 0005 amendment 5, ADR 0019) |
| REPL storage | REPL data in a database file (`repl.db` by default) with the catalog at page 1; models are found by name (`create-model`, `drop-model`, `insert`, `replace` takes an id, `find`, `delete`, `scan`); `set`/`get` removed; in-memory store removed; writes are durable through the WAL (no checkpoint per write), `checkpoint` command, recovery reported on open, a `-wal` without its database is refused (`StaleWal`) |
| Buffer pool | CLOCK page cache inside the pager, 1024 frames by default (`set_pool_capacity`, 0 = no cache), copy-out reads, clean frames only with the LSN of their image (eviction never writes), readers fill it with the latest version, uncommitted pages stay in the op map (no-steal), shared behind a `Mutex` (ADR 0007, amendments 1 and 2; ADR 0019) |
| Document format | Version byte + container (u32 len, u32 count, 15-byte entries, key area, value area), keys sorted, LE except UUID, 10 types, 16 MiB / depth 100 limits, eager parse then borrowed reads; `_id` UUID v7 as the 16-byte B+Tree key and inside the document (ADR 0008) |
| JSON input | serde_json streaming visitor into DocumentBuilder, no tree; extended JSON ($uuid/$date/$binary/$float) is an opt-in mode for queries and REPL insert/replace, catalog stays plain; hand-written output (ADR 0009, amendment 1) |
| Platforms | Target: Linux, macOS and Windows. Today the code is unix-only (`std::os::unix::fs::FileExt` in the pager and WAL; CI runs on Ubuntu only). New code must not add platform-specific code without a `shortcut:` comment and an entry in the cross-platform open decision below |

## 10. Open decisions

- Concurrency control, what remains: cross-process readers (a `-shm` style
  wal-index, ADR 0019 option A), file header v3 with a checkpoint marker (ADR
  0019, Q12), and multiple writers. Writes still use one database-level exclusive
  lock (ADR 0015, ADR 0017).
- Project name and license.
- Cross-platform port: how to abstract positional file I/O (`read_exact_at`/
  `write_all_at` vs. Windows `seek_read`/`seek_write`), durable fsync on macOS
  (`F_FULLFSYNC`), OS randomness for UUIDs (`/dev/urandom` today), and adding
  macOS and Windows to CI. Known unix-only code: `src/storage/pager/disk.rs`,
  `src/storage/wal/log.rs`, `src/storage/wal/recovery.rs`, `src/document/uuid.rs`
  (UUID v7 randomness from `/dev/urandom`, used by the REPL and `se-client`),
  `src/bin/se-server.rs` (SIGTERM through `tokio::signal::unix`, under
  `cfg(unix)`, with a `shortcut:` note), and the tests `tests/pager_disk.rs` and
  `tests/pager_freelist.rs`.
  File lock: `File::try_lock` in `lock_exclusive` (`src/storage/pager/disk.rs`)
  is advisory on unix and mandatory on Windows, where other handles cannot
  read or write the locked file, so a backup tool cannot read the database
  while the engine has it open. The Windows port must keep this lock.
