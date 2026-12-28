# Phase 10: Aggregation pipeline

Status: done. ADR 0016 is accepted; the steps below were each one commit on
`feat/aggregation`.

Goal: a MongoDB-style aggregation pipeline over one model. A pipeline is a JSON
array of stages: `$match`, `$project`, `$skip`, `$limit`, `$sort`, `$count` and
`$group` with the accumulators `$sum`, `$avg`, `$min`, `$max` and `$count`.
Streaming stages run in a push chain, and blocking stages (`$sort`, `$group`,
`$count`) keep bounded state in memory. Sorting by any field becomes possible,
and a sort that matches an index can use it. The pipeline is read-only and works
inside a transaction.

The new work is in the query layer (`src/query/`), one input helper in
`src/document/json`, and the REPL. No change to the document format, the WAL,
the node format or the file header. No new dependency, no `unsafe`.

Related decisions:

- [ADR 0016](../decisions/0016-aggregation-pipeline.md) (aggregation
  pipeline): stages, syntax, memory, index sort.
- [ADR 0012](../decisions/0012-query-language.md) (query language): borrowed
  filters and projections, no owned AST.
- [ADR 0014](../decisions/0014-secondary-indexes.md) (secondary indexes):
  order-preserving key encoding, missing as null, arrays rejected.
- [ADR 0015](../decisions/0015-transactions-and-concurrency-control.md)
  (transactions): reads inside a transaction, `TransactionAborted`.
- [ADR 0009](../decisions/0009-json-serde.md) (JSON input): extended mode.

Reading: _Database Internals_ Ch. 1 DBMS Architecture (query processor,
execution engine) and Ch. 2 and 4 for index range scans. The book covers
aggregation very little. Also Graefe, "Volcano" and "Query Evaluation
Techniques for Large Databases", and the MongoDB aggregation documentation.
Section names were cited from memory: verify against the book.

## Decisions approved by the owner (2026-12-09)

1. **Stages.** `$match`, `$project` (the Phase 7 projection, unchanged),
   `$skip`, `$limit`, `$sort`, `$count`, `$group` with `$sum`, `$avg`, `$min`,
   `$max`, `$count`. Deferred: `$unwind`, `$first`, `$last`, `$push`,
   `$addToSet`, `$lookup`, `$out`, `$merge`, `$addFields`, `$set`, computed
   `$project`, `$facet`, `$bucket`, `$sample`, `$literal`.
2. **Syntax.** A JSON array of stage objects, each with exactly one `$` key.
   `[]` returns all documents. New `json::parse_value_into_mode(input, builder,
   mode)` deserializes exactly one JSON value (`ValueSeed`, then `end()`).
   `query::parse_pipeline(text, out)` writes the root `{"pipeline": <array>}` in
   extended mode. `Pipeline::new(ArrayRef)`. A non-array is `InvalidPipeline`.
   Input API only, no format change.
3. **`$sort`.** A single-key object `{"$sort": {"a": -1}}` or the array form
   `[{"a": 1}, {"b": -1}]`. An object with more than one key is rejected (the
   builder sorts keys, ADR 0008). Directions are int64 `1` or `-1`.
   `MAX_SORT_KEYS = 32`. No duplicate path. Paths through `FieldPath::parse`.
4. **Expressions.** A field reference is a string starting with `$` plus a valid
   `FieldPath`, resolved with `ObjectRef::get_path` (no array fan-out; a digit
   segment indexes an array). Other values are constants. `$group._id` may be a
   one-level object of field references and constants. Missing is null for sort
   and for a scalar `_id`, and omitted in a composite `_id`. `"$a.b"` through an
   array of objects yields missing (MongoDB differs). A string constant starting
   with `$` cannot be written.
5. **Representation.** `Pipeline<'p> { stages: Vec<Stage<'p>> }` of validated
   borrowed views (`Match(Filter)`, `Project(Projection)`, `Skip(u64)`,
   `Limit(u64)`, `Sort(SortSpec)`, `Group(GroupSpec)`, `Count(&str)`), bounded by
   `MAX_PIPELINE_STAGES = 64`. A bounded container of borrowed views, not the
   owned AST that ADR 0012 rejected. Errors:
   `QueryError::InvalidPipeline { path: String, reason: &'static str }` (path
   like `2.$group.total`). Rules: one key per stage; `$skip` int64 `>= 0`;
   `$limit` int64 `> 0`; `$count` a non-empty string, no leading `$`, no `.`;
   `$group` needs `_id`, outputs have no `.` and no leading `$`, each
   `{<acc>: <expr>}` has a single key, the `$count` accumulator takes `{}`,
   `MAX_GROUP_FIELDS = 256`.
6. **Execution.** A push chain `push(stages, states, doc, sink)` and
   `finish(stages, states, sink)` with `split_first_mut`. Pull (Volcano) is
   rejected because the cursor lends its buffer (ADR 0005). Streaming: `$match`,
   `$project`, `$skip`, `$limit`. Blocking: `$sort`, `$group`, `$count`, which
   emit in `finish`. `Break` means "stop sending upstream". `$limit` breaks
   after N and stops the B+Tree scan. `finish` always runs over all stages in
   order, so `[$sort, $limit 5, $group]` still emits group output. A head
   `$match` stays the first stage and runs on every candidate. The planner only
   narrows.
7. **Memory.** Owned data, justified against CLAUDE.md section 5.1 steps 1 to 6:
   the source bytes live in the reused buffer of `read_scan`, so borrowing is
   impossible. `$sort`: one arena `Vec<u8>` plus `Vec<Range<usize>>` spans
   (options 3 and 5), parsed in `finish` into `Vec<DocumentRef>` borrowing the
   arena, a stable `sort_by` with an infallible comparator (`order::compare` on
   `get_path`, reversed for `-1`). `$group`: `BTreeMap<Vec<u8>, Group>` keyed by
   `index::encode_value` of `_id` (equal iff `order::compare` is equal, so `1`
   and `1.0` group together; output ordered by `_id` ascending, which is defined
   unlike MongoDB). `Group` holds the first-seen `_id` mini-document and a
   `Vec<Acc>` (`Sum(Num Int|Float)`, `Avg { sum, n }`, `Min`/`Max(Option<Vec<u8>>)`,
   `Count(u64)`). Rejected: a linear `Vec` of groups (O(n x g)), a `HashMap` over
   document bytes (not canonical), storing only `_id`s and re-reading (breaks
   after `$project` or `$group`). `MAX_STAGE_BYTES = 100 MiB` per blocking stage,
   approximate. Exceeding it returns `QueryError::MemoryLimit { stage }` with no
   partial output. A private `run(..., max_bytes)` lets tests use a small limit.
   Deferred: spill to disk (own ADR), top-k sort, pre-encoded sort keys.
8. **Sort order.** `order::compare`. Missing sorts as null. An array sorts as a
   whole value (MongoDB uses the min or max element). Stable sort, so ties keep
   scan order.
9. **Accumulators.** `$sum`: int64 `checked_add` (`QueryError::Overflow`), the
   first float turns the sum into f64 (`i64_to_f64`), non-numeric and missing
   are ignored, a constant argument works (`{"$sum": 1}` counts), no numbers
   gives int64 `0`. `$avg`: numbers only, f64 or null when `n == 0`.
   `$min`/`$max`: `order::compare` over present non-null values, none gives
   null. `$count` accumulator: `{}`, int64. The `$count` stage emits
   `{name: n}`, and nothing on empty input.
10. **Planner.** Only a `$match` at stage 0 is planned (otherwise
    `CollectionScan`). No rewrites. A later `$match` runs in memory. `$skip` and
    `$limit` are not pushed down.
11. **Index sort** (step 8, droppable). Chosen once before the scan by a single
    function shared by `explain` and the executor. Pattern `[$match?] $sort...`
    with all keys in the same direction `d`. `IdLookup`: drop the sort. Sort on
    `_id` only with `IdRange` or `CollectionScan`: drop the sort, scan in `d`.
    `IndexScan` whose index fields start with the sort paths: drop the sort,
    scan in `d`. `CollectionScan` and some index has the sort paths as a prefix
    (first in descriptor order): `IndexScan` Unbounded/Unbounded in `d`, drop the
    sort. Else sort in memory. Correct because missing is indexed as null,
    arrays are rejected from indexes (ADR 0014; revisit if multikey indexes
    arrive), and index ties are broken by `_id`. Mixed directions and equality
    prefix plus sort are deferred.
12. **Output.** Each stage emits a `DocumentRef` built with `DocumentBuilder`
    into a reused per-stage buffer. Group output is `{_id, <name>: result, ...}`.
    Over 16 MiB gives `Document(TooLarge)`. The REPL prints one extended-JSON
    line per result without the uuid prefix.
13. **Deferred syntax.** `$regex` and `$elemMatch` stay deferred (regex needs a
    dependency ADR). The README sentence changes in step 10 to "planned after
    Phase 10". No `sort` option on `find` or `query`.
14. **Transactions.** `aggregate` takes `&Database` and is read-only. It sees an
    open transaction's uncommitted writes, returns `TransactionAborted` in a
    doomed transaction, and never writes. `$out` and `$merge` are deferred. No
    crash tests.
15. **REPL.** `aggregate <model> <pipeline-json> [explain]`. The raw-argument
    handling is generalised to JSON that starts with `[` for this command.
    `explain` prints the Plan line and then a stages line, with the sort marked
    `memory`, `index <name> forward|reverse` or `removed`. `explain` reads no
    documents.
16. **Errors.** New `InvalidPipeline` and `MemoryLimit`. Reused: `Overflow`,
    `Document(TooLarge)`, `Catalog(ModelNotFound)` and the pager errors. A
    `KeyError` mapping is needed (check `catalog/indexing.rs` at step 6). Errors
    never hold document values (ADR 0012).
17. **Tests.** Unit tables per module. `tests/query_aggregate.rs` integration
    (each stage, early stop counting callback calls, memory limit through the
    private `run`, missing model, inside a transaction, after an abort). A
    proptest against a naive in-memory model (compare with `order::identical`).
    `src/query/aggregate_index_tests.rs` (`FORCE_SCAN` is `cfg(test)` and
    crate-private). REPL tests. No crash tests. ADR 0016 is the only new ADR.

## Design constraints

- Public API: `parse_pipeline(text, &mut Vec<u8>) -> Result<(), QueryError>`;
  `Pipeline::new(ArrayRef<'p>) -> Result<Self, QueryError>`;
  `aggregate(db: &Database, model: &str, p: &Pipeline<'_>, f: impl
  FnMut(DocumentRef<'_>) -> Result<ControlFlow<()>, QueryError>) ->
  Result<u64, QueryError>`; `explain_aggregate`.
- Borrow first (CLAUDE.md section 5.1). Owned data only inside blocking stages,
  as justified in ADR 0016.
- `finish` runs over every stage even after a `Break`.
- `explain` and the executor share one function for the index-sort decision.
- No panics, no unchecked arithmetic, no `as` casts (CLAUDE.md section 5.2).
- Errors never hold document values.
- No change to the document format, the WAL or the file header.

## Steps

Each step is one commit on `feat/aggregation`, in order. Each commit passes
`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and
`cargo test`.

| # | Step | Goal | Reading | Status |
|---|---|---|---|---|
| 0 | ADR and roadmap | ADR 0016 (proposed), this file, README row 10 | Ch. 1 DBMS Architecture | Done in the working tree (`docs: add phase 10 plan and ADR 0016`) |
| 1 | Parse one JSON value | `json::parse_value_into_mode`; `feat(document): parse a single JSON value into a builder` | Ch. 1 | Done |
| 2 | Validate pipelines | `parse_pipeline`, `Pipeline::new`, `Stage`, `InvalidPipeline`; `feat(query): validate aggregation pipelines` | Ch. 1 | Done |
| 3 | Streaming stages | push chain, `$match`, `$project`, `$skip`, `$limit`, `$count`, `aggregate`; `read_scan` and `choose` become `pub(super)`; `feat(query): run streaming aggregation stages` | Graefe, Volcano | Done |
| 4 | `$sort` | arena, spans, stable sort, `MemoryLimit`; `feat(query): sort aggregation results by any field` | Ch. 1 | Done |
| 5 | Group accumulators | `Acc` for `$sum`, `$avg`, `$min`, `$max`, `$count`, `Overflow`; `feat(query): add group accumulators` | Graefe, Query Evaluation Techniques | Done |
| 6 | `$group` | `BTreeMap` keyed by `encode_value`, composite `_id`, `KeyError` mapping; `feat(query): execute group stages` | Graefe, Query Evaluation Techniques | Done |
| 7 | Naive-model test | proptest against an in-memory model; `test(query): check aggregation against a naive model` | Ch. 4 | Done |
| 8 | Index sort | shared rule function, `explain` and executor, `aggregate_index_tests.rs`; `perf(query): use indexes to sort aggregation input` | Ch. 2 and 4 range scans | Done |
| 9 | REPL | `aggregate <model> <pipeline-json> [explain]`; `feat(repl): add aggregate command` | n/a | Done |
| 10 | Docs | ADR 0016 accepted, README sentence and row 10, CLAUDE.md section 9; `docs: close phase 10 aggregation` | n/a | Done |

### Step 0: ADR and roadmap

- Files: `docs/decisions/0016-aggregation-pipeline.md` (proposed),
  `docs/roadmap/phase-10-aggregation.md` (this file), README roadmap row 10 set
  to "In progress".
- Docs only, no code.
- Commit: `docs: add phase 10 plan and ADR 0016`

### Step 1: Parse one JSON value

- `json::parse_value_into_mode(input, builder, mode)`: `ValueSeed`, then `end()`.
  Exactly one value, trailing input is an error.
- Tests: scalars, arrays, nested objects, trailing garbage, empty input, both
  modes.

### Step 2: Validate pipelines

- `parse_pipeline` writes `{"pipeline": <array>}` in extended mode.
  `Pipeline::new` validates every stage and builds the borrowed views.
- Tests: a table of valid and invalid stages with the expected
  `InvalidPipeline` path and reason; limits (`MAX_PIPELINE_STAGES`,
  `MAX_SORT_KEYS`, `MAX_GROUP_FIELDS`).

### Step 3: Streaming stages

- Push chain with `Break` semantics. `aggregate` and `explain_aggregate`.
- Tests: each stage; early stop counts callback calls; a blocking stage after a
  `Break`; missing model; inside a transaction; after an abort.

### Step 4: `$sort`

- Arena, spans, stable `sort_by`, `MemoryLimit` through the private `run`.
- Tests: ties keep scan order, missing as null, mixed types, both directions,
  the array form, the memory limit.

### Step 5: Group accumulators

- `Acc` with the rules of decision 9.
- Tests: int overflow, int to float switch, non-numeric ignored, `$avg` of
  nothing, `$min` and `$max` over mixed types.

### Step 6: `$group`

- `BTreeMap` keyed by `encode_value`. Verify the facts about NaN, `-0.0` and
  `KeyError::NumberRange` before relying on them.
- Tests: scalar and composite `_id`, `1` and `1.0` together, ordered output,
  missing `_id` field, `TooLarge`.

### Step 7: Naive-model test

- Proptest of random pipelines against a naive model, compared with
  `order::identical`.

### Step 8: Index sort

- One shared decision function. Tests force a scan (`FORCE_SCAN`) and compare
  with the indexed result. Droppable if it grows too large.

### Step 9: REPL

- `aggregate <model> <pipeline-json> [explain]` with the generalised raw
  arguments. REPL tests for output and `explain`.

### Step 10: Docs

- ADR 0016 accepted with amendments for what differed. README row 10 to
  "Done" and the sentence on sorting, `$regex` and `$elemMatch`. CLAUDE.md
  section 9 (Query language row).

## Known limits and follow-ups (expected)

- Blocking stages hold up to 100 MiB each in memory, with no spill to disk.
- The sort comparator calls `get_path` on each comparison. Pre-encoded sort
  keys and a top-k sort are deferred.
- Only the `$match` at stage 0 is planned, and `$skip` and `$limit` are not
  pushed down.
- The index sort needs one direction for all keys and no equality prefix.
  Mixed directions are deferred.
- No `$unwind`, `$first`, `$last`, `$push`, `$addToSet`, `$lookup`, `$out`,
  `$merge`, `$addFields`, `$set`, computed `$project`, `$facet`, `$bucket`,
  `$sample` or `$literal`.
- No `$regex` or `$elemMatch` (a regex engine needs a dependency ADR).
- No `sort` option on `find` or `query`.
- Differences from MongoDB: group output is ordered by `_id`; no array fan-out
  in field references; arrays sort and compare as whole values; a multi-key
  sort needs the array form; objects compare ignoring key order; a string
  constant that starts with `$` cannot be written.
- The index sort must be revisited if multikey indexes arrive.
- Risks to watch: `Break` and `finish` semantics; memory with no spill;
  comparator cost; index-sort correctness (null for missing, arrays rejected);
  `explain` and executor divergence; `encode_value` facts for NaN, `-0.0` and
  `KeyError::NumberRange`.
