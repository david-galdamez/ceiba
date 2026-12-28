# 0016. Aggregation pipeline

- Status: accepted
- Date: 2026-12-09

## Context

Phase 7 gave the engine filters, projections and a planner over `_id` and
secondary indexes (ADR 0012, ADR 0014). It can return documents, but it cannot
sort by an arbitrary field, count, or group. Phase 10 adds an aggregation
pipeline in the MongoDB style: a JSON array of stages, each one reading the
output of the previous one.

Facts from earlier phases that shape the design.

- A scan callback receives a `DocumentRef` that borrows the buffer of
  `read_scan`. The buffer is reused for the next document, so a document
  cannot outlive its callback (ADR 0005, ADR 0012).
- ADR 0012 rejected an owned query AST. Filters and projections are borrowed
  views over a parsed query document.
- The document builder sorts keys (ADR 0008), so a JSON object cannot carry an
  ordered list of sort keys.
- `order::compare` is the total order for values. `index::encode_value`
  produces bytes whose byte order equals `order::compare` (ADR 0014).
- Missing fields are indexed as null and arrays are rejected from indexes
  (ADR 0014).
- `Database` reads inside an open transaction see its uncommitted writes, and
  a doomed transaction returns `TransactionAborted` (ADR 0015).

This is the material of _Database Internals_ Ch. 1 (DBMS Architecture: query
processor and execution engine) and Ch. 2 and 4 (index range scans). The book
covers aggregation very little. Also read Graefe, "Volcano" and "Query
Evaluation Techniques for Large Databases", and the MongoDB aggregation
documentation. Section names are cited from memory: verify against the book.

## Options considered

### 1. Stages

- **Full MongoDB set.** Too large, and several stages need new features
  (`$unwind` needs fan-out, `$lookup` needs joins, `$out` writes).
- **A small core.** `$match`, `$project` (the Phase 7 projection, unchanged),
  `$skip`, `$limit`, `$sort`, `$count` and `$group` with the accumulators
  `$sum`, `$avg`, `$min`, `$max` and `$count`.

**Chosen:** the small core. Deferred: `$unwind`, `$first`, `$last`, `$push`,
`$addToSet`, `$lookup`, `$out`, `$merge`, `$addFields`, `$set`, computed
`$project`, `$facet`, `$bucket`, `$sample`, `$literal`.

### 2. Syntax and parsing

A pipeline is a JSON array of stage objects, each with exactly one `$` key.
`[]` returns every document. The text is parsed in extended mode (ADR 0009)
into a root document `{"pipeline": <array>}`, and `Pipeline::new(ArrayRef)`
validates it. A non-array is `InvalidPipeline`.

The JSON reader only parses objects today. This needs one new input helper,
`json::parse_value_into_mode(input, builder, mode)`. It deserializes exactly one
JSON value with the existing `ValueSeed`, then calls `end()`. It is an input
API only: there is no change to the document format or to the output.
`query::parse_pipeline(text, &mut Vec<u8>)` uses it.

### 3. `$sort` syntax

The builder sorts keys, so `{"a": 1, "b": -1}` would lose the order of the
keys. Two forms are accepted: a single-key object `{"$sort": {"a": -1}}`, and
an array of single-key objects `{"$sort": [{"a": 1}, {"b": -1}]}`. An object
with more than one key is rejected. Directions are int64 `1` or `-1`. At most
`MAX_SORT_KEYS = 32` keys, no duplicate path, and every path goes through
`FieldPath::parse`.

### 4. Expressions

- **Full expression language.** Out of scope.
- **Field references and constants.** A string that starts with `$` followed
  by a valid `FieldPath` is a field reference, resolved with
  `ObjectRef::get_path`. There is no array fan-out, and a digit segment indexes
  an array. Every other value is a constant. `$group._id` may also be a
  one-level object of field references and constants (a composite key).

Missing is null for sort and for a scalar `_id`, and is omitted in a composite
`_id`. A reference like `"$a.b"` through an array of objects yields missing
(MongoDB differs). A string constant that starts with `$` cannot be written.

**Chosen:** field references and constants only.

### 5. Pipeline representation

- **Owned AST.** Rejected by ADR 0012.
- **Borrowed views in a bounded container.**
  `Pipeline<'p> { stages: Vec<Stage<'p>> }`, where `Stage` is `Match(Filter)`,
  `Project(Projection)`, `Skip(u64)`, `Limit(u64)`, `Sort(SortSpec)`,
  `Group(GroupSpec)` or `Count(&str)`. Every variant is validated and borrows
  the query document. The `Vec` holds views only and is bounded by
  `MAX_PIPELINE_STAGES = 64`.

**Chosen:** the borrowed views. The `Vec` of views is an owned container, but
it does not own document data, so it is not the AST ADR 0012 rejected.

Errors use `QueryError::InvalidPipeline { path: String, reason: &'static str }`
with a path such as `2.$group.total`. Rules: one key per stage; `$skip` is an
int64 `>= 0`; `$limit` is an int64 `> 0`; `$count` is a non-empty string with no
leading `$` and no `.`; `$group` needs `_id`, output names have no `.` and no
leading `$`, each accumulator is `{<acc>: <expr>}` with one key, the `$count`
accumulator takes `{}`, and `MAX_GROUP_FIELDS = 256`.

### 6. Execution model

- **Pull (Volcano).** Each stage asks the previous one for a row. Rejected: the
  cursor lends its buffer, so a stage cannot hold a row while the scan
  advances (ADR 0005).
- **Push chain.** `push(stages, states, doc, sink)` and
  `finish(stages, states, sink)`, walking the stages with `split_first_mut`.

**Chosen:** push. `$match`, `$project`, `$skip` and `$limit` stream. `$sort`,
`$group` and `$count` are blocking and emit in `finish`. `Break` means "stop
sending upstream": `$limit` returns it after N documents, and the B+Tree scan
stops. `finish` always runs over all stages in order, so
`[$sort, $limit 5, $group]` still emits its group output. A head `$match` stays
the first stage and runs on every candidate. The planner only narrows the
scan.

### 7. Memory for blocking stages

The source bytes live in the reused buffer of `read_scan`, so borrowing is not
possible for a stage that must keep rows. Per the order in CLAUDE.md section
5.1, each option was studied.

1. Restructure scope: the buffer is owned by the scan and reused per row, so
   a stage cannot keep a borrow past the callback.
2. Lifetimes: same reason, the lifetime ends with the callback.
3. Offsets: usable for `$sort`, see below.
4. `Cow`: every blocking path needs ownership, so it never borrows.
5. Arena: usable for `$sort`, see below.
6. Owned data: needed for `$group` state.

- **`$sort`.** One arena `Vec<u8>` plus `Vec<Range<usize>>` spans (options 3
  and 5). `finish` parses the spans into `Vec<DocumentRef>` borrowing the
  arena, then runs a stable `sort_by` with an infallible comparator
  (`order::compare` on `get_path`, reversed for `-1`).
- **`$group`.** `BTreeMap<Vec<u8>, Group>` keyed by `index::encode_value` of
  the `_id`. Two keys are equal exactly when `order::compare` says so, so `1`
  and `1.0` group together. The output is ordered by `_id` ascending, which is
  defined (MongoDB's is not). `Group` holds the first-seen `_id`
  mini-document and a `Vec<Acc>`, with `Sum(Num Int|Float)`, `Avg { sum, n }`,
  `Min` and `Max(Option<Vec<u8>>)` and `Count(u64)`.
- **Rejected for `$group`.** A linear `Vec` of groups (O(n x g)). A `HashMap`
  over document bytes (the bytes are not canonical). Storing only `_id`s and
  re-reading (breaks after `$project` or `$group`).

Each blocking stage is capped by `MAX_STAGE_BYTES = 100 MiB`, counted
approximately. Exceeding it returns `QueryError::MemoryLimit { stage }` and no
partial output. A private `run(..., max_bytes)` lets tests use a small limit.
Deferred: spilling to disk (needs its own ADR), top-k sort, pre-encoded sort
keys.

**Chosen:** the arena for `$sort` and the encoded-key map for `$group`. This
section is the justification that CLAUDE.md section 5.1 requires for owned
data.

### 8. Sort order

`order::compare` decides. A missing field sorts as null. An array sorts as a
whole value (MongoDB uses the min or max element). The sort is stable, so ties
keep scan order.

### 9. Accumulators

- `$sum`: int64 with `checked_add` (`QueryError::Overflow`). The first float
  turns the sum into f64. Non-numeric and missing values are ignored. A
  constant argument works (`{"$sum": 1}` counts). With no numbers the result
  is int64 `0`.
- `$avg`: numbers only. The result is f64, or null when `n == 0`.
- `$min` and `$max`: `order::compare` over present, non-null values. With none,
  null.
- `$count` accumulator: argument `{}`, result int64.
- `$count` stage: emits `{name: n}`, and nothing on empty input.

### 10. Planner

Only a `$match` at stage 0 is planned. Otherwise the scan is a
`CollectionScan`. There are no rewrites. A later `$match` runs in memory.
`$skip` and `$limit` are not pushed down.

### 11. Index sort

Chosen once, before the scan, by a single function shared by `explain` and the
executor, so they cannot diverge. The pattern is `[$match?] $sort...` with every
key in the same direction `d`.

- `IdLookup`: drop the sort.
- Sort on `_id` only, with `IdRange` or `CollectionScan`: drop the sort and
  scan in `d`.
- `IndexScan` whose index fields start with the sort paths: drop the sort and
  scan in `d`.
- `CollectionScan` and some index has the sort paths as a prefix (the first in
  descriptor order): use `IndexScan` Unbounded/Unbounded in `d` and drop the
  sort.
- Anything else: sort in memory.

This is correct because missing fields are indexed as null, arrays are rejected
from indexes (ADR 0014), and index ties are broken by `_id`. If multikey
indexes arrive, this rule must be revisited. Mixed directions and an
equality prefix followed by a sort are deferred. This part is its own step and
can be dropped without affecting the rest.

### 12. Output

Each stage emits a `DocumentRef` built with `DocumentBuilder` into a reused
per-stage buffer. A group output is `{_id, <name>: result, ...}`. A result over
16 MiB fails with `Document(TooLarge)`. The REPL prints one extended-JSON line
per result, without the uuid prefix.

### 13. Not in this phase

`$regex` and `$elemMatch` are deferred: a regex engine needs a dependency and
its own ADR. There is no `sort` option on `find` or `query`.

### 14. Transactions

`aggregate` takes `&Database` and is read-only. Inside an open transaction it
sees the uncommitted writes. In a doomed transaction it returns
`TransactionAborted`. It never writes. `$out` and `$merge` are deferred. There
are no crash tests, because nothing is written.

### 15. REPL

`aggregate <model> <pipeline-json> [explain]`. The raw-argument handling is
generalised for JSON that starts with `[` for this command. `explain` prints
the `Plan` line and then a stages line, with the sort marked `memory`,
`index <name> forward|reverse` or `removed`. `explain` reads no documents.

### 16. Errors

New: `InvalidPipeline` and `MemoryLimit`. Reused: `Overflow`,
`Document(TooLarge)`, `Catalog(ModelNotFound)` and the pager errors. A
`KeyError` from `encode_value` needs a mapping, to be checked in step 6 (see
`catalog/indexing.rs`). Errors never hold document values (ADR 0012).

### 17. Tests

Unit tables per module. `tests/query_aggregate.rs` covers each stage, early
stop (counting callback calls), the memory limit through the private `run`, a
missing model, use inside a transaction and after an abort. A proptest compares
the pipeline against a naive in-memory model, using `order::identical`.
`src/query/aggregate_index_tests.rs` covers the index sort (`FORCE_SCAN` is
`cfg(test)` and crate-private). REPL tests. No crash tests.

## Decision

- The stage set of option 1, the syntax of options 2 and 3 and the expressions
  of option 4. `parse_value_into_mode` is the only new input helper.
- `Pipeline<'p>` is a bounded container of validated borrowed views
  (option 5), with `InvalidPipeline` errors that carry a path.
- A push executor with streaming and blocking stages (option 6).
- Owned data only inside blocking stages: an arena for `$sort`, an encoded-key
  `BTreeMap` for `$group`, capped at 100 MiB per stage (option 7).
- Sort order, accumulators, planner and index sort as in options 8 to 11.
- Output, transactions, REPL, errors and tests as in options 12 to 17.
- Public API:
  - `parse_pipeline(text: &str, out: &mut Vec<u8>) -> Result<(), QueryError>`
  - `Pipeline::new(ArrayRef<'p>) -> Result<Self, QueryError>`
  - `aggregate(db: &Database, model: &str, p: &Pipeline<'_>, f: impl
    FnMut(DocumentRef<'_>) -> Result<ControlFlow<()>, QueryError>) ->
    Result<u64, QueryError>`
  - `explain_aggregate`
- No new dependency, no `unsafe`, and no change to the document format, the
  WAL, the node format or the file header.

## Consequences

- Blocking stages hold their input in memory, up to 100 MiB each, with no
  spill to disk. A larger input fails with `MemoryLimit`.
- The comparator calls `get_path` on every comparison, which costs more than
  pre-encoded sort keys. Deferred.
- Differences from MongoDB, to document for users: group output is ordered by
  `_id`; there is no array fan-out in field references; arrays compare as whole
  values; a multi-key sort needs the array form; objects compare ignoring key
  order; a string constant that starts with `$` cannot be written.
- The index sort relies on null-for-missing and on arrays being rejected from
  indexes. A future multikey index breaks that rule and needs a new ADR.
- `explain` and the executor share one rule function. A change to one without
  the other is a bug that the index tests must catch.
- `read_scan` and `choose` become `pub(super)` so the aggregation module can
  reuse them.
- Not in scope (see the Phase 10 roadmap): the deferred stages and
  accumulators, `$regex` and `$elemMatch`, spill to disk, top-k sort,
  pre-encoded sort keys, mixed-direction index sort, writing stages, and a
  `sort` option on `find`.

## Amendments

### Amendment 1: implementation notes (Phase 10)

- `explain_aggregate` and the REPL `aggregate ... explain` print only the plan
  of the head stage (`Plan` line), not the planned stages line with the sort
  marked `memory`, `index` or `removed`. The index sort is visible only
  through the `IndexScan` plan.
- The shared rule function is `choose_head` in `query/exec.rs`. It returns a
  `HeadPlan { plan, direction, sort_at }`. A `$sort` that the scan order
  replaces is not removed from the stage list: its state is marked as a
  pass-through, so stage indexes stay stable.
- With an index sort, ties come in index order (then `_id`), while the in-memory
  sort keeps scan order. Tie order is unspecified; the tests compare only the
  sort keys.
- `FORCE_SCAN` also disables the index sort, so a forced scan is the in-memory
  baseline.
- The REPL has no stages line, and `explain` accepts only a trailing `explain`
  word (or the quoted form).
