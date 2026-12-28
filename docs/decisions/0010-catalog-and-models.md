# 0010. Catalog and models

- Status: accepted (Phase 6, step 11, 2026-12-01)
- Date: 2026-12-01

## Context

Until Phase 5 the REPL keeps one B+Tree fixed at page 1 (`REPL_ROOT`, marked
`shortcut:` in `src/cmd/repl.rs::open_or_create`). It holds `set`/`get` keys
and documents together. The project model is Database, Models (collections),
Documents (AGENTS.md section 9), so a database file needs a catalog: a way to
find the tree of each model by name.

Facts that constrain the choice:

- ADR 0005 already supports many trees in one file. A tree is identified by
  its root page id, which never changes (option 4), and the file header
  (format version 2) has `catalog_root` at offset 44, 0 meaning none. The
  Consequences of ADR 0005 say the catalog tree stores the other trees' root
  ids. So no format change is needed.
- ADR 0008 keys a model tree by the 16-byte `_id` and stores documents as
  values. A descriptor can be a document too.
- ADR 0006: `Pager::atomic` makes several page writes one logged operation,
  and a nested `atomic` joins the outer one.
- The pager file format, the WAL format and the `StorageEngine` trait must not
  change in this phase.

## Options considered

### 1. Where the catalog lives (Q1)

- **A B+Tree rooted at `catalog_root`**, key = model name bytes, value = the
  model descriptor. Reuses the engine, is ordered (listing in name order), and
  the root page id of a model never changes, so a descriptor is written once.
- **A fixed list inside page 0 or a dedicated page.** Needs a new page type,
  has a size limit, and does not reuse the tree code.

**Chosen:** the B+Tree.

### 2. Descriptor encoding (Q2)

- **A Phase 5 document** `{"root": int64, "schema"?: object}`. Needs no new
  codec, and the schema is already a document (ADR 0011).
- **A hand-written binary struct.** A new format to version and review.

**Chosen:** a document, decoded strictly (see Decision).

### 3. One tree per model or one shared tree (Q3)

- **One B+Tree per model**, root page id in the descriptor. Drop is "free the
  whole tree", scans stay inside one model.
- **One shared tree with a model prefix on every key.** Keys grow, 16-byte
  `_id` ordering is mixed with the prefix, and drop becomes a range delete.

**Chosen:** one tree per model. `BTree::open` checks that the root is a node
page.

### 4. Model names (Q4)

- ASCII `[A-Za-z][A-Za-z0-9_-]{0,63}`, case-sensitive, at most 64 bytes. This
  is below `max_key_len` at 512-byte pages (105).
- A leading `_` or `.` is reserved for future system models and for Phase 8
  index names.
- Rejected: arbitrary UTF-8 (normalization and case questions, no need yet).

### 5. Databases per file (Q5)

One database per file (AGENTS.md section 9). `Database` wraps the engine and
the catalog tree. Several databases per server is Phase 11.

### 6. Lifecycle (Q6)

- API: `create_model(name, schema_json: Option<&str>)`, `drop_model(name)`
  and `models(callback)`, which gives borrowed `(name, Descriptor<'_>)`.
- No rename (follow-up).
- Dropping a model needs a new tree operation, `BTree::destroy`
  (ADR 0005, amendment 6).

### 7. Atomicity (Q7)

- **One `Pager::atomic` per create and per drop.** Create: check the name,
  `BTree::create`, catalog put. Drop: catalog get, `destroy`, catalog delete.
  A nested `atomic` joins the outer one (ADR 0006 option 4), so the B+Tree
  operations inside keep their own `atomic` calls. `CatalogError` has
  `From<PagerError>`.
- **Chunked or tombstone drop** (mark dropped, free pages in several
  operations). More states to recover. Left as a follow-up.

**Chosen:** one `atomic` each. Cost: a drop logs the full image of every
freed page in one WAL record, so memory is about the size of the model, and
more than about 4 GiB fails with `WalError::RecordTooLarge`.

Insert also uses `atomic`: `put`; if `put` returns true (the key existed) the
insert returns `DuplicateId`, and the abort undoes the overwrite.

### 8. Bootstrap and old files (Q11)

- **Bump the file format version.** Gives old files a clean error, but the
  header layout did not change (`catalog_root` exists since version 2), and
  the only old files are test files.
- **No bump**, decide from the header and the file size.

**Chosen:** no bump.

- `Database::create`: `Pager::create`, then one `atomic` that runs
  `BTree::create` and `set_catalog_root`. The catalog lands at page 1.
- `Database::open`: `catalog_root` None and `page_count == 1` means the file
  was left between `Pager::create` and catalog creation (a crash), so the
  catalog is created now. `catalog_root` None and `page_count > 1` is
  `NoCatalog` ("file written before Phase 6: start a new file"). There is no
  migration of Phase 5 `repl.db` files.

### 9. Catalog cache and handles (Q13)

- **Cache descriptors in memory.** Owned data (AGENTS.md 5.1, needs an ADR),
  invalidation on drop, and nothing to measure yet.
- **No cache**: each operation does one catalog get, a descriptor parse and a
  borrowed schema validation.

**Chosen:** no cache, and the API is by model name only. No model handle is
exposed, because it could outlive a drop. Revisit with a profile or in
Phase 9 or 11. No owned-data ADR is needed.

### 10. Error type and layout (Q10)

One `thiserror` enum `CatalogError` in `src/catalog/error.rs`: `Pager`
(`#[from] PagerError`), `Engine` (`#[from] BTreeError`), `Document`
(`#[from] DocumentError`), `InvalidName(&'static str)`, `ModelExists`,
`ModelNotFound`, `InvalidSchema { path: String, reason: &'static str }`,
`Validation { path: String, rule: &'static str }`, `IdMismatch`,
`DuplicateId`, `NotFound`, `CorruptCatalog(&'static str)`, `NoCatalog`.
`ModelNotFound` is the error for a missing model (the plan first called it
`NoSuchModel`). `Database::delete` returns `Result<bool, CatalogError>`: `true`
when a document was removed, `false` when no document has that `_id`. A
missing document is not an error for delete, so there is no `NotFound` case
there. Errors never carry model names. Layout:
`src/catalog/{mod,error,name,schema,descriptor,database}.rs` and
`pub mod catalog;` in `lib.rs`. The new layer sits above `storage` and
`document`. The owned `String` paths are explained in ADR 0011.

`Database` is built on the concrete `BTreeEngine` and calls `BTree` and
`Pager::atomic` directly, with a `shortcut:` comment: the catalog is bound to
the B+Tree engine, generalize when a second engine exists. `drop_tree` is not
added to the `StorageEngine` trait.

### 11. The REPL (Q12)

- Commands: `create-model <name> [<schema json>]`, `drop-model <name>`,
  `models` (prints `<name>`, followed by the schema JSON when there is one),
  `insert <model> <json>`, `replace <model> <id> <json>`,
  `find <model> <id>`, `delete <model> <id>`, `scan <model>`
  (`<uuid> : <json>`). `verify`, `checkpoint`, `stats` and `exit` stay.
- The raw-JSON fast path becomes a helper: N words, then the rest of the line
  when it starts with `{`.
- `replace` takes the `_id` as an argument (owner decision, step 10). JSON
  input has no `$uuid` form (ADR 0009: extended forms are output only), so
  the id cannot be read from the JSON text. The plan had `replace <model>
  <json>`.
- `set`, `get` and the key-value `delete` are removed (the owner confirmed).
  `REPL_ROOT` and the page-1 tree go away. `verify` checks the catalog tree
  plus every model tree.
- Rejected: keeping a raw key-value tree beside the catalog (a second
  meaning for the same file).

## Decision

### On-disk contents

No change to the pager file format, the WAL or the node format. What changes
is what the file holds:

- **File header.** `catalog_root` (offset 44, ADR 0005) is the root page id of
  the catalog tree. For a file made by `Database::create` it is page 1.
- **Catalog tree.** A B+Tree like any other (ADR 0005). Key: the model name,
  1 to 64 ASCII bytes (rules in Options considered 4). Value: the descriptor,
  one document in the ADR 0008 format (version byte `1`, then one object
  container), so it is stored in the leaf cell or an overflow chain like any
  value. Names are unique because tree keys are unique.
- **Descriptor.** An object with at most two keys:
  - `root`: int64, the root page id of the model tree, in `1..=u32::MAX`.
  - `schema`: an object, optional, the validation schema (ADR 0011).
  Decoding is strict: any other key, a `root` that is not an int64 or is out
  of range, or a `schema` that is not an object is
  `CatalogError::CorruptCatalog`. There is no descriptor version field: the
  document version byte plus the rejection of unknown keys serve that purpose.
  The encoder builds it in one pass: key `root`, int64, key `schema`,
  `begin_object`, `json::parse_into(schema_text)`, `end`, `finish`.
  `parse_into` streams into whatever object is open, so its doc comment is
  widened from "open root" to "open object". The encoder calls `check_schema`
  (ADR 0011) first. A model without a schema has the descriptor
  `{"root": N}`.
- **Model tree.** A B+Tree whose root page id is the descriptor's `root`. Key:
  the 16-byte big-endian UUID `_id`. Value: the document (ADR 0008).
- **Page accounting.** Every page of the file belongs to the free list, the
  catalog tree, or one model tree (nodes and overflow pages), so
  `verify_file(&[catalog, models...])` can account for all of them.

### Behavior

- The catalog is created with the file, as described in Options considered 8.
- `create_model` and `drop_model` are one atomic operation each
  (Options considered 7). `drop_model` frees every page of the model tree,
  overflow chains included, in the order given by ADR 0005 amendment 6.
- A failed create or drop leaves no trace: same page count and same WAL end.
- `insert`, `replace`, `find`, `delete` and `scan` take the model name. Each
  call does one catalog get and parses the descriptor. Validation and the
  `_id` rule are ADR 0011.

## Consequences

- Phase 5 `repl.db` files are refused with `NoCatalog`; there is no migration.
- No format bump: a Phase 5 binary would open a Phase 6 file and treat the
  catalog at page 1 as its key-value tree. There are no deployed binaries.
- A drop is one WAL record with full images of the freed pages. Memory is
  about the size of the model, and more than about 4 GiB fails
  (`RecordTooLarge`). Follow-up: tombstone and chunked freeing.
- No catalog cache: every operation pays a catalog lookup, a descriptor parse
  and a schema walk.
- Schemas are fixed at creation. No alter, rename or re-check of existing
  documents.
- Names are ASCII only.
- A duplicate id costs a full `put` in memory before the abort. Collisions of
  v7 ids are practically impossible.
- The catalog depends on the B+Tree engine, not on `StorageEngine`.
- No raw key-value REPL commands.
- No concurrency control (Phase 9).
- Out of scope: query filters and projections (Phase 7), secondary indexes
  (Phase 8), transactions across commands (Phase 9), server and wire protocol
  (Phase 11), changing a schema or renaming a model, validation actions other
  than reject, value constraints, an in-memory catalog cache, chunked drop, a
  file format version bump, `drop_tree` on the `StorageEngine` trait.
- No new dependency. No `unsafe`.
