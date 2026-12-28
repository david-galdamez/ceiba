# 0008. Document binary format

- Status: accepted (Phase 5, step 6, 2026-12-01)
- Date: 2026-11-30

## Context

After Phase 4 the engine stores opaque bytes: `StorageEngine::put(tree, key,
value)` and `get`, over a B+Tree with a buffer pool and a WAL. Nothing knows
what a value is. The REPL stores `set key value` text. Phase 5 defines what a
document looks like on disk and how code reads it.

Facts about the current code that constrain the design:

- A value larger than a leaf cell goes to an overflow chain, whole (ADR 0005,
  section 5, "the whole value out of line"). An inline prefix was left for
  later, "once the document format (Phase 5) shows whether it helps".
- Right-only appends (ADR 0005, tree invariant 5, "Exception, right-only
  appends") fill leaves completely when keys arrive in order. Random keys
  split pages everywhere.
- Reads copy the whole value out of the B+Tree into a caller buffer (ADR
  0007, Q4 copy-out). Zero-copy guards are Phase 9.
- `src/storage/pager/codec.rs` has little-endian helpers (`read_u32`,
  `slice`, ...) but they return `PageError`, a pager error. The document layer
  needs its own error type and its own small helpers over `get`.
- The REPL keeps a single tree fixed at page 1 (`REPL_ROOT` in
  `src/cmd/repl.rs`) until the catalog exists (Phase 6).
- ADR 0003 says "No serialization crates": the codecs are hand written.
- The lints deny indexing, `unwrap` and unchecked arithmetic. Every read of
  untrusted bytes must be bounds-checked.

Goal of this phase: a self-describing binary document format with in-place
field access (a field is found without decoding the whole document), a
borrowed reader, a streaming builder, a UUID `_id`, JSON in and out, and a
REPL `insert` / `find`.

Constraints:

- New layer `src/document/` above `storage`. No new dependency except `serde`
  and `serde_json` for JSON input (ADR 0009). No `unsafe`, no panics
  (AGENTS.md 5.2, 5.3).
- No change to the pager file format, the WAL or the `StorageEngine` trait.
- Reading never allocates per field: `DocumentRef<'a>` borrows the buffer
  (AGENTS.md 5.1).

Reading (_Database Internals_): Ch. 3 intro, Binary Encoding (Primitive
Types, Strings and Variable-size Data, Bit-Packed Data, Versioning); Ch. 3
Slotted Pages; Ch. 4 Overflow Pages.

## Options considered

### 1. Layout for field lookup (Q2)

Rough cost per field for `"age": 5` stored as int64 (name 3 bytes, value 8):

- **BSON** (MongoDB): a linear list `tag | name NUL | value`. Cost
  1 + 3 + 1 + 8 = 13 bytes. Smallest of the three for scalars, simple to
  write, but finding a field is O(n) and a nested document must be skipped
  value by value or by its length prefix. No random access to array elements.
- **MessagePack**: compact varints and tiny headers (a fixint is one byte, a
  short string has a one byte header). The same field costs about
  1 + 3 + 1 = 5 bytes (small int) or 1 + 3 + 9 = 13 (int64). There are no
  lengths for maps, only counts, so skipping a value means decoding it and
  there is no random access at all.
- **Sorted entry table, Postgres JSONB / MySQL JSON style**: a fixed-size
  entry per field (tag, key length, key offset, value offset, value length),
  sorted by key, followed by the keys and the values. Binary search finds a
  field in O(log n) and array element `i` is entry `i` in O(1). Cost
  15 + 3 + 8 = 26 bytes for the same field, about twice BSON.

**Chosen:** the sorted entry table. The shape is the one of the slotted pages
of ADR 0003 (an offset table first, then the data), and in-place field
access is the point of the phase. The space cost is accepted and written down
in the consequences.

### 2. Insertion order (Q3)

- **Keep insertion order** (MongoDB). Needs a second index (sorted by key for
  lookup, plus the order) or a linear scan.
- **Sorted key order** (Postgres `jsonb`). Iteration and JSON output follow
  the sorted order.

**Chosen:** sorted. Consequence: `find` prints keys in byte order, not in
the order the user typed.

### 3. Field names (Q4)

- **Inline in every document.** Self-describing, no dependency on a catalog.
- **A per-model dictionary of names.** Smaller documents, but needs the
  catalog (Phase 6).

**Chosen:** inline. A dictionary can come in a v2 once the catalog exists.

### 4. Limits (Q5)

`MAX_DOCUMENT_SIZE` is 16 MiB (as MongoDB), so all offsets and lengths are
`u32`. A key is at most `u16::MAX` bytes. `MAX_DEPTH` is 100: it bounds the
recursion of parse, the JSON reader and `Display`. Large documents already
spill to overflow chains (ADR 0005, section 5), so nothing changes in the
B+Tree.

### 5. Byte order and alignment (Q6)

- Little-endian for every length, offset and number, like ADR 0003.
- The UUID is the only big-endian value (RFC 4122 order), because it is also
  the B+Tree key, and `memcmp` order must be time order (Q12).
- No alignment: reads use `from_le_bytes` on copied arrays, never a cast of a
  pointer.

### 6. Versioning (Q7)

- **Version in the file header.** Every document of a file has the same
  version, so a change needs a full rewrite. The header is not touched in
  this phase.
- **One version byte at the start of each document.** `parse` rejects any
  value other than `1`. Documents of different versions can coexist, and a
  migration can be lazy (rewrite on update) (Ch. 3, Versioning).

**Chosen:** a version byte per document.

### 7. Validation: eager or lazy (Q8)

- **Lazy**: check each container when it is first touched. Every accessor
  returns a `Result`.
- **Eager**: `DocumentRef::parse(&[u8])` checks the whole tree once and
  returns a view. Accessors return `Option` or plain values and cannot fail
  on a checked document.

**Chosen:** eager. Reads already copy the whole value out of the B+Tree (ADR
0007), so an O(size) check costs about as much as that copy. Revisit with the
Phase 9 guards.

### 8. Building a document (Q9)

- **Build an owned tree, then encode.** Simple, but allocates a node per
  value and needs an owned-data ADR (AGENTS.md 5.1, step 6).
- **Streaming builder** that writes straight into a caller buffer.

**Chosen:** streaming. `DocumentBuilder::new(out: &mut Vec<u8>)` with `key`,
`null`, `bool`, `int64`, `float64`, `string`, `binary`, `uuid`, `datetime`,
`begin_object`, `begin_array`, `end`, `finish`. Every call returns a
`Result`. The output buffer belongs to the caller. Internal scratch stacks for
the pending entries and keys are reused `Vec`s, like the scratch buffer of ADR
0004. Both are owned, but neither outlives the build, and no value is cloned
into a tree, so no owned-data ADR is needed.

### 9. How `_id` is stored and generated (Q11, Q12)

- **UUID v4** (random): inserts land all over the B+Tree, split pages and
  evict hot pages from the buffer pool.
- **UUID v7**: a 48-bit millisecond timestamp prefix, then random bits. New ids
  are larger than old ones, so inserts use the right-only append path of ADR
  0005.

**Chosen:** v7. The B+Tree key is the 16 raw UUID bytes. `_id` also stays
inside the document, so the document is complete on its own for Phase 6
validation and Phase 7 projections (cost about 33 bytes; both copies must
agree).

Randomness, in order:

1. **`getrandom` crate or the `uuid` crate with its `v7` feature**: a new
   dependency (needs its own ADR) and it hides what we want to learn.
2. **Hashing with `RandomState`**: a hack, not a source of randomness.
3. **Read 10 bytes from `/dev/urandom` with `std::fs`**: no dependency, works
   on Linux and macOS, not on Windows.

**Chosen:** 3, as a temporary shortcut marked in the code with `// shortcut:
unix-only randomness, replace when the cross-platform work happens`. It
conflicts with the owner's goal that the database runs on Linux, macOS and
Windows. Today the pager and the WAL are also unix-only
(`std::os::unix::fs::FileExt`) and the port is planned later; when it
happens this must be replaced too, with the `getrandom` crate (dependency
ADR) or a `cfg(windows)` path.

Amendment (2026-12-25, ADR 0022): `/dev/urandom` is replaced by the `getrandom`
crate on every platform, and the `shortcut:` note is gone. The pager and the WAL
are no longer unix-only either (ADR 0021).

### 10. JSON (Q13)

- **`serde_json`**: builds an owned `Value` tree and then converts it, two
  passes, plus an owned-data ADR and a dependency ADR.
- **A hand-written parser (about 300 lines)** in `src/document/json.rs` that
  drives the same builder API. Phase 7 filters are JSON stored as documents
  and reuse it.

**Chosen:** hand-written.

Amendment (2026-11-30, ADR 0009): the JSON input path is no longer
hand-written. `serde_json` lexes the text and a serde visitor streams each
token into `DocumentBuilder`. The writer stays hand-written. The hand-written
parser that this section chose was removed.

## Decision

### Types

One `u8` tag each; unknown tags are rejected (Ch. 3, Bit-Packed Data).

| Tag | Type     | Value bytes                                       |
|-----|----------|---------------------------------------------------|
| 0   | null     | 0                                                 |
| 1   | bool     | 1 (`0` or `1`)                                    |
| 2   | int64    | 8, little-endian                                  |
| 3   | float64  | 8, little-endian IEEE 754                         |
| 4   | string   | UTF-8, no length prefix (the entry has it)        |
| 5   | binary   | raw bytes                                         |
| 6   | array    | a container                                       |
| 7   | object   | a container                                       |
| 8   | uuid     | 16, RFC order (big-endian)                        |
| 9   | datetime | 8, `i64` milliseconds since the Unix epoch, LE    |

### Document

```
0   u8   version (1)
1   container (the root object)
```

### Container (objects and arrays have the same shape)

All offsets are relative to the start of the container.

```
0                u32  len     bytes of the whole container
4                u32  count   number of entries
8                count x entry (15 bytes each)
8 + 15*count     key area     keys concatenated, in entry order
...              value area   values, in insertion order

entry: tag u8 | key_len u16 | key_off u32 | value_off u32 | value_len u32
```

- Object entries are sorted by key bytes (`memcmp`) with no duplicates.
  Lookup is a binary search.
- Array entries are in index order and every key is empty. Element `i` is
  entry `i`.
- Each entry is self-contained (explicit lengths). A nested container is a
  container with its own relative offsets, so it can be copied as is.
- The table comes first, not last, so that a future inline prefix (ADR 0005,
  section 5) reaches it from the first page.

Example, `{"a": 1}`: the version byte plus a container of 8 + 15 + 1 + 8 =
32 bytes, 33 in total (offsets relative to the container):

```
01                       version
20 00 00 00              len = 32
01 00 00 00              count = 1
02                       entry: tag int64
01 00                      key_len = 1
17 00 00 00                key_off = 23 (8 + 15)
18 00 00 00                value_off = 24
08 00 00 00                value_len = 8
61                       key area: "a"
01 00 00 00 00 00 00 00  value area: 1 as i64 LE
```

### Reader

`DocumentRef::parse(&[u8]) -> Result<DocumentRef<'_>, DocumentError>` checks:

- the version byte;
- `len` fits the slice exactly, with no trailing bytes;
- `count * 15` fits (with `checked_*`);
- every key and value range is inside the container;
- every tag is known; fixed-width values have the exact length; a bool is 0
  or 1;
- strings and keys are valid UTF-8;
- object keys are strictly increasing (this gives uniqueness and makes the
  binary search correct);
- array keys are empty;
- a nested container's `len` equals the entry's `value_len`;
- depth is at most `MAX_DEPTH`.

Parse guarantees safety, not canonical form: two different byte strings can
decode to the same document (the value area order is not fixed). Accessors
still use `.get()` because of the lints, and never fail on a checked
document. `Value<'a>` (named to avoid a clash with `btree::node::ValueRef`)
borrows the buffer. `ObjectRef::get_path("a.b.2.c")` walks objects and uses a
numeric segment as an array index. MongoDB's implicit fan-out over arrays is
Phase 7. `DocumentRef::id() -> Option<Uuid>`.

### Builder

Values are written straight into `out`. On `end()` the pending entries are
sorted and the table plus key area are spliced in at `frame_start + 8`, and
each `value_off` is shifted by the inserted size. Nested containers use
relative offsets, so they do not move internally. The cost is a `memmove` of
O(size x depth), fine at the limits. Misuse is an error, never a panic: a
value without a key in an object, a key in an array, an unbalanced `end`, a
duplicate key, a document over the size limit, nesting over the depth limit.

### UUID layout (v7)

```
bytes 0-5   48-bit Unix milliseconds, big-endian
byte  6     0x70 | 4 random bits
byte  7     random
byte  8     0x80 | 6 random bits
bytes 9-15  random
```

`Uuid` is `Copy` over `[u8; 16]`. `Uuid::v7_from_parts(ms, [u8; 10])` is pure
(for tests), `Uuid::now_v7()` reads `SystemTime` and the random bytes. Display
and `FromStr` use the 8-4-4-4-12 hex form.

### JSON

`json::parse_into(input: &str, b: &mut DocumentBuilder)` streams the members
of a top-level object into the builder's open top object (the REPL writes `_id`
first). Numbers: `i64` first, else `f64`; `-0` parses as the float `-0.0`;
non-finite values are rejected.
Strings support every escape, including `\u` surrogate pairs, and are
borrowed when there is no escape. Depth is limited. Output (`Display` for
`DocumentRef`): uuid, binary and datetime print as `{"$uuid":"..."}`,
`{"$binary":"<hex>"}`, `{"$date":ms}`; NaN and infinities as
`{"$float":"NaN"}`, and so on. Input does not accept these extended forms by
default. ADR 0009 amendment 1 adds an opt-in extended input mode. A
user-given `_id` is a duplicate-key error.

### Where it lives

`src/document/` with `mod.rs`, `error.rs`, `uuid.rs`, `reader.rs`,
`builder.rs`, `json.rs`, and `pub mod document;` in `lib.rs`. One `thiserror`
enum `DocumentError`: `Truncated`, `BadVersion`, `BadTag`, `Malformed(&'static
str)`, `InvalidUtf8`, `DuplicateKey`, `TooLarge`, `TooDeep`,
`Builder(&'static str)`, `Json(serde_json::Error)`, `BadUuid`, `Io`.

Storage: B+Tree key = the 16 raw UUID bytes, value = the document bytes. Until
the catalog (Phase 6) the REPL calls `engine.put` directly. Phase 5 defines
the key encoding of `_id` only; order-preserving encoding of any other type
is Phase 8.

## Consequences

- 15 bytes per field plus inline names: a small document is 2 to 3 times the
  size of the same BSON and reaches overflow sooner. A compact v2 (u16 offsets
  under 64 KiB, small scalars inline in the entry, no repeated names) is
  future work; the version byte is for that.
- The bytes are not canonical (the value area keeps insertion order).
  Phase 7 equality and Phase 8 index keys must compare values, not bytes.
- Key order differs from MongoDB and is visible in `find`.
- Eager parse is O(size) on every read. Revisit with Phase 9 guards.
- The builder splice is O(size x depth).
- UUID: `/dev/urandom` is a unix-only shortcut that conflicts with the cross-platform goal and must be replaced (see section 9); v7 is not monotonic within one
  millisecond; the clock can go backward, so ids are only nearly sorted;
  uniqueness comes from 74 random bits.
- `_id` is stored twice (key and document). Phase 6 validation must keep them
  equal.
  Amendment (2026-12-01, ADR 0010 and ADR 0011): resolved in Phase 6.
  `put_document` checks `doc.id() == Some(key)` on insert and replace and
  returns `IdMismatch` otherwise.
- JSON integers beyond `i64` become a lossy `f64`. Extended JSON is output
  only. Quoting JSON for `shlex` in the REPL is awkward.
- Putting the entry table at the front only keeps the ADR 0005 inline-prefix
  option open. It does not implement it.
- One REPL tree holds both `set`/`get` keys and documents until the catalog.
- Out of scope: catalog and collections (Phase 6); validation and schemas
  (Phase 6); filters and projections (Phase 7, only `get_path` here); indexes
  and key encoding for types other than `_id` (Phase 8); in-place or partial
  updates (an update rewrites the whole document); a field-name dictionary,
  compression, varints, a compact v2; decimal, regex and timestamp types;
  extended JSON as input (ADR 0009 amendment 1 adds it as an opt-in mode);
  REPL delete or update of documents; zero-copy reads
  from page guards (Phase 9); a monotonic counter within one millisecond for
  v7; any change to the file header, the WAL or the engine trait.
- No new dependency except serde and serde_json for JSON input (ADR 0009),
  no `unsafe`, no format change of the pager file or the WAL. No owned-data ADR: `DocumentRef` and `Value<'a>` borrow everything.
- Phase 7 follow-up (2026-12-01, ADR 0012): the two notes that Phase 7 closes,
  value equality (the `Value` doc in `reader.rs`) and array fan-out (the
  `get_path` doc), are resolved by ADR 0012. Equality and order come from
  `document::order::compare`, and fan-out comes from the query layer's
  `visit_path`. `get_path` keeps its one-path behavior.
- Phase 7b note (2026-12-03, ADR 0013): partial updates (`$set`, `$unset`,
  `$inc`) still rewrite the whole document. The changed document is rebuilt
  with `DocumentBuilder` and written as a new value. No in-place update was
  added, so the format and the out-of-scope list above are unchanged.
