# Ceiba

Ceiba is a document-oriented database written from scratch in Rust, built as
a learning project while studying *Database Internals* (Alex Petrov).

It starts as a simple key-value storage engine and grows step by step into a
full document database: MongoDB-style JSON-like documents, collections with
validation, secondary indexes, ACID transactions, a binary TCP protocol, and
eventually vector tables for similarity search.

> **Status:** Phases 0 to 13 are done: an on-disk pager with a buffer pool, a
> persistent B+Tree behind a `StorageEngine` trait, a write-ahead log that makes
> every B+Tree operation atomic and durable across crashes, a binary document
> format with a UUID v7 `_id` and JSON input and output, a catalog of models with
> per-model validation schemas, JSON filters and projections, partial updates
> with `delete_many`, secondary indexes (single-field, compound and unique,
> with index scans in queries), multi-document ACID transactions, and an async
> TCP server with a binary protocol, a client library and a client binary. Readers
> run on snapshots next to the single writer (Phase 12). Tested through a REPL
> and over the network, on Linux, macOS and Windows (Phase 13). Nothing here is
> production-ready.

---

## Goals

- **Learn by building.** Every component (pager, B+Tree, WAL, buffer pool,
  query engine...) is implemented by hand to understand how real databases work.
- **Fast reads.** A B+Tree storage engine and a binary document format designed
  so that fields can be read in place, without deserializing the whole document.
- **Zero-copy where possible.** The code favors references and slices over
  owned copies. Any exception is studied and documented.
- **Safe by default.** No panics in library code (enforced by strict Clippy
  lints). `unsafe` is allowed only with a documented justification.
- **Open to any client.** A documented binary wire protocol so that drivers can
  be written in any language.

## Concepts

```
Server
 └── Database            (one data file per database, fixed-size pages)
      ├── Model           (equivalent to a MongoDB collection, with optional validation rules)
      │    ├── Document   (JSON-like, binary encoded, identified by a UUID `_id`)
      │    └── Indexes    (single-field, compound, unique)
      └── Vector table    (future: vectors + approximate nearest-neighbor index)
```

The [data and queries guide](docs/guides/data-and-queries.md) explains document
types, filters, projections, updates, validation, indexes and aggregation.
Every command, option and limit is listed in the
[reference](docs/guides/reference.md).

### Transactions

A transaction groups reads, writes and DDL into one unit: either all of it is
committed, or none of it, even after a crash. `begin` starts one, and `commit`
or `abort` ends it. The Rust API has `Database::{begin, commit, abort,
in_transaction}` and `transaction(closure)`, which commits on `Ok` and aborts on
`Err`. `sync` and `set_pool_capacity` are refused while a transaction is open.
Isolation, failed statements, the lock and the limits are in the
[operations guide](docs/guides/operations.md#transactions).

## Architecture

```
 ┌──────────────┐      binary protocol over TCP      ┌──────────────────────────┐
 │ Client / CLI │ ─────────────────────────────────▶ │ Server (tokio)           │
 └──────────────┘                                    │  ├─ Protocol / parser    │
                                                     │  ├─ Query engine         │
                                                     │  ├─ Transactions (ACID)  │
                                                     │  ├─ Catalog & validation │
                                                     │  ├─ Indexes              │
                                                     │  ├─ Document format      │
                                                     │  └─ Storage engine       │
                                                     │      ├─ B+Tree           │
                                                     │      ├─ Buffer pool      │
                                                     │      ├─ WAL & recovery   │
                                                     │      └─ Pager (disk)     │
                                                     └──────────────────────────┘
```

The buffer pool is a CLOCK page cache with 1024 frames by default. Its frames
are always clean, so evicting one never writes. Committed pages live in the WAL
and reach the database file only at a checkpoint or during recovery. The pages
an operation changes stay in memory until its WAL record is durable (ADR 0006,
ADR 0007, ADR 0019).

The server is split into four layers in the library. `protocol` holds the frame
and body codecs, the requests, the replies and the error codes, with no I/O.
`server` runs the accept loop, the connections, transactions, batches and
shutdown. `client` is a blocking client over `std::net`. `cli` holds the command
syntax that the REPL and `ceiba-client` share. The wire format is in
[ADR 0018](docs/decisions/0018-wire-protocol.md) and the server design in
[ADR 0017](docs/decisions/0017-server-architecture.md).

The storage engine sits behind a `StorageEngine` trait, so other
implementations (for example an LSM-Tree) can be tried later.

## Roadmap

| Phase | Milestone                                                                 | Status      |
|-------|---------------------------------------------------------------------------|-------------|
| 0     | In-memory key-value store + REPL to test it (store removed in Phase 2)    | Done        |
| 1     | Pager: on-disk file, fixed-size pages, slotted page layout                | Done        |
| 2     | B+Tree key-value storage engine behind a `StorageEngine` trait            | Done        |
| 3     | Write-ahead log (WAL) and crash recovery                                  | Done        |
| 4     | Buffer pool / page cache                                                  | Done        |
| 5     | Binary document format with in-place field access, UUID `_id`             | Done        |
| 6     | Databases, models (collections), catalog and per-model validation         | Done        |
| 7     | [Query engine: JSON filters, projections and partial updates](docs/roadmap/phase-7-query.md) | Done        |
| 8     | [Secondary indexes: single-field, compound, unique, index scans](docs/roadmap/phase-8-indexes.md) | Done        |
| 9     | [ACID transactions: multi-document, serializable, one database-level lock](docs/roadmap/phase-9-transactions.md) | Done        |
| 10    | [Aggregation pipeline: $match, $project, $sort, $skip, $limit, $count, $group](docs/roadmap/phase-10-aggregation.md) | Done |
| 11    | [Async TCP server (tokio), binary wire protocol, separate client binary](docs/roadmap/phase-11-server.md) | Done |
| 12    | [MVCC readers: snapshot reads that do not block the single writer](docs/roadmap/phase-12-mvcc-readers.md) | Done        |
| 13    | [macOS and Windows support, with the three platforms in CI](docs/roadmap/phase-13-cross-platform.md) | Done        |
| 14    | [Extensive documentation: how Ceiba works and how to use it](docs/roadmap/phase-14-documentation.md) | In progress |
| 15    | Security (authentication, TLS) and backups                                | Future      |
| 16    | Vector tables with an approximate nearest-neighbor index (e.g. HNSW)      | Future      |

## Getting started

Requirements: [rustup](https://rustup.rs). The `rust-toolchain.toml` file pins
the Rust version. rustup installs it on first use.

```bash
cargo build
cargo run --bin ceiba-repl -- [path] [--recreate-wal]    # the test REPL (default file: repl.db)
cargo run --bin ceiba-server -- --db ./app.db            # the server
cargo run --bin ceiba-client -- --connect 127.0.0.1:7878 # the client
```

The guides show the commands in use, and the reference lists every command,
option and limit:

- [Getting started](docs/guides/getting-started.md): a ten-minute tour with one
  model.
- [Data and queries](docs/guides/data-and-queries.md): document types, filters,
  updates, validation, indexes and aggregation.
- [Reference](docs/guides/reference.md): every command, option and limit.
- [Operations](docs/guides/operations.md): the two files, durability,
  checkpoints, transactions, timeouts, the server, and a lost WAL.

### Inspect a database file

The `pager_demo` example writes a small database file with a free page, a
slotted page with a hole, and a compacted page. Then dump its bytes:

```bash
cargo run --example pager_demo -- --force
xxd -a target/pager-demo.db
```

The default page size is 512 bytes. Add `--page-size 4096` to write the file
with the engine's default page size (ADR 0001). `--force` deletes the file and
its `-wal` file first if they already exist. The guide
[Inspecting a pager file and its WAL with `xxd`](docs/guides/inspect-pager-file.md)
explains every byte of the file. The same guide's WAL section shows the `-wal`
file, its records, and what `checkpoint` and a `kill -9` do to it.

## Server and client

`ceiba-server` serves one database file over TCP. `ceiba-client` is an
interactive client. It takes the same commands as the REPL and prints nearly the
same output. The few differences are listed in the
[reference](docs/guides/reference.md#ceiba-client).

```bash
cargo run --bin ceiba-server -- --db ./app.db --listen 127.0.0.1:7878
cargo run --bin ceiba-client -- --connect 127.0.0.1:7878
```

**Security.** There is no authentication and no TLS. Anyone who can reach the
port can read, write and drop data. The server listens on `127.0.0.1` by
default. Do not bind it to a network you do not trust.

The options are in the [reference](docs/guides/reference.md#ceiba-server). The
[operations guide](docs/guides/operations.md) covers the files, transactions,
timeouts, logging, stopping the server, and recovery with `--recreate-wal`. A
client for another language can follow the
[wire protocol guide](docs/guides/wire-protocol.md).

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --lib
cargo test
```

All of them must pass before every commit. The
[CI workflow](.github/workflows/ci.yml) runs the same commands on every push
and pull request on Linux and macOS, except `cargo doc`, which runs on Linux
only. On Windows it runs only for pull requests to `main`, because it is slow.
See [AGENTS.md](AGENTS.md) for the development workflow and coding rules.

## References

- Alex Petrov, *Database Internals* (O'Reilly, 2019)
- MongoDB documentation: data model, query and aggregation semantics
- SQLite file format documentation: pages and B-Trees on disk

## License

To be decided.
