# Phase 11: Server, wire protocol and client

Status: done. ADR 0017 (server architecture) and ADR 0018 (wire protocol) are
accepted, with amendments of 2026-12-15. The steps below were each one commit on
`feat/server`, in order. Protocol version 1 is frozen (ADR 0018).

Goal: an async TCP server (tokio) that serves one database to many clients over
a documented binary protocol, a blocking client library, and a client binary
with a REPL. A client can create models, write and read documents, run queries,
aggregations, index commands and transactions, and run the maintenance commands
`checkpoint`, `stats` and `verify`. The server stops cleanly: it drains the
connections, releases their transactions and checkpoints the WAL.

The new work is in a new `protocol` module (frame and body codecs), a `server`
module, a `client` module, a `cli` module shared with the REPL, two binaries in
`src/bin`, one constructor on `Database` (`create_model_with`), and the
documentation. The storage layers do not change: no change to the document
format, the WAL, the node format or the file header. The new dependency is
`tokio`, with a minimal feature set.

## Goals

- **Many clients, one database.** Connections share one `Database` behind the
  database-level lock of ADR 0015. Each request takes the lock for its own
  statement, and a transaction takes it for its whole life.
- **A documented protocol.** Version 1 is fixed in ADR 0018 and documented in a
  guide, so a driver can be written in any language.
- **Limits and clean failure.** Frame, batch, connection, lock-wait, idle
  transaction, write and handshake limits protect the server. A failed statement
  returns a stable error code. A fatal error shuts the server down.
- **Shutdown that loses nothing committed.** On a stop signal, the server stops
  accepting, gives connections a short deadline, aborts what is left and runs a
  final checkpoint.

## Non-goals

- No authentication, no TLS, no users or roles. The server binds to localhost by
  default (Q12).
- No MVCC and no concurrent readers. Readers wait for the lock, as in Phase 9.
- No cursors and no `getMore`. A streamed result holds the lock until its last
  batch is sent (Q5).
- No replication, no sharding, no clustering.
- No metrics endpoint. Logging uses `tracing` (Q16); no log shipping or tracing export.
- No checksum in the protocol (Q17). The engine's WAL checksum and the document
  parser remain the only checks.
- No change to the REPL's behaviour. It stays as a test tool during Phase 11
  (Q15).
- No Windows or macOS support beyond what the engine already has. Ctrl-C works
  everywhere. SIGTERM is unix-only and is marked with a `shortcut:` note.

## Decisions approved by the owner

1. **Concurrency.** `Arc<tokio::sync::Mutex<Database>>` with `spawn_blocking`.
   The mutex is the ADR 0015 lock across connections. It is FIFO, and the
   owned guard lives as long as a transaction does (ADR 0017).
2. **Document encoding.** Documents travel in the ADR 0008 binary format. The
   server does not convert to JSON.
3. **Body layout.** Positional typed fields, with no schema language (ADR 0018).
4. **Client-generated `_id`.** The client generates the UUID v7. `Insert`
   requires a uuid `_id` and answers `MissingId` otherwise. The server never
   rebuilds a document.
5. **Streaming.** `Find`, `Aggregate`, `ListModels` and `ListIndexes` send
   batches while holding the lock. No `getMore` until MVCC. The client's streaming
   method is `Cursor::next_document`, not `next`: clippy reads `next` as an
   iterator method.
6. **Transactions.** Scoped to the connection. Disconnect aborts. An idle
   transaction is aborted after 30 s and the connection then answers
   `TransactionTimedOut` until the client sends `Abort`.
7. **Limits.** Frame body 16 MiB + 64 KiB, batch about 1 MiB, 128 connections,
   lock wait 5 s, idle transaction 30 s, write 30 s, handshake 10 s. All are
   configurable.
8. **Request ids.** `request_id` in every header in version 1. Replies are in
   order on one connection.
9. **Client.** A blocking client on `std::net`. The server is async, the client
   is not.
10. **Layout.** One package. The protocol, server, client and cli modules live in
    the library. The binaries are in `src/bin`.
11. **Names.** Placeholders: `se-server`, `se-client` and the protocol magic
    `STNP`. They are renamed when the project gets its name (CLAUDE.md section 10).
12. **Bind address.** `127.0.0.1` by default.
13. **Maintenance commands.** `Checkpoint`, `Stats` and `Verify` are exposed on
    the protocol.
14. **Schema on creation.** The schema is an optional document in `CreateModel`.
    `Database::create_model_with(name, Option<ObjectRef>)` is added in step 6,
    and `create_model` stays as is.
15. **REPL.** The REPL stays during Phase 11, and step 11 checks that the client
    and the REPL give the same output.
16. **Logging.** `tracing` in the server module, `tracing-subscriber` (`fmt`, `env-filter`) in the binaries (owner changed this from `eprintln!`, 2026-12-14). As built: `se-server` installs the subscriber (`RUST_LOG`, default `info`). `se-client` installs none and logs nothing, and the client library emits no events.
17. **Checksum.** None in the protocol.
18. **Statistics.** `Stats` and `Verify` reply with an `Info` document, which
    keeps the protocol free of one opcode per field.

## Architecture

```
 se-client (CLI)            se-server
 ┌─────────────────┐        ┌────────────────────────────────────────────┐
 │ cli (shared)    │  TCP   │ accept loop (semaphore, 128 connections)   │
 │ client (std::net)│ ────▶ │  └─ connection task (tokio)                │
 └─────────────────┘        │      ├─ handshake (10 s)                   │
                            │      ├─ frame reader (12-byte header)      │
                            │      ├─ transaction state (owned guard)    │
                            │      └─ spawn_blocking ──▶ Database        │
                            │            (Arc<Mutex<Database>>, ADR 0015) │
                            └────────────────────────────────────────────┘
```

- **`protocol`**: frame header, body primitives, request and response codecs,
  error codes and the classifier from engine errors. No I/O, no tokio.
- **`server`**: accept loop, connection state machine, transaction lifetime,
  batching, timeouts, shutdown.
- **`client`**: a blocking connection that sends one request and reads replies
  until the stream ends.
- **`cli`**: parsing of the command syntax shared by the REPL and the client
  (step 10), so both accept the same arguments.

### Wire protocol summary

Version 1, little endian. Full layout in ADR 0018.

- **Header (12 bytes):** `body_len` u32, `opcode` u8, `flags` u8 (bit 0 `MORE`),
  `reserved` u16 (0), `request_id` u32.
- **Handshake:** `Hello` (magic `STNP`, version range, client name) answered by
  `HelloOk` (version, `max_frame_body`, `batch_target`, server name). Other
  frames before `Hello` get `HandshakeRequired`.
- **Body primitives:** `str` (u16 length), `doc` (u32 length, ADR 0008 bytes),
  `opt<T>` (u8 tag), `u64`, `bool`, `uuid` (16 bytes), `strs` (u16 count).
  Trailing bytes are `MalformedFrame`.
- **Requests:** models (`CreateModel`, `DropModel`, `ListModels`), documents
  (`Insert`, `Replace`, `FindById`, `DeleteById`), queries (`Find`, `Count`,
  `Explain`, `Aggregate`), writes (`UpdateMany`, `UpdateOne`, `DeleteMany`),
  indexes (`CreateIndex`, `DropIndex`, `ListIndexes`), transactions (`Begin`,
  `Commit`, `Abort`), and maintenance (`Checkpoint`, `Stats`, `Verify`).
- **Replies:** `Ok`, `Id`, `Found`, `Deleted`, `Count`, `WriteResult`, `Text`,
  `Info`, and the streamed `Batch` followed by `Done` or `Error`. `Error` carries
  a stable `u16` code, a retryable flag, the transaction state (none, open,
  doomed, lost) and a message that never holds document values.

## Limits and timeouts

| Limit | Value | Enforced by |
|---|---|---|
| Frame body | `MAX_DOCUMENT_SIZE` + 64 KiB (16 MiB + 64 KiB) | reader, before allocating |
| Batch | about 1 MiB (`batch_target`) | the streaming sender |
| Batch channel | capacity 2, `blocking_send` | the streaming sender |
| Connections | 128 | semaphore in the accept loop |
| Lock wait | 5 s, `LockTimeout` (retryable) | `lock_owned` under `timeout` |
| Idle transaction | 30 s, then `TxnLost` until `Abort` | the connection state |
| Write | 30 s | the socket write |
| Handshake | 10 s | the connection task |
| Frame body | 30 s after the header (`frame_timeout`, from step 4); the header too, inside a transaction (step 8) | the connection task |
| Idle connection with no transaction | none: it holds one of the 128 permits | n/a (known limit) |
| Client read and write | 30 s each, connect 10 s (`ClientConfig`) | the client socket |
| Shutdown | 10 s deadline, then abort the rest | the shutdown task |

## Steps

Each step is one commit on `feat/server`, in order. Each commit passes
`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and
`cargo test`.

| # | Step | Goal | Reading | Status |
|---|---|---|---|---|
| 0 | ADR and roadmap | ADR 0017 and 0018 (proposed), this file, README row 11 | Ch. 1 DBMS Architecture | Done (`39604f6`, `docs: add phase 11 plan and ADRs 0017, 0018`) |
| 1 | Frame and body codec | header, body primitives, `MAX_FRAME_BODY` checked before allocating, proptests; `feat(protocol): add frame header and body codec` | Ch. 1 (transport) | Done (`87576d1`) |
| 2 | Requests | encode and decode for every request opcode; `feat(protocol): encode and decode requests` | Ch. 1 (transport) | Done (`3dc459e`) |
| 3 | Responses and errors | response codec, `Batch`/`Done`/`Error`, stable error codes, the classifier that unwraps `QueryError`, `CatalogError`, `BTreeError` and `PagerError`; `feat(protocol): add responses and error codes` | Ch. 1 | Done (`a0a9218`) |
| 4 | Accept and handshake | tokio listener, semaphore, `Hello`/`HelloOk`, `BadMagic`, `UnsupportedVersion`, `HandshakeRequired`, 10 s handshake; adds `tokio`, `tracing`, `tracing-subscriber` and `src/bin/se-server.rs`; `feat(server): accept connections and handshake` | Ch. 1, Ch. 8 (failure models) | Done (`20aec0d`) |
| 5 | Client library | blocking `std::net` client: connect, handshake, one request, read replies; `feat(client): add blocking client library` | Ch. 1 | Done (`096a57a`) |
| 6 | Shared database | `Arc<tokio::sync::Mutex<Database>>`, `spawn_blocking`, autocommit for every request; adds `Database::create_model_with(name, Option<ObjectRef>)`; `feat(server): run statements on the shared database` | Ch. 5 (locks) | Done (`f5c4750`) |
| 7 | Streaming | `Find`, `Aggregate`, `ListModels`, `ListIndexes` in batches of about 1 MiB over a capacity-2 channel; `feat(server): stream query results in batches` | Ch. 1 | Done (`321446f`) |
| 8 | Transactions | `Begin`, `Commit`, `Abort` scoped to the connection; disconnect aborts; idle timeout and `TxnLost`; lock-wait timeout; defensive abort; serializability stress test; `feat(server): add connection-scoped transactions` | Ch. 5 (isolation, timeouts) | Done (`394c035`) |
| 9 | Shutdown | `watch` channel, Ctrl-C, SIGTERM under `cfg(unix)` with a `shortcut:` note, 10 s deadline, final checkpoint in `spawn_blocking`, fatal `Poisoned`; `feat(server): shut down gracefully` | Ch. 8 and 9 (failure models, detection) | Done (`34eaa07`) |
| 10 | Shared command parsing | REPL and client parse the same command syntax through `src/cli`; `refactor(cli): share command parsing with the client` | n/a | Done (`9750ed0`) |
| 11 | Client binary | `se-client` interactive REPL over the protocol, and a REPL parity test that checks the same commands give the same output; `feat(client): add the interactive client binary`, then `test(repl): wait for the count prompt line in the kill tests` (`4a74de7`) | n/a | Done (`36361c2`, `4a74de7`) |
| 12 | Docs | ADR 0017 and 0018 accepted, `docs/guides/wire-protocol.md`, README (roadmap row 11 and a Server section), CLAUDE.md sections 9 and 10; protocol frozen at version 1; `docs: close phase 11 server` | n/a | Done (`docs: close phase 11 server`, this commit) |

### Step 0: ADR and roadmap

- Files: `docs/decisions/0017-server-architecture.md`,
  `docs/decisions/0018-wire-protocol.md` (both proposed),
  `docs/roadmap/phase-11-server.md` (this file), README roadmap row 11 set to
  "In progress" and linked here.
- Docs only, no code.
- Commit: `docs: add phase 11 plan and ADRs 0017, 0018`

### Step 1: Frame and body codec

- `src/protocol/`: the 12-byte header, the `MORE` flag, `MalformedFrame` for any
  reserved bit or reserved field, `FrameTooLarge` before allocating.
- The body primitives of ADR 0018: `str`, `doc` (validated with
  `DocumentRef::parse`), `opt<T>`, `u64`, `bool`, `uuid`, `strs`.
- Tests: unit tables for each primitive; proptests that every encoded value
  decodes to itself, and that random bytes never panic (no panics, CLAUDE.md
  section 5.2); the trailing-bytes rule.

### Step 2: Requests

- Encode and decode for every opcode in ADR 0018. A request body is a typed
  struct that borrows from the frame buffer (`&str`, `DocumentRef`), per
  CLAUDE.md section 5.1.
- Tests: a proptest round trip for each request; an unknown opcode is
  `UnknownOpcode`; a body with a bad tag is `MalformedFrame`.

### Step 3: Responses and errors

- Response encode and decode, including the streamed `Batch` and `Done`.
- The stable error code table, and the classifier. It unwraps `QueryError` to
  `CatalogError` to `BTreeError` to `PagerError` until it finds a known
  variant. Unknown variants map to `Internal` (505).
- Tests: every error variant the engine can return maps to one code; the codes
  are unique; no message contains a document value (checked with a document
  that has recognisable strings).

### Step 4: Accept and handshake

- Adds the `tokio` dependency (ADR 0017, features `rt-multi-thread`, `net`,
  `io-util`, `sync`, `time`, `signal`, `macros`).
- Adds `tracing` (server events and a span per connection) and `tracing-subscriber`
  (`fmt`, `env-filter`; installed only by the binary, `RUST_LOG` picks the level).
- `src/bin/se-server.rs`: listener on `127.0.0.1` by default, a semaphore of 128,
  the handshake under 10 s.
- Tests: a handshake succeeds; a wrong magic, a version out of range, and a
  frame before `Hello` each get the right error and close.

### Step 5: Client library

- `src/client/`: blocking `std::net::TcpStream`. Connect, `Hello`, then one call
  per request that reads replies until `Done` or `Error`.
- Tests: the client against a server in the same test process.

### Step 6: Shared database

- `Arc<tokio::sync::Mutex<Database>>`. Each request takes `lock_owned` under the
  5 s lock-wait timeout, moves the guard into `spawn_blocking`, and gets it back.
  Autocommit only in this step.
- Adds `Database::create_model_with(name, Option<ObjectRef>)`, which `create_model`
  calls with `None`.
- A compile-time test that `OwnedMutexGuard<Database>` is `Send`.
- Tests: two clients insert and read each other's writes; a write and a read
  from two connections serialise under the lock.

### Step 7: Streaming

- `Find`, `Aggregate`, `ListModels` and `ListIndexes` send `Batch` frames of
  about 1 MiB through a capacity-2 channel with `blocking_send`. `MORE` is set on
  all but the last.
- Tests: a result larger than one batch arrives in order; an error in the middle
  of a stream arrives as `Error` after the earlier batches; a slow reader does
  not lose frames.

### Step 8: Transactions

- `Begin` moves a guard into the connection state. `Commit` and `Abort` release
  it. A disconnect aborts. Idle 30 s sets `TxnLost` until `Abort`. Lock wait 5 s
  is `LockTimeout`. The defensive abort runs when a lock is first taken inside a
  transaction.
- Tests: a transaction across requests; disconnect aborts; idle timeout (with a
  short test-only value, configured through the server config); `TxnLost` answers
  until `Abort`; `LockTimeout` is retryable; a serializability stress test with
  many connections doing transfers between accounts, checked against an invariant
  total.

### Step 9: Shutdown

- A `watch` channel for the stop state. Ctrl-C everywhere, SIGTERM under
  `cfg(unix)` with a `shortcut:` note that points to the cross-platform open
  decision.
- After the stop signal: no new connections, `ShuttingDown` for new requests,
  10 s for connections to finish, then the remaining transactions are aborted,
  then the final checkpoint runs in `spawn_blocking`. A `Poisoned` pager skips
  the checkpoint.
- Tests: a stop with an open transaction aborts it and keeps the committed data;
  a checkpoint failure is reported; a poisoned pager is fatal. A crash test is
  not needed, because the WAL and recovery do not change.

### Step 10: Shared command parsing

- `src/cli/`: the command syntax that the REPL uses moves into a module, and the
  REPL calls it. No change to the REPL's output.
- Tests: the existing REPL tests still pass.

### Step 11: Client binary

- `src/bin/se-client.rs`: an interactive client over the protocol, with the same
  commands as the REPL.
- A parity test runs one script through the REPL and through the client against
  a server, and compares the output.

### Step 12: Docs

- ADR 0017 and 0018 accepted, with amendments for what differed.
- `docs/guides/wire-protocol.md`: the header, the body layouts, the opcode and
  error tables, a worked handshake in hex.
- README: roadmap row 11 set to "Done", and a Server section with the commands.
  CLAUDE.md sections 9 and 10 updated.
- The protocol is frozen at version 1.

## Design constraints

- Borrow first (CLAUDE.md section 5.1). Owned data only at the `spawn_blocking`
  boundary, as justified in ADR 0017.
- No panics in library code. Protocol decoding of random bytes must return
  errors, never panic (CLAUDE.md section 5.2).
- Every request that takes the lock releases it when the response is sent, or
  when the transaction ends.
- The lock is taken before any WAL or file access, as in ADR 0015.
- Errors never hold document values (ADR 0012).
- Protocol changes after step 12 bump the version (ADR 0018).
- No change to the document format, the WAL, the node format or the file header.

## What shipped

- **`protocol`** (steps 1 to 3): the 12-byte header, the body primitives, a codec
  for every request and reply opcode of ADR 0018, and 44 stable error codes with
  the classifier that maps engine errors to them. No I/O and no tokio.
- **`server`** (steps 4 and 6 to 9): `Server::start` with a listener, a semaphore
  of 128 connections, the 10 s handshake, statements on
  `Arc<tokio::sync::Mutex<Database>>` through `spawn_blocking`, streams in batches
  of about 1 MiB, connection-scoped transactions with the lock-wait and idle
  timeouts, and a stop that returns a `ShutdownReport`.
- **`client`** (step 5): a blocking `std::net` client with a typed method for each
  request. `Cursor` reads the streams.
- **`cli`** (step 10): the command syntax shared by the REPL and `se-client`.
- **Binaries.** `se-server` (`--db`, `--listen`, `--max-connections`) and
  `se-client` (`--connect`). `se-client` gives the REPL's commands and output. A
  parity test in `tests/client_bin.rs` runs one script through both.
- **Engine.** `Database::create_model_with`, the schema as a document. No change to
  the document format, the WAL, the node format or the file header.
- **Tests.** `tests/protocol_*.rs` (frame, request and response round trips and
  malformed input), `tests/server_*.rs` (handshake, operations, streams,
  transactions, shutdown), `tests/client.rs`, and `tests/client_bin.rs`. The
  transaction tests include a stress test: many connections move money between
  accounts, and every reader sees the same total. That is the invariant the
  database lock must keep.
- **Docs.** ADR 0017 and 0018 are accepted, with amendments. The
  [wire protocol guide](../guides/wire-protocol.md) has a worked hex session.
- **Dependencies.** `tokio` with seven features, `tracing` and
  `tracing-subscriber`, as ADR 0017 decided.

## Known limits and follow-ups

- **Global lock.** Every statement, stream and transaction holds the one
  database lock, so a slow reader, a long stream or an open transaction stalls
  every other connection. MVCC readers are the fix, and they are the next
  concurrency step after Phase 11.
- **No cursors.** A stream holds the lock until its last frame is sent. There is
  no `getMore`.
- **Idle connections.** A connection with no transaction has no idle timeout. It
  holds one of the 128 permits until the client closes, so 128 idle clients refuse
  the next one.
- **Stalled frames.** A client that stops in the middle of a frame while it holds
  a transaction keeps the lock until `frame_timeout` (30 s) closes the
  connection.
- **Client read timeout.** The Rust client's default read timeout is 30 s. A
  statement that runs longer fails on the client, although the server finishes
  it.
- **No authentication and no TLS.** The default address is `127.0.0.1:7878`.
  `se-server` warns when it is told to listen on another address.
- **Poisoned pager gap.** A panic between `wal.append` and `install_pool` inside
  `commit_op` could leave a stale pool. The checkpoint on drop would then write
  stale pages. Closing it needs a pager change, so that the drop skips the
  checkpoint when the pager was poisoned from outside. Deferred.
- **`is_doomed` reads a page.** The pager's doom flag is private, so the server
  reads the catalog root page to learn whether a transaction is doomed. A
  `Pager::is_doomed()` accessor would remove the read.
- **Two messages for one condition.** The server answers `Commit` or `Abort` with no
  transaction as "no transaction is open". The pager says "No transaction in
  progress". `tests/client_bin.rs` normalises the difference. Use one text.
- **A second `Hello`** after the handshake gets `Internal` (505). The protocol has
  no code of its own for it.
- **A document that does not parse** in a request frame closes the connection
  with `InvalidDocument` (210), not `MalformedFrame` (101). ADR 0018 amendment 1 b
  records this.
- **Timeouts are not set from the command line.** `se-server` exposes only
  `--db`, `--listen` and `--max-connections`. The other limits are `ServerConfig`
  fields.
- **One `fsync` per autocommit write.** Group commit remains deferred (ADR 0015).
- **SIGTERM is unix-only.** Windows needs the cross-platform port (CLAUDE.md
  section 10). It is marked with a `shortcut:` note in `src/bin/se-server.rs`.
- **Duplicated request building.** `se-client` builds requests and formats output
  the way the REPL does, because the REPL runs the engine directly. The parity test
  catches drift, but the two copies remain (`shortcut:` note in `se-client`).
- **No checksum in the protocol.** A corrupted frame is caught by the document
  parser or the engine, not by the protocol (Q17).
- **Logging.** Only `se-server` installs a `tracing` subscriber. `se-client` logs
  nothing, and there is no metrics endpoint.
- **Memory.** Each connection can hold a 16 MiB frame, so 128 connections can
  hold about 2 GiB in the worst case (a risk, not solved).

## Risks to watch

- **Global lock.** A slow reader or a long-lived transaction stalls every
  connection. The batch channel, the write timeout and the idle timeout bound
  it, but do not remove it.
- **Lost guard.** A `spawn_blocking` panic loses the guard. The server treats it
  as fatal.
- **Cancel safety.** `read_exact` is not cancel-safe inside `select!`. Frames are
  read to the end before any cancellation is checked.
- **Blocking on async threads.** The final `Database` drop checkpoints. Every
  such call goes through `spawn_blocking`.
- **Memory per connection.** Up to 16 MiB per frame, with 128 connections, in
  the worst case.
- **Slowloris.** Limited by the handshake timeout and the write timeout.
- **Poisoned pager.** Fatal. The server stops rather than answer from a state it
  cannot trust.
- **Fsync per autocommit write.** Each autocommit write waits for its own
  `fsync`.
- **SIGTERM.** Unix-only in this phase.
- **Protocol churn.** Layouts can change until step 12. The protocol is frozen
  at version 1 then, and a change after that bumps the version.

## Database Internals references

Reading for this phase (_Database Internals_, Alex Petrov):

- Ch. 1 DBMS Architecture: the transport layer, the connection and the
  client-server interaction. Basis for the framing and the handshake.
- Ch. 5 Transaction Processing and Recovery: locks, isolation levels and
  timeouts. Basis for the lock, the transaction lifetime and the lock-wait
  timeout.
- Ch. 8 Distributed Systems, part II introduction: failure models (crash,
  omission, timing). Basis for the timeouts and the shutdown rules.
- Ch. 9 Failure Detection: how a peer is judged to have failed. Basis for the
  idle and write timeouts.

Section names are cited from memory. Verify them against the book before the
ADRs are accepted.

Related decisions:

- [ADR 0017](../decisions/0017-server-architecture.md) (server architecture):
  tokio, the lock, transaction lifetime, limits, shutdown, ownership.
- [ADR 0018](../decisions/0018-wire-protocol.md) (wire protocol): framing,
  bodies, opcodes, error codes.
- [ADR 0015](../decisions/0015-transactions-and-concurrency-control.md)
  (transactions): the database-level lock, the doom rule and the file lock.
- [ADR 0008](../decisions/0008-document-format.md) (document format): the bytes
  that documents travel in.
- [ADR 0006](../decisions/0006-wal-and-recovery.md) (WAL and recovery): the
  checkpoint on shutdown.
- [ADR 0012](../decisions/0012-query-language.md) (query language): errors never
  hold document values.
