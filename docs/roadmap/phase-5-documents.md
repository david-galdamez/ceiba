# Phase 5: Documents

Goal: a binary document format with in-place field access, a borrowed reader,
a streaming builder, a UUID v7 `_id`, JSON in and out, and REPL `insert` and
`find` commands. It is a new layer, `src/document/`, above `storage`. The
pager file format, the WAL and the `StorageEngine` trait do not change.

Related decisions: [ADR 0008](../decisions/0008-document-format.md) (document
format). It adds a note to [ADR 0005](../decisions/0005-btree-node-format.md)
(section 5: the entry table at the front of the document keeps the inline
prefix option open, without implementing it).
[ADR 0009](../decisions/0009-json-serde.md) (JSON input through serde_json)
amends ADR 0008 section 10.

Out of scope: catalog and collections (Phase 6; the REPL keeps one tree at
page 1), validation and schemas (Phase 6), filters and projections (Phase 7;
only `get_path` here), indexes and order-preserving key encoding for any type
other than `_id` (Phase 8), in-place or partial updates (an update rewrites the
whole document), a field-name dictionary, compression, varints and a compact
v2 layout, decimal, regex and timestamp types, extended JSON as input
(`$uuid`, `$date`, `$binary`), REPL delete or update of documents, zero-copy
reads from page guards (Phase 9, ADR 0007), a monotonic counter within one
millisecond for v7, any change to the file header, the WAL or the engine trait.

Reading (_Database Internals_): Ch. 3 intro, Binary Encoding (Primitive Types,
Strings and Variable-size Data, Bit-Packed Data, Versioning); Ch. 3 Slotted
Pages; Ch. 2 B-Tree Basics (sequential keys); Ch. 4 Overflow Pages.

## Design constraints

- Types: null, bool, int64, float64, string, binary, array, object, uuid,
  datetime (`i64` ms since the Unix epoch). One `u8` tag each; unknown tags are
  rejected.
- Layout: one version byte (`1`), then a container. A container is
  `len u32 | count u32 | count x 15-byte entry | key area | value area`, with
  offsets relative to the container. An entry is
  `tag u8 | key_len u16 | key_off u32 | value_off u32 | value_len u32`.
  Object entries are sorted by key bytes (binary search, no duplicates); array
  entries are in index order with empty keys.
- Little-endian for all lengths, offsets and numbers. The UUID is big-endian
  (RFC order) because it is also the B+Tree key. No alignment: reads use
  `from_le_bytes`.
- Limits: `MAX_DOCUMENT_SIZE` 16 MiB, key length at most `u16::MAX`,
  `MAX_DEPTH` 100.
- Sorted key order, not insertion order. Field names inline.
- Eager validation: `DocumentRef::parse` checks the whole tree once, so
  accessors cannot fail on a parsed document. Parse guarantees safety, not
  canonical bytes.
- The builder is a streaming API into a caller buffer, with reused scratch
  stacks. `end()` sorts the entries and splices the table in.
- `_id`: UUID v7, 16 raw bytes as the B+Tree key, also stored inside the
  document. Randomness from `/dev/urandom` through `std::fs` (temporary, unix only,
  marked `// shortcut:`).
- JSON input uses `serde_json` through a streaming visitor (ADR 0009). Output
  is hand written and uses `{"$uuid"}`, `{"$binary"}`, `{"$date"}` and
  `{"$float"}` for the types JSON lacks.
- One `thiserror` enum `DocumentError`.
- No new dependency except `serde` and `serde_json` (ADR 0009). No `unsafe`,
  no panics. No owned-data ADR: readers borrow, `Uuid` is `Copy`.

## How each step works

The agent implements each step following the approved plan, with tests, and
explains the change for review. The owner reviews the diff before the commit.
See [AGENTS.md](../../AGENTS.md) sections 3 and 4.

## Steps

| #  | Step                 | Goal                                                                                                         | Reading (_Database Internals_)                 | Status    |
| -- | -------------------- | ------------------------------------------------------------------------------------------------------------ | ---------------------------------------------- | --------- |
| 0  | ADR and roadmap      | ADR 0008 (proposed), note in ADR 0005 and in the phase 2 roadmap, this file, README row                      | Ch. 3 intro; Binary Encoding; Versioning       | Done |
| 1  | `Uuid` and skeleton  | `document/{mod,error,uuid}.rs`, `lib.rs`; `tests/document_uuid.rs` (version and variant bits, big-endian ms prefix, memcmp order, Display/FromStr round trip with proptest, FromStr never panics, `now_v7` distinct) | Ch. 3 Primitive Types; Ch. 2 B-Tree Basics | Done |
| 2  | Reader               | `document/reader.rs`: `DocumentRef::parse`, `ObjectRef`/`ArrayRef` (`get`, `len`, `iter`), `Value<'a>`, `get_path`, `id`; `tests/document_reader.rs` (hand-written byte fixtures, every rejection rule, proptest on random bytes and byte-flip mutations) | Ch. 3 Strings and Variable-size Data; Slotted Pages | Done |
| 3  | Builder              | `document/builder.rs`; `tests/document_builder.rs` (model to builder to parse to read round trip, golden bytes against the step 2 fixture, misuse errors, duplicate key, size and depth limits) | Ch. 3 Bit-Packed Data | Done |
| 4  | JSON in and out      | `document/json.rs` (input through `serde_json`, ADR 0009; `serde` and `serde_json` added to `Cargo.toml`), `Display` for `DocumentRef`; unit tests (escapes, surrogates, int vs float, depth, trailing garbage), proptest model to JSON to document, parser never panics | —                                              | Done |
| 5  | REPL                 | `Insert { json }` and `Find { id }` in `src/cmd/commands.rs` and `repl.rs`; `scan` prints `<uuid> : <json>` for 16-byte keys with a valid document; tests including a large document in overflow and `tests/repl.rs` restart | Ch. 4 Overflow Pages | Done |
| 6  | Docs                 | ADR 0008 and ADR 0009 accepted, roadmap statuses and known limits, README (status, REPL commands, types table), AGENTS.md section 9 rows (document format; JSON input: serde_json visitor, ADR 0009) | —                                              | Done      |

One commit per step on `feat/documents`.

## Known limits and follow-ups

- 15 bytes per field plus inline names: small documents are 2 to 3 times the
  size of BSON and reach overflow sooner. A compact v2 is future work.
- The bytes are not canonical (the value area keeps insertion order), so Phase 7
  equality and Phase 8 index keys must compare values, not bytes.
- Key order differs from MongoDB and is visible in `find`.
- Eager parse is O(size) on every read; revisit with Phase 9 guards.
- The builder splice is O(size x depth).
- UUID: `/dev/urandom` is a unix-only shortcut that conflicts with the
  cross-platform goal (Linux, macOS, Windows) and must be replaced when that
  work happens (`getrandom` with a dependency ADR, or a `cfg(windows)` path); v7 is not monotonic within one millisecond;
  the clock can go backward, so ids are only nearly sorted; uniqueness comes
  from 74 random bits.
- `_id` is stored twice (key and document); Phase 6 validation must keep them
  equal.
- JSON integers beyond `i64` become a lossy `f64`; extended JSON is output
  only. The REPL `insert` takes the rest of the line as raw JSON when it starts
  with `{`, so no quoting is needed; `insert '{...}'` also works.
- `-0` parses as the float `-0.0`, not as the integer `0`.
- JSON syntax errors report line and column from `serde_json` (ADR 0009).
- The table-first layout only keeps the ADR 0005 inline prefix option open.
- One REPL tree holds `set`/`get` keys and documents until the Phase 6 catalog.
  `scan` prints an entry as a document when its key is 16 bytes and its value
  parses.
