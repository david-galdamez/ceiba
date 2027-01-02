# Getting started

This guide takes about ten minutes. Ceiba is a document database: it stores
JSON objects, called documents. It has no login and no encryption yet, so run
it on your own machine only.

## 1. What you need

You need [rustup](https://rustup.rs). It installs the Rust version that the
project pins, the first time you build. In the project folder, run:

```bash
cargo build
```

## 2. Start the server and the client

The server serves one database file over TCP. Start it in one terminal. It
creates `books.db` the first time:

```bash
cargo run --bin ceiba-server -- --db ./books.db
```

In a second terminal, start the client:

```bash
cargo run --bin ceiba-client
```

The client prints `$ ` and waits. Below, a line with `$ ` is a command you
type (without the `$ `). The lines under it are what Ceiba prints. Type `exit`
to leave.

`ceiba-repl` opens a file directly, with no server, and takes the same
commands. The examples here are tested through it.

## 3. Create a model and insert documents

A model is a group of documents, like a table:

```ceiba
$ create-model books
OK
```

In the examples, `<uuid>` stands for an id. Yours will be different. When a
command has `<uuid>`, paste the last id that Ceiba printed.

`insert` adds a document and prints its `_id`, a unique id that Ceiba makes.
If the text after the command starts with `{`, Ceiba reads the rest of the
line as JSON, so no quotes are needed:

```ceiba
$ insert books {"title": "Dune", "author": "Frank Herbert", "year": 1965, "price": 9.5, "tags": ["sci-fi", "classic"]}
<uuid>
$ insert books {"title": "Emma", "author": "Jane Austen", "year": 1815, "price": 4.5, "tags": ["classic"]}
<uuid>
$ insert books {"title": "Neuromancer", "author": "William Gibson", "year": 1984, "price": 7.25, "tags": ["sci-fi"]}
<uuid>
```

## 4. Find documents

`scan` prints every document. Each line is the `_id`, a colon and the document.
Ceiba keeps the fields sorted by name, not in the order you typed them:

```ceiba
$ scan books
<uuid> : {"_id":{"$uuid":"<uuid>"},"author":"Frank Herbert","price":9.5,"tags":["sci-fi","classic"],"title":"Dune","year":1965}
<uuid> : {"_id":{"$uuid":"<uuid>"},"author":"Jane Austen","price":4.5,"tags":["classic"],"title":"Emma","year":1815}
<uuid> : {"_id":{"$uuid":"<uuid>"},"author":"William Gibson","price":7.25,"tags":["sci-fi"],"title":"Neuromancer","year":1984}
```

`find` prints one document by `_id`. The last id printed is Neuromancer's:

```ceiba
$ find books <uuid>
{"_id":{"$uuid":"<uuid>"},"author":"William Gibson","price":7.25,"tags":["sci-fi"],"title":"Neuromancer","year":1984}
```

`query` takes a filter, a JSON object. A plain value means "equal", or, on an
array such as `tags`, "the array has this value". The second object lists the
fields to return; `_id` always comes too:

```ceiba
$ query books {"tags": "classic"} {"title": 1, "year": 1}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Dune","year":1965}
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Emma","year":1815}
```

Words that start with `$` are operators: `$gt` means "greater than". `limit`
sets how many documents to print at most:

```ceiba
$ query books {"year": {"$gt": 1900}} {"title": 1} limit 1
<uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Dune"}
```

## 5. Update and delete

`update-one` changes the first document that matches. `$set` sets a field:

```ceiba
$ update-one books {"title": "Emma"} {"$set": {"price": 5.5}}
matched=1 modified=1
```

To delete, you need an `_id`. `query` prints it, so we use it to find Emma:

```ceiba
$ query books {"title": "Emma"} {"price": 1}
<uuid> : {"_id":{"$uuid":"<uuid>"},"price":5.5}
$ delete books <uuid>
(deleted)
$ count books
2
```

## 6. An index and `explain`

Without an index, Ceiba reads every document to answer a filter. `explain`
shows the plan:

```ceiba
$ explain books {"title": "Dune"}
CollectionScan
```

Now add a unique index on `title`. A unique index refuses two documents with
the same value. The list of paths is a JSON array, so it needs single quotes:

```ceiba
$ create-index books by_title '["title"]' unique
OK
$ explain books {"title": "Dune"}
IndexScan by_title lower >= 0x0344756e650000, upper < 0x0344756e650001
```

The values after `lower` and `upper` are the index key in hex. Ignore them.
A second "Dune" is refused:

```ceiba
$ insert books {"title": "Dune", "author": "Copy", "year": 1, "price": 1, "tags": []}
Catalog error: Duplicate key in a unique index
```

`ceiba-client` puts `Server error:` in front of the same text.

## 7. Transactions

A transaction groups changes. `commit` keeps them all, and `abort` drops them
all. Here two changes are committed together:

```ceiba
$ begin
OK
$ insert books {"title": "The Left Hand of Darkness", "author": "Ursula K. Le Guin", "year": 1969, "price": 8, "tags": ["sci-fi"]}
<uuid>
$ update-one books {"title": "Neuromancer"} {"$set": {"price": 8}}
matched=1 modified=1
$ commit
OK
$ count books
3
```

Here the new book is aborted, so it never appears:

```ceiba
$ begin
OK
$ insert books {"title": "Temp", "author": "Nobody", "year": 2000, "price": 1, "tags": []}
<uuid>
$ abort
OK
$ count books
3
```

## 8. Stop and start again

In the server terminal, press Ctrl-C. Nothing is lost: each change was already
on disk when Ceiba printed its result. The client stops too the next time you
use it, because its server is gone. Start both again, the server with the same
`--db` path:

```bash
cargo run --bin ceiba-server -- --db ./books.db   # first terminal
cargo run --bin ceiba-client                      # second terminal
```

In the client, `count books` still prints `3`.

A database is two files: `books.db` and `books.db-wal`. The `-wal` file holds
changes not yet in `books.db`. Keep both together. Without the `-wal` file,
Ceiba refuses to open `books.db`. Only `--recreate-wal` opens it anyway, and
that drops the changes that were only in the lost file.

## 9. Where to go next

- The [data and queries guide](data-and-queries.md): document types, queries,
  updates, validation, indexes and aggregation.
- The [reference](reference.md): every command, option and limit.
- The [operations guide](operations.md): the two files, durability,
  transactions, timeouts and the server.
- The [Rust library guide](rust-library.md), to use Ceiba from your program.
- The [wire protocol guide](wire-protocol.md), for a client in another language.
- The [pager file guide](inspect-pager-file.md), for the bytes of the files.
