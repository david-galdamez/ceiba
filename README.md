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

### Document types

| Type       | Description                          | JSON output                          |
|------------|--------------------------------------|--------------------------------------|
| `null`     | Absence of value                     | `null`                               |
| `bool`     | `true` / `false`                     | `true` / `false`                     |
| `int64`    | 64-bit signed integer                | number                               |
| `float64`  | 64-bit IEEE 754 floating point       | number; non-finite as `{"$float":"NaN"}`, `"Infinity"` or `"-Infinity"` |
| `string`   | UTF-8 text                           | string                               |
| `binary`   | Raw bytes                            | `{"$binary":"<hex>"}`                |
| `array`    | Ordered list of values               | array                                |
| `object`   | Nested document                      | object                               |
| `uuid`     | 128-bit identifier (used for `_id`)  | `{"$uuid":"..."}`                    |
| `datetime` | `i64` ms since the Unix epoch        | `{"$date":ms}`                       |

JSON input numbers become `int64` when they fit, else `float64`. The extended
forms (`$uuid`, `$binary`, `$date`, `$float`) are written on output. Queries and
the REPL `insert` and `replace` also read them. To insert a line of `scan`
output again, copy only the document after ` : ` and remove its `_id` first:
`insert` and `replace` set `_id` themselves, so an `_id` in the input gives
`Duplicate key`. Catalog schemas are read as plain JSON.

### Queries

Queries use JSON filters, similar to MongoDB. This makes client libraries easy
to write:

```json
{ "age": { "$gt": 18 }, "status": "active" }
```

- **Operators:** `$eq`, `$ne`, `$gt`, `$gte`, `$lt`, `$lte`, `$in`, `$nin`,
  `$exists`, `$type` (the ten type names), `$not`, `$and`, `$or`, `$nor`.
  A plain value is equality, and clauses are ANDed.
- **Paths:** dotted paths such as `"address.city"` or `"items.0.sku"`.
- **Arrays:** a path reaches the elements of an array one level down, so
  `{"tags": "x"}` matches `["x", "y"]`. Nested arrays are not entered.
- **Projections** choose the fields to return. Use inclusion (`{"name": 1}`)
  or exclusion (`{"secret": 0}`), not both. `_id` is returned unless it is
  excluded with `"_id": 0`.
- **Extended JSON** (`$uuid`, `$date`, `$binary`, `$float`) is accepted in
  filters and projections, so a value copied from `scan` output works as is.

```json
{ "_id": { "$uuid": "0190c0de-0000-7000-8000-000000000000" } }
{ "created": { "$gte": { "$date": 1700000000000 } } }
{ "$or": [ { "status": "new" }, { "tags": { "$in": ["urgent", "vip"] } } ] }
{ "address.city": { "$ne": null } }
```

Aggregations are available through `aggregate` (see
[Aggregation](#aggregation)). `$regex` and `$elemMatch` are not supported, and
no roadmap phase plans them.

### Updates

An update changes documents without a full `replace`. It is JSON with one or
more of these operators, each taking dotted paths:

- `$set`: sets a field, creating missing parent objects.
- `$unset`: removes a field.
- `$inc`: adds a number to an `int64` or `float64` field. A missing field starts
  at the increment.

```json
{ "$set": { "address.city": "Lima", "status": "active" }, "$unset": { "temp": 1 }, "$inc": { "visits": 1 } }
```

`_id` cannot be changed, and paths go through objects only, not arrays. Any
other operator is rejected. A changed document is rebuilt and checked against
the model's schema before it is written. `update_many` and `delete_many` are one
atomic operation: every match changes, or none does, and one WAL record covers
the whole write (ADR 0013).

### Validation

A model can have a validation schema, given when it is created. Insert and
replace reject a document that does not match it. The schema is a small subset
of JSON Schema (ADR 0011):

- `type`: one type name, or a list (`["string", "null"]`). The names are the
  ten types in the table above: `null`, `bool`, `int64`, `float64`, `string`,
  `binary`, `array`, `object`, `uuid`, `datetime`.
- `required`: field names that must exist. A field set to `null` is present.
- `properties`: a schema for each named field. Nest them for nested fields.
- `additionalProperties`: `false` rejects fields that are not in `properties`.
- `items`: a schema for every element of an array.

The root type must be `object`. `_id` is always allowed and cannot appear in
`properties` or `required`. Unknown keywords and type names are rejected when
the model is created. The schema is fixed after creation, and existing
documents are not checked again. Ranges, enums, patterns and lengths are not
supported yet.

```
$ create-model users {"type":"object","required":["name"],"properties":{"name":{"type":"string"},"age":{"type":["int64","null"]}},"additionalProperties":false}
OK
$ insert users {"name":"Ada","age":36}
<uuid>
$ insert users {"name":"Bob","age":"old"}
Catalog error: Document does not match the schema at 'age': type does not match
```

### Transactions

A transaction groups reads, writes and DDL (`create-model`, `drop-model`,
`create-index`, `drop-index`) into one unit. Either all of it is committed, or
none of it is, even after a crash. In the REPL:

```
$ begin
OK
$ insert users {"name":"Ada","age":36}
<uuid>
$ create-index users by_age '["age"]'
OK
$ commit
OK
```

`abort` drops every change of the open transaction. The Rust API has
`Database::{begin, commit, abort, in_transaction}` and `transaction(closure)`,
which commits on `Ok` and aborts on `Err`.

- **Isolation.** Write transactions are serializable by serial execution: one
  writer runs at a time, under a database-level exclusive lock. Reads run on
  snapshots (ADR 0019), so a read does not wait for a write, and it sees the
  database as of its start. Snapshot isolation is used for reads only. There is
  still one writer.
- **Commit.** A commit writes one WAL record with every page the transaction
  changed. Nothing reaches the database file before the commit (no-steal), and
  `begin` and `abort` write nothing.
- **Failed statements.** A statement that fails after it has written a page
  dooms the transaction. Later reads, writes and `commit` return
  `TransactionAborted`, and `commit` closes the transaction as an abort. A
  statement that fails before any write (a validation error, for example) leaves
  the transaction usable. A `replace` of a missing document dooms it when the
  model has no index, because the write comes before the check. There are no
  savepoints, so the caller aborts and retries.
- **Limits.** `checkpoint`, `sync` and `set_pool_capacity` are refused while a
  transaction is open. The transaction lives in memory until commit, and one
  commit record is limited to about 4 GiB.
- **Exit.** If the REPL exits or reaches end of input with a transaction open,
  it prints `transaction aborted`. Dropping a database aborts an open
  transaction before its checkpoint.
- **File lock.** The database file is locked while it is open. A second process
  that opens the same file gets an error that says it is in use. The lock is
  advisory on unix and mandatory on Windows.

## Platforms

Ceiba runs on Linux, macOS and Windows. CI runs the format check, clippy and
all tests on Linux and macOS on every push, and on Windows on pull requests to
`main` (ADR 0021, ADR 0022).

- **Durability on Windows.** Durability after a power cut is not proven on
  Windows. Ceiba does not fsync the directory there, so a power cut can still
  lose the name of a new WAL file (ADR 0021). Ceiba reports that loss when it
  opens the database, and does not lose the commits silently (ADR 0023). No
  power-cut tests run on real or virtual hardware.
- **Other programs on Windows.** The lock on the database file is mandatory
  there. Other programs, backup tools included, cannot read the database file
  while it is open.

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

For a ten-minute tour with one model, read the
[getting started guide](docs/guides/getting-started.md).

```bash
cargo build
cargo run --bin ceiba-repl -- [path] [--recreate-wal]   # starts the test REPL (default file: repl.db)
```

REPL commands. Data is stored in a database file (`repl.db` by default, or the
path given as argument) plus its write-ahead log `<path>-wal`, and persists
between runs. The file holds a catalog at page 1 that maps model names to
their trees:

```
$ create-model <name> [<schema json>]
$ drop-model <name>
$ models
$ insert <model> <json>
$ replace <model> <id> <json>
$ find <model> <id>
$ delete <model> <id>
$ update-many <model> <filter> <update>
$ update-one <model> <filter> <update>
$ delete-many <model> <filter>
$ scan <model>
$ query <model> [<filter>] [<projection>] [skip N] [limit N] [reverse]
$ count <model> [<filter>]
$ explain <model> <filter>
$ aggregate <model> <pipeline> [explain]
$ create-index <model> <name> <json-array-of-paths> [unique]
$ drop-index <model> <name>
$ indexes <model>
$ begin
$ commit
$ abort
$ verify
$ checkpoint
$ stats
$ exit
```

`create-model` makes an empty model, with an optional schema (see
[Validation](#validation)). `drop-model` removes a model and all its documents.
`models` prints each model name, followed by its schema when it has one.

`insert <model> <json>` stores a JSON object as a new document under a generated
UUID v7 `_id` and prints that `_id`. `replace <model> <id> <json>` replaces the
document with that `_id` and prints `OK`. `find <model> <id>` prints the
document as JSON, or `(nil)`. `delete <model> <id>` prints `(deleted)` or
`(not found)`. `scan <model>`
prints every document in `_id` order as `<uuid> : <json>`, with `_id` in its
`{"$uuid"}` form inside the JSON.

`query <model> [<filter>] [<projection>] [skip N] [limit N] [reverse]` prints
each matching document as `<uuid> : <json>`, in `_id` order, or in index order
when the planner uses an index (`reverse` gives descending order of either).
`count <model> [<filter>]` prints the number of matches, and `count` with no
filter counts every document. `explain <model> <filter>` prints
the plan that `query` and `count` would use, with the real indexes of the model:
`IdLookup <uuid>`, `IdRange lower ... , upper ...`,
`IndexScan <name> lower ..., upper ...`, or `CollectionScan`. `insert` and `replace` accept extended JSON (`$uuid`,
`$date`, `$binary`, `$float`) as well as plain JSON.

```
$ query users {"age":{"$gt":18}} {"name":1} limit 10
<uuid> : {"_id":{"$uuid":"<uuid>"},"name":"Ada"}
$ count users {"status":"active"}
2
$ explain users {"_id":{"$uuid":"<uuid>"}}
IdLookup <uuid>
```

When the JSON starts with `{`, the rest of the line is taken as raw JSON, so
`insert users {"a": 1}` needs no quoting; `insert users '{...}'` also works.

### Aggregation

`aggregate <model> <pipeline> [explain]` runs a pipeline (a JSON array of
stages, extended JSON input) and prints one JSON line per output document.
Stages: `$match`, `$project`, `$skip`, `$limit`, `$sort`, `$count` and `$group`
(accumulators `$sum`, `$avg`, `$min`, `$max`, `$count`). `$sort` takes one key
as an object and several keys as an array of objects. A `$match` at stage 0 uses
indexes like `query`, and a `$sort` over an indexed field (or `_id`) is served
by the index when all keys share one direction. `$sort` and `$group` hold their
input in memory, up to 100 MiB each. `explain` prints the plan of the head
stage. Differences from MongoDB: group output is ordered by `_id`, field
references do not fan out over arrays, and `$unwind` is not supported.

```
$ aggregate users [{"$match":{"age":{"$gt":18}}},{"$group":{"_id":"$city","n":{"$count":{}}}}]
{"_id":"Lima","n":3}
```

`create-index users by_age '["age"]'` builds an index over the given paths
(a JSON array of strings, quoted so the shell-style split keeps it whole); add
the word `unique` to reject duplicate values. It prints `OK`, or the error (for
example a duplicate found while building a unique index). `drop-index <model>
<name>` removes it, and `indexes <model>` prints one line per index:
`<name> <fields as JSON array> unique|non-unique`.

`verify` checks the tree invariants of the catalog and of every model, and that
each page of the file is in a tree or on the free list. It prints `OK height=.. entries=.. node_pages=.. overflow_pages=..`.
A `repl.db` written before Phase 6 has no catalog and is refused with
`NoCatalog`.

`update-many <model> <filter> <update>` and `update-one <model> <filter> <update>`
apply an update (see [Updates](#updates)) and print `matched=N modified=M`.
`delete-many <model> <filter>` prints `deleted=N`. The filter is required, so
type `{}` to delete every document.

Outside a transaction, each change (`create-model`, `drop-model`,
`create-index`, `drop-index`, `insert`, `replace`, `delete`, `update-many`,
`update-one` and `delete-many`) is one atomic operation: when the REPL shows its
result, the change is durable in the WAL. `checkpoint` writes the logged operations into the database file and
empties the WAL; it prints `OK wal_bytes=X->Y`. A clean `exit` checkpoints too.
If the REPL is killed, the next start replays the WAL and prints
`recovered N operations (M pages) from <path>-wal`. Keep the `-wal` file next to
its database: deleting it loses the operations not yet checkpointed. A database
without its `-wal` is refused, so copy both files together. The REPL also
refuses a `-wal` file whose database is missing.

`--recreate-wal` opens a database whose `-wal` was lost. It makes an empty WAL,
then opens the database. The commits that were only in the lost WAL are gone.
It fails if the WAL exists or if the database does not exist. Run `verify`
after it. It can also refuse: if the WAL was lost in the middle of a checkpoint
and page 0 is damaged or does not match the file length, the database cannot be
opened with Ceiba's tools. If `--recreate-wal` itself is interrupted, it can
leave an incomplete `-wal`. Delete that file before you try again.

`stats` prints the buffer pool counters since the REPL opened the file:
`OK hits=N misses=N evictions=N write_backs=N`.

The REPL is a test tool: it opens the database file directly, without a server.
To use the database over the network, see [Server and client](#server-and-client).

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
interactive client that takes the same commands as the REPL and prints nearly
the same output. The few differences are listed in
`src/bin/ceiba-client.rs`.

```bash
cargo run --bin ceiba-server -- --db ./app.db --listen 127.0.0.1:7878
cargo run --bin ceiba-client -- --connect 127.0.0.1:7878
```

`ceiba-server` creates the file when it does not exist. Its options are `--db`
(default `ceiba.db`), `--listen` (default `127.0.0.1:7878`),
`--max-connections` (default 128) and `--recreate-wal`. `--recreate-wal` works
as in the REPL: see `--recreate-wal` under
[Getting started](#getting-started). `ceiba-client --connect` defaults to
`127.0.0.1:7878`. The REPL is still there, as a test tool:
`cargo run --bin ceiba-repl -- [path] [--recreate-wal]`.

**Security.** There is no authentication and no TLS. Anyone who can reach the
port can read, write and drop data. The server listens on `127.0.0.1` by
default, and it logs a warning when it is told to listen on another address. Do
not bind it to a network you do not trust.

**Logging.** `ceiba-server` logs with `tracing`. `RUST_LOG` sets the level, and
the default is `info`, for example
`RUST_LOG=debug cargo run --bin ceiba-server -- ...`. `ceiba-client` logs nothing.

**Transactions over the wire.** `begin` keeps the database lock for the
connection until `commit` or `abort`. While it is held, writes, DDL, `begin` and
`checkpoint` from other connections wait for it, for up to 5 s, and then get a
lock timeout. Reads do not wait: they run on a snapshot and see the last commit.
A transaction with no request for 30 s is aborted. Disconnecting aborts it too.

**Snapshot reads.** Reads run on a snapshot and take no database lock, so a
read does not wait for a write. A snapshot older than 60 s gets `SnapshotTooOld`
(retryable). `ceiba-client` has `begin-read`, which keeps one snapshot across
requests until `commit` or `abort`. While a reader holds a snapshot older than
the last commit, an explicit checkpoint reports busy and the automatic ones are
skipped.

**Stopping.** Ctrl-C stops the server, and so does SIGTERM on unix. The server
stops accepting, gives each connection 10 s to finish its request, aborts the
transactions that are still open, and checkpoints the WAL before it exits. If a
reader still holds a snapshot after 5 s, the checkpoint is skipped. The WAL keeps
the data, and the next start recovers it.

On Windows, Ctrl-Break, closing the console and system shutdown stop the server
too. After the last two, Windows ends the process within a few seconds, even if
the shutdown is not done. The next start recovers the WAL.

A client for another language can follow the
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
