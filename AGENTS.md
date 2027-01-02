# AGENTS.md

Guidelines for AI agents (Claude Code and others) working on this repository.

## 1. Project context

The project is Ceiba, a document database written from scratch in Rust (see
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
- For the chapters in `docs/internals/`, Sonnet writes and Opus checks each
  claim against the code, instead of Haiku.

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

- Small modules with clear responsibilities, following the layers in the README.
- Public items have doc comments (`///`).
- Async code uses `tokio`. The storage layer stays runtime-agnostic where
  practical.

## 6. Tests and CI

Tests are mandatory, and all checks must pass before every commit:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --lib
cargo test
```

- Unit tests next to the code (`#[cfg(test)]`), integration tests in `tests/`.
- Property-based tests (`proptest`) for encoders/decoders, page layouts, and
  B+Tree invariants.
- Crash/recovery tests for the WAL (`tests/crash.rs`, `tests/crash_model.rs`)
  with every change to the WAL, recovery or write order.
- The CI pipeline in the git repository runs the same checks (`cargo doc` on
  Linux only). A red CI is never merged. CI runs on Linux and macOS on every
  push and pull request. Windows runs only on pull requests to `main`, because
  it takes about 10 minutes.
- The Rust version is pinned in `rust-toolchain.toml`. Raise it on purpose, in
  its own commit, which also fixes any new clippy warnings.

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
- Feature PRs target `develop`, not `main`.
- No AI attribution: never add `Co-Authored-By` trailers for Claude or any
  other AI to commits or PRs.

## 9. Decisions already made

The ADRs in `docs/decisions/` are the source of truth, amendments included.
**Read the ADRs of an area before planning or changing it**, and do not reopen
an accepted decision without the owner.

| Area                                      | ADRs                         |
|-------------------------------------------|------------------------------|
| Page size, file format, free list         | 0001, 0003, 0004, 0023       |
| B+Tree nodes, overflow pages              | 0005                         |
| WAL, recovery, checkpoints                | 0006, 0015, 0019, 0023       |
| Buffer pool                               | 0007 (amendment 2), 0019     |
| Document format, `_id`, JSON input        | 0008, 0009                   |
| Catalog, models, validation               | 0010, 0011                   |
| Filters, updates, aggregation             | 0012, 0013, 0016             |
| Secondary indexes                         | 0014                         |
| Transactions, locking, MVCC readers       | 0015, 0019                   |
| Server, client, wire protocol (v1 frozen) | 0017, 0018, 0019             |
| Project and binary names                  | 0020                         |
| Platforms: files, durability, randomness  | 0021, 0022, 0023             |

Not covered by an ADR:

- Vectors will live in dedicated vector tables (future phase).
- The REPL (`ceiba-repl`) stays as a test tool.
- Target platforms are Linux, macOS and Windows. The code runs and is tested on
  all three in CI (Windows only on pull requests to `main`). Platform-specific
  code stays in small places:
  `src/storage/file_io.rs`, `sync_parent_dir` in
  `src/storage/pager/disk.rs`, and the stop signals in
  `src/bin/ceiba-server.rs`. New platform-specific code needs a `shortcut:`
  comment or an ADR (ADR 0021).

## 10. Open decisions

- Concurrency control, what remains: cross-process readers (a `-shm` style
  wal-index, ADR 0019 option A), and multiple writers. Writes still use one
  database-level exclusive lock (ADR 0015, ADR 0017).
- License.
- Durability after a power cut on Windows is not proven (ADR 0021, ADR 0023).
  A lost WAL name is reported when the database is opened, not repaired.
- An old WAL next to a newer database file is not detected. The header does
  not store the LSN of the last checkpoint (ADR 0019, Q12). This is studied
  again with backups in Phase 15.
