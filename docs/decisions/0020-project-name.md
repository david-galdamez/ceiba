# 0020. Project name

- Status: accepted
- Date: 2026-12-22

## Context

The project used working names since Phase 0: the crate `storage-engine-rs`, the
binaries `se-server` and `se-client`, and the magics `STENGDB\0`, `STENGWAL` and
`STNP`. AGENTS.md section 10 kept the name as an open decision. The owner chose
**Ceiba**, a tree that is sacred in Maya culture, which fits an engine built on
B+Trees.

The rename comes before the macOS and Windows port and before the user
documentation, so that both are written once, with the final names.

Two older texts disagree about the protocol magic. ADR 0017 (section 8) and the
Phase 11 roadmap (decision 11) call `STNP` a placeholder that changes when the
project gets its name. ADR 0018 (amendment 1) froze protocol version 1 later,
with `STNP` in it. This ADR settles that.

Nobody has used the database yet, so there are no database files or clients to
keep compatible with. This is the cheapest moment to change the magics: later,
every change to them would break someone.

On 2026-12-22 the crate names `ceiba`, `ceiba-server` and `ceiba-client` were
not registered on crates.io. Two small unrelated projects use a similar name: a
PHP query builder (`ceibacore/ceiba-db`) and a web service for scientific data.
Trademarks were not checked.

## Options considered

### What to rename

- **Everything, magics included.** No trace of the old name. Every database and
  WAL file created before is rejected with `BadMagic`, and so is a client built
  before. Today that costs nothing but creating local files again. Reading both
  magics would avoid even that, at the cost of code and tests that have no other
  use.
- **Names people see, but not the magics.** Old files and clients keep working,
  but there are none to protect, and the bytes `STENG` and `STNP` would stay
  forever as a historical detail.
- **Nothing.** No work, but the documentation and any release would carry a
  working name.

### Name of the REPL binary

- `ceiba-repl`: says what it is.
- `ceiba`: short, but it takes the best name for a test tool, and a binary with
  the same name as the library collides in the `cargo doc` output.

## Decision

Rename everything, the magics included.

| Item                         | Old                              | New                     |
|------------------------------|----------------------------------|-------------------------|
| Project                      | storage-engine-rs (working name) | Ceiba                   |
| Package and library          | `storage-engine-rs`              | `ceiba`                 |
| Server binary                | `se-server`                      | `ceiba-server`          |
| Client binary                | `se-client`                      | `ceiba-client`          |
| REPL binary                  | `storage-engine-rs`              | `ceiba-repl`            |
| Server name in `HelloOk`     | `storage-engine-rs/<version>`    | `ceiba/<version>`       |
| Client name in `Hello`       | `storage-engine-rs-client/<version>` | `ceiba-client/<version>` |
| `ceiba-server --db` default  | `se.db`                          | `ceiba.db`              |
| Database magic               | `STENGDB\0`                      | `CEIBADB\0`             |
| WAL magic                    | `STENGWAL`                       | `CEIBAWAL`              |
| Protocol magic               | `STNP`                           | `CEIB`                  |

The new magics have the same sizes as the old ones, so no field or offset moves.
No code accepts the old magics. From now on the magics are frozen, with file
format version 2 and protocol version 1. This replaces the notes in ADR 0017 and
the Phase 11 roadmap. ADRs 0003, 0006 and 0018 get a short amendment that points
here.

Unchanged:

- The file format version, the WAL version and the protocol version.
- The REPL default file `repl.db`.
- The `StorageEngine` trait and the phrase "storage engine" where it names the
  layer and not the project.
- Older ADRs and roadmap files. They record what was true when they were
  written, so they keep the old names. ADR 0017 gets a short amendment that
  points here.

## Consequences

- The layout of the files does not change, but files created before this change,
  such as a local `repl.db`, no longer open (`BadMagic`) and must be created
  again.
- Protocol version 1 keeps its number. A client built before this change gets
  `BadMagic`. The two names in the handshake are free text, so their content can
  change without a new version.
- Log targets are module paths, so they start with `ceiba::`. A filter such as
  `RUST_LOG=storage_engine_rs=debug` stops matching.
- A test pins the three magics as literal bytes, so that they cannot change by
  accident.
- The owner renames the GitHub repository after the rename is merged. The
  license is still an open decision.
