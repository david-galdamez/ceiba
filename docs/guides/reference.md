# Reference

`ceiba-repl` and `ceiba-client` take the commands below. `ceiba-server` takes
only options, listed at the end. For how the data model works, read the
[data and queries guide](data-and-queries.md). For a first session, read the
[getting started guide](getting-started.md).

## Syntax

Arguments are split the way a POSIX shell splits them (the `shlex` rules):
quotes group words. Five rules apply on top:

- **Raw JSON.** A JSON argument that starts with `{` is read as it is, up to its
  closing brace, so spaces and quotes inside it need no quoting. This holds for
  the schema of `create-model`, the document of `insert` and `replace`, the
  filter and projection of `query` (both optional, in that order), the filter of
  `count`, `explain`, `update-one`, `update-many` and `delete-many`, and the
  update of `update-one` and `update-many`. An `aggregate` pipeline is raw when
  it starts with `[`.
- **Arrays.** Arrays are not raw. Quote them with single quotes, as in
  `'["age"]'`. This is how `create-index` takes its paths.
- **Extended JSON.** Documents, filters, projections, updates and pipelines take
  the forms in [Document types](data-and-queries.md#document-types), such as
  `{"$uuid": ...}`. A model schema is plain JSON.
- **Query options.** `skip N`, `limit N` and `reverse` come after the filter and
  projection of `query`, in any order. `skip` and `limit` need a whole number.
- **`<uuid>`.** The `_id` of a document, as `insert` and `scan` print it: 36
  characters, in five groups of hex digits separated by `-`. Give it bare. The
  `{"$uuid": ...}` form is not accepted here. In the examples, `<uuid>` means
  the last id that was printed.

## Commands

The commands are grouped by what they work on. Each one has its syntax in a
`text` block, then what it prints. Errors print with the layer that failed as a
prefix, such as `Catalog error: Model not found`. A syntax error (an unknown
command or a missing argument) is printed by `clap` on stderr, so the examples
do not show it.

The `ceiba` examples in this section run in order on one new database, and
`tests/docs.rs` checks them.

```ceiba
$ create-model books
OK
$ insert books { "title" : "Ubik", "year" : 1969 }
<uuid>
$ query books {"title": "Ubik"} {"title": 1} limit 1
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Ubik"}
$ models
books
```

**Models.** Create, list and drop models.

### `create-model`

```text
create-model <name> [<schema>]
```

Creates an empty model. The optional schema is a JSON object; see
[Validation](data-and-queries.md#validation). Prints `OK`.

Errors: `Catalog error: Model already exists`, or an invalid name or schema.

### `drop-model`

```text
drop-model <name>
```

Removes the model, its documents and its indexes. Prints `OK`.

Errors: `Catalog error: Model not found`.

### `models`

```text
models
```

Prints one line per model, in name order: the name, then its schema as JSON
when it has one, with the keys sorted.

```ceiba
$ create-model members {"type":"object","required":["name"]}
OK
$ models
books
members {"required":["name"],"type":"object"}
$ drop-model members
OK
```

**Documents.** Insert, read, replace and delete by `_id`, and scan a model.

### `insert`

```text
insert <model> <json>
```

Inserts the document under a new `_id`, a UUID v7 that Ceiba generates, and
prints that `_id`. An `_id` in the JSON is refused; see
[Document types](data-and-queries.md#document-types).

Errors: `Catalog error: Model not found`, `Catalog error: Document does not
match the schema at ...`, `Document error: Invalid JSON: ...`.

### `replace`

```text
replace <model> <id> <json>
```

Replaces the whole document that has `<id>` with `<json>`. The `_id` stays
`<id>`. Prints `OK`.

Errors: `Catalog error: Document not found` when no document has that `_id`.

### `find`

```text
find <model> <id>
```

Prints the document with that `_id` as JSON, with the fields sorted by name.

Prints `(nil)` when no document has that `_id`.

```ceiba
$ insert books {"title": "Dune", "year": 1965}
<uuid>
$ find books <uuid>
{"_id":{"$uuid":"<uuid>"},"title":"Dune","year":1965}
$ replace books <uuid> {"title": "Dune", "year": 1966}
OK
$ find books <uuid>
{"_id":{"$uuid":"<uuid>"},"title":"Dune","year":1966}
```

### `delete`

```text
delete <model> <id>
```

Removes the document with that `_id`.

Prints `(deleted)`, or `(not found)` when no document has that `_id`.

```ceiba
$ delete books <uuid>
(deleted)
$ delete books <uuid>
(not found)
$ find books <uuid>
(nil)
```

### `scan`

```text
scan <model>
```

Prints every document of the model, in `_id` order, as `<uuid> : <json>`. The
`_id` inside the JSON is in its `{"$uuid": ...}` form.

```ceiba
$ insert books {"title": "Emma", "year": 1815}
<uuid>
$ scan books
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Ubik","year":1969}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Emma","year":1815}
```

**Queries.** Read documents by filter, count them, show the plan, or run a
pipeline. Filters are described in [Queries](data-and-queries.md#queries).

### `query`

```text
query <model> [<filter>] [<projection>] [skip N] [limit N] [reverse]
```

Prints each matching document as `<uuid> : <json>`. Without a filter, every
document matches. The projection is described in
[Projections](data-and-queries.md#projections).

Documents come in `_id` order, or in index order when the planner uses an index.
`reverse` walks them backwards. `skip N` drops the first N matches, and
`limit N` prints at most N.

Errors: `InputError: skip needs a number`, `InputError: unknown option '...'`,
and `Query error: ...` for a bad filter or projection.

```ceiba
$ query books {"year": {"$gt": 1900}} {"title": 1}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Ubik"}
$ query books {} {"title": 1} reverse limit 1
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Emma"}
```

### `count`

```text
count <model> [<filter>]
```

Prints how many documents match. Without a filter, it counts every document.

```ceiba
$ count books
2
```

### `explain`

```text
explain <model> <filter>
```

Prints the plan that `query` and `count` use for the filter, without reading
any document. The plans are `IdLookup <uuid>`, `IdRange lower ..., upper ...`,
`IndexScan <name> lower ..., upper ...` and `CollectionScan`. See
[Indexes](data-and-queries.md#indexes). The filter is required.

```ceiba
$ explain books {"title": "Dune"}
CollectionScan
```

### `aggregate`

```text
aggregate <model> <pipeline> [explain]
```

Runs the pipeline, a JSON array of stages, and prints one JSON document per
line. These lines have no `<uuid> :` prefix. With `explain`, it prints the plan
for reading the input instead of running the pipeline. The stages are described
in [Aggregation](data-and-queries.md#aggregation).

```ceiba
$ aggregate books [{"$count": "n"}]
{"n":2}
```

**Updates.** Change or delete the documents that match a filter. Updates are
described in [Updates](data-and-queries.md#updates).

### `update-one`

```text
update-one <model> <filter> <update>
```

Applies the update to the first document that matches. Prints
`matched=N modified=M`. `matched` is 1 or 0, and `modified` is 0 when the update
leaves the document as it is.

```ceiba
$ update-one books {"title": "Emma"} {"$set": {"year": 1816}}
matched=1 modified=1
```

### `update-many`

```text
update-many <model> <filter> <update>
```

Applies the update to every matching document. Prints `matched=N modified=M`.

```ceiba
$ update-many books {"year": {"$gt": 2000}} {"$set": {"modern": true}}
matched=0 modified=0
```

### `delete-many`

```text
delete-many <model> <filter>
```

Removes every matching document. The filter is required: `{}` matches all.
Prints `deleted=N`.

```ceiba
$ delete-many books {"year": {"$gt": 1900}}
deleted=1
$ count books
1
```

**Indexes.** Create, drop and list the indexes of a model. Indexes are
described in [Indexes](data-and-queries.md#indexes).

### `create-index`

```text
create-index <model> <name> <fields> [unique]
```

Creates an index named `<name>` over the paths in `<fields>`, a JSON array of
one to eight paths, quoted as `'["age"]'`. With `unique`, two documents may not
have the same values for these paths. Prints `OK`.

Errors: `Catalog error: Duplicate key in a unique index`,
`Catalog error: Index already exists`, `Catalog error: Indexed field is an
array`, and `InputError: fields must be a JSON array of strings ...`. Any word
other than `unique` gives `InputError: unknown option '...', expected 'unique'`.

```ceiba
$ create-index books by_title '["title"]' unique
OK
$ create-index books by_title '["title"]'
Catalog error: Index already exists
```

### `drop-index`

```text
drop-index <model> <name>
```

Removes the index. Prints `OK`.

Errors: `Catalog error: Index not found`.

### `indexes`

```text
indexes <model>
```

Prints one line per index: its name, its fields as a JSON array, and `unique`
or `non-unique`. Prints nothing when the model has no index.

```ceiba
$ indexes books
by_title ["title"] unique
$ drop-index books by_title
OK
```

**Maintenance.** Check the database, write the WAL into the file, and show the
buffer pool counters.

### `verify`

```text
verify
```

Checks the catalog, every model tree and the page accounting: every page of the
file is in a tree or on the free list. Prints
`OK height=H entries=N node_pages=N overflow_pages=N`, the totals over the
catalog and the model trees. Runs inside a transaction too.

### `checkpoint`

```text
checkpoint
```

Writes every logged operation into the database file and empties the WAL.
Prints `OK wal_bytes=X->Y`: the size of the WAL in bytes before and after. After
is only the WAL header.

Refused after `begin`:
`Pager error: Cannot checkpoint inside an atomic operation`. On a server, it
reports that it is busy while a reader holds an older snapshot.

### `stats`

```text
stats
```

Prints the buffer pool counters since the database was opened:
`OK hits=N misses=N evictions=N write_backs=N`. Runs inside a transaction too.

**Transactions.** A transaction groups commands until `commit` or `abort`. The
rules are in [Transactions](operations.md#transactions). After `begin`,
`checkpoint`, `begin` and `begin-read` are refused. Every other command runs,
including `create-model`, `drop-model`, `create-index` and `drop-index`, and
their changes wait for `commit`.

### `begin`

```text
begin
```

Starts a transaction. Prints `OK`.

Errors when one is open: `Catalog error: A transaction is already in progress`
in the REPL, `Server error: A transaction is already in progress` in the
client.

### `begin-read`

```text
begin-read
```

Starts a read-only transaction that sees one snapshot, until `commit` or
`abort`. Prints `OK`. This command is for `ceiba-client` only. In `ceiba-repl`
it prints `InputError: begin-read is only available in ceiba-client` and goes
on.

In the client, a write inside it fails with
`Server error: the transaction is read-only`. Starting it while another
transaction is open fails with `Server error: a transaction is already open`.

```ceiba
$ begin-read
InputError: begin-read is only available in ceiba-client
```

### `commit`

```text
commit
```

Commits the open transaction as one durable operation. Prints `OK`.

With no open transaction it fails with `Catalog error: No transaction in
progress` in the REPL, or `Server error: no transaction is open` in the client.

### `abort`

```text
abort
```

Discards the open transaction and every change made in it. Prints `OK`.

With no open transaction it fails the same way as `commit`.

```ceiba
$ begin
OK
$ insert books {"title": "Persuasion", "year": 1817}
<uuid>
$ checkpoint
Pager error: Cannot checkpoint inside an atomic operation
$ abort
OK
$ commit
Catalog error: No transaction in progress
$ count books
1
```

### `exit`

```text
exit
```

Quits. It prints nothing, unless a transaction is open: then it prints
`transaction aborted` first. The same happens at the end of input.

```ceiba
$ begin
OK
$ exit
transaction aborted
```

## ceiba-server

```text
ceiba-server [OPTIONS]
```

| Option | Default | Meaning |
|--------|---------|---------|
| `--db <path>` | `ceiba.db` | Database file. Created when it does not exist. |
| `--listen <addr>` | `127.0.0.1:7878` | Address to listen on. There is no authentication or TLS; see [the operations guide](operations.md#warning). |
| `--max-connections <n>` | `128` | Connections served at once. One more gets `TooManyConnections`. |
| `--recreate-wal` | off | Makes a new empty WAL for a database that lost it, then starts. Fails if the WAL exists. See [the operations guide](operations.md#when-the-wal-is-lost). |
| `-h, --help` | | Prints the help and exits. |
| `-V, --version` | | Prints the version and exits. |

## ceiba-client

```text
ceiba-client [OPTIONS]
```

| Option | Default | Meaning |
|--------|---------|---------|
| `--connect <addr>` | `127.0.0.1:7878` | Address of the server. |
| `-h, --help` | | Prints the help and exits. |
| `-V, --version` | | Prints the version and exits. |

The client takes the same commands as the REPL and prints the same output, with
these differences:

- `begin-read` exists only in the client.
- A server error prints as `Server error: <message>`, not with the prefix of the
  layer that failed. The wording can differ too: `no transaction is open` where
  the REPL says `No transaction in progress`.
- The hint `the transaction is doomed: run abort` follows only the error
  `TransactionAborted`.
- When the connection is lost or the server shuts down, the client prints an
  error on stderr and exits with status 1. If it cannot connect at start, it
  prints `Error: cannot connect to <addr>` on stderr and exits with status 1.

## ceiba-repl

```text
ceiba-repl [OPTIONS] [path]
```

| Option | Default | Meaning |
|--------|---------|---------|
| `[path]` | `repl.db` | Database file. Created when it does not exist. The REPL opens it directly, with no server. |
| `--recreate-wal` | off | Makes a new empty WAL for a database that lost it, then starts. Fails if the WAL exists. See [the operations guide](operations.md#when-the-wal-is-lost). |
| `-h, --help` | | Prints the help and exits. |
| `-V, --version` | | Prints the version and exits. |

The REPL is a test tool. The database file holds a catalog at page 1 that maps
model names to their trees. A file written before Phase 6 has no catalog and
cannot be opened: the REPL stops with `Catalog error: File written before
Phase 6: start a new file` on stderr. To use a database over the network, see
[Starting and stopping the server](operations.md#starting-and-stopping-the-server).

## Limits

| Limit | Value | Notes |
|-------|-------|-------|
| Document size | 16 MiB | The encoded size, not the JSON text. |
| Nesting depth | 100 | Objects and arrays inside each other. |
| Model name | 64 bytes | See the name rules below. |
| Indexes per model | 16 | |
| Fields per index | 8 | |
| Index key | 1,001 bytes | The encoded fields and the 16-byte `_id`, for 4 KiB pages, the default. |
| Path segments | 100 | Parts of a dotted path, such as `a.b.c`. |
| Filter clauses | 512 | Each plain value, each operator, and each filter under `$and`, `$or` or `$nor` counts 1. |
| Values in `$in` or `$nin` | 10,000 | Length of the list. |
| Projection paths | 256 | |
| Update paths | 256 | Paths of one update, all operators together. |
| Pipeline stages | 64 | |
| Sort keys | 32 | |
| Outputs in `$group` | 256 | Fields other than `_id`. |
| Memory per `$sort` or `$group` | 100 MiB | Per stage. More fails with `Stage $sort exceeded the memory limit`, or `$group`. |
| Buffer pool | 1,024 pages | 4 MiB at 4 KiB pages. |
| Automatic checkpoint | 4 MiB of WAL | A commit checkpoints when the WAL is larger than this. |

Model and index names follow the same rules. A name is 1 to 64 bytes, starts
with an ASCII letter, and then has only ASCII letters, digits, `_` or `-`. It is
case-sensitive. So a name cannot start with `_` or contain `.`.
