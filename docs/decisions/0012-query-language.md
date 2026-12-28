# 0012. Query language

- Status: accepted (Phase 7, step 10, 2026-12-02)
- Date: 2026-12-01

## Context

Phase 7 adds queries: MongoDB-style JSON filters, projections and, in
Phase 7b, partial updates. Three facts from earlier phases shape the design.

- ADR 0008 (section 10) and ADR 0011 already treat JSON languages as borrowed
  documents. A schema is a Phase 5 document that is walked through borrowed
  views, with no compile step and no owned tree.
- `Value` has no equality and no order. Phase 5 stored bytes that are not
  canonical (ADR 0008, consequences), so a filter cannot compare bytes. It must
  compare values.
- `ObjectRef::get_path` (ADR 0008, section "Reader") takes one path through
  objects and array indexes. It has no fan-out over arrays. MongoDB matches a
  filter on any element of an array, so the query layer needs its own walk.

The B+Tree cursor is a lending cursor (ADR 0005, option 7). Its values are only
valid until the next call, so a pull iterator of owned documents is not
possible without copying each one.

The project rules also apply: no owned data without an ADR (AGENTS.md 5.1), no
panics, no new dependency beyond what ADR 0009 already added, and error
messages must not contain document values.

## Options considered

### 1. How a filter is evaluated

- **A typed owned AST** built from the filter text. Easy to read and fast to
  dispatch, but it allocates a node per clause. Owned data needs an ADR with
  the alternatives tried (AGENTS.md 5.1). The gain in dispatch is small for
  filters of a few clauses. Rejected.
- **A flat compiled list of operations.** Faster per document, but it is a
  second owned structure and needs its own cache and invalidation. Deferred:
  a possible follow-up with its own owned-data ADR.
- **A borrowed walk of the validated filter document.** `Filter::new` checks the
  whole grammar once and keeps the borrowed root. `Filter::matches` walks the
  filter and the document together. Nothing is built, and nothing allocates
  per document.

**Chosen:** the borrowed walk. Operators are dispatched by string compare on
each evaluation. This is the same pattern as ADR 0011 (validate eagerly, read
without errors afterwards).

### 2. Value comparison

- **Error on comparison across types.** One bad document would fail the whole
  query, so this is rejected.
- **Compare the bytes.** Bytes are not canonical (ADR 0008): the value area
  keeps insertion order, and the same number can have different encodings.
  Rejected.
- **One total order with BSON-like type brackets.** The types are sorted into
  brackets, and numbers compare by exact value across `int64` and `float64`.

**Chosen:** the bracketed total order, `document::order::compare`:

```
Null < Numbers (int64, float64) < String < Object < Array < Binary < Uuid < Bool < Datetime
```

Details:

- Uuid takes the place of BSON's ObjectId, because Uuid is the `_id` type.
- Integers and floats compare exactly, with no `as` cast and no rounding (bit
  decomposition plus `trunc`). `-0.0` equals `0`.
- NaN equals NaN and is smaller than every other number (owner decision 5).
- Strings compare by UTF-8 bytes. There is no collation.
- Objects compare their entries in sorted key order, then by value, then by
  count. Equality ignores insertion order.
- Arrays compare element by element, then by length.
- `$eq` and `$in` use "compares equal", so `{"n": 1}` matches `1.0`.
- `$gt`, `$gte`, `$lt` and `$lte` match only values in the literal's bracket.
  This is type bracketing, as in MongoDB.

The same order will be used for `_id` ranges, for a future sort, and for Phase
8 index keys, which must agree with it.

### 3. Arrays, null and missing fields

- **Fan-out over arrays** (MongoDB behavior). A comparison matches when the
  value, or any element one level down, satisfies it.
- **No fan-out.** Simpler, but a filter like `{"tags": "x"}` could not match
  `["x", "y"]`, which users expect.

**Chosen:** fan-out, one level deep. `visit_path(root, path, f)` calls `f` once
for each value reached and once for each branch where the path is missing.
Nested arrays are not entered, as in MongoDB. The rules are:

- `$eq`, `$gt`, `$gte`, `$lt`, `$lte`, `$in` match when the value, or any
  element one level down, satisfies them.
- `$ne`, `$nin` and `$not` are the negation of the positive form.
- `$type` checks the value and the elements of an array value.
- `$exists: true` matches when any branch reaches a value. `$exists: false` is
  its exact negation: it matches when no branch reaches a value.
- `{"a": null}`, `$eq: null` and `$in` with `null` also match a branch where
  the field is missing. `{"a": {"$ne": null}}` therefore means "present and
  not null".
- `$gte: null` and `$lte: null` act like `$eq: null`. `$gt: null` and
  `$lt: null` match nothing.

### 4. Projections

- **Write JSON straight from the document view.** Fast, but it ties the
  projection to JSON output. Rejected.
- **Build the result with `DocumentBuilder`.** The output is a document, so it
  can be stored, filtered or projected again. Subtrees are copied with
  `DocumentBuilder::value`, which keeps the size and depth checks.

**Chosen:** `DocumentBuilder`. Inclusion and exclusion cannot be mixed, except
for `_id: 0` in an inclusion projection. `_id` is included by default. Dotted
inclusion keeps parent objects and applies to the elements of arrays, as in
MongoDB. Path collisions (`a` with `a.b`) are errors. In a projection path, a
digits-only segment is an object key, never an array index. Projection paths
through arrays fan out over the object elements only, as in MongoDB.

### 5. Planner and executor

- **A planner with one `Plan` enum.** The enum is:

  ```rust
  enum Plan {
      IdLookup(Uuid),
      IdRange { lower: Bound<Uuid>, upper: Bound<Uuid> },
      CollectionScan,
  }
  ```

  `IdLookup` comes from `_id` equality. `IdRange` comes from `_id` bounds with
  uuid literals. Everything else is a scan. Several top-level `_id` operators
  are intersected: the tightest lower and upper bounds are kept, and on a tie
  `Excluded` beats `Included`. `_id` `$eq` with range operators gives
  `IdLookup`, and the residual filter still checks the bounds. A non-uuid
  `_id` literal anywhere at the top level makes the plan a scan. An empty
  interval is allowed and returns nothing. The plan only narrows the keys; the
  whole filter runs on every candidate. Phase 8 adds an `IndexScan` variant.
- **A pull iterator.** Not possible: the cursor lends its buffer (ADR 0005,
  option 7), so each document would need a copy.
- **A push executor.** `find` calls a callback for each `DocumentRef`. The
  callback returns `ControlFlow` (through `Result<ControlFlow<()>, QueryError>`),
  so `limit` and the callback can stop the scan early.

**Chosen:** the `Plan` enum and the push executor. `skip` and `limit` count
matched documents. `Direction::Reverse` gives `_id` descending. `Direction` is
the existing `crate::storage::engine::Direction` (`src/storage/engine.rs:20`). `count` on an
empty filter reads no values (`next_entry(None)`), so overflow pages are not
read.

### 6. Errors and limits

- **Error values** holding the document value, or a borrowed path. Rejected: a
  borrowed path cannot hold the joined path `a.b.2` (ADR 0011, option 3), and
  errors must not carry document values.
- **Owned `String` for the path, built only on failure.** This reuses the
  owned-data exception of ADR 0011, option 3. A valid query allocates nothing
  for errors.

**Chosen:** one `thiserror` enum `QueryError`. Path strings are built only on
failure. The limits are constants in `src/query/mod.rs`:

| Constant | Value | Bounds |
|---|---|---|
| `MAX_PATH_SEGMENTS` | `MAX_DEPTH` (100) | a deeper path can never match |
| `MAX_FILTER_CLAUSES` | 512 | operators plus logical branches |
| `MAX_IN_LEN` | 10_000 | elements of `$in` and `$nin` |
| `MAX_PROJECTION_PATHS` | 256 | projection paths |
| `MAX_UPDATE_PATHS` | 256 | update paths (the conflict check is O(n²)) |

Filter nesting is bounded by `MAX_DEPTH`, and that bounds the recursion of the
evaluator.

### 7. Operator scope

Phase 7 supports `$eq`, `$ne`, `$gt`, `$gte`, `$lt`, `$lte`, `$in`, `$nin`,
`$exists`, `$type`, `$not`, `$and`, `$or` and `$nor`. `$type` accepts only the
ten type names of ADR 0008, with no "number" alias.

Aggregations are not in Phase 7. They need sort and group buffers, which are
owned data, and Phase 10 owns them. Regex, `$all`, `$elemMatch`, `$size`,
`$mod`, `$expr`, `$where`, `$text`, geo and bitwise operators are also out of
scope.

## Decision

- Filters, projections and updates are JSON text. They are parsed with the
  extended JSON mode (ADR 0009, amendment 1) into a caller buffer, and then
  walked as borrowed views.
- `Filter::new(ObjectRef<'f>)` checks the whole grammar and counts clauses.
  `Filter::matches(&self, ObjectRef<'_>) -> bool` never fails and never
  allocates.
- The value order and the array, null and missing rules are the ones in
  Context and in options 2 and 3.
- Filter language: an operator object has at least one key, and all its keys
  start with `$`. A value object with no `$` key, including `{}`, is a literal
  (equality with an embedded document). Mixing `$` keys and plain keys is an
  error.
- `visit_path` at a fan-out point: an array element that is not an object gives
  a missing branch (`f(None)`). An empty array gives no branch. So
  `{"a.b": null}` matches `{"a": [1]}` but not `{"a": []}`.
- The table tests of Phase 7, step 6 are the specification for these corner
  cases. MongoDB parity is not promised for them.
- Projections build their output with `DocumentBuilder`.
- The planner returns `Plan`. The executor is a push executor with
  `ControlFlow`.
- Owned data is limited to caller-owned buffers, the reused cursor buffer, and
  error path strings built on failure. There are no id lists and no sort
  buffers. No new dependency and no `unsafe`.
- Both ADR 0008 notes are closed by this ADR: value equality (order and
  `same_value`) and array fan-out (`visit_path`). `DocumentRef::get_path` keeps
  its one-path behavior.

## Consequences

- Filter evaluation dispatches on operator strings for every document. A
  compiled form is a possible follow-up with its own owned-data ADR.
- Every candidate document is parsed eagerly before the filter runs. This is
  the main performance cost of Phase 7. It is revisited with the Phase 9
  guards.
- The total order is shared with Phase 8 index keys. Changing it later changes
  stored index order, so it is fixed now.
- Object equality ignores key order. This differs from MongoDB.
- NaN is the smallest number in range comparisons. This differs from MongoDB
  in corner cases.
- Strings compare by bytes, not by collation.
- Errors never hold document values, which makes them safe to log.
- The limits bound the cost of one query: the number of clauses, the `$in`
  list, the projection paths and the update paths.
- No new dependency, no `unsafe`, no change to the file format, the WAL, the
  node format or the `StorageEngine` trait.
