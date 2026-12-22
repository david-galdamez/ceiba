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

On 2026-12-22 the crate names `ceiba`, `ceiba-server` and `ceiba-client` were
not registered on crates.io. Two small unrelated projects use a similar name: a
PHP query builder (`ceibacore/ceiba-db`) and a web service for scientific data.
Trademarks were not checked.

## Options considered

### What to rename

- **Everything, magics included.** No trace of the old name. But every existing
  database and WAL file would be rejected with `BadMagic`, and so would every
  version 1 client. Reading both magics would avoid that, at the cost of code
  and tests that have no other use.
- **Names people see, but not the magics.** Files and clients keep working. The
  bytes `STENG` and `STNP` stay as a historical detail.
- **Nothing.** No work, but the documentation and any release would carry a
  working name.

### Name of the REPL binary

- `ceiba-repl`: says what it is.
- `ceiba`: short, but it takes the best name for a test tool, and a binary with
  the same name as the library collides in the `cargo doc` output.

## Decision

Rename the names people see and keep the magics.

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

Unchanged:

- The database magic `STENGDB\0`, the WAL magic `STENGWAL` and the protocol magic
  `STNP`. They are opaque identifiers now, not placeholders. This replaces the
  notes in ADR 0017 and the Phase 11 roadmap.
- The REPL default file `repl.db`.
- The `StorageEngine` trait and the phrase "storage engine" where it names the
  layer and not the project.
- Older ADRs and roadmap files. They record what was true when they were
  written, so they keep the old names. ADR 0017 gets a short amendment that
  points here.

## Consequences

- The on-disk format does not change, and existing files open as before.
- Protocol version 1 does not change. The two names in the handshake are free
  text, so their content can change without a new version.
- A `ceiba-server` started without `--db` opens `ceiba.db`. Someone who used the
  old default gets a new, empty database until they pass `--db se.db`.
- Log targets are module paths, so they start with `ceiba::`. A filter such as
  `RUST_LOG=storage_engine_rs=debug` stops matching.
- A test pins the three magics as literal bytes, so that a later rename cannot
  change them by accident.
- Whoever inspects a file with a hex dump sees `STENG`, not `CEIBA`. The guides
  explain it.
- The owner renames the GitHub repository after the rename is merged. The
  license is still an open decision.
