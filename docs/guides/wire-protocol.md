# Wire protocol: a driver guide (version 1)

This guide is for someone who writes a client in another language. It describes
version 1 of the protocol as the server implements it. The layouts were read from
`src/protocol/` (frame, body, request, response and error codes) and from the
server code that answers them (`src/server/`). The decisions are in
[ADR 0018](../decisions/0018-wire-protocol.md) (protocol) and
[ADR 0017](../decisions/0017-server-architecture.md) (server). If this guide and
an ADR disagree, the code is right and the ADR amendment says why.

Version 1 is frozen. A change to a body layout, a new required field or a change
of meaning of an existing code bumps the version (see [Versioning](#versioning)).

## Conventions

- Every integer is **little endian**.
- A **request** is sent by the client. A **reply** is sent by the server. The
  opcode says which one a frame is: requests are `0x01` to `0x52`, replies are
  `0x80` to `0x8B` and `0xFF`.
- Field names below are the names in the Rust code. They are for reference only.
- The server listens on `127.0.0.1:7878` by default
  (`ceiba-server --listen`). There is no TLS and no authentication. Do not expose
  the port to a network you do not trust.

## Connection and handshake

1. Open a TCP connection.
2. Send `Hello` (opcode `0x01`) as the **first frame**. Use request id 1.
3. Read the reply:
   - `HelloOk` (`0x81`): the connection is ready. Keep the `version`,
     `max_frame_body` and `batch_target` it announces.
   - `Error` (`0xFF`): the server closes the connection after it. The codes are
     `BadMagic` (105) when the magic is not `CEIB`, `UnsupportedVersion` (104)
     when your version range does not include 1, and `TooManyConnections` (107)
     when the server is full. That last one arrives **before** you send anything,
     with request id 0.
4. Any frame other than `Hello` before the handshake gets `HandshakeRequired`
   (106) and the connection is closed. The handshake must finish within 10 s, or
   the server closes the connection **without** sending an `Error`.

After the handshake:

- **Request ids.** Start at 1, and increase by 1 for each request. Skip 0: the
  server uses 0 for frames that are not replies to a request (see
  [Errors](#errors-and-txn_state)). Each reply echoes the id of its request.
- **Order.** The server handles one request at a time on a connection, and its
  replies come in the order the requests were sent. Wait for the whole reply
  (`Done` or `Error` for a stream) before you send the next request.
- **Timeouts.** The server closes the connection if a frame body does not arrive
  within 30 s of its header, and if a reply write does not finish within 30 s.
  See [Transactions and timeouts](#transactions-and-timeouts).

## Frame layout

Every frame starts with a 12-byte header, followed by `body_len` bytes of body.

| Offset | Size | Field        | Meaning |
|-------:|-----:|--------------|---------|
| 0      | 4    | `body_len`   | u32, length of the body, not counting the header |
| 4      | 1    | `opcode`     | request or reply opcode |
| 5      | 1    | `flags`      | bit 0 is `MORE`; every other bit must be 0 |
| 6      | 2    | `reserved`   | u16, must be 0 |
| 8      | 4    | `request_id` | u32, chosen by the client; 0 when the frame answers no request |

- `MORE` (bit 0) is set only on a `Batch` that is followed by another frame of
  the same stream (see [Streams](#streams-batch-more-done-and-error)).
- The largest body is **`max_frame_body`** from `HelloOk`: 16,842,752 bytes
  (16 MiB + 64 KiB). The server checks `body_len` before it reads the body. A
  larger value gets `FrameTooLarge` (102) and the connection is closed, because
  the next frame cannot be found. Check your own requests against the same limit
  before you send them.
- There is no checksum. The document parser and the storage engine check the
  content.

A body must be read **exactly**. Bytes left after the last field are
`MalformedFrame` (101), and so is a body that is shorter than its opcode needs.

## Primitive encodings

These are the types used inside bodies.

| Type      | Encoding |
|-----------|----------|
| `u8`      | 1 byte |
| `u16`     | 2 bytes, LE |
| `u32`     | 4 bytes, LE |
| `u64`     | 8 bytes, LE |
| `bool`    | `u8`: 0 is false, 1 is true. Any other value is `MalformedFrame` |
| `str`     | `u16` byte length, then that many UTF-8 bytes. Invalid UTF-8 is `MalformedFrame`. At most 65,535 bytes |
| `strs`    | `u16` count, then that many `str` |
| `uuid`    | 16 raw bytes, in the order of ADR 0008 (the same bytes that the document's `_id` holds) |
| `opt<T>`  | `u8` tag: 0 is absent, 1 is present and followed by a `T`. Any other tag is `MalformedFrame` |
| `doc`     | `u32` byte length, then an ADR 0008 document. The server checks it with `DocumentRef::parse`; a document that does not parse gets `InvalidDocument` (210) |
| `[u8; 4]` | 4 raw bytes (used only for the `Hello` magic `CEIB`) |

A document is ADR 0008 bytes: a version byte, a container length, a count, the
entries, the keys and the values. This guide does not describe that layout. Use
an encoder that follows ADR 0008. The limits are 16 MiB and a nesting depth of
100. The server checks that `_id` is a `uuid`. It does not check the UUID
version, but the client library generates version 7 (ADR 0018).

## Requests

Derived from `Request::decode` in `src/protocol/request.rs`. Body fields are in
the order listed.

| Opcode | Name         | Body fields | Reply |
|-------:|--------------|-------------|-------|
| `0x01` | Hello        | magic `[u8;4]` (`CEIB`), min_version `u16`, max_version `u16`, client `str` | `HelloOk` or `Error` |
| `0x02` | Ping         | none | `Pong` |
| `0x10` | CreateModel  | name `str`, schema `opt<doc>` | `Ok` |
| `0x11` | DropModel    | name `str` | `Ok` |
| `0x12` | ListModels   | none | `Batch`\* `Done` (docs `{name, schema?}`) |
| `0x20` | Insert       | model `str`, doc | `Id` |
| `0x21` | Replace      | model `str`, doc | `Ok` |
| `0x22` | FindById     | model `str`, id `uuid` | `Found` |
| `0x23` | DeleteById   | model `str`, id `uuid` | `Deleted` |
| `0x24` | Find         | model `str`, filter `doc`, projection `opt<doc>`, skip `u64`, limit `opt<u64>`, reverse `bool` | `Batch`\* `Done` |
| `0x25` | Count        | model `str`, filter `opt<doc>` | `Count` |
| `0x26` | Explain      | same body as `Find` | `Text` |
| `0x27` | Aggregate    | model `str`, pipeline `doc` (`{"pipeline": [...]}`), explain `bool` | `Batch`\* `Done`, or `Text` when explain is true |
| `0x28` | UpdateMany   | model `str`, filter `doc`, update `doc` | `WriteResult` |
| `0x29` | UpdateOne    | model `str`, filter `doc`, update `doc` | `WriteResult` |
| `0x2A` | DeleteMany   | model `str`, filter `doc` | `Count` |
| `0x30` | CreateIndex  | model `str`, name `str`, fields `strs`, unique `bool` | `Ok` |
| `0x31` | DropIndex    | model `str`, name `str` | `Ok` |
| `0x32` | ListIndexes  | model `str` | `Batch`\* `Done` (docs `{name, fields, unique}`) |
| `0x40` | Begin        | none | `Ok` |
| `0x41` | Commit       | none | `Ok` |
| `0x42` | Abort        | none | `Ok` |
| `0x43` | BeginRead    | none | `Ok` |
| `0x50` | Checkpoint   | none | `Info` |
| `0x51` | Stats        | none | `Info` |
| `0x52` | Verify       | none | `Info` |

Notes on the bodies:

- `Find` and `Explain` take a filter document. Send `{}` to match every document.
  `Count` takes an optional filter, and no filter counts every document.
- `Insert` needs a document with a `uuid` `_id`. The client generates it (UUID
  v7). A document without one gets `MissingId` (217). The server never adds an
  `_id`.
- `Replace` takes the target from the document's `_id`. A missing target gets
  `NotFound` (307).
- `Aggregate` takes the pipeline as a document with one key, `pipeline`, whose
  value is an array of stage documents. The stages are those of ADR 0016.
- Update documents follow ADR 0013.
- The filter, projection, update and pipeline are checked by the server, not by
  you. Their errors come back as `InvalidFilter` (204), `InvalidProjection` (205),
  `InvalidUpdate` (207) and `InvalidPipeline` (206).

## Replies

Derived from `Response::decode` in `src/protocol/response.rs`.

| Opcode | Name        | Body fields |
|-------:|-------------|-------------|
| `0x80` | Ok          | none |
| `0x81` | HelloOk     | version `u16`, max_frame_body `u32`, batch_target `u32`, server `str` |
| `0x82` | Pong        | none |
| `0x83` | Id          | `uuid` (the `_id` of the inserted document) |
| `0x84` | Found       | `opt<doc>` |
| `0x85` | Deleted     | `bool` |
| `0x86` | Count       | `u64` |
| `0x87` | WriteResult | matched `u64`, modified `u64` |
| `0x88` | Batch       | count `u32`, then `count` documents. `MORE` is in the header |
| `0x89` | Done        | total `u64`: documents sent in the whole stream |
| `0x8A` | Text        | `str` |
| `0x8B` | Info        | `doc` with the keys below |
| `0xFF` | Error       | code `u16`, retryable `bool`, txn_state `u8`, message `str` |

Keys of `Info` documents (all values are int64):

- `Checkpoint`: `wal_before`, `wal_after` (WAL bytes before and after).
- `Stats`: `hits`, `misses`, `evictions`, `write_backs` (buffer pool counters).
- `Verify`: `height`, `entries`, `node_pages`, `overflow_pages`.

`ListModels` and `ListIndexes` return documents: `{name, schema?}` per model, and
`{name, fields: [...], unique}` per index, in name or creation order.

## Streams: Batch, MORE, Done and Error

`Find`, `Aggregate`, `ListModels` and `ListIndexes` reply with a stream. A stream is
one of:

- `Batch`\* then `Done`: the documents, then the total.
- `Batch`\* then `Error`: the documents that were sent, then a failure.

Rules a driver must follow:

- Every `Batch` except the last has `MORE` (bit 0 of `flags`) set. The last has it
  clear, and it is followed by `Done`.
- A stream with **no documents** is just `Done` with `total` 0. The server never
  sends an empty `Batch`, so a `Batch` always holds at least one document.
- `Done.total` is the number of documents in all batches. Check it. A mismatch
  means the stream is broken.
- When a stream ends in `Error`, every `Batch` before it has `MORE` set, because
  the failure was not known when they were sent. Those documents were correct
  when they were read. The stream simply stopped early. The Rust client hands them
  out as they arrive, and reports the `Error` after them. A driver can do the
  same, or buffer them and discard them. Either way, the connection stays usable.
- `Aggregate` with `explain` set is not a stream. It is one `Text` frame and no
  `Done`.

A stream inside a write transaction (after `Begin`) runs under the database
lock. The connection holds that lock until `Commit` or `Abort`, not only until
the last frame. Writes, DDL, `Begin` and `Checkpoint` from other connections
wait for it, then get `LockTimeout`.

Any other stream reads from a snapshot and holds no lock, but a slow reader
keeps its snapshot open. If a commit happens after the snapshot was taken, the
WAL cannot be emptied until the snapshot ends: an explicit `Checkpoint` gets
`CheckpointBusy` (409), and the automatic checkpoints are skipped and tried
again after a later commit. The server checks the age of the snapshot before it
sends each `Batch`. Past 60 s, it ends the stream with `SnapshotTooOld` (407).
Inside a read-only transaction, the age counts from `BeginRead`.

Read the frames as they arrive, and do not stop in the middle. The protocol has
no cancel frame. If you must stop, close the socket: the server notices at its
next write, stops the scan and releases what the connection holds. A closed
socket ends the connection, so use `limit` when you only want part of a result.

## Errors and txn_state

An `Error` reply has this body:

- `code` (`u16`): the stable number of the error. Branch on this, never on the
  message.
- `retryable` (`bool`): the same request may be sent again. In version 1 this is
  set for `LockTimeout` (405), `SnapshotTooOld` (407) and `CheckpointBusy` (409).
- `txn_state` (`u8`): the state of this connection's transaction after the error:

  | Value | State | Meaning |
  |------:|-------|---------|
  | 0 | none  | no transaction is open |
  | 1 | open  | a transaction is open and usable |
  | 2 | doomed | a failed statement that had changed a page doomed the transaction. Only `Abort`, or `Commit` (which then closes it as an abort), ends it. Reads and writes get `TransactionAborted` |
  | 3 | lost  | the server aborted the transaction after the idle timeout, or a read-only transaction outlived the snapshot age (407). Every request except `Abort` gets `TransactionTimedOut` (406) until you send `Abort` |

- `message` (`str`): text for people. It never contains document values. Do not
  parse it.

The codes come in ranges. The hundreds digit is the category. Unknown codes in a
known category should be treated as a generic error of that category.

| Code | Name | Retryable | Meaning |
|-----:|------|:---------:|---------|
| 101 | MalformedFrame | no | a frame or body breaks a rule of the protocol |
| 102 | FrameTooLarge | no | `body_len` is over `max_frame_body` |
| 103 | UnknownOpcode | no | the request opcode is not in version 1 |
| 104 | UnsupportedVersion | no | no version in the client's range is supported |
| 105 | BadMagic | no | the `Hello` magic is not `CEIB` |
| 106 | HandshakeRequired | no | a frame arrived before `Hello` |
| 107 | TooManyConnections | no | the server is at its connection limit |
| 108 | ShuttingDown | no | the server is stopping |
| 201 | InvalidName | no | a model or index name breaks the naming rules |
| 202 | InvalidSchema | no | a schema breaks ADR 0011 |
| 203 | Validation | no | a document does not match the model's schema |
| 204 | InvalidFilter | no | a filter breaks the grammar |
| 205 | InvalidProjection | no | a projection breaks the rules |
| 206 | InvalidPipeline | no | an aggregation pipeline breaks the rules |
| 207 | InvalidUpdate | no | an update breaks the rules |
| 208 | ImmutableId | no | an update tries to change `_id` |
| 209 | TypeMismatch | no | an operator met a value of the wrong type |
| 210 | InvalidDocument | no | a document is not valid |
| 211 | InvalidIndex | no | an index definition breaks the rules |
| 212 | IndexKeyTooLarge | no | an index key is too large |
| 213 | IndexedArray | no | an indexed field is an array |
| 214 | KeyTooLarge | no | a key is too large |
| 215 | Overflow | no | integer arithmetic overflowed |
| 216 | MemoryLimit | no | a blocking stage exceeded its memory limit (100 MiB) |
| 217 | MissingId | no | an insert or replace has no uuid `_id` |
| 301 | ModelNotFound | no | no model has this name |
| 302 | ModelExists | no | a model with this name exists |
| 303 | IndexNotFound | no | the model has no index with this name |
| 304 | IndexExists | no | an index with this name exists |
| 305 | DuplicateId | no | a document with this `_id` exists |
| 306 | DuplicateKey | no | a unique index already holds this key |
| 307 | NotFound | no | the document does not exist |
| 308 | IdMismatch | no | the `_id` in the document does not match its key |
| 401 | TransactionAborted | no | the transaction is doomed: abort it |
| 402 | TransactionInProgress | no | a transaction is already open |
| 403 | NoTransaction | no | no transaction is open |
| 404 | OperationInProgress | no | an operation is already in progress |
| 405 | LockTimeout | **yes** | the database lock was not free within 5 s |
| 406 | TransactionTimedOut | no | the transaction was aborted after the idle timeout or the snapshot age: send `Abort` |
| 407 | SnapshotTooOld | **yes** | a read outlived the server's snapshot age (60 s). A new request takes a new snapshot. Inside a read-only transaction, send `Abort` first |
| 408 | ReadOnlyTransaction | no | a write or DDL statement inside a read-only transaction. The transaction stays open |
| 409 | CheckpointBusy | **yes** | an explicit `Checkpoint` found a snapshot pinned below the WAL end. Retry after the readers end |
| 501 | Io | no | an I/O error on the server |
| 502 | Corrupt | no | the database file is corrupt |
| 503 | Poisoned | no | fatal: the server stopped after a panic or a failed pager; it closes every connection |
| 504 | Locked | no | the database file is locked by another process |
| 505 | Internal | no | an error with no better code, or a request the server did not expect |

Connection behaviour after an `Error`:

- The server **closes** the connection after 101, 102, 104, 105, 106, 107, 108
  and 503. It also closes after 210 when the frame's own document did not parse.
- The connection **stays open** after every other error. That includes 103
  (`UnknownOpcode`), where the frame was intact, and 405 (`LockTimeout`).
- A frame-level error on the header is sent with request id 0, because the server
  cannot trust the header.

## Transactions and timeouts

- `Begin` (`0x40`) keeps the database lock for this connection until `Commit` or
  `Abort`. Writes, DDL, `Begin` and `Checkpoint` from other connections wait for
  the lock in order. A statement that waits more than **5 s** gets `LockTimeout`
  (405), which is retryable.
- Between `Begin` and `Commit`, the transaction's statements run under the lock
  the connection holds. Other connections' reads do not wait. `FindById`,
  `Count`, `Explain`, `Stats`, `Verify`, `Find`, `Aggregate`, `ListModels`,
  `ListIndexes` and `BeginRead` run on a snapshot with no lock. They see the
  last commit, not the open transaction's writes (`Stats` reports the live
  counters of the buffer pool). `Ping`, and `Commit` or `Abort` with no
  transaction open, are answered without the lock.
- A statement that fails **after it has changed a page** dooms the transaction
  (`txn_state` 2). A statement that fails before it changes any page leaves the
  transaction open. Further reads and writes of a doomed transaction get
  `TransactionAborted`. `Abort` ends it. `Commit` on a doomed transaction closes
  it as an abort and answers `TransactionAborted`.
- `Commit` or `Abort` with no transaction open gets `NoTransaction` (403), and the
  server answers without taking the lock. The message of this error is "no
  transaction is open". The engine's own text for the same case is "No
  transaction in progress". A driver should branch on the code.
- An **idle transaction**, with no request for **30 s**, is aborted by the server.
  The lock is released and `txn_state` becomes 3 (lost). Every request except
  `Abort` then gets `TransactionTimedOut` (406). Send `Abort` to acknowledge it.
  The answer is `Ok`, and the state goes back to 0.
- Closing the connection aborts an open transaction.
- Statements outside a transaction are **autocommit**: each one is its own
  transaction. Each write waits for its own `fsync`. A read takes a snapshot for
  the length of the request and takes no database lock.

Timeouts at a glance (server side, from `ServerConfig`):

| What | Limit | Result when it expires |
|------|-------|------------------------|
| Handshake (`Hello` read and reply) | 10 s | connection closed, no `Error` |
| Frame body after its header | 30 s | connection closed |
| Frame header, while a transaction is open | 30 s | connection closed, transaction aborted |
| Reply write | 30 s | connection closed |
| Lock wait (writes, DDL, `Begin`, `Checkpoint`) | 5 s | `LockTimeout` (405), retryable |
| Idle transaction (write or read-only) | 30 s | `TxnLost` state, `TransactionTimedOut` until `Abort` |
| Snapshot age (reads, read-only transactions) | 60 s | `SnapshotTooOld` (407), retryable |
| Shutdown | 10 s | remaining connections are closed |

The Rust client's defaults are 10 s to connect and 30 s for each read and write.
A statement that takes longer than the read timeout fails on the client side,
even though the server finishes it. Choose timeouts above the longest statement
you send.

## Read-only transactions and snapshot reads

Reads do not wait for writes, and writes do not wait for reads. A read sees
the database as of the moment it started. The server takes no database lock for
a read.

- **Autocommit reads.** `FindById`, `Count`, `Explain`, `Stats`, `Verify`,
  `Find`, `Aggregate`, `ListModels` and `ListIndexes` outside a transaction
  take one snapshot for the whole request. A stream holds that snapshot until
  its last batch is sent.
- **`BeginRead`** (`0x43`) opens a read-only transaction. It holds one snapshot
  across requests, so every read in it sees the same data. The reply is `Ok`,
  and the transaction is open. `Commit` and `Abort` both end it, and `Commit`
  answers `Ok`. Its idle timeout is 30 s, as for other transactions.
- **Inside a read-only transaction**, a write or DDL statement gets
  `ReadOnlyTransaction` (408), which is not retryable. The transaction stays
  open. `Begin` or `BeginRead` gets `TransactionInProgress` (402).
- **`Checkpoint`** from any connection gets `CheckpointBusy` (409) while a
  snapshot is pinned below the WAL end. Inside a read-only transaction the error
  keeps `txn_state` 1, because the transaction's own snapshot causes it. The
  automatic checkpoints of the server do not report it.
- **Snapshot age.** A snapshot older than 60 s gives `SnapshotTooOld` (407). For
  a point read the check runs after the read, so a read that takes 60 s or more
  gets 407 even though it finished. A stream gets the error after the batches
  it already sent, with `MORE` set on them.

What a driver should do:

- **407 outside a transaction.** Send the same request again. It takes a new
  snapshot. `retryable` is `true`.
- **407 inside a read-only transaction.** The snapshot is gone and `txn_state`
  is 3 (lost). Send `Abort`, then `BeginRead` again, then the reads. Do not
  retry the read on the same transaction: it gets `TransactionTimedOut` (406).
- **409.** Wait, then retry the `Checkpoint`. It does not succeed until the
  readers end. A driver that holds a read-only transaction must send `Commit` or
  `Abort` before it retries, because its own snapshot blocks the checkpoint. A
  409 does not mean the data is damaged: the WAL is safe.
- **408.** Send `Abort` (or `Commit`) to end the read-only transaction. Then
  write in a write transaction (`Begin`) or in autocommit.
- **Disconnecting** aborts a read-only transaction and frees its snapshot.

## Limits

| Item | Value |
|------|-------|
| Frame body (`max_frame_body`) | 16,842,752 bytes (16 MiB + 64 KiB), announced in `HelloOk` |
| Document | 16 MiB, depth 100 (ADR 0008) |
| Batch (`batch_target`) | about 1 MiB (1,048,576 bytes), announced in `HelloOk`. A batch always holds at least one document, so a single larger document is sent alone |
| `str` | 65,535 bytes |
| Error message | 65,535 bytes; longer text is cut |
| Connections | 128 by default. One more gets `TooManyConnections` |
| Lock wait (writes, DDL, `Begin`, `Checkpoint`) | 5 s |
| Idle transaction | 30 s |
| Snapshot age (reads) | 60 s |

## Versioning

- Version 1 is the only version. The `Hello` range lets a client offer several
  versions, and the server picks one. A server that does not support version 1
  answers `UnsupportedVersion`.
- A change to any body layout, a new required field, or a change to the meaning
  of a code or opcode bumps the version.
- Within a version, new opcodes and new error codes may be added. An error code
  never changes its number, and a number is never reused. A client must treat:
  - an unknown **reply** opcode as a protocol error;
  - an unknown **error code** as a generic error in the same category.
- The `version` in `HelloOk` is the one the connection uses. Do not send a
  version-2 request on a version-1 connection.

## Worked example: a session in hex

The session below was run against `ceiba-server` on a new database file. The
requests are the bytes that the crate's codec produces. The replies are the bytes
that the server sent. Each reply was decoded again with the codec and matched
its request. The session runs `CreateModel` first, because `Insert` needs the
model to exist:

```
Hello -> HelloOk -> CreateModel -> Ok -> Insert -> Id -> Find -> Batch -> Done
```

Each frame is shown as its 12-byte header and then its body. `>` is a request and
`<` is a reply. The document (65 bytes) is the ADR 0008 encoding of
`{"_id": <uuid>, "name": "Ada"}`. It appears in `Insert` and again in the `Batch`
reply, byte for byte.

```
> Hello, id 1: header 11 00 00 00 01 00 00 00 01 00 00 00  (body 17 bytes)
43 45 49 42 01 00 01 00 07 00 65 78 61 6d 70 6c
65

< HelloOk: header 17 00 00 00 81 00 00 00 01 00 00 00  (body 23 bytes)
01 00 00 00 01 01 00 00 10 00 0b 00 63 65 69 62
61 2f 30 2e 31 2e 30

> CreateModel "people", id 2: header 09 00 00 00 10 00 00 00 02 00 00 00  (body 9 bytes)
06 00 70 65 6f 70 6c 65 00

< Ok: header 00 00 00 00 80 00 00 00 02 00 00 00  (body 0 bytes)

> Insert "people", id 3: header 4d 00 00 00 20 00 00 00 03 00 00 00  (body 77 bytes)
06 00 70 65 6f 70 6c 65 41 00 00 00 01 40 00 00
00 02 00 00 00 08 03 00 26 00 00 00 2d 00 00 00
10 00 00 00 04 04 00 29 00 00 00 3d 00 00 00 03
00 00 00 5f 69 64 6e 61 6d 65 01 90 2f 3a 4b 7c
7d 2e 8a 1b 3c 4d 5e 6f 7a 8b 41 64 61

< Id: header 10 00 00 00 83 00 00 00 03 00 00 00  (body 16 bytes)
01 90 2f 3a 4b 7c 7d 2e 8a 1b 3c 4d 5e 6f 7a 8b

> Find "people", id 4: header 20 00 00 00 24 00 00 00 04 00 00 00  (body 32 bytes)
06 00 70 65 6f 70 6c 65 09 00 00 00 01 08 00 00
00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00

< Batch, last (MORE clear): header 49 00 00 00 88 00 00 00 04 00 00 00  (body 73 bytes)
01 00 00 00 41 00 00 00 01 40 00 00 00 02 00 00
00 08 03 00 26 00 00 00 2d 00 00 00 10 00 00 00
04 04 00 29 00 00 00 3d 00 00 00 03 00 00 00 5f
69 64 6e 61 6d 65 01 90 2f 3a 4b 7c 7d 2e 8a 1b
3c 4d 5e 6f 7a 8b 41 64 61

< Done, total 1: header 08 00 00 00 89 00 00 00 04 00 00 00  (body 8 bytes)
01 00 00 00 00 00 00 00
```

Reading the frames:

- **Hello** body: magic `CEIB`, min version `01 00`, max version `01 00`, client
  name `str` `07 00` + `example`.
- **HelloOk** body: version `01 00`; `max_frame_body` `00 00 01 01` =
  16,842,752; `batch_target` `00 00 10 00` = 1,048,576; server name `str`
  `0b 00` + `ceiba/0.1.0`. That is 2 + 4 + 4 + 2 + 11 = 23 bytes, the body
  length in the header.
- **CreateModel** body: name `str` `06 00` + `people`, then `opt` tag `00` (no
  schema). **Ok** has an empty body.
- **Insert** body: model `str` `06 00` + `people`, then the document: length
  `41 00 00 00` = 65, then the 65 bytes. The reply **Id** carries the same 16
  `uuid` bytes as the document's `_id`.
- **Find** body: model `str`; filter document `09 00 00 00` + `01 08 00 00 00
  00 00 00 00` (the empty document `{}`); projection tag `00` (none); skip
  `u64` = 0; limit tag `00` (none); reverse `00`. That is 8 + 13 + 1 + 8 + 1 + 1
  = 32 bytes.
- **Batch** (flags `00`, so `MORE` is clear, which makes it the last batch):
  count `01 00 00 00`, then the document (length `41 00 00 00` = 65).
- **Done** total `01 00 00 00 00 00 00 00` = 1.

Frames are in the order sent. The request ids are 1 to 4, and every reply echoes
the id of its request.

## Checklist for a new driver

1. Open TCP, send `Hello` with id 1, read `HelloOk`. Handle an `Error` with id 0
   first (`TooManyConnections`).
2. Use the `max_frame_body` from `HelloOk` to reject oversized requests before you
   send them.
3. Number requests from 1, skip 0, and check that each reply echoes the id.
4. Read streams to `Done` or `Error`. Check `Done.total`, and expect `MORE` on
   every batch but the last.
5. Branch on the numeric code. Retry only when `retryable` is true.
6. Inside a transaction, keep sending requests, or they time out after 30 s. After
   `TransactionTimedOut`, send `Abort`.
7. Treat `ShuttingDown` (108) and `Poisoned` (503) as the end of the connection.
