# Phase 6: Catalog, models and validation

Goal: a database file gets a catalog, a B+Tree whose root is the file
header's `catalog_root` (ADR 0005, offset 44), mapping model names to model
descriptors. Each model is its own B+Tree keyed by the 16-byte `_id`
(ADR 0008), and its descriptor holds an optional validation schema. Create and
drop model are each one atomic WAL operation, and drop frees every page of the
tree, overflow chains included. Insert and replace validate against the
schema and check that `_id` equals the key. The REPL stops using the page-1
tree (`REPL_ROOT`) and looks models up in the catalog. It is a new layer,
`src/catalog/`, above `storage` and `document`. The pager file format, the WAL
format and the `StorageEngine` trait do not change. The B+Tree gets one new
operation, `BTree::destroy`.

Related decisions: [ADR 0010](../decisions/0010-catalog-and-models.md)
(catalog and models), [ADR 0011](../decisions/0011-validation-schema.md)
(validation schema). It adds amendment 6 to
[ADR 0005](../decisions/0005-btree-node-format.md) (`BTree::destroy`) and a
note to [ADR 0008](../decisions/0008-document-format.md) (`_id` stored twice:
resolved).

Out of scope: query filters and projections and partial updates (Phase 7),
secondary indexes (Phase 8), transactions across commands and concurrency
(Phase 9), server, wire protocol and several databases per server (Phase 11),
changing a schema after creation, renaming a model, validation actions other
than reject, re-checking existing documents, value constraints (ranges, enums,
patterns, lengths), migrating Phase 5 `repl.db` files, an in-memory catalog
cache, chunked drop, a file format version bump, `drop_tree` on the
`StorageEngine` trait.

Reading (_Database Internals_): Ch. 1 DBMS Architecture; Data Files and Index
Files (index-organized tables); Ch. 3 Binary Encoding, Versioning; Ch. 4
Propagating Splits and Merges (breadcrumbs), Overflow Pages, Vacuum and
Maintenance, Right-Only Appends; Ch. 5 Recovery, Log Semantics, Steal and
Force Policies, ARIES. Section names were cited from memory: check them
against the book.

## Design constraints

- Catalog: a B+Tree rooted at `catalog_root`, key = model name bytes, value =
  descriptor. The model root page id never changes, so a descriptor is written
  once.
- Descriptor: a Phase 5 document `{"root": int64, "schema"?: object}`, decoded
  strictly (only those keys, `root` in `1..=u32::MAX`, else `CorruptCatalog`).
  No version field. One tree per model.
- Names: ASCII `[A-Za-z][A-Za-z0-9_-]{0,63}`, case-sensitive, at most 64
  bytes. A leading `_` or `.` is reserved. A borrowed `ModelName<'a>`.
- One database per file. `Database` wraps the engine and the catalog tree and
  is built on the concrete `BTreeEngine` (`shortcut:` comment).
- Lifecycle: `create_model`, `drop_model`, `models`, one `Pager::atomic` each.
  `BTree::destroy` walks the tree post-order over the `Path` breadcrumbs and
  never reads a page after freeing it.
- Bootstrap: `Database::create` makes the catalog at page 1. `open` creates
  it when `catalog_root` is None and `page_count == 1`, and returns
  `NoCatalog` when `catalog_root` is None and `page_count > 1`. No format
  bump.
- Validation: a strict JSON Schema subset (`type`, `required`, `properties`,
  `additionalProperties`, `items`) with this engine's ten type names.
  `check_schema` at creation rejects unknown keywords and types, a root type
  other than `"object"`, and `_id` in root `properties` or `required`. The
  validator walks the borrowed schema and the document together, with no
  allocation on success. The error path is an owned `String` (ADR 0011).
- Documents: insert and replace go through one private `put_document`:
  parse, `doc.id() == Some(id)` else `IdMismatch`, validate, `put` inside
  `atomic`. Insert gives `DuplicateId`, replace gives `NotFound`.
- One `thiserror` enum `CatalogError`. No model names in errors. No catalog
  cache; the API is by name only.
- REPL: `create-model`, `drop-model`, `models`, `insert`, `replace`, `find`,
  `delete`, `scan` take a model; `replace`, `find` and `delete` also take the
  `_id`. `set`, `get` and the key-value `delete` are removed. `verify` checks
  the catalog tree and every model tree.
- No new dependency. No `unsafe`.

## How each step works

The agent implements each step following the approved plan, with tests, and
explains the change for review. The owner reviews the diff before the commit.
See [AGENTS.md](../../AGENTS.md) sections 3 and 4.

## Steps

| #  | Step                          | Goal                                                                                                         | Reading (_Database Internals_)                 | Status    |
| -- | ----------------------------- | ------------------------------------------------------------------------------------------------------------ | ---------------------------------------------- | --------- |
| 0  | ADRs and roadmap              | ADR 0010 and ADR 0011 (proposed), ADR 0005 amendment 6 (proposed), note in ADR 0008, this file, README row   | Ch. 1 DBMS Architecture; Data Files and Index Files | Done |
| 1  | `BTree::destroy`              | `src/storage/btree/tree.rs`: `destroy` and `destroy_inner` in `pager.atomic`, post-order over `Path`, `free_chain`; module doc; `tests/btree_destroy.rs` (empty tree; height 3 or more with overflow at 512-byte pages; two trees, destroy one, `verify_file` full accounting and free page count grows by node and overflow pages; corrupt child gives an error and nothing is freed; proptest random puts, destroy, accounting holds, other tree unchanged) | Ch. 4 Propagating Splits and Merges (Breadcrumbs); Overflow Pages; Vacuum and Maintenance | Done |
| 2  | Crash model: destroy          | `tests/crash_model.rs`: `Op::Destroy { tree }` and `Act::Destroy` (never the last tree); `apply` calls `destroy`; the existing property (recovery gives D_R, `verify_file` passes, free count matches) | Ch. 5 Recovery; Log Semantics | Done |
| 3  | Catalog skeleton and names    | `src/catalog/{mod,error,name}.rs`, `lib.rs`; unit tests per name rule (empty, 64 vs 65, first char, `.`, `_`, non-ASCII); proptest: parse never panics and accepted names match the regex | —                                              | Done |
| 4  | Schema                        | `src/catalog/schema.rs`: `check_schema(ObjectRef)`, `validate(schema, doc)`; `tests/catalog_schema.rs` (table tests per keyword: type, unions, required, properties nested 3 levels, additionalProperties with the `_id` exemption, items; error path text `a.b.2`; every `check_schema` rejection; proptest with `tests/support/doc_model.rs`: `{additionalProperties: true}` accepts all, a schema derived from a document accepts it and a changed field type fails, never panics on random pairs) | — (MongoDB `$jsonSchema`, JSON Schema docs) | Done |
| 5  | Descriptor                    | `src/catalog/descriptor.rs`: `encode(root, schema_json, &mut Vec<u8>)` (calls `check_schema`), `Descriptor<'a>::parse` giving `{ root: PageId, schema: Option<ObjectRef<'a>> }`; widen the `json::parse_into` doc comment; unit tests: round trip, no schema, golden bytes for `{"root":1}`, strict decode rejects extra key, non-int root, root 0, root above `u32::MAX`, non-object schema | Ch. 3 Binary Encoding; Versioning | Done |
| 6  | Database: create, list        | `src/catalog/database.rs`: `Database::{create, open, from_pager}`, `create_model`, `models`, `verify`; `tests/catalog_models.rs` (create then list in name order; `ModelExists`, `InvalidName`, `InvalidSchema` leave no trace: same page count, same WAL end; persists across reopen; a file left after `Pager::create` gets a catalog on open; Phase 5 style file gives `NoCatalog`; `verify` full accounting over catalog and models) | Ch. 4 Page Header (Magic Numbers); Ch. 5 Log Semantics | Done |
| 7  | Drop model                    | `database.rs`: `drop_model` (one atomic: get, destroy, catalog delete); tests: drop a model with overflow documents then verify accounting; drop then create reuses free pages; `ModelNotFound`; proptest create/drop sequences against a `BTreeSet` with verify after each | Ch. 4 Vacuum and Maintenance; Ch. 5 Steal and Force Policies | Done |
| 8  | Documents in models           | `database.rs`: `insert`, `replace`, `find`, `delete`, `scan`, private `put_document`; `tests/catalog_documents.rs` (a rejected document leaves tree and WAL unchanged; nested rules; replace keeps `_id`, `NotFound`; `IdMismatch` through a crafted document; `DuplicateId` abort restores the old value; two models isolated; root unchanged after a root split and survives reopen; proptest insert/replace/delete across two models against a `BTreeMap`) | Ch. 1 Index-Organized Tables; Ch. 4 Right-Only Appends | Done |
| 9  | Catalog crash test            | `tests/catalog_crash.rs` (reuses `tests/support/{db,pages}.rs` like `crash.rs`): create-model, insert, drop-model, create-model, WAL snapshot after each; cut at each record end, end plus 1, and mid-record; after each cut `Database::open` works, the model set equals the expected one, and `verify` full accounting holds (no leak after a crash during drop) | Ch. 5 Recovery; ARIES (redo only) | Done |
| 10 | REPL                          | `src/cmd/commands.rs`, `src/cmd/repl.rs`: remove `REPL_ROOT`, `NotAReplDatabase`, `Get`, `Set` and key-value `Delete`; `open_or_create` returns `Database` (keep `StaleWal`); new commands; `ReplError::Catalog`; raw-JSON helper; rewrite the `repl.rs` unit tests (raw JSON with spaces after `insert <model>` and `create-model <name>`, `NoCatalog` message); update the `tests/repl.rs` restart and SIGKILL tests to use `create-model` and `insert` | —                                              | Done |
| 11 | Docs                          | ADR 0010, ADR 0011 and ADR 0005 amendment 6 accepted; roadmap statuses and known limits; README (status, REPL commands, validation section); AGENTS.md section 9 rows (Catalog, Validation, REPL storage row); `docs/guides/inspect-pager-file.md` (`catalog_root` is page 1) | —                                              | Done |

One commit per step on `feat/catalog`.

## Decisions made during the phase

- Step 10 (owner): the REPL takes the id as an argument:
  `replace <model> <id> <json>`, not `replace <model> <json>`. JSON input has
  no `$uuid` form (ADR 0009: extended forms are output only), so the id cannot
  come from the JSON text. ADR 0010 has the same syntax.
- `Database::delete` returns `Result<bool, CatalogError>`: `true` when a
  document was removed, `false` when none had the `_id`. There is no
  `NotFound` for delete. A missing model is `ModelNotFound` (the plan said
  `NoSuchModel`).

## Known limits and follow-ups

- Drop is one WAL record with full images of the freed pages: memory is about
  the size of the model, and more than about 4 GiB fails (`RecordTooLarge`).
  Follow-up: tombstone and chunked freeing.
- No catalog cache: every operation pays a lookup, a descriptor parse and a
  schema walk.
- Schemas are fixed at creation: no alter, no rename, no re-check, no warn
  mode, no value constraints.
- Names are ASCII only. One database per file (several per server in
  Phase 11).
- Phase 5 `repl.db` files are refused with `NoCatalog`, no migration.
- No format bump: a Phase 5 binary would open a Phase 6 file and treat the
  catalog at page 1 as its key-value tree (there are no deployed binaries).
- No raw key-value REPL commands.
- `models` prints a schema in canonical form (keys sorted), not as typed.
- A duplicate id costs a full `put` in memory before the abort (v7 collisions
  are practically impossible).
- The catalog depends on the B+Tree engine, not on `StorageEngine`
  (`shortcut:`).
- No concurrency (Phase 9).
