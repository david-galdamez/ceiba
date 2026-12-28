# 0013. Partial updates

- Status: accepted (Phase 7, step 18, 2026-12-03)
- Date: 2026-12-02

## Context

Phase 7a (ADR 0012) reads documents with JSON filters. Phase 7b changes them
without a full `replace`: MongoDB-style `$set`, `$unset` and `$inc`, applied to
one document (`update_one`) or to every match (`update_many`), plus
`delete_many`.

Facts from earlier phases that shape the design:

- The document format (ADR 0008) is not canonical and has length-prefixed
  containers with offsets relative to each container. Changing one value
  changes the length of every enclosing container. ADR 0008 lists "in-place or
  partial updates" as out of scope: an update rewrites the whole document.
- Reads copy the whole value out of the B+Tree into a caller buffer (ADR 0007,
  copy-out); large values live in overflow chains (ADR 0005, section 5).
  `BTree::put` takes the new value as `&[u8]`.
- The B+Tree cursor is a lending cursor that holds `&Pager` for its whole life
  (ADR 0005, option 7; `src/storage/btree/cursor.rs`). `put` and `delete` need
  `&mut Pager`. Two `compile_fail` doc tests (cursor.rs, tree.rs) show that a
  write cannot run while a cursor is alive.
- `Pager::atomic` (ADR 0006) makes any number of page writes one WAL record
  of full page images. A nested call joins the outer one. Reads inside an
  operation see its own writes (read-your-writes). An operation that changes no
  page writes no record (ADR 0006, amendment 1). Policy is no-steal and
  no-force: the whole operation stays in memory until commit.
- Insert and replace go through `put_document` (ADR 0011): parse, `_id`
  check, schema `validate`, `put`, in one `atomic`.
- ADR 0012 already reserved `MAX_UPDATE_PATHS` (256) and the `QueryError`
  variants `InvalidUpdate`, `ImmutableId`, `TypeMismatch` and `Overflow`.

Owner decisions (2026-12-01) that apply here: 7 (one `Pager::atomic` per
`update_many`, `update_one` and `delete_many`), 8 (no-op updates are not
written; the result reports `matched` and `modified`), 9 (`MAX_UPDATE_PATHS`
256), 12 (update paths through arrays are rejected with `InvalidUpdate`), 13
(free functions in `query::exec`). The owner decisions of 2026-12-02 (Phase 7b
roadmap, decisions 14 to 23) are reflected below.

Reading (_Database Internals_): Ch. 3, Binary Encoding (why a value cannot be
patched in place); Ch. 4, Propagating Splits and Merges (what a write does to
the leaf a cursor stands on); Ch. 5, Buffer Management, Recovery (Write-Ahead
Log, Log Semantics, Steal and Force Policies). Section names are cited from
memory; check them against the book.

## Options considered

### 1. Update language

- **Replacement only** (what `replace` does today). The caller must read,
  change and write the whole document, and two fields cannot be changed
  without knowing the rest.
- **The full MongoDB operator set** (`$push`, `$pull`, `$rename`, `$min`,
  `$max`, `$mul`, positional `$`, upserts...). Every operator is code to
  review, and the array operators need positional paths.
- **A small subset: `$set`, `$unset`, `$inc`.** Covers "change a field",
  "remove a field" and "count something". Paths only through objects.

**Chosen:** the subset. Other operators are rejected by name, so adding one
later cannot change the meaning of an update that works today.

### 2. How an update is represented

- **An owned compiled list of operations.** Needs an owned-data ADR
  (AGENTS.md 5.1) and gains little for a few paths.
- **A borrowed walk of the checked update document**, as for filters (ADR
  0012, option 1) and schemas (ADR 0011, option 2). `Update::new` checks the
  whole update once and keeps three borrowed `ObjectRef`s (`$set`, `$unset`,
  `$inc`). `apply` reads them on demand.

**Chosen:** the borrowed walk.

### 3. How the new document is produced

- **Patch the stored bytes in place.** Changing a value changes the length
  of every enclosing container, so every `len` and `value_off` above it moves.
  The stored bytes are a copy anyway (copy-out), may be an overflow chain, and
  `put` writes a whole value. ADR 0008 already rejected this.
- **Decode into an owned tree, change it, encode it again.** Simple to read,
  but it allocates a node per value and needs an owned-data ADR (AGENTS.md 5.1,
  step 6).
- **Rebuild on write:** walk the old document (a borrowed `ObjectRef` over the
  read buffer) and the update together, and stream the result into a
  `DocumentBuilder` over a caller-owned output buffer. Untouched values are
  copied with `DocumentBuilder::value`, so every size and depth check of the
  builder applies.

**Chosen:** rebuild on write. Borrowing (AGENTS.md 5.1) was checked in order:

1. Restructure or borrow: the old document is borrowed from the reused read
   buffer for the whole walk. The update is borrowed from its parsed buffer.
2. Borrowed views: all reads go through `ObjectRef`, `ArrayRef` and `Value`.
3. Indices or offsets: not needed.
4. `Cow`: not needed.
5. Arena: not needed.

The only owned memory is the pattern that ADR 0008 (option 8) and ADR 0012
(Decision) already accept: one caller-owned output `Vec<u8>` reused for every
document of the operation, plus the builder's reused scratch stacks. No value
is cloned into a tree, and no `Vec` lives longer than the call. No new
owned-data exception is needed, so this ADR has no step-6 justification.

The builder sorts a container's entries when it is closed (`end`), so fields
can be written in any order. `apply` does not need a sorted merge of fields
and paths. For each field it asks each update path whether it touches the
field: not at all, the field itself, or something below it. This is the same
classification as projections (ADR 0012, option 4). The cost is
O(fields × paths) per level visited, with at most `MAX_UPDATE_PATHS` paths.

### 4. Detecting a no-op update (owner decision 8)

- **Compare the old and new bytes.** Rebuild writes the value area in
  sorted key order, while the stored bytes keep insertion order (ADR 0008:
  not canonical). Equal documents can have different bytes. Rejected.
- **`order::same_value` on each touched value.** It checks the type tag only
  at the top: `{"b": 1}` and `{"b": 1.0}` are both objects and compare
  equal, so `$set {"a": {"b": 1.0}}` over `{"a": {"b": 1}}` would be called a
  no-op and the type change would be lost. Rejected.
- **A deep identity check while the document is rebuilt.** At each touched
  path `apply` compares the old and the new value with a new
  `order::identical`: same type at every level, equal values, object
  equality ignoring insertion order, and floats compared by bit pattern (so
  `-0.0` and `0.0` differ, NaN equals the same NaN).

**Chosen:** the deep identity check, as a new function; `same_value` (ADR
0012) is unchanged. `Applied { changed, len }` reports the result. A document
with `changed == false` is not written. If no document changes, the operation
writes no page, so no WAL record and no fsync.

### 5. Atomicity

- **One `atomic` per document** (MongoDB `updateMany` behavior). After an
  error or a crash, some matches are updated and some are not.
- **One `atomic` for the whole operation** (owner decision 7). All or
  nothing, one WAL record, one fsync.
- **Chunks of N documents per `atomic`.** Bounds memory, but the caller can
  see partial results again.

**Chosen:** one `atomic` per `update_many`, `update_one` and `delete_many`.
Any error (a type mismatch, an overflow, a schema violation, a document that
grows past `MAX_DOCUMENT_SIZE`, a corrupt document, an I/O error) aborts the
whole operation, and the database is left exactly as it was. The write loop
must propagate every error: `atomic` rolls back only when the closure returns
an error.

### 6. Iterating while writing

- **Keep the cursor open across `put` and `delete`.** It cannot be done:
  the cursor holds `&Pager` and the writes need `&mut Pager`, which is an
  E0502 borrow error. A cursor that kept only a page id and a position would
  still be wrong. Its state is a private copy of one leaf (`leaf: Vec<u8>`)
  and a gap index between cells. A `put` that grows a value can split that
  leaf and move cells into a new right sibling. A `delete` can merge the leaf
  into a sibling and free it, or move cells between leaves (Ch. 4,
  Propagating Splits and Merges). An overflow chain can be freed and its pages
  reused in the same operation. The stale copy would then skip the cells that
  moved, visit cells again, or follow the `next_leaf` link of a freed page.
- **Collect the matching ids first, then write.** Correct and simple, but it
  needs an owned list of 16 bytes per match (16 MiB for a million matches),
  which needs an owned-data ADR, and the documents are read twice.
- **Re-seek after each write.** Scan with a cursor until a match that must
  be written. Copy its 16-byte key to a stack `Uuid`. Drop the cursor. Write
  or delete. Open a new cursor at `Excluded(key)`.

**Chosen:** re-seek. It is correct because it depends only on key order,
which writes keep, and not on where cells sit in pages:

- Invariant: every key up to and including `last` has been seen exactly
  once, and no key greater than `last` has been seen.
- A write at `last` either replaces its value (the key set does not change)
  or removes `last`. Either way the keys greater than `last` are unchanged.
  `_id` is immutable (`ImmutableId`), so no document moves in key order.
- A new descent from the root at `Excluded(last)` reads the current tree
  (read-your-writes inside the operation, ADR 0006). It finds the smallest
  key greater than `last`, which is the next unseen key. So no document is
  visited twice and none is skipped, whatever splits or merges happened.
- No other writer exists: the functions take `&mut Database`, and there is
  no concurrency until Phase 9.

This rules out the Halloween problem on the primary tree: an update can never
move a document ahead of the scan and update it twice. Phase 8 index scans
over a field that the update changes must handle it, for example by scanning
in `_id` order or by collecting ids.

A matched document whose update is a no-op needs no write, so the cursor stays
open and the scan continues without a re-seek. The cost is one extra
root-to-leaf descent per written document: O(writes × tree height) page
reads, mostly buffer pool hits. The writes always go forward in `_id` order.

## Decision

### Grammar

```
update := { "$set"?: {path: value, ...},
            "$unset"?: {path: any, ...},
            "$inc"?: {path: int64 | float64, ...} }
path   := dotted field path (FieldPath, ADR 0012)
```

The update is JSON text parsed with `query::parse_json` (extended input,
ADR 0009 amendment 1). So `{"$set": {"at": {"$date": 0}}}` sets a datetime.

### Checks in `Update::new` (no document needed)

Each failure is `InvalidUpdate { path, reason }`, unless it says otherwise.
`path` is the location in the update (`$set.a.b`), or empty for the root.

- The root has at least one key (`{}` is rejected: "update has no operator").
- Every root key is `$set`, `$unset` or `$inc`. A key without `$` is
  rejected ("use replace for a whole document"), alone or mixed with
  operators. Any other `$` key is "unknown update operator".
- Each operator's argument is a non-empty object (`{"$set": {}}` is rejected,
  unlike MongoDB 5.0+, as an empty `$and` is in ADR 0012).
- Each path passes `FieldPath::parse`: non-empty segments, no segment that
  starts with `$` (so positional `$` and `$[]` are rejected), at most
  `MAX_PATH_SEGMENTS`.
- A path whose first segment is `_id` (`_id`, `_id.x`) in any operator is
  `ImmutableId`.
- A `$inc` value is an `int64` or a `float64`. `$unset` values are ignored.
  `$set` values can be anything, including objects with `$`-prefixed keys,
  as `insert` allows.
- At most `MAX_UPDATE_PATHS` (256) paths across all operators.
- No two paths, across all operators, are equal or a segment-wise prefix of
  each other (`a` with `a.b`, `$set.a` with `$unset.a`). `a` and `ab` do not
  conflict. The check is O(n²) over at most 256 paths.

### Apply semantics (`Update::apply(doc, out) -> Applied`)

`out` is cleared, and the rebuilt document is written into it. Paths are
resolved through objects only. A digits-only segment is an object key, never
an array index (as in projections).

- **Through an array** (a value that the path must descend into is an
  array): `InvalidUpdate`, for every operator (owner decision 12). An array
  as the final target is allowed: `$set` replaces it, `$unset` removes it,
  `$inc` gives `TypeMismatch`.
- **`$set`**: replaces the value, or adds the field. Missing parents are
  created as objects. A non-object on the way (a scalar or `null`) is
  `TypeMismatch`.
- **`$unset`**: removes the field. A missing field, a missing parent or a
  scalar on the way is a no-op. A parent left empty stays as `{}`.
- **`$inc`**: the target must be a number or missing:

  | target \ increment | int64 `j`                           | float64 `g`                 |
  |--------------------|-------------------------------------|-----------------------------|
  | missing            | int64 `j` (parents created)         | float64 `g`                 |
  | int64 `i`          | `i.checked_add(j)`, else `Overflow` | float64 `i64_to_f64(i) + g` |
  | float64 `f`        | float64 `f + i64_to_f64(j)`         | float64 `f + g`             |
  | anything else      | `TypeMismatch`                      | `TypeMismatch`              |

  `i64_to_f64` rounds once and is exact for |i| ≤ 2^53. The addition rounds
  again. A float result can be ±Infinity or NaN; it is stored as is, since
  the format allows it (ADR 0008).
- **Changed:** `changed` is true when at least one touched path is not
  `identical` before and after: a field set to a new value, added or
  removed, or a number whose value or type changed. `$inc` by `0` on an
  int64 does not change it. `$inc` by `0.0` on an int64 does (the type
  becomes float64).
- Errors from the document (`TypeMismatch`, `Overflow`, an array on the
  path) have `path` set to the dotted field path, and never hold values or
  the document's `_id`. The first error in walk order (sorted keys) is the one
  returned.
- The rebuilt document goes through the builder, so it is still bound by
  `MAX_DOCUMENT_SIZE` (`TooLarge`) and `MAX_DEPTH` (`TooDeep`).

### Checks before a write

A changed document goes through the same checks as insert and replace, in
the new `pub(crate) fn check_document(schema, id, bytes)` that
`put_document` also uses: `DocumentRef::parse`, `doc.id() == Some(id)`
(`IdMismatch`), and schema `validate` (ADR 0011, `Validation`). So a schema
is enforced on updates too. Removing a `required` field, or adding a field
under `additionalProperties: false`, is rejected and aborts the operation.
After this refactor a missing model reports `ModelNotFound` before any
document error in `put_document`.

### Execution

- Catalog hook: `Database::write_model(model, f)` runs one `Pager::atomic`.
  Inside it, it looks up the descriptor and calls
  `f(&mut Pager, ModelRef { tree, schema })`. The write loop therefore uses
  `BTree::range` and `overflow::read_value` on that pager, not
  `Database::scan` (which needs `&Database` and cannot be used inside an
  operation).
- The plan is ADR 0012's `plan(filter)`. `IdLookup`: one `get`, a filter
  check, at most one write. `IdRange` and `CollectionScan`: the re-seek loop
  in option 6, forward only, starting at the plan's lower bound, and every
  candidate is checked against the whole filter.
- `delete_many` with the empty filter reads keys only (`read_value` is
  skipped), like `count`.
- `update_one` handles the first match in `_id` order, written or not, then
  stops.
- Results: `update_many` and `update_one` return
  `UpdateResult { matched, modified }`, and `delete_many` returns the number
  deleted. Counters use `saturating_add`.
- A stored key that is not 16 bytes is reported as `CatalogError::IdMismatch`.

### WAL and memory

One operation is one WAL record of full page images (ADR 0006). Its size is
`24 + n × (4 + page_size)`, where `n` is the number of distinct pages the
operation changed:

- leaves and internal nodes rewritten, split or merged;
- new overflow pages;
- freed pages (each one is written as a free-list page);
- page 0 when the page count or the free list changes.

A page changed many times is logged once (the dirty map is keyed by page id).
No-steal means the whole operation stays in memory until commit: about twice
the record size (dirty map plus encode buffer). An update or delete that
touches a whole model logs about the whole model, like `drop_model` (ADR
0010). A record over `u32::MAX` bytes (about 4 GiB at 4 KiB pages) fails at
encode time with `WalError::RecordTooLarge`. The operation is then dropped,
and the pager stays usable. Recovery reads the WAL into memory (ADR 0006
shortcut), so a large record also costs that much memory on the next open.
The checkpoint threshold does not bound a single record; it runs right after
such a commit.

### Errors and limits

No new error variants: `InvalidUpdate`, `ImmutableId`, `TypeMismatch` and
`Overflow` exist since Phase 7 step 4, and catalog failures arrive as
`QueryError::Catalog`. Path strings are built only on failure (ADR 0011,
option 3). `MAX_UPDATE_PATHS` = 256.

## Consequences

- An update costs a full rebuild of the document (O(size × depth) builder
  splices), plus a full rewrite of its B+Tree value, overflow chain included.
  Verbatim copy of untouched containers (they are self-contained, ADR 0008)
  is a possible performance follow-up with no format change.
- One bad document aborts an `update_many` or `delete_many`, unlike MongoDB.
  The error names the field path, not the document.
- A large multi-document write is one large WAL record held in memory
  (no-steal). Chunked operations or steal with undo records are Phase 9
  topics.
- Each written document costs one extra descent (re-seek). There is no id
  list.
- Paths through arrays, array operators, positional paths, upserts, `$min`,
  `$max`, `$mul`, `$rename` and `$currentDate` are not supported.
- The rebuilt document is written in sorted key order, so its bytes may
  differ from the old ones even where values are equal. This is not
  visible, because Display and JSON output are already sorted.
- Schemas are now enforced on updates, not only on insert and replace.
- No change to the file format, the WAL format, the node format, the
  document format or the `StorageEngine` trait. The catalog gains two
  `pub(crate)` items (`write_model`, `check_document`) and `put_document` is
  built on them. No new dependency, no `unsafe`.
