# 0011. Validation schema

- Status: accepted (Phase 6, step 11, 2026-12-01)
- Date: 2026-12-01

## Context

A model can have a validation schema (ADR 0010). Insert and replace must
reject a document that does not match it. The schema is stored in the model
descriptor as a document (ADR 0010), and documents are read through borrowed
views (ADR 0008), so the validator can walk both without copying.

Phase 7 will filter documents with a MongoDB-style JSON language, so the
schema language should look familiar, but it must stay small: every keyword is
code the owner reviews.

## Options considered

### 1. Schema language (Q8)

- **A strict JSON Schema subset** with this engine's ten type names. Known to
  users, maps to the document types directly.
- **MongoDB `$jsonSchema`.** Larger, with BSON type aliases that do not match
  our types.
- **A custom DSL.** Nothing to reuse and a new thing to learn.

**Chosen:** the strict subset. Unknown keywords and types are rejected at
creation, so a typo is never silently ignored.

### 2. When the schema is checked and compiled

- **Compile the schema to an owned structure** at model creation or open.
  Faster per document, but owned data and a cache to invalidate (ADR 0010
  option 9).
- **Walk the borrowed schema `ObjectRef` and the document together.** Nothing
  compiled and no allocation on success.

**Chosen:** the walk. The cost is a schema walk on every insert and replace.

### 3. Error path (AGENTS.md 5.1)

The error says where a document failed (`a.b.2`). The path is known only
while walking, in pieces borrowed from the document keys and array indexes.

Tried, in the order of section 5.1:

1. **Borrowed path.** A `&str` cannot be built: the path joins several keys
   and indexes, which are not contiguous in the document, so no single slice
   holds `a.b.2`.
2. **Explicit lifetime on the error** (`Validation<'a> { path: ..., }` holding
   the pieces, for example a list of segments borrowed from the document). The
   error would borrow the document bytes. The REPL gets the document text,
   builds the bytes, calls insert, and wants to print or return the error
   after the buffer is gone; `CatalogError` is also wrapped by `ReplError` and
   `thiserror`, and has to be one type without a lifetime for `?` across the
   layers.
3. **Indices or offsets** into the document: the same lifetime problem, and
   offsets mean nothing to the caller.
4. **`Cow`:** the path is always built, never borrowed whole, so it would
   always be the owned case.
5. **Arena or slab:** more machinery than one short string.
6. **Owned `String`.**

**Chosen:** owned `String`, built only on the failure path, so a valid
insert allocates nothing. This is the owned-data exception that 5.1 asks an
ADR for. The same applies to `InvalidSchema { path, reason }` at creation.
The `rule` and `reason` parts are `&'static str`. Errors do not carry model
names or document values.

## Decision

### Grammar

```
schema := {
  "type"?: T | [T, ...],
  "required"?: [string, ...],
  "properties"?: { name: schema, ... },
  "additionalProperties"?: bool,
  "items"?: schema
}
T := "null" | "bool" | "int64" | "float64" | "string" | "binary"
   | "array" | "object" | "uuid" | "datetime"
```

The type names are the ten document types of ADR 0008.

### Semantics

- `type`: the value's type is the named type, or one of the listed types
  (a union, used for nullable fields such as `["string", "null"]`).
- `required`: every listed field must exist in the object. A field set to
  null is present.
- `properties`: each listed field that exists must match its sub-schema.
  Nested paths are nested `properties`.
- `additionalProperties`: when `false`, fields not listed in `properties` are
  rejected. When `true` or absent, they are allowed.
- `items`: every element of an array must match the sub-schema.
- Each keyword applies only to values of its kind: `required`, `properties`
  and `additionalProperties` only to objects, `items` only to arrays. On a
  value of another kind they do nothing (use `type` to constrain the kind).
- An empty schema `{}` accepts every document.
- Nothing else: no ranges, enums, patterns, lengths, `oneOf`, references or
  defaults (value constraints are out of scope).

### Checks at model creation (`check_schema`)

`check_schema` rejects, with `InvalidSchema { path, reason }`:

- any unknown keyword or unknown type name;
- a keyword whose value has the wrong shape;
- a root `type` other than `"object"` (a document is always an object);
- `_id` in the root `properties` or in the root `required`.

### The `_id` rules

- The validator always allows `_id` at the root, even with
  `additionalProperties: false`.
- The schema cannot describe or require `_id`: the engine owns it. Insert
  writes `_id` first (a new v7 UUID); replace writes the key's `_id` first.
  A user `_id` in the JSON is already rejected as `DocumentError::DuplicateKey`.
- Both insert and replace go through one private `put_document(model, id,
  bytes)`:
  1. `DocumentRef::parse` the bytes;
  2. `doc.id() == Some(id)`, else `IdMismatch`;
  3. `schema::validate`, else `Validation { path, rule }`;
  4. `tree.put` inside `Pager::atomic`.
  Insert returns `DuplicateId` if the key exists; replace returns `NotFound`
  if it is missing. Delete needs no validation.
- This resolves the ADR 0008 consequence "`_id` is stored twice (key and
  document); Phase 6 validation must keep them equal".

### Behavior

- A rejected document leaves the tree and the WAL unchanged.
- Validation runs on insert and replace only. Existing documents are not
  re-checked, and the schema cannot be changed after creation.
- The only action is reject (no warn mode).

## Consequences

- A valid insert allocates nothing in the validator; a failure allocates one
  path `String`.
- Every insert and replace walks the schema (no compile, no cache).
- Phase 7b note (2026-12-03, ADR 0013): validation also runs on updates. Each
  document changed by `update_one` or `update_many` goes through the same
  check before it is written, so the "insert and replace only" rule above no
  longer holds for updates.
- Schemas are fixed at creation. Changing a schema, re-checking existing
  documents and value constraints are follow-ups.
- The keyword set is fixed and unknown keywords are rejected, so the language
  can grow later without silently changing the meaning of stored schemas.
- No new dependency. No `unsafe`.
