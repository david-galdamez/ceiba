# Using Ceiba from Rust

Ceiba is a library as well as a server. Your program can use it in two ways:

- **Embedded.** `Database` opens a file in your own process.
- **Over the network.** `Client` talks to a running `ceiba-server`.

The crate is not published, so depend on it by path. The examples also use
`tempfile` for a throwaway folder and `tokio` to run a server.

```toml
[dependencies]
ceiba = { path = "../ceiba" } # your copy of the repository
tempfile = "3"
tokio = { version = "1", features = ["rt-multi-thread"] }
```

Ceiba uses edition 2024. The project is built and tested with the Rust version
in `rust-toolchain.toml`. The API can change at any time. Ceiba is not
production-ready.

Each Rust example below is a whole program body, and `cargo test` runs it. The
last line, when it starts with `#`, only gives `?` its error type.

## Open or create a database

`Database::create` makes a new file. It fails if the file or its `-wal` exists.
`Database::open` opens an existing one, and replays the WAL if needed.
`PagerOptions` sets the page size of a new file. The default is 4 KiB.

```rust
use ceiba::catalog::Database;
use ceiba::storage::pager::disk::PagerOptions;

let dir = tempfile::tempdir()?; // removed when `dir` is dropped
let path = dir.path().join("app.db");

let mut db = Database::create(&path, PagerOptions::default())?;
db.create_model("books", None)?;
drop(db); // closes the file

let db = Database::open(&path)?;
let mut names = Vec::new();
db.models(|name, _| {
    names.push(name.as_str().to_owned());
    Ok(())
})?;
assert_eq!(names, ["books"]);
# Ok::<(), Box<dyn std::error::Error>>(())
```

Only one `Database` can have a file open at a time, in this process or another.
Dropping it runs a checkpoint if it can, and ignores its error. A database is
two files; see [the two files](operations.md#the-two-files).

## Build a document

A document is a binary object in a buffer you own. `DocumentBuilder` writes
it, and `DocumentRef` reads it without copying. A stored document needs a uuid
`_id`, which you make with `Uuid::now_v7`.

```rust
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid, Value, json};

let id = Uuid::now_v7()?;
let mut bytes = Vec::new();
let mut builder = DocumentBuilder::new(&mut bytes);
builder.key("_id")?;
builder.uuid(id)?;
builder.key("title")?;
builder.string("Dune")?;
// JSON text can add more fields to the same object.
json::parse_into(r#"{"author": {"name": "Herbert"}}"#, &mut builder)?;
builder.finish()?;

let doc = DocumentRef::parse(&bytes)?; // checks every byte once
assert_eq!(doc.id(), Some(id));
// The strings borrow from `bytes`.
let title = doc.root().get("title");
assert!(matches!(title, Some(Value::String("Dune"))));
let name = doc.root().get_path("author.name");
assert!(matches!(name, Some(Value::String("Herbert"))));
println!("{doc}"); // prints JSON
# Ok::<(), Box<dyn std::error::Error>>(())
```

`json::parse_into` reads plain JSON. For the `{"$uuid": ...}` forms and the
other [types](data-and-queries.md#document-types), use `json::parse_into_mode`.

## Models, insert, find, replace, delete

A model is a named group of documents. `create_model` takes an optional
[schema](data-and-queries.md#validation) as JSON text. Each write is its own
commit, unless a [transaction](#transactions) is open.

```rust
use ceiba::catalog::Database;
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid, json};
use ceiba::storage::pager::disk::PagerOptions;

fn book(id: Uuid, fields: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut bytes = Vec::new();
    let mut builder = DocumentBuilder::new(&mut bytes);
    builder.key("_id")?;
    builder.uuid(id)?;
    json::parse_into(fields, &mut builder)?;
    builder.finish()?;
    Ok(bytes)
}

let dir = tempfile::tempdir()?;
let path = dir.path().join("app.db");
let mut db = Database::create(&path, PagerOptions::default())?;
db.create_model("books", Some(r#"{"type":"object","required":["title"]}"#))?;

let id = Uuid::now_v7()?;
db.insert("books", id, &book(id, r#"{"title": "Emma"}"#)?)?;
db.replace("books", id, &book(id, r#"{"title": "Dune"}"#)?)?;

let mut out = Vec::new(); // reuse this buffer between calls
assert!(db.find("books", id, &mut out)?);
assert_eq!(DocumentRef::parse(&out)?.id(), Some(id));

assert!(db.delete("books", id)?);
assert!(!db.find("books", id, &mut out)?);
# Ok::<(), Box<dyn std::error::Error>>(())
```

`Database` also has `drop_model`, `create_index`, `drop_index` and `indexes`.

## Queries

A filter, a projection and an update are documents too. `query::parse_json`
writes one into your buffer, and `Filter`, `Projection` and `Update` check it
and borrow it. Their grammar is in
[data and queries](data-and-queries.md#queries).

`exec::find` calls your function for each match. Return
`ControlFlow::Break(())` to stop.

```rust
use std::ops::ControlFlow;

use ceiba::catalog::Database;
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid, Value, json};
use ceiba::query::exec::{self, FindOptions};
use ceiba::query::filter::Filter;
use ceiba::query::update::Update;
use ceiba::query::{self, Pipeline};
use ceiba::storage::pager::disk::PagerOptions;

let dir = tempfile::tempdir()?;
let path = dir.path().join("app.db");
let mut db = Database::create(&path, PagerOptions::default())?;
db.create_model("books", None)?;
for json_text in [
    r#"{"title": "Dune", "year": 1965}"#,
    r#"{"title": "Emma", "year": 1815}"#,
] {
    let id = Uuid::now_v7()?;
    let mut bytes = Vec::new();
    let mut builder = DocumentBuilder::new(&mut bytes);
    builder.key("_id")?;
    builder.uuid(id)?;
    json::parse_into(json_text, &mut builder)?;
    builder.finish()?;
    db.insert("books", id, &bytes)?;
}

let mut filter_bytes = Vec::new();
query::parse_json(r#"{"year": {"$gt": 1900}}"#, &mut filter_bytes)?;
let filter = Filter::new(DocumentRef::parse(&filter_bytes)?.root())?;

let options = FindOptions {
    limit: Some(10),
    ..FindOptions::default()
};
let found = exec::find(&db, "books", &filter, options, |doc| {
    let title = doc.root().get("title");
    assert!(matches!(title, Some(Value::String("Dune"))));
    Ok(ControlFlow::Continue(()))
})?;
assert_eq!(found, 1);
assert_eq!(exec::count(&db, "books", &filter)?, 1);

let mut update_bytes = Vec::new();
query::parse_json(r#"{"$inc": {"year": 1}}"#, &mut update_bytes)?;
let update = Update::new(DocumentRef::parse(&update_bytes)?.root())?;
let result = exec::update_many(&mut db, "books", &filter, &update)?;
assert_eq!((result.matched, result.modified), (1, 1));

// An aggregation pipeline is a JSON array, stored under `pipeline`.
let mut bytes = Vec::new();
let stages = r#"[{"$sort": {"year": 1}}, {"$limit": 1}]"#;
query::parse_pipeline(stages, &mut bytes)?;
let root = DocumentRef::parse(&bytes)?.root();
let Some(Value::Array(stages)) = root.get("pipeline") else {
    return Err("no pipeline".into());
};
let pipeline = Pipeline::new(stages)?;
query::aggregate(&db, "books", &pipeline, |doc| {
    let title = doc.root().get("title");
    assert!(matches!(title, Some(Value::String("Emma"))));
    Ok(ControlFlow::Continue(()))
})?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

`exec` also has `update_one`, `delete_many` and `explain`. A document passed to
your function is valid only during that call, so copy what you want to keep.

## Transactions

`transaction` runs a closure. It commits on `Ok` and aborts on `Err`. The
`begin`, `commit`, `abort` and `in_transaction` methods do the same by hand.

```rust
use ceiba::catalog::{CatalogError, Database};
use ceiba::document::{DocumentBuilder, Uuid};
use ceiba::storage::pager::disk::PagerOptions;

let dir = tempfile::tempdir()?;
let path = dir.path().join("app.db");
let mut db = Database::create(&path, PagerOptions::default())?;
db.create_model("books", None)?;

let id = Uuid::now_v7()?;
let mut doc = Vec::new();
let mut builder = DocumentBuilder::new(&mut doc);
builder.key("_id")?;
builder.uuid(id)?;
builder.finish()?;

// The second insert fails, so the first one is undone too.
let result = db.transaction(|db| -> Result<(), CatalogError> {
    db.insert("books", id, &doc)?;
    db.insert("books", id, &doc)
});
assert!(matches!(result, Err(CatalogError::DuplicateId)));
assert!(!db.find("books", id, &mut Vec::new())?);

db.begin()?;
db.insert("books", id, &doc)?;
assert!(db.in_transaction());
// Both are refused inside a transaction.
assert!(db.engine_mut().sync().is_err());
assert!(db.engine_mut().pager_mut().set_pool_capacity(64).is_err());
db.commit()?; // or db.abort()?
assert!(db.find("books", id, &mut Vec::new())?);
# Ok::<(), Box<dyn std::error::Error>>(())
```

A statement that fails after it has written a page *dooms* the transaction:
only `abort` ends it cleanly. See
[failed statements](operations.md#failed-statements).

`sync` checkpoints the WAL. If an old snapshot blocks that, it does nothing
and returns `Ok`. `set_pool_capacity` sets how many pages the buffer pool
keeps. Both are on the engine under the database, reached with `engine_mut`.

## Snapshots

`Database` has one writer: writes take `&mut self`. To read on another thread
while it writes, take a `ReadHandle` with `read_handle`. Its `snapshot` method
returns a `DbSnapshot`: the database as of the last commit. It never sees later
commits or an open transaction. The query functions that only read accept a
`&Database` or a `&DbSnapshot` (the `ReadSource` trait).

```rust
use ceiba::catalog::Database;
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid};
use ceiba::query::filter::Filter;
use ceiba::query::{self, exec};
use ceiba::storage::pager::disk::PagerOptions;

let dir = tempfile::tempdir()?;
let path = dir.path().join("app.db");
let mut db = Database::create(&path, PagerOptions::default())?;
db.create_model("books", None)?;
let mut all = Vec::new();
query::parse_json("{}", &mut all)?;
let all = Filter::new(DocumentRef::parse(&all)?.root())?;

let reader = db.read_handle(); // does not borrow `db`
let old = reader.snapshot()?;

std::thread::scope(|scope| {
    let counting = scope.spawn(|| exec::count(&old, "books", &all));

    let id = Uuid::now_v7()?;
    let mut doc = Vec::new();
    let mut builder = DocumentBuilder::new(&mut doc);
    builder.key("_id")?;
    builder.uuid(id)?;
    builder.finish()?;
    db.insert("books", id, &doc)?; // the reader does not block this

    let seen = counting.join().map_err(|_| "the reader panicked")??;
    assert_eq!(seen, 0);
    Ok::<(), Box<dyn std::error::Error>>(())
})?;

assert_eq!(exec::count(&old, "books", &all)?, 0);
assert_eq!(exec::count(&reader.snapshot()?, "books", &all)?, 1);
# Ok::<(), Box<dyn std::error::Error>>(())
```

The library has **no snapshot age limit**; only the server has one. A snapshot
that is older than the last commit blocks checkpoints, so the WAL keeps
growing. Drop snapshots early. A `ReadHandle` or a snapshot also keeps the file
open and locked after the `Database` is dropped.

## The client

`Client` is blocking and needs no async runtime. The server is async, so this
example uses `tokio` to run one in the same process, on a free port. Normally
you connect to a `ceiba-server`.

```rust
use std::net::SocketAddr;

use ceiba::catalog::Database;
use ceiba::client::{Client, ClientConfig, ClientError};
use ceiba::document::{DocumentBuilder, DocumentRef, Uuid};
use ceiba::protocol::{ErrorCode, FindRequest};
use ceiba::query;
use ceiba::server::{Server, ServerConfig};
use ceiba::storage::pager::disk::PagerOptions;

let dir = tempfile::tempdir()?;
let db = Database::create(&dir.path().join("app.db"), PagerOptions::default())?;
let runtime = tokio::runtime::Runtime::new()?;
let config = ServerConfig::new(SocketAddr::from(([127, 0, 0, 1], 0)));
let server = runtime.block_on(Server::start(config, db))?;

let mut client = Client::connect(server.addr(), &ClientConfig::default())?;
client.create_model("books", None)?;

let mut bytes = Vec::new();
let mut builder = DocumentBuilder::new(&mut bytes);
builder.key("_id")?;
builder.uuid(Uuid::now_v7()?)?; // the client makes the `_id`
builder.finish()?;
let doc = DocumentRef::parse(&bytes)?;
client.insert("books", &doc)?;

let mut filter = Vec::new();
query::parse_json("{}", &mut filter)?;
let mut cursor = client.find(&FindRequest {
    model: "books",
    filter: DocumentRef::parse(&filter)?,
    projection: None,
    skip: 0,
    limit: None,
    reverse: false,
})?;
let mut count = 0;
while let Some(found) = cursor.next_document()? {
    assert_eq!(found.id(), doc.id());
    count += 1;
}
assert_eq!(count, 1);
drop(cursor);

match client.insert("books", &doc) {
    Err(ClientError::Server { error_code, .. }) => {
        assert_eq!(error_code, Some(ErrorCode::DuplicateId));
    }
    other => return Err(format!("unexpected: {other:?}").into()),
}
client.ping()?; // a server error leaves the connection usable

drop(client);
runtime.block_on(server.shutdown())?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

Things to know:

- Read a cursor to its end. Dropping it early closes the connection. To get
  fewer documents, set `limit`.
- `begin`, `commit` and `abort` control a transaction, and `begin_read` starts
  a [read-only one](operations.md#snapshot-reads).
- `ClientConfig` sets the connect, read and write timeouts.
- A `Server` error has a `retryable` flag. It is set for a lock timeout, an
  expired snapshot and a busy checkpoint. See
  [timeouts](operations.md#timeouts).
- A socket or timeout error, or a bad reply, breaks the connection: connect
  again. After a timeout you do not know if a write happened.

## Errors

Every error is an enum, so you can match on it. Each one also implements
`std::error::Error`.

| From | Type | Notes |
|------|------|-------|
| `Database` | `catalog::CatalogError` | Wraps the lower layers |
| `query` | `query::QueryError` | `Catalog` holds a `CatalogError` |
| `document` | `document::DocumentError` | Bad bytes or bad JSON |
| `Client` | `client::ClientError` | `Server` holds the server's code |
| `Server` | `server::ServerError` | From `shutdown` only |

`Server::start` returns an `std::io::Error`. A failed commit can *poison* the
database: later calls fail, so drop it and open it again.

## Which modules to use

Build on these:

- `catalog`, `document` and `query` for an embedded database.
- `client` to call a server, and `server` to run one.
- `protocol` for the request types, error codes and for writing drivers. The
  wire format is in the [wire protocol guide](wire-protocol.md).

Treat `storage`, `index` and `cli` as internal: they are public, but they are
not meant as an API. The exceptions are the items that the modules above make
you name:

- `storage::pager::disk::PagerOptions`, to create a database.
- `storage::pager::snapshot::{ReadHandle, DbSnapshot}`, for snapshots.
- `storage::engine::Direction`, for `FindOptions::direction`.
- `engine_mut`, only for `sync` and `set_pool_capacity`. Do not write to model
  trees through it: that skips validation and indexes.
