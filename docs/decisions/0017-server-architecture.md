# 0017. Server architecture

- Status: accepted
- Date: 2026-12-14

## Context

Until Phase 10 the engine is a library and a test REPL. Phase 11 turns it into
a server that many clients can use at the same time, with a binary protocol
(ADR 0018), a client library and a client binary. The server needs four things
the engine does not have yet.

- **Concurrency across connections.** `Database` is `Send` and `!Sync`
  (ADR 0015, `RefCell` in the buffer pool, ADR 0007). It can move between
  threads, but two threads cannot share a `&Database`. The database-level
  exclusive lock of ADR 0015 becomes a real lock between connections.
- **Transactions that outlive one request.** A `begin` on one request and a
  `commit` on a later one must work, and a disconnect must not leave a
  transaction open forever.
- **Blocking work inside an async runtime.** Every engine call does file I/O and
  may `fsync`. Run on a tokio worker thread, it stalls every other connection.
- **Limits and shutdown.** Clients can be slow, idle, or many. A stop signal must
  checkpoint the WAL before the process exits (ADR 0006).

CLAUDE.md section 9 fixes the async runtime (`tokio`) and the custom binary
protocol. Section 5.1 requires a written justification for owned data. Section 7
requires an ADR for each new dependency. This ADR covers the new dependency,
the concurrency model, the transaction lifetime, the limits, shutdown, and the
module layout. The wire format is in ADR 0018.

Facts from earlier phases that shape the design.

- `Database` methods take `&mut self`, and at most one transaction is open per
  pager (ADR 0015). A second `begin` fails with `TransactionInProgress`.
- `Database` has no `Sync`, so `&Database` cannot be shared with a blocking
  thread. Only ownership can move there.
- `Database::drop` aborts an open transaction, then checkpoints (ADR 0015). A
  checkpoint writes the whole WAL into the file, so it is blocking work.
- Errors never hold document values (ADR 0012), so error messages can cross the
  wire without leaking data.

This is the material of _Database Internals_ Ch. 1 (DBMS architecture: transport
and the connection layer in front of the query processor) and Ch. 5 (locks,
isolation, timeouts). The failure models and failure detection discussed in
Part II (Ch. 8 and 9) inform the timeouts and the shutdown rules. Section names
are cited from memory; verify against the book.

## Options considered

### 1. Dependency: tokio features

- **Full `tokio` feature set.** Simple, but it pulls in code the server does
  not use and makes the dependency surface harder to review.
- **A minimal set.** Only the features the server uses.
- **Extra crates** (`tokio-util`, `bytes`). Each one adds a dependency and an
  ADR. The framing is small and owned by this project.

**Chosen:** `tokio` with `rt-multi-thread`, `net`, `io-util`, `sync`, `time`,
`signal` and `macros`. Logging adds `tracing` and `tracing-subscriber` (section 5). Nothing else: no `tokio-util`, no `bytes`.
`rt-multi-thread` is needed for `spawn_blocking` on a worker pool. The client
library does not use tokio.

### 2. Concurrency model

- **One task per connection plus a single engine thread (actor).** A dedicated
  OS thread owns `Database`, and requests arrive over a channel. It serializes
  the work naturally. But the transaction owner must then be a lease the actor
  tracks by hand, and the lock-wait timeout and fairness must be rebuilt on top
  of the channel.
- **`Arc<tokio::sync::Mutex<Database>>` with `spawn_blocking`.** A connection
  takes the lock with `lock_owned`, moves the owned guard into a
  `spawn_blocking` closure, runs one engine call, and gets the guard back with
  the result. The lock is the database-level lock of ADR 0015, now shared by
  the connections. Tokio's mutex is FIFO, so no connection starves. `lock_owned`
  takes an `Arc` and returns an `OwnedMutexGuard`, which can live as long as
  the connection's transaction does.
- **A per-table or per-model lock.** Rejected for the same reason as ADR 0015:
  page 0, the catalog and the allocator are shared.
- **A `std::sync::Mutex` and blocking threads per connection.** Simpler to
  reason about, but it does not scale to the connection limit in Q7 and blocks
  async code when it waits.

**Chosen:** `Arc<tokio::sync::Mutex<Database>>` with `spawn_blocking`. The
mutex is the database-level exclusive lock of ADR 0015, held per statement for
autocommit, and held by the connection for the life of its transaction.

Rules:

- **Lock wait.** `lock_owned` runs under a 5 s timeout. A timeout returns
  `LockTimeout`, which is retryable. The request is not run.
- **Autocommit.** A statement outside a transaction takes the lock, runs in
  `spawn_blocking`, and releases the guard when the response is written.
- **Transactions.** `Begin` keeps the guard in the connection state. Every
  request until `Commit` or `Abort` runs with that guard, and no other
  connection can run anything.
- **Defensive abort.** When a lock is first taken, if `in_transaction()` is
  already true, the server aborts that transaction before running the request.
  It should never happen, because a disconnect aborts (see 3), but the check
  is cheap and a leftover transaction must not leak into another client.
- **Poisoned pager.** `PagerError::Poisoned` means the in-memory state can no
  longer be trusted. It is fatal: the server responds with the error, closes
  every connection, and shuts down (see 6).
- **Lost guard.** If a `spawn_blocking` closure panics, the guard is dropped
  without being returned, and the mutex is unlocked while the database state is
  unknown. The server treats a join error from `spawn_blocking` as fatal, the
  same as `Poisoned`.

### 3. Transaction lifetime

- **Transactions named by an id** that outlive the connection. Needs a
  registry, cleanup of abandoned ids, and a way to resume after a reconnect.
- **Connection-scoped transactions.** The transaction belongs to the connection
  that began it. Simple, and the lock follows the connection.

**Chosen:** connection-scoped transactions, with these rules.

- **Disconnect aborts.** When the connection closes for any reason, its
  transaction is aborted and its guard is released.
- **Idle timeout 30 s.** A transaction with no request for 30 s is aborted and
  the guard is released. The connection enters the sticky `TxnLost` state (the
  `txn_state` value 3 of ADR 0018). Every request except `Abort` returns
  `TransactionTimedOut`, until the client sends `Abort` to acknowledge it. The
  server does not roll back silently to a state the client did not expect.
- **Lock wait 5 s.** See 2. Retryable.
- **Doomed transactions.** The doom rule of ADR 0015 is unchanged. `txn_state`
  reports `doomed` (2) while the transaction is doomed.

### 4. Backpressure and limits

Q7 sets the values. All are configurable through the server configuration.

- **`max_connections` 128.** A semaphore with `try_acquire_owned`. A connection
  over the limit gets `TooManyConnections` and is closed, so the accept loop is
  never blocked.
- **In-order requests.** A connection handles one request at a time. Replies
  come in the order requests were sent (Q8). `request_id` lets the client
  match replies without a second channel, and the server echoes it.
- **Batches.** Streamed results (`Find`, `Aggregate`, `ListModels`,
  `ListIndexes`) are sent in batches of about 1 MiB (`batch_target`, announced
  in `HelloOk`). The batches go through a bounded `mpsc` channel of capacity 2,
  and the blocking side uses `blocking_send`. A slow client fills the channel,
  the blocking side waits, and it holds the lock while it waits (Q5). The
  stall is visible on purpose. MVCC removes it (after Phase 11).
- **Write timeout 30 s.** A write to a socket that does not drain within 30 s
  closes the connection. This bounds the damage from a slow reader, but the
  lock is released only when the connection task ends.
- **Handshake 10 s.** A connection that does not finish `Hello` within 10 s is
  closed. This blocks slowloris clients from holding a semaphore permit.
- **Frame limit.** The body limit is checked against the header before any
  allocation (ADR 0018).

### 5. Logging

- **`tracing`.** The standard choice for async Rust: levels, structured fields
  and spans that follow a connection across `spawn_blocking`. Costs two
  dependencies.
- **`eprintln!`.** One line per event, no levels, no structure.

**Chosen (owner decision, 2026-12-14):** `tracing` for the library and
`tracing-subscriber` (features `fmt`, `env-filter`) in the binaries.
- The `server` module only emits events and spans (`tracing::info!`, `warn!`,
  `error!`, `debug!`). It never installs a subscriber, so tests stay silent.
- `src/bin/se-server.rs` installs the subscriber; `RUST_LOG` selects the level
  (default `info`).
- One span per connection with fields `peer` and `conn_id`; statements log
  `opcode` and `request_id`. Events never include document values or filters
  (ADR 0012).
- Events: connection accepted/closed, handshake failure, lock wait timeout,
  transaction aborted (disconnect, idle timeout, shutdown), shutdown phases,
  poisoned pager (`error`).
- The storage layer stays free of `tracing` (CLAUDE.md 5.4).

### 6. Graceful shutdown

- **Stop accepting, drain, checkpoint, exit.** The server stops accepting
  connections when a stop signal arrives, and open connections get a
  `ShuttingDown` error for new requests.
- **Signals.** A `watch` channel carries the stop state. Ctrl-C (`tokio::signal::ctrl_c`)
  is portable. SIGTERM uses `tokio::signal::unix::signal` under `cfg(unix)`.

  shortcut: SIGTERM is unix-only. Windows gets Ctrl-C only, which is the
  cross-platform port item in CLAUDE.md section 10.

- **Deadline 10 s.** Connections have 10 s to finish their current request and
  release their transactions. After that the server aborts the remaining
  transactions and closes the sockets.
- **Final checkpoint.** After the connections stop, the database checkpoints in
  `spawn_blocking`, so the WAL is written into the file (ADR 0006). The checkpoint
  is blocking work and never runs on a tokio worker.
- **Poisoned or lost guard.** Shutdown starts at once, and the checkpoint is
  skipped when the pager is poisoned, because its state is not trusted.

### 7. Ownership of data across `spawn_blocking`

CLAUDE.md section 5.1 requires that borrowing be tried first. `spawn_blocking`
requires a `'static + Send` closure, so the data the closure uses must be owned
by it. The engine calls run on the blocking pool, so their inputs and outputs
must be moved in and out.

What moves:

- The `OwnedMutexGuard<Database>`, which is `Send` because `Database` is `Send`
  (checked by a compile-time test at step 6 of the Phase 11 roadmap, as ADR 0015
does for `Database`).
- The request body buffer. It is moved into the closure, parsed as a
  `DocumentRef` or a filter view, and returned with the response.
- The response buffer. Replies are built into a `Vec<u8>` that is moved back
  to the connection and reused for the next reply.

Options tried, in the order of CLAUDE.md section 5.1:

1. **Restructure scope.** The guard and the buffers cannot be borrowed by a
   closure on another thread. `Database` is `!Sync`, so `&Database` cannot
   cross threads at all. Restructuring does not remove the need to move the
   guard.
2. **Explicit lifetimes and borrowed views.** Lifetimes cannot outlive the
   closure, and `spawn_blocking` has no scoped form.
3. **Indices or offsets.** Indices into the request buffer do not help: the
   buffer still has to move into the closure to be read there.
4. **`Cow`.** Only helps when some paths own and others borrow. Here every call
   crosses the thread boundary, so every path must own.
5. **Arena or slab allocation.** An arena that the connection owns still has
   to move into the closure, so it does not remove the move. It would help to
   reuse the buffers, and the design does reuse them (below).
6. **Owned data.** Used, as follows. The buffers are moved in and returned out,
   so one allocation per connection serves many requests (no per-request
   allocation, no clone). The guard is moved in and returned out.

Rejected alternatives within option 6:

- **`Arc<Database>` shared between threads.** Does not compile: `Database` is
  `!Sync` (ADR 0015).
- **`block_in_place`.** Borrows across the call, but it runs the engine on a
  tokio worker thread. It is not allowed on a `current_thread` runtime, and it
  removes a worker from the pool for the whole call. `spawn_blocking` is the
  intended path for blocking work.
- **Cloning request bodies.** A body can be up to 16 MiB, and a clone doubles
  the peak memory of every request.

**Consequence:** this design needs an ADR under section 5.1, which this is. The
move is one owned guard and reused buffers. No `Rc`, no `Arc` of data, and no
`clone` per request.

### 8. Layout

- **A workspace with several crates.** Clear boundaries, but more `Cargo.toml`
  files and a bigger change for a learning project.
- **A single package.** The library holds the protocol, server, client and CLI
  modules. The binaries live in `src/bin`. The REPL stays in `src/main.rs`.

**Chosen:** a single package (Q10).

- `src/protocol/`: frame codec, requests, responses, error codes. No I/O.
- `src/server/`: listener, connection state, transaction lifetime, batching,
  shutdown.
- `src/client/`: the blocking `std::net` client library (Q9).
- `src/cli/`: command parsing shared by the REPL and the client (step 10).
- `src/bin/se-server.rs` and `src/bin/se-client.rs`. The names are placeholders
  (Q11), like the protocol magic `STNP`.
- `src/main.rs` keeps the REPL during Phase 11 (Q15).

### 9. Network defaults

- **Bind address.** `127.0.0.1` by default (Q12). Remote access needs an
  explicit flag.
- **Authentication and TLS.** None in Phase 11. A server bound to localhost
  is not exposed to the network, and the README says so.

## Decision

- Add `tokio` with the seven features above, and nothing else.
- Share `Database` as `Arc<tokio::sync::Mutex<Database>>`. Run engine calls in
  `spawn_blocking`, moving the owned guard and the reused buffers in and out.
  Lock wait 5 s (`LockTimeout`, retryable).
- Scope transactions to the connection. Disconnect aborts. Idle 30 s moves the
  connection to the sticky `TxnLost` state until the client sends `Abort`. A
  defensive abort runs when a lock is first taken inside a transaction. A
  poisoned pager is fatal and starts shutdown.
- Limits (all configurable): 128 connections, frame body 16 MiB + 64 KiB,
  batches about 1 MiB over a capacity-2 channel with `blocking_send`, write
  timeout 30 s, handshake 10 s.
- Requests are handled strictly in order on one connection, and every request
  carries a `request_id` that the reply echoes.
- Shut down on Ctrl-C, and on SIGTERM under `cfg(unix)` (shortcut note in the
  code). A `watch` channel carries the stop state. Deadline 10 s, then a final
  checkpoint in `spawn_blocking`, skipped when the pager is poisoned.
- Log with `tracing`.
- Layout: one package. Modules `protocol`, `server`, `client`, `cli` in the
  library. Binaries `se-server` and `se-client` in `src/bin` (placeholder
  names). The REPL stays in `src/main.rs`.
- Bind `127.0.0.1` by default. No authentication and no TLS in Phase 11.

## Consequences

- One global lock. A slow client that holds a batch, or an idle transaction
  inside the timeout, stalls every other connection. The limits bound this but
  do not remove it. MVCC readers are the fix, after Phase 11.
- A `spawn_blocking` panic loses the guard, and the server must stop (fatal).
  The same applies to a poisoned pager.
- `read_exact` is not cancel-safe inside `select!`. Frame reading must not be
  cancelled mid-frame, so the shutdown and timeout logic wait on the request
  boundary, not in the middle of a read.
- Blocking calls on async threads must be avoided. The final `Database` drop
  checkpoints, so the shutdown path runs it in `spawn_blocking`.
- Memory per connection is bounded by the frame limit and the batch target,
  times the connection limit (128 times about 16 MiB in the worst case). This
  is recorded as a risk, not solved.
- Slowloris is limited by the handshake timeout and the write timeout. Idle
  connections before a handshake hold a permit until the 10 s timeout.
- SIGTERM is unix-only. Windows needs the cross-platform port (CLAUDE.md
  section 10).
- One `fsync` per autocommit write. Group commit remains deferred (ADR 0015).
- A panic in a blocking statement poisons the server: later requests answer
  `Poisoned` and the server shuts down. Known gap: a panic after `wal.append`
  but before `install_pool` inside `commit_op` could leave a stale pool, and
  the checkpoint on drop would then write stale pages. Only `Result`-based code
  runs in that window. Closing it needs a pager change (poison the pager from
  outside so the drop skips the checkpoint); deferred.
- `tracing` and `tracing-subscriber` add two dependencies (and their
  transitive crates) to the package.
- Not in this ADR (see the Phase 11 roadmap): the wire format (ADR 0018),
  authentication, TLS, MVCC, streaming with `getMore`, and cursor timeouts.

## Amendments

### Amendment 1: implementation notes (2026-12-15)

The decisions above stand. This amendment records how the code differs from the
text, or adds detail the text did not give. It was checked against `src/server/`
and `src/client/` at the end of Phase 11 (`feat/server`, commit `4a74de7`).

a. **Transactions run through dispatch.** `Begin`, `Commit` and `Abort` are
   ordinary statements on the blocking thread, like every other request. The
   session does not decide when a transaction ends. After each statement it asks
   `Database::in_transaction()`. If no transaction is open, the guard is dropped
   on the blocking thread before the reply is written, and the session is Idle.
   If one is open, the guard goes back into the session. The one exception is a
   `Commit` or `Abort` with no transaction open: the connection answers
   `NoTransaction` (403) without taking the lock.
b. **The idle wait uses `peek`.** Inside a transaction, a connection waits for the
   next byte with `TcpStream::peek` under the idle timeout. `peek` consumes
   nothing, so a timeout cannot cut a header in two. The first design used
   `readable()`, whose cached readiness was stale after a read that did not hit
   `WouldBlock`.
c. **Shutdown details.** An idle connection gets `ShuttingDown` with request id 0,
   then it is closed. A request that was already read when the stop arrived is
   refused with `ShuttingDown` under its own request id, and it is not started. A
   request already running finishes first. `serve` always calls
   `Session::close()`, whatever ended the connection, so an open transaction is
   aborted and the lock is released. `ServerHandle::shutdown()` returns a
   `ShutdownReport { forced, aborted_transaction, checkpointed, poisoned }`.
   `forced` counts the connections aborted at the deadline. `aborted_transaction`
   is set when the final step found a transaction that a forced connection left
   open. `checkpointed` is false when the server was poisoned. After a poison, an
   idle connection gets `Poisoned` (503) instead of `ShuttingDown`.
d. **Panics and poisoning.** A panic inside a blocking statement is handled by
   `PoisonOnPanic`, which is declared after the lock guard, so it drops first and
   sets the shared flag before the lock is released. Later statements get
   `Poisoned`, the server stops, and the final drop aborts the staged operation.
   `ServerConfig::fault` is a `FaultHook` that runs under the lock before each
   statement. The tests use it to cause a panic. It is `None` in `se-server`. The
   pager gap in Consequences is still open.
e. **Streaming as built.** The frames are built on the blocking thread by
   `Emitter` (`src/server/stream.rs`). The connection task only writes them. The
   channel holds two frames (`STREAM_QUEUE`), and `blocking_send` waits when it is
   full. The connection sends each written buffer back through a std channel, so
   a long stream reuses a few buffers. An empty result is `Done(0)`, with no empty
   `Batch`. A batch closes before it would pass `batch_target`, and it always
   holds at least one document. If a stream ends in `Error`, every batch before it
   has `MORE` set. On the client, the streaming method is `Cursor::next_document`,
   not `next`, because clippy reads `next` as an iterator method. Dropping a cursor
   before `Done` or `Error` marks the client broken and shuts the socket down. The
   server then notices at its next write, stops the scan and releases the lock.
f. **`create_model_with`.** `create_model` and `create_model_with` both call the
   private helper `create_model_encoded`, which runs one atomic operation.
   `create_model` keeps its JSON path (`descriptor::encode`). `create_model_with`
   checks the schema with `check_schema`, then stores it in its document form.
g. **Doomed transactions.** The pager's doom flag is private and has no accessor.
   `dispatch::is_doomed` reads the catalog root page, which returns
   `TransactionAborted` in a doomed transaction. It runs only after a failed
   statement. A `Pager::is_doomed()` accessor would remove that read. It is a
   possible cleanup, not a fix.
h. **Two messages for one condition.** The server answers `Commit` or `Abort` with
   no transaction open as "no transaction is open" (`NoTransaction`, 403). The
   pager's `Display` for the same error is "No transaction in progress". The text
   differs on the wire and in the REPL. `tests/client_bin.rs` normalises the
   difference, so the parity test passes. Pick one text in a later step.
i. **Errors in a stream.** An `Error` that ends a stream is sent after the batches
   already built. Those batches are all sent with `MORE` set, as ADR 0018 requires.
   The client has already returned the documents of those batches from
   `next_document` when the `Error` arrives, and the connection stays usable.
j. **Limits the table did not list.** `frame_timeout` (30 s, `ServerConfig`)
   bounds the read of each frame body. Inside a transaction it also bounds the
   header read. A client that stops in the middle of a frame while it holds a
   transaction keeps the lock for up to 30 s. The handshake timeout closes the
   connection without an `Error` frame. The client's default read and write
   timeouts are 30 s each.
k. **No idle timeout outside a transaction.** A connection with no transaction
   has no idle timeout. It holds one of the 128 permits until the client closes,
   so 128 idle clients refuse the next connection. This is a known limit.
l. **Logging as built (Q16).** The library emits `tracing` events and spans. The
   `se-server` binary installs the subscriber (`RUST_LOG`, default `info`).
   `se-client` installs no subscriber and logs nothing, so `RUST_LOG` has no
   effect on it.
m. **Binary options.** `se-server` takes `--db` (default `se.db`), `--listen`
   (default `127.0.0.1:7878`) and `--max-connections` (default 128). The other
   limits are `ServerConfig` fields, and only tests and library users set them.
   `se-client` takes `--connect` (default `127.0.0.1:7878`).
n. **Stop signals.** Ctrl-C works everywhere. SIGTERM is listened for under
   `cfg(unix)`, with the shortcut note in `src/bin/se-server.rs`. On Linux, SIGTERM
   ended a running server with `checkpointed: true`.

### Amendment 2: server reads on snapshots (2026-12-22)

ADR 0019 (MVCC readers) moves reads off the database lock. The decisions above
stand. The points below are what Phase 12 built, from `src/server/` at commit
`265f263`.

a. **Reads on snapshots.** Idle reads (`FindById`, `Count`, `Explain`, `Stats`,
   `Verify`) and streams (`Find`, `Aggregate`, `ListModels`, `ListIndexes`) take a
   fresh snapshot from a `ReadHandle`, and they run in `spawn_blocking` without
   the `Mutex<Database>`. The server keeps the `ReadHandle` next to the mutex.
   Inside a write transaction the same requests use the guard, so they see the
   transaction's own writes.
b. **Lock wait.** `lock_wait` (5 s) now applies only to writes, DDL, `Begin` and
   `Checkpoint`.
c. **Read-only transactions.** `BeginRead` keeps a `DbSnapshot` in the session
   (`Txn::Reading`). It takes no lock and reports `txn_state` `Open`. The idle
   timeout (`idle_txn_timeout`, 30 s) gives `Lost`, as for a write transaction.
   `max_snapshot_age` (`ServerConfig`, 60 s) is checked at the end of each held
   read and before each stream batch. A snapshot past it gives `SnapshotTooOld`
   (407) and `Lost`. The rules of the requests inside the transaction are in
   ADR 0018, amendment 2.
d. **Shutdown drain.** The final checkpoint polls for up to 5 s while a reader
   still holds a snapshot (`READER_DRAIN`). If a snapshot still blocks it, the
   checkpoint is skipped and `ShutdownReport.checkpointed` is `false`. Nothing
   is lost: the WAL is durable, and the next open recovers it (ADR 0006).
e. **Poisoned pager gap closed.** The gap of Phase 11 (a panic between the WAL
   append and the pool install could leave a stale pool) is closed. A panic while
   a lock of `Shared` is held poisons that `std::sync::Mutex`. The pager then
   returns `PagerError::Poisoned`, which the server maps to 503 and treats as
   fatal. The pager's drop skips its checkpoint when the pager is poisoned.
f. **Fault hooks.** `FaultHook::new` still runs for statements that take the lock.
   `FaultHook::on_read` runs for reads served from a snapshot, which take no lock
   (amendment 1, d).

### Amendment 3: final names (2026-12-22)

The decisions above stand. The project is now called Ceiba, as recorded in
[ADR 0020](0020-project-name.md).

a. **Binaries.** The server binary is `ceiba-server` and the client binary is
   `ceiba-client`. The text above keeps the names it was written with
   (`se-server`, `se-client`) and is not edited.
b. **Default file.** `ceiba-server --db` defaults to `ceiba.db`.
c. **Protocol magic.** The `Hello` magic is `CEIB`. Section 8 calls `STNP` a
   placeholder; it was replaced when the project got its name.

### Amendment 4: stop signals on Windows (2026-12-25, Phase 13)

The decisions above stand. The stop signals of section 6 now cover Windows.

a. **Console events.** `src/bin/ceiba-server.rs` stops on Ctrl-C, Ctrl-Break,
   the console window closing, and the system shutting down. This replaces the
   shortcut in section 6 that said Windows gets Ctrl-C only. That shortcut
   pointed to the cross-platform item of AGENTS.md section 10, now closed.
b. **Cut short.** After the last two events, Windows ends the process within a
   few seconds, even if the shutdown is not done. The deadlines of section 6 are
   longer than that, so the final checkpoint may not run. Nothing committed is
   lost: the next open recovers the WAL (ADR 0006).
c. **SIGTERM** stays under `cfg(unix)`, as in section 6.
