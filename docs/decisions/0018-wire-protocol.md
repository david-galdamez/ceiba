# 0018. Wire protocol

- Status: proposed
- Date: 2026-12-14

## Context

CLAUDE.md section 9 fixes a custom binary protocol over TCP, and section 1 says
the project should be open to any client, so drivers can be written in any
language. Phase 11 defines version 1 of that protocol. The server and the
client library are written against it (ADR 0017).

The protocol carries the operations the engine already has: models, documents,
filters, projections, updates, indexes, aggregation, transactions, and the
maintenance commands `checkpoint`, `stats` and `verify`. Documents travel in the
binary format of ADR 0008, so the server does not convert them to JSON and back.

The format has to meet these requirements.

- A reader can check the length of a frame before it allocates anything.
- A reader can match a reply to its request, and can tell a streamed reply from
  a single one.
- A new client can tell that it is talking to a compatible server, and an
  incompatible one fails at the handshake.
- Errors carry a stable number, so a driver can branch on them, and a message
  that never contains document values (ADR 0012).
- The engine's own error types can be mapped to the wire without losing the
  category.

_Database Internals_ Ch. 1 covers the transport layer and the client-server
interaction, which this design follows: a framed message, a request identifier,
and a version negotiation. Section names are cited from memory; verify against
the book.

## Options considered

### 1. Framing

- **Length-prefixed frames with a fixed header.** The reader reads 12 bytes,
  checks the length, then reads the body. It is simple, and the length check
  comes before any allocation.
- **Delimited frames** (newline or a terminator byte). Needs escaping, and
  documents can hold any byte.
- **A checksum per frame.** The TCP checksum covers transport errors, and the
  WAL already covers storage. A second checksum adds cost and a new format to
  maintain.

**Chosen:** a 12-byte header and a length-prefixed body, with no checksum
(Q17). The body limit is checked against the header first.

### 2. Body encoding

- **JSON bodies.** Easy to debug, and every language has a parser. But documents
  would be converted to JSON and back on each hop, extended JSON would be needed
  for the binary types, and the size would grow.
- **Protocol Buffers or a similar schema tool.** A dependency and a schema
  language. The format would be defined twice, once in the schema and once in
  ADR 0008.
- **Positional typed fields.** Each request has a fixed layout of typed fields
  (Q3). Documents are ADR 0008 bytes (Q2). It is small, needs no dependency, and
  the layout is written in this ADR.

**Chosen:** positional typed fields, with documents in ADR 0008 format (Q2, Q3).
Any change to a body layout bumps the protocol version.

### 3. Who generates `_id`

- **The server generates the UUID v7** (the REPL does this today). The server
  then has to rebuild the document with the new `_id`, which means copying the
  document bytes.
- **The client generates the UUID v7** (Q4). `Insert` requires a document with
  a `uuid` `_id`, and the server answers `MissingId` otherwise. The server does
  not rebuild documents.

**Chosen:** the client generates the `_id`. This keeps the server from copying
documents. A client library can offer a convenience that fills in `_id`, but the
protocol does not.

### 4. Streamed results

- **One reply with every document.** Simple, but the whole result must fit in
  memory, and a 16 MiB frame caps it.
- **Batches with a cursor and `getMore`.** Needs a cursor id, a timeout for
  unused cursors, and a way to resume while other writes run. The lock of
  ADR 0015 is held while the cursor is open, so the cursor would hold a
  database-wide lock between requests.
- **Batches that hold the lock** until the last batch is sent (Q5). A `Find`
  is `Batch*` followed by `Done`, or `Batch*` followed by `Error`. No cursor
  id, and no `getMore`, until MVCC readers exist.

**Chosen:** batches that hold the lock. Every batch but the last has `MORE` set
in its header, and the last has `Done`.

### 5. Request ids and ordering

- **No request id.** Requests are answered in order, and the client matches
  replies by position. Simpler, but a client cannot pipeline safely after a
  timeout.
- **A `request_id` in every header, echoed by the server** (Q8). Replies are
  still in order (ADR 0017), but a client can match replies to requests, detect
  a lost reply, and log the id.

**Chosen:** `request_id` in every header. The server echoes it, and it uses 0
for unsolicited frames.

### 6. Error codes

- **Error names as strings.** Readable, but a driver branches on strings, and a
  rename breaks it.
- **Numbers grouped by category**, stable for the life of version 1 (chosen).
  The hundreds digit gives the category, the number is fixed, and a retryable
  flag is in the reply.

**Chosen:** `u16` codes by category. Numbers never change. A new code takes a
new number, and a meaning never moves to another number.

### 7. Mapping engine errors

- **Match each error type by hand in the server.** Easy to get wrong, and each
  nested error type needs its own match.
- **A classifier that unwraps the layers.** `QueryError` wraps `CatalogError`,
  which wraps `BTreeError`, which wraps `PagerError`. The classifier walks down
  the layers until it finds a known variant, so the wire code is decided in one
  place.

**Chosen:** a classifier that unwraps `QueryError` to `CatalogError` to
`BTreeError` to `PagerError` (step 3 of the Phase 11 roadmap). Messages come from
the engine's `Display`, which never includes document values (ADR 0012).

## Decision

### Header and limits

Protocol version 1. All integers are little endian. The header is 12 bytes:

| Offset | Size | Field | Meaning |
|---|---|---|---|
| 0 | 4 | `body_len` u32 | length of the body, excluding the header |
| 4 | 1 | `opcode` u8 | request or response opcode |
| 5 | 1 | `flags` u8 | bit 0 is `MORE` (responses only); any other bit set is `MalformedFrame` |
| 6 | 2 | `reserved` u16 | must be 0 |
| 8 | 4 | `request_id` u32 | chosen by the client, echoed by the server; 0 means unsolicited |

- `MAX_FRAME_BODY = MAX_DOCUMENT_SIZE + 64 KiB`, that is 16 MiB + 64 KiB. The
  server announces it in `HelloOk`. The reader checks `body_len` against it
  before allocating. A larger value is `FrameTooLarge`, and the connection is
  closed, because the reader can no longer find the next frame.
- No checksum (Q17).

### Body primitives

| Type | Encoding |
|---|---|
| `str` | `u16` length, then UTF-8 bytes. Invalid UTF-8 is `MalformedFrame` |
| `doc` | `u32` length, then the ADR 0008 bytes. Validated with `DocumentRef::parse` before use |
| `opt<T>` | `u8` tag: 0 is absent, 1 is present followed by `T` |
| `u64` | 8 bytes |
| `bool` | `u8`, 0 or 1. Any other value is `MalformedFrame` |
| `uuid` | 16 bytes in the ADR 0008 order |
| `strs` | `u16` count, then that many `str` |

A body must be read exactly. Trailing bytes after the last field are
`MalformedFrame`.

### Handshake

The first frame on a connection must be `Hello`. Any other frame before it gets
`HandshakeRequired`, and the connection is closed. The handshake must finish
within 10 s.

- **Client** sends `Hello`: `magic` (the 4 bytes `b"STNP"`), `min_version` u16,
  `max_version` u16, `client` str.
- **Server** answers `HelloOk`: `version` u16 (the chosen version), `max_frame_body`
  u32, `batch_target` u32, `server` str.
- If the magic is wrong, the server sends `Error(BadMagic)` and closes. If no
  version in the range is supported, it sends `Error(UnsupportedVersion)` and
  closes.

An unknown opcode after the handshake gets `Error(UnknownOpcode)`, and the
connection stays open, because the frame has a known length. A frame whose body
does not match its opcode is `MalformedFrame`, and the connection is closed,
since the reader may have lost its place.

### Request opcodes

| Opcode | Name | Body | Reply |
|---|---|---|---|
| 0x01 | Hello | see above | HelloOk |
| 0x02 | Ping | none | Pong |
| 0x10 | CreateModel | name str, schema opt<doc> | Ok |
| 0x11 | DropModel | name str | Ok |
| 0x12 | ListModels | none | Batch* Done, docs `{name, schema?}` |
| 0x20 | Insert | model str, doc (must have a uuid `_id`) | Id |
| 0x21 | Replace | model str, doc (`_id` from the document) | Ok |
| 0x22 | FindById | model str, id uuid | Found |
| 0x23 | DeleteById | model str, id uuid | Deleted |
| 0x24 | Find | model str, filter doc, projection opt<doc>, skip u64, limit opt<u64>, reverse bool | Batch* Done |
| 0x25 | Count | model str, filter opt<doc> | Count |
| 0x26 | Explain | same body as Find | Text (the plan line) |
| 0x27 | Aggregate | model str, pipeline doc `{"pipeline": [...]}`, explain bool | Batch* Done, or Text when explain is true |
| 0x28 | UpdateMany | model str, filter doc, update doc | WriteResult |
| 0x29 | UpdateOne | model str, filter doc, update doc | WriteResult |
| 0x2A | DeleteMany | model str, filter doc | Count (documents deleted) |
| 0x30 | CreateIndex | model str, name str, fields strs, unique bool | Ok |
| 0x31 | DropIndex | model str, name str | Ok |
| 0x32 | ListIndexes | model str | Batch* Done, docs `{name, fields: [...], unique}` |
| 0x40 | Begin | none | Ok |
| 0x41 | Commit | none | Ok |
| 0x42 | Abort | none | Ok |
| 0x50 | Checkpoint | none | Info (`wal_before`, `wal_after` as int64) |
| 0x51 | Stats | none | Info (`hits`, `misses`, `evictions`, `write_backs`) |
| 0x52 | Verify | none | Info (`height`, `entries`, `node_pages`, `overflow_pages`) |

### Response opcodes

| Opcode | Name | Body |
|---|---|---|
| 0x80 | Ok | none |
| 0x81 | HelloOk | see handshake |
| 0x82 | Pong | none |
| 0x83 | Id | uuid |
| 0x84 | Found | opt<doc> |
| 0x85 | Deleted | bool |
| 0x86 | Count | u64 |
| 0x87 | WriteResult | matched u64, modified u64 |
| 0x88 | Batch | u32 `n`, then `n` docs. `MORE` is set on every batch but the last |
| 0x89 | Done | total u64 (documents sent in the stream) |
| 0x8A | Text | str |
| 0x8B | Info | doc |
| 0xFF | Error | code u16, retryable bool, txn_state u8, message str |

- A streamed reply is `Batch*` followed by `Done`, or `Batch*` followed by
  `Error`. A stream that ends in `Error` has already sent some batches, and the
  client discards them.
- A stream with no document is just `Done` with `total` 0: there is no empty
  `Batch`. A `Batch` always holds at least one document. When a stream ends in
  `Error`, the batches before it have `MORE` set, because the failure was not
  known when they were sent. `Aggregate` with `explain` set is not a stream: it
  is one `Text` frame.
- `txn_state`: 0 none, 1 open, 2 doomed, 3 lost (the idle-timeout state of
  ADR 0017).
- `Info` and `ListModels`/`ListIndexes` documents use the ADR 0008 format. Their
  keys are fixed in this table.
- The message is a human-readable text, and it never contains document values
  (ADR 0012).

### Error codes

The numbers are stable for version 1 and never change. A new code takes an
unused number.

| Code | Name | Retryable |
|---|---|---|
| **1xx protocol** | | |
| 101 | MalformedFrame | no |
| 102 | FrameTooLarge | no |
| 103 | UnknownOpcode | no |
| 104 | UnsupportedVersion | no |
| 105 | BadMagic | no |
| 106 | HandshakeRequired | no |
| 107 | TooManyConnections | no |
| 108 | ShuttingDown | no |
| **2xx bad input** | | |
| 201 | InvalidName | no |
| 202 | InvalidSchema | no |
| 203 | Validation | no |
| 204 | InvalidFilter | no |
| 205 | InvalidProjection | no |
| 206 | InvalidPipeline | no |
| 207 | InvalidUpdate | no |
| 208 | ImmutableId | no |
| 209 | TypeMismatch | no |
| 210 | InvalidDocument | no |
| 211 | InvalidIndex | no |
| 212 | IndexKeyTooLarge | no |
| 213 | IndexedArray | no |
| 214 | KeyTooLarge | no |
| 215 | Overflow | no |
| 216 | MemoryLimit | no |
| 217 | MissingId | no |
| **3xx state** | | |
| 301 | ModelNotFound | no |
| 302 | ModelExists | no |
| 303 | IndexNotFound | no |
| 304 | IndexExists | no |
| 305 | DuplicateId | no |
| 306 | DuplicateKey | no |
| 307 | NotFound | no |
| 308 | IdMismatch | no |
| **4xx transactions** | | |
| 401 | TransactionAborted | no |
| 402 | TransactionInProgress | no |
| 403 | NoTransaction | no |
| 404 | OperationInProgress | no |
| 405 | LockTimeout | yes |
| 406 | TransactionTimedOut | no |
| **5xx server** | | |
| 501 | Io | no |
| 502 | Corrupt | no |
| 503 | Poisoned (fatal: the server closes all connections and shuts down) | no |
| 504 | Locked | no |
| 505 | Internal | no |

The retryable flag is set only for `LockTimeout` in version 1. The flag is
carried in every error, so a later version can mark more codes without a new
opcode.

### Versioning

- Version 1 is the only version. A layout change to any body, a new required
  field, or a change to a code's meaning bumps the version.
- New opcodes and new error codes can be added within a version. Clients must
  treat an unknown response opcode as a protocol error, and an unknown error
  code as a generic error with the same category.
- The protocol is frozen at step 12 of the Phase 11 roadmap. Until then the
  layouts can change in the same branch.

## Consequences

- A reader can reject an oversized frame before allocating, and the limit is
  the same one the engine applies to documents plus a fixed margin.
- The server never converts documents. Insert and replace check the `_id`
  presence and the document layout, and nothing else is rebuilt.
- Because the client generates `_id`, a request that does not have one fails
  with `MissingId` rather than receiving a generated one. This is a deliberate
  difference from the REPL.
- Streaming holds the database lock until the last batch is sent. A slow client
  therefore slows everyone (ADR 0017). `getMore` and cursors come with MVCC.
- Error numbers are part of the public contract. Any change to a number is a
  breaking change and needs a new version.
- Without a checksum, corruption inside a frame is caught only by the document
  parser (`DocumentRef::parse`) and by the engine. This is a known gap, and it
  is accepted for version 1 (Q17).
- The message text is for people. Drivers must branch on codes, not on text.
- A binary protocol needs a documented layout for every language. The protocol
  guide (`docs/guides/wire-protocol.md`) is part of Phase 11 step 12.
