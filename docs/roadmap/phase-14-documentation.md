# Phase 14: documentation

Status: in progress. Steps 0 to 3 are done. Steps 4 to 14 are pending.
Steps 0 to 8 go in the first pull request to `develop`. Steps 9 to 14 go in the
second.

Goal: a user can run and query Ceiba without reading an ADR. A learner can
follow one write and one read through every layer, then open the right source
file.

## Non-goals

- No new features. Doc work that finds a bug reports it.
- No page per module, no second copy of byte layouts (rustdoc and ADRs).
- No book summary, MongoDB comparison, benchmarks or translations.
- No security or backup guides (Phase 15). Only the current warnings stay.
- No rewrites of old ADRs or roadmap files. ADR 0020 keeps them as history.

## Findings

The drift is in prose about behaviour, which tests cannot catch. The facts
below were checked against the code.

### Wrong or stale

| # | Where (file and section) | Claim | Reality |
|---|--------------------------|-------|---------|
| 1 | `README.md`, Concepts > Document types; ADR 0009 | `scan` and `query` output can be inserted again | False for `insert` and `replace`. Both write `_id` first, so the `_id` in the output gives `Duplicate key`. The test `insert_with_user_id_fails` pins this. |
| 2 | `docs/guides/wire-protocol.md`, "Streams: Batch, MORE, Done and Error" | A stream holds the database lock until its last frame | Only inside a write transaction. Other streams read from a snapshot (ADR 0017, amendment 2). |
| 3 | `docs/guides/wire-protocol.md`, "Transactions and timeouts" | During a transaction no other connection can run anything | Snapshot reads run. |
| 4 | `docs/guides/wire-protocol.md`, "Transactions and timeouts" | A failed write dooms the transaction | Only if the write failed after staging a page (`Database::commit` docs). |
| 5 | `README.md`, "Server and client" | Other connections wait for the lock | Only writes, DDL, `Begin` and `Checkpoint` wait. |
| 6 | `docs/guides/inspect-pager-file.md`, "The WAL file" and "Checkpoint" | Dirty frames, writes on eviction, write-through at capacity 0 | All reversed by ADR 0007, amendment 2. Frames are always clean. |
| 7 | `README.md`, Concepts > Queries | `$regex` and `$elemMatch` are "planned after Phase 10" | Stale. No later phase has them. |
| 8 | `README.md`, "Architecture" | "Today the pager, the B+Tree ... exist" | Phase 4 wording. |
| 9 | `README.md`, "Getting started": the list of atomic changes | Lists the atomic changes | Omits `create-index` and `drop-index`. |
| 10 | Top doc comment of `src/lib.rs`; module docs of `src/server/stream.rs`; commit comments in `src/storage/pager/disk.rs` | Crate is a "storage engine library"; streams always hold the lock; commit writes "then to the file"; "future readers" | All stale. |

### Duplicated

- Timeouts and limits, transaction rules and REPL commands are each written in
  two to four places: the README, the wire guide, ADRs, clap help and docs.

### Missing

- **Limits.** The user docs do not list:
  - model name rules;
  - 16 indexes per model, 8 fields per index, 1001-byte keys at 4 KiB pages;
  - 512 filter clauses, 10,000 `$in` values, 64 stages, 32 sort keys.
- **Index surprises.** A missing field counts as `null`, so two documents
  without a unique field collide. Arrays on an indexed path are rejected
  (ADR 0014, option 5).
- **Rust API.** Nothing explains `Database`, `query` or `Client`.
- **The system as it is now.** ADRs record history, and amendments reverse
  their text. Read from the top, ADR 0007 teaches the wrong invariant.

### Healthy and rustdoc

- All relative links and anchors resolve. The wire guide's 47 error codes and
  39 opcodes match the code.
- `cargo doc --no-deps --lib` with warnings denied reports 24 problems: 15
  redundant link targets, 6 links from public docs to private items, 2
  unresolved links and 1 ambiguous link. Step 2 fixes them.

## Documents

### Tree

| File | Reader | Contents | Sources |
|------|--------|----------|---------|
| `README.md` | All | What it is, status, quick start, concept tree, docs index, roadmap, development. The security warning in short form. | — |
| `docs/guides/getting-started.md` | User | Build; start the server and the client; model, insert, query, update, index, transaction, restart | `src/cli/`, both binaries |
| `docs/guides/data-and-queries.md` | User | Types and extended JSON; filters, arrays and null; projections; updates; schemas; indexes and `explain`; aggregation; MongoDB differences | `src/query/`, `src/catalog/schema.rs`, ADRs 0009, 0011 to 0014, 0016 |
| `docs/guides/reference.md` | User | Every command with syntax and output; binary options; all limits | `src/cli/commands.rs`, the constants |
| `docs/guides/operations.md` | User | The two files; durability; `checkpoint`, `verify`, `stats`; transactions and timeouts; stopping; `--recreate-wal`; platforms; "error message, what to do" | `src/server/config.rs`, ADRs 0015, 0017, 0019, 0021, 0023 |
| `docs/guides/rust-library.md` | User | Path dependency; embedded `Database`; building documents; queries; transactions; snapshots; `Client`; which modules are internal | `src/catalog/`, `src/query/`, `src/client/` |
| `docs/guides/wire-protocol.md` | Driver author | Corrections only | — |
| `docs/guides/inspect-pager-file.md` | Learner | Corrections only | — |
| `docs/internals/overview.md` | Learner | Layers; one insert and one find, step by step; the server's threads; reading order; glossary | `src/lib.rs`, `src/server/` |
| `docs/internals/pages-and-btree.md` | Learner | Page, slots, free list, node, split, merge, overflow, cursor | ADRs 0001, 0003 to 0005 |
| `docs/internals/durability.md` | Learner | WAL record, commit order, no-steal and no-force, buffer pool, checkpoint, recovery, a crash at each point | ADRs 0006, 0007 (am. 2), 0021, 0023 |
| `docs/internals/transactions-and-snapshots.md` | Learner | One writer, doom rule, WAL index, visibility, pinned readers, a worked timeline | ADRs 0015, 0019 |
| `docs/internals/documents-and-queries.md` | Learner | Document layout, catalog, index keys, planner, push executor, blocking stages | ADRs 0008, 0010, 0012 to 0014, 0016 |

The README moves its long sections to the guides. Each step's review guide
maps every moved block.

### Chapter template

Every `docs/internals/` chapter, in this order: the problem; the idea, with a
diagram; how Ceiba does it; "see it yourself" (a command or a test); where to
read the code (file and function); why (ADR links); book reading.

### One source per topic

Other documents link to the source and do not restate it.

| Topic | Source |
|-------|--------|
| User-visible behaviour | guides |
| Commands, options, limits | `docs/guides/reference.md` |
| Server timeouts | `docs/guides/operations.md`. The wire guide keeps its own table, because drivers need it. |
| Error codes, opcodes | `docs/guides/wire-protocol.md` |
| How it works now | `docs/internals/` |
| Why, and rejected options | ADRs |
| Exact byte layouts | ADRs and rustdoc |
| History | `docs/roadmap/` |

### Book references

The repo admits its section names were cited from memory (ADR 0019, amendment
1k; phases 7, 11 and 12). So:

- Chapters cite only chapter numbers and titles already used in the repo (Ch. 1
  to 6), with no section names or page numbers.
- The owner confirms each "Reading" line against the book. An unconfirmed line
  is deleted.

## Keeping the docs correct

Five automatic checks, with no new dependencies:

1. **Transcript test** (`tests/docs.rs`). Blocks fenced as `ceiba` are real
   `ceiba-repl` sessions. Rules for writers:
   - A line that starts with `$ ` is a command. The lines after it, up to the
     next `$ ` or the end of the block, are its exact output, blank lines
     included. A block starts with a command and is closed.
   - All the blocks of one file run in order, in one process, on one new
     database. A later block sees the data and the open transaction of the
     earlier ones.
   - Write every id in the output as `<uuid>`. In a command, `<uuid>` means the
     last id printed, by any command.
   - Only stdout is shown. A command that writes to stderr fails the test: a
     syntax error such as an unknown command or a missing argument, so it
     cannot be shown in a `ceiba` block. Use a `text` block.
   - `exit` is optional and must be the last command of the file. A file that
     ends inside a transaction must end with `exit`, followed by
     `transaction aborted`.
   - The output must be the same on every run and platform: no file paths, and
     take care with the counters of `stats` and `checkpoint`.
2. **Reference test.**
   - Every clap subcommand appears in `reference.md`, and the reverse. This
     goes in `src/cli/tests.rs`, because `Cmd` is private.
   - Every `--flag` in each binary's `--help` appears in `reference.md`.
   - Public limits match their constants. Private ones (1024 frames, the 4 MiB
     WAL threshold) are not checked; the reference names them.
   - `ErrorCode::ALL` (number, name, `retryable`) and the opcodes match the
     tables of the wire guide, both ways (`tests/docs.rs`, done in step 3). The
     opcodes are read from the source text of `src/protocol/`. The other tables
     and the prose of that guide are not checked.
3. **Link test** (`tests/docs.rs`). Relative links and anchors in every markdown
   file outside `target/` and hidden directories. External URLs are not
   checked, because that makes CI flaky. Anchors are checked in markdown
   targets only, and only `#` headings make anchors.
4. **Library guide as doctests.** `src/lib.rs` includes
   `rust-library.md` with `#[cfg(doctest)] #[doc = include_str!(...)]`.
   `cargo test` runs them.
5. **`cargo doc --no-deps --lib`** with `RUSTDOCFLAGS="-D warnings"`, on Linux
   only, in CI.

Cost: items 1 to 4 add seconds to `cargo test` (`tests/docs.rs` takes less than
one today). Item 5 takes 3 seconds in CI, where clippy already checked the
dependencies, and about 14 seconds from nothing on a 12-core machine. Push runs
take about 4 to 5 minutes today.

Rule for AGENTS.md: a change to a command, option, limit, error code or
documented behaviour updates its source document in the same commit. Tests
cover lists and output. Prose is covered by review only.

## Decisions

All five were approved by the owner as written here.

| # | Decision | Reason |
|---|----------|--------|
| D1 | Sonnet writes the `docs/internals/` chapters. Opus checks each claim against the code. AGENTS.md section 4 gets a rule for this. | The chapters explain lock order, visibility and crash windows. That is too hard for Haiku. |
| D2 | Five internals chapters: overview, pages and B+Tree, durability, transactions and snapshots, documents and queries. | ADRs cannot teach the current state. One chapter per layer is too much to keep up to date. |
| D3 | Correct the docs. `insert` keeps its behaviour and does not accept `_id`. | Changing `insert` changes behaviour. That needs its own plan. |
| D4 | Plain markdown, not mdBook. | GitHub renders it, links to code and ADRs work, and there is no site to host. The tree can become an mdBook later with one `SUMMARY.md`. |
| D5 | The five automatic checks in "Keeping the docs correct". Not `missing_docs`. | `missing_docs` checks that a comment exists, not that it is true. |

Pull requests, both to `develop`, one commit per step:

- **PR 1:** steps 0 to 8 (the guides and the checks).
- **PR 2:** steps 9 to 14 (the internals chapters and the close).

Per AGENTS.md section 8, commits and pull requests carry no AI attribution.

## Steps

Every step passes `cargo fmt --check`, `cargo clippy --all-targets -- -D
warnings` and `cargo test`. The "claims list" is the review guide's list of
each factual claim with its file and function. Opus checks it against the code.
It is not committed.

| Step | Change | Verified by | Role | Status |
|------|--------|-------------|------|--------|
| 0 | This file. The README row 14 links to it. | Review | Haiku | Done |
| 1 | Fix findings 1 to 9 in place. Add a dated correction to ADR 0009. | Each fix cites the code in the review guide | Haiku; Sonnet checks | Done |
| 2 | Fix finding 10 and the 24 rustdoc problems. Add `cargo doc` to CI. | `cargo doc` with warnings denied is clean. The CI time is noted. | Sonnet | Done |
| 3 | `tests/docs.rs`: the link test and the transcript runner. Error code and opcode checks. | Break one link and one transcript output by hand. Both must fail. | Sonnet | Done |
| 4 | `docs/guides/getting-started.md` | Transcript test | Haiku | Pending |
| 5 | `docs/guides/data-and-queries.md`. Remove the moved README text. | Transcript test | Haiku | Pending |
| 6 | `docs/guides/reference.md` and its tests. Remove the moved README text. | Reference test | Sonnet (tests); Haiku (text) | Pending |
| 7 | `docs/guides/operations.md`. Remove the moved README text. | The owner follows the `--recreate-wal` section | Haiku; Sonnet checks | Pending |
| 8 | `docs/guides/rust-library.md` as doctests | `cargo test --doc` | Sonnet | Pending |
| 9 | `docs/internals/overview.md`. The README is reduced to its final form. | Claims list; second check; links | Sonnet writes; Opus checks | Pending |
| 10 | `docs/internals/pages-and-btree.md` | Claims list; second check; owner review | Sonnet writes; Opus checks | Pending |
| 11 | `docs/internals/durability.md` | Same as step 10 | Sonnet writes; Opus checks | Pending |
| 12 | `docs/internals/transactions-and-snapshots.md` | Same as step 10 | Sonnet writes; Opus checks | Pending |
| 13 | `docs/internals/documents-and-queries.md` | Same as step 10 | Sonnet writes; Opus checks | Pending |
| 14 | Close: README status and row 14; AGENTS.md rule and docs map; this file set to done | All checks | Haiku | Pending |

Step 5 is the largest guide. If its diff is too big for one sitting, split it
at "Indexes". The guides come first, because they empty the README.

## Risks

- **Confident but wrong prose.** Findings 2 to 6 survived the close of Phase
  12. Mitigation: the claims list and the second check.
- **Docs rot in Phases 15 and 16.** Mitigation: one source per topic, and no
  line numbers in docs.
- **Lost content in the move.** Steps 5 to 7 map each removed README block to
  its new place.
- **Rustdoc fixes in step 2.** If they grow, split them from the CI change.
- **Old anchors.** Links such as `README.md#updates` may break. The link test
  covers only links inside the repo.
