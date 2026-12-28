# Phase 8: Secondary indexes

Status: done. All steps are closed on `feat/indexes`, and ADR 0014 is accepted
(step 11). Single-field, compound and unique indexes, and index scans in
`find`, `count`, `delete_many` and the update paths, are in place. The
amendments in ADR 0014 record the details fixed at close.

Goal: single-field, compound and unique secondary indexes on a model. An index
is a B+Tree whose keys are an order-preserving encoding of the indexed fields,
followed by the document's `_id`. The query planner uses an index for an
equality or a range on its fields, instead of scanning the whole model. Writes
(insert, replace, update, delete) keep every index in step with its documents,
in the same atomic operation (one WAL record per write).

The index metadata lives inside the model descriptor (ADR 0014, option 1). The
new layer code is `src/index/` (key encoding, index specs, keys built from
documents). The catalog stores the descriptors and maintains the trees. The
query layer gains an `IndexScan` plan and a `read_model` entry point.

The pager file format, the WAL format, the node format, the document format,
the file header and the `StorageEngine` trait do not change. No new dependency,
no `unsafe`.

Related decisions:

- [ADR 0014](../decisions/0014-secondary-indexes.md) (secondary indexes): the
  descriptor layout, the key encoding, the entry layout, the planner rules and
  the write rules.
- [ADR 0010](../decisions/0010-catalog-and-models.md) (catalog and models): the
  descriptor format and why the file header is not bumped (Q2).
- [ADR 0012](../decisions/0012-query-language.md) (query language): the value
  order that the key encoding must match exactly.
- [ADR 0013](../decisions/0013-partial-updates.md) (partial updates): the
  re-seek loop and the write path that index maintenance joins.

Reading (_Database Internals_): Ch. 1 DBMS Architecture, Primary and Secondary
Indexes; Ch. 3 Binary Encoding (key encoding); Ch. 5 Recovery, Log Semantics (one WAL
record per write). Section names were cited from memory: check them against the book.

## Decisions approved by the owner (2026-12-04)

1. **Descriptors.** An `indexes` array in the model descriptor:
   `[{name, fields: [path...], unique: bool, root: int64}]`. The alternative,
   separate catalog entries keyed `.<model>.<index>`, is rejected. Limits:
   `MAX_INDEXES` = 16, `MAX_INDEX_FIELDS` = 8. Names follow the `ModelName`
   rules. Indexing `_id` is forbidden. Entries are read borrowed
   (`IndexRef<'b>`).
2. **No version bump.** The file header is not bumped (same reasoning as ADR
   0010, Q8). Descriptors without `indexes` still parse. The strict descriptor
   parser is the format guard for old binaries.
3. **Key encoding.** Order-preserving, and it agrees exactly with
   `order::compare`. Each component is a bracket byte (`bracket()` + 1, values
   1..=9) followed by a payload:
   - `Null`: no payload.
   - Numbers: `Int64` and `Float64` share one encoding, so `1` and `1.0` are
     equal. The payload is the order-flipped `f64` rounded toward -∞ (8 bytes)
     and a `u16` big-endian delta with the exact integer remainder (below
     2^11). `-0.0` is stored as `0`. `NaN` has its own sub-tag below all
     numbers.
   - `String` and `Binary`: `0x00` is escaped as `00 FF`, the value ends with
     `00 00`.
   - `Uuid`: 16 raw bytes. `Bool`: 1 byte.
   - `Datetime`: `i64` big-endian with the sign bit flipped.
   - `Object`: entries (escaped key, value), ended by `0x00`.

   Components are self-delimiting, so a compound key is the concatenation of
   its components. The `i64` to `f64` floor is done without `as` (high and low
   halves, `next_down` when rounding went up). Ascending only. Reverse scans
   cover descending single fields. Per-field descending is a follow-up.
4. **Entry layout.** Every index key is `enc(fields) ++ _id` (16 bytes), with
   an empty value. The alternative, a unique index with `key = enc` and
   `value = _id`, is rejected: one layout and one scan path are simpler. The
   unique check is a prefix probe: seek to `enc`; if the next entry starts with
   `enc` and has a different `_id`, the write fails with `DuplicateKey`. A key
   longer than `max_key_len` fails with `CatalogError::IndexKeyTooLarge`, and
   the operation aborts. `max_key_len` is 105 bytes at 512-byte pages and 1001
   bytes at 4 KiB.
5. **Missing, null and arrays.** A missing field is indexed as `null`, so every
   document is in every index. Unique indexes count null or missing as a value
   (one document may lack the field), like MongoDB. An array along an indexed
   path is rejected with `IndexedArray`, also during a backfill. Multikey,
   sparse and partial indexes are follow-ups.
6. **Atomicity.** The document write and all index updates run in the same
   `write_model` atomic operation, so one WAL record covers them. `delete`
   moves under `write_model` (today `Database::delete` is not wrapped). An
   index whose old and new keys are identical is not written. Two reusable
   buffers hold the old key and the new key.
7. **Backfill.** `create_index` is one atomic operation: create the tree, then
   a re-seek loop (ADR 0013 style) over the model tree. A uniqueness or array
   violation aborts everything, and the page count and the WAL end are
   unchanged. The whole index is one WAL record, with the same limit of about
   4 GiB as `drop_model`.
8. **Planner.** `Plan<'k>` gains `IndexScan { index: &str, lower: Bound<&'k
   [u8]>, upper: Bound<&'k [u8]> }`, and the bounds borrow a key buffer that
   the caller owns. Only top-level `AND` keys count, and only scalar, non-array
   literals with `$eq`, `$gt`, `$gte`, `$lt` and `$lte`. An equality on a field
   is a prefix. A range on the next field is bounded inside the literal's type
   bracket. `$gte: null` is treated as `$eq: null`. Choice order: (1) `_id`
   equality; (2) a unique index with an equality on all its fields; (3) the
   longest equality prefix, then an index with a range; (4) on a tie, the first
   index in descriptor order; (5) an `_id` range; (6) a full scan. `$in`,
   `$or`, `$ne`, `$exists`, `$type`, and object or array literals do not use an
   index (follow-up). The whole filter is still checked per candidate. Results
   of an index plan come in index order. This is documented in `FindOptions`
   and shown by `explain`.
9. **Writes.** `delete_many` may use any index plan; it re-seeks from
   `Excluded(last index key)`. An `update_*` uses an index plan only if no
   update path overlaps the index fields (`path::overlaps`), which avoids the
   Halloween problem. Otherwise it uses the `_id` plan or a scan.
10. **Read API.** A new `Database::read_model(&self, model, |&Pager,
    ModelRef|)`, the twin of `write_model`. `find` and `count` plan with the
    indexes in hand. The index cursor and the document lookup both borrow
    `&Pager`.
11. **Unique in multi-document updates.** Uniqueness is checked after each
    document in an `update_many`, as MongoDB does. A swap of two unique values
    in one `update_many` can therefore fail. This is a documented consequence.
12. **Verify.** `verify_file` also covers the index trees. It checks that the
    entry count equals the document count, that each document's key is
    present, and that uniqueness holds.

## Design constraints

- Index keys are bounded by `max_key_len`, which depends on the page size.
  Tests use 512-byte pages to reach the limit with small data.
- An index is a second copy of part of each document. No write may leave an
  index and its model in different states, so every write is one atomic
  operation.
- Each write costs one extra tree operation per index whose key changed.
- The encoding must match `order::compare` on every pair, including
  concatenations of components. A mismatch returns wrong results without an
  error, so the proptests check it.
- No panics, no unchecked arithmetic, no `as` casts (CLAUDE.md section 5.2).
  This includes the `i64` to `f64` conversion in the encoder.

## Steps

Each step is one commit, in order. Each commit passes `cargo fmt --check`,
`cargo clippy --all-targets -- -D warnings` and `cargo test`.

| # | Step | Goal | Reading | Status |
|---|---|---|---|---|
| 0 | ADR and roadmap | ADR 0014 (proposed), this file | Ch. 1 Primary and Secondary Indexes | Done (`eb8c659` docs: add phase 8 plan and ADR 0014) |
| 1 | Key encoding | `index/{mod,key}.rs`, order-preserving encoding | Ch. 3 Binary Encoding | Done (`e9ad52c` feat(index): add order-preserving key encoding) |
| 2 | Index specs and keys | `index/spec.rs`, `IndexRef`, `build_key`, new `CatalogError` variants | — | Done (`089ad07` feat(index): build index keys from documents) |
| 3 | Descriptor storage | `indexes` in the model descriptor: strict parse and encoder | Ch. 1 Data Files and Index Files | Done (`e5f3986` feat(catalog): store index descriptors) |
| 4 | Create, drop and verify indexes | `create_index`, `drop_index`, `indexes()`; `drop_model` destroys index trees | Ch. 2 B-Tree Basics; Ch. 4 Propagating Splits and Merges | Done (`016fbf5` feat(catalog): create, drop and verify indexes) |
| 5 | Maintain on insert, replace, delete | Index updates in `write_model` | Ch. 5 Recovery, Log Semantics | Done (`bf6d537` feat(catalog): maintain indexes on insert, replace, delete) |
| 6 | Maintain in update and delete many | `Writer::write` gets `old: &[u8]`; index maintenance in `update_many` and `delete_many` | — | Done (`1f7e586` feat(query): maintain indexes in update_many and delete_many) |
| 7 | Crash tests | `tests/crash.rs`, `tests/crash_model.rs` patterns for index writes | Ch. 5 Recovery, ARIES | Done (`3f16c1c` test(index): add crash tests for index maintenance; `5dd24a4` test(index): make test helpers const fn for clippy) |
| 8 | Planner | `Plan::IndexScan` and the choice order | Ch. 1 Query Processor | Done (`c5fcce6` feat(query): plan index scans) |
| 9 | Execution | `Database::read_model`; index scans in `find`, `count`, `delete_many` | Ch. 2 B-Tree Basics | Done (`fbf5a44` feat(query): execute index scans) |
| 10 | REPL | `create-index`, `drop-index`, `indexes`; `explain` prints `IndexScan` | — | Done (`57d08b6` feat(repl): add index commands) |
| 11 | Docs | ADR 0014 accepted, README roadmap row 8, CLAUDE.md section 9 Indexes row | — | Done (`docs: close phase 8 indexes`, this commit) |

### Step 0: ADR and roadmap

- Files: `docs/decisions/0014-secondary-indexes.md` (proposed),
  `docs/roadmap/phase-8-indexes.md` (this file).
- Commit: `docs: add phase 8 plan and ADR 0014`

### Step 1: Key encoding

- `src/index/mod.rs` (new), `src/index/key.rs` (new): the encoder for one
  value and for a compound key (concatenation), plus the `i64` to `f64`
  floor without `as`.
- Tests (unit tests in `key.rs`):
  - NaN sorts below all numbers; `-0.0` and `0` encode the same;
  - `i64::MIN` and `i64::MAX`, and their float neighbours;
  - `2^53` and `2^53 + 1` against the floats `2^53` and `2^53 + 2`;
  - a String with `0x00` inside, escaped as `00 FF` and terminated `00 00`.
- Proptests: `enc` order equals `order::compare` for values from
  `tests/support/doc_model.rs`, including concatenations of components.
- Commit: `feat(index): add order-preserving key encoding`

### Step 2: Index specs and keys

- `src/index/spec.rs` (new): `IndexSpec`, `IndexRef<'b>` (borrowed view over a
  descriptor entry), validation of names and field paths.
- `build_key(doc, spec, buf)`: builds `enc(fields) ++ _id` into a reusable
  buffer. Missing fields are `null`. An array along a path returns
  `IndexedArray`.
- `CatalogError` gains `IndexExists`, `IndexNotFound`,
  `InvalidIndex(&'static str)`, `DuplicateKey`, `IndexKeyTooLarge` and
  `IndexedArray`.
- Tests: limits (`MAX_INDEXES`, `MAX_INDEX_FIELDS`), `_id` rejected, bad names,
  missing and null fields, arrays rejected.
- Commit: `feat(index): build index keys from documents`

### Step 3: Descriptor storage

- `src/catalog/descriptor.rs`: `indexes` array with a strict parse (unknown
  keys are `CorruptCatalog`) and the encoder.
- Tests: round trip; a descriptor without `indexes` still parses; corrupt
  cases (unknown key, bad `root`, too many indexes, bad fields).
- Commit: `feat(catalog): store index descriptors`

### Step 4: Create, drop and verify indexes

- `src/catalog/`: `create_index(model, name, fields, unique)`, `drop_index`,
  `indexes()`. `create_index` is one atomic operation with the re-seek backfill
  (decision 7). `drop_model` destroys index trees in the same operation.
  `verify_file` covers the index trees (decision 12).
- Tests on 512-byte pages: create on existing data; a unique violation during
  backfill leaves the page count and WAL end unchanged; drop frees all pages;
  `verify_file` reports a missing entry.
- Commit: `feat(catalog): create, drop and verify indexes`

### Step 5: Maintain on insert, replace, delete

- `src/catalog/`: `write_model` updates every index in the same atomic
  operation. `Database::delete` moves under `write_model`. Old and new keys
  are compared, and an identical key is not written.
- Tests: insert, replace and delete keep the index equal to the model; a
  `DuplicateKey` aborts the document write too; `IndexKeyTooLarge` aborts.
- Commit: `feat(catalog): maintain indexes on insert, replace, delete`

### Step 6: Maintain in update and delete many

- `src/query/exec.rs`: `Writer::write` gets `old: &[u8]` so the old index key
  can be built. `update_*` and `delete_many` maintain every index.
- Tests: proptest against a `BTreeMap` model, then `verify` after each run.
- Commit: `feat(query): maintain indexes in update_many and delete_many`

### Step 7: Crash tests

- `tests/crash.rs` and `tests/crash_model.rs`: crash during an index write,
  during `create_index`, and during `drop_index`. After recovery, the index
  equals the model.
- Commit: `test(index): add crash tests for index maintenance` (then
  `test(index): make test helpers const fn for clippy`, a lint fix)

### Step 8: Planner

- `src/query/plan.rs`: `Plan::IndexScan` with borrowed bounds; the choice order
  of decision 8; the rules for `update_*` (decision 9).
- Tests: a table of filters and the plan each one gets.
- Commit: `feat(query): plan index scans`

### Step 9: Execution

- `Database::read_model` (decision 10). Index scans in `find`, `count` and
  `delete_many` (re-seek from `Excluded(last index key)`).
- Tests: a proptest that the index plan returns the same set as a forced
  scan, using a crate-private switch to force the scan.
- Commit: `feat(query): execute index scans`

### Step 10: REPL

- `create-index <model> <name> <json-array-of-paths> [unique]`, `drop-index`,
  `indexes`. `explain` prints the `IndexScan` plan.
- Commit: `feat(repl): add index commands`

### Step 11: Docs

- ADR 0014 accepted; README roadmap row 8; CLAUDE.md section 9 Indexes row.
- Commit: `docs: close phase 8 indexes`

## Known limits and follow-ups (expected)

- Multikey indexes (an entry per array element) are out of scope. Arrays along
  an indexed path are rejected.
- Sparse and partial indexes are out of scope.
- Descending fields in a compound index are out of scope. Reverse scans cover
  descending single fields only.
- `$in` and `$or` index plans, and `$ne`, `$exists`, `$type` and object or
  array literals, do not use an index.
- Sort by an indexed field (the index order is not used for `sort`).
- Cost-based plan choice. The rules are fixed.
- Covered queries (answering from the index without reading the document).
- Chunked backfill. `create_index` is one WAL record, with the same limit of
  about 4 GiB as `drop_model`.
- Collation. The order is the ADR 0012 value order only.
- Keys are bounded by `max_key_len` (105 bytes at 512-byte pages, 1001 bytes at
  4 KiB). A longer value fails the write with `IndexKeyTooLarge`.
- Unique checks run after each document of a multi-document update, so a swap
  of two unique values in one `update_many` can fail.
- Results of an index plan come in index order, not in `_id` order. This is
  documented in `FindOptions`.
- B+Tree rebalancing and index tree compaction are not part of this phase.
