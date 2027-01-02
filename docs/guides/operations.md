# Operations

This guide covers the files of a database, durability and recovery,
checkpoints, transactions, timeouts, the server, and what to do when the WAL
is lost. Command syntax, options and limits are in the
[reference](reference.md). The output shown here is real, with paths shortened
and every id written as `<uuid>`.

## Warning

Ceiba is not production-ready. The server has no authentication and no TLS.
Anyone who can reach its port can read, write and drop data. It listens on
`127.0.0.1` by default. If you give it another address, the server logs a
warning. Run it on your own machine, or on a network you trust. Security and
backups come in Phase 15.

## The two files

A database is two files in one folder:

- `app.db`, the database file. It holds the catalog, the models, the indexes
  and the documents.
- `app.db-wal`, the write-ahead log (WAL). It holds committed changes that are
  not yet in the database file.

Keep the two files together. Deleting the WAL loses the commits in it that were
not yet checkpointed. Copy both files only while the database is closed. Ceiba
has no online backup yet.

When Ceiba opens a database:

- A database without its WAL is refused. Restore the WAL, or see
  [When the WAL is lost](#when-the-wal-is-lost).
- A WAL without its database is refused. Ceiba does not start a new database
  next to an old WAL.
- An old WAL next to a newer database is not detected. The header does not
  record the last checkpoint. Never put back a WAL that is older than its
  database.

### The file lock

Only one process can open a database at a time. A second process fails with
`database is in use by another process: app.db`.

- On Linux and macOS the lock is advisory. A program that does not take the
  lock can still read and change the file.
- On Windows the lock is mandatory. Other programs, backup tools included,
  cannot read the file while Ceiba has it open.

## Durability and recovery

When a command prints `OK` for a change, the change is in the WAL and flushed to
disk. Outside a transaction, each command is one change. A transaction is
durable when its `commit` prints `OK`.

Ceiba never writes an uncommitted change to the database file. A transaction
that is open when the process stops is lost.

After a kill (`kill -9`) or a crash, the next open replays the WAL, and the
committed changes come back. The REPL prints a line when it replays records:

```text
recovered 3 operations (5 pages) from app.db-wal
```

An operation is one WAL record. The line appears only when something is
replayed, so a clean exit prints nothing. The server prints nothing when it
recovers.

## Checkpoints

A checkpoint copies committed pages from the WAL into the database file, syncs
the file, and empties the WAL. If a checkpoint stops halfway, nothing is lost:
the WAL still holds the changes.

A checkpoint runs when you run `checkpoint` (it prints the WAL size before and
after, in bytes; the size after is 32, the WAL header), after a commit when the
WAL is larger than 4 MiB, and when the database closes. A clean REPL `exit`
checkpoints, and so does the last step of a server stop.

A checkpoint is refused or skipped in two cases:

- Inside a transaction, `checkpoint` is refused: `Cannot checkpoint inside an
  atomic operation`. Send `commit` or `abort` first.
- While a server reader holds a snapshot older than the last commit,
  `checkpoint` is busy: `Checkpoint busy: a reader snapshot still needs the
  WAL`. The automatic checkpoints skip silently and run at a later commit or at
  close.

Skipping a checkpoint is safe. The WAL keeps every commit, and the next open
replays it.

## Checking a database

`verify` checks the whole file: the catalog, every model and index tree, and
the free list. It checks that each page is in exactly one tree or on the free
list. It prints one line when all checks pass, and an error when one fails.

```ceiba
$ create-model log
OK
$ insert log {"event":"start"}
<uuid>
$ verify
OK height=1 entries=2 node_pages=2 overflow_pages=0
```

- `height` is the number of levels of the tallest tree, root and leaves
  included.
- `entries` is the number of cells in the leaves of all the trees, catalog and
  indexes included. Here one cell is the catalog entry of `log`, and one is its
  document. A model with one index counts each document twice.
- `node_pages` counts leaf and internal pages. `overflow_pages` counts the pages
  that hold the rest of a large value.

`stats` prints the buffer pool counters since the database was opened:

```text
OK hits=5 misses=0 evictions=0 write_backs=2
```

- `hits` counts reads that found the page in memory. `misses` counts reads that
  loaded it from disk.
- `evictions` counts pages dropped from memory to make room.
- `write_backs` counts pages that checkpoints copied from the WAL into the file.
  An eviction never writes, because pages in memory are always clean. A new
  database already shows 2, because creating the file writes two pages this
  way.

The counters start again at zero each time the database opens. `verify` and
`stats` also run inside a transaction.

## Transactions

A transaction groups commands into one unit. `begin` starts it, `commit` makes
all its changes durable at once, and `abort` drops them. Until `commit`, other
connections do not see the changes. Schema changes (`create-model`,
`drop-model`, `create-index`, `drop-index`) are part of a transaction too.

```ceiba
$ create-model books {"type":"object","required":["title"]}
OK
$ begin
OK
$ insert books {"title":"Ubik"}
<uuid>
$ insert books {"title":"Emma"}
<uuid>
$ commit
OK
$ count books
2
```

`begin` and `abort` write nothing to the WAL. `commit` writes one WAL record
that holds every page the transaction changed.

Write transactions are serializable: one writer runs at a time, under a
database-level lock. A read sees the database as it was when it started.

### Failed statements

A statement that fails before it writes a page leaves the transaction open. A
validation error is one example:

```ceiba
$ begin
OK
$ insert books {"year":1965}
Catalog error: Document does not match the schema at 'title': required field is missing
$ insert books {"title":"Dune","year":1965}
<uuid>
$ abort
OK
$ count books
2
```

A statement that fails after it has written a page dooms the transaction. Then
reads, writes and `commit` fail with `Transaction aborted by a failed
statement`. Only `abort` ends the transaction cleanly. `commit` also fails, and
it ends the transaction as an abort.

One way to doom a transaction is to replace a document that does not exist, in
a model with no index. The write happens before the check:

```ceiba
$ create-model notes
OK
$ begin
OK
$ replace notes 00000000-0000-0000-0000-000000000000 {"text":"hi"}
Catalog error: Document not found
$ count notes
Query error: Pager error: Transaction aborted by a failed statement
the transaction is doomed: run `abort`
$ abort
OK
$ count notes
0
```

The same `replace` in a model with an index does not doom the transaction. A
duplicate key in a unique index does.

There are no savepoints. To undo part of a transaction, abort it and run the
commands again.

### Abort, size and exit

`abort` drops every change of the open transaction and prints `OK`. If the REPL
exits with a transaction open, it prints `transaction aborted` and drops the
changes. In Rust, dropping the database also aborts it, before the final
checkpoint.

The changes stay in memory until `commit`, so a very large transaction needs
that much memory. A commit is one WAL record with a 32-bit length, so one commit
holds at most about 4 GiB.

### Over the wire

- `begin` holds the database lock for its connection until `commit` or `abort`.
- Writes, DDL, `begin` and `checkpoint` from other connections wait up to 5 s
  for the lock. Then they fail with `timed out waiting for the database lock`.
  That error is retryable.
- Reads from other connections do not wait. They see the last commit. The
  connection that holds the transaction sees its own writes.
- An idle transaction is aborted after 30 s, and closing the connection aborts
  it. See [Timeouts](#timeouts).
- A second `begin` fails with `A transaction is already in progress`. `commit`
  or `abort` with no transaction open fails with `no transaction is open`.

## Timeouts

The server's times are fixed in `ServerConfig::new`, in
`src/server/config.rs`. Only `--max-connections` has a command-line option. The
other times change only in the source code.

| What | Time | What the client sees |
|------|------|----------------------|
| Handshake (`Hello` and its reply) | 10 s | The connection closes. No error message. |
| Rest of a frame, after its header | 30 s | The connection closes. |
| Frame header, while a transaction is open | 30 s | The connection closes. The transaction is aborted. |
| Writing a reply | 30 s | The connection closes. |
| Lock wait (writes, DDL, `begin`, `checkpoint`) | 5 s | `timed out waiting for the database lock`. Retryable. |
| Idle transaction, or idle read-only transaction | 30 s | Aborted, and the lock or snapshot is released. The next request fails with `the transaction timed out and was aborted: send Abort`. |
| Age of a snapshot | 60 s | See [Snapshot reads](#snapshot-reads). Retryable. |
| Connections still running at shutdown | 10 s | They are closed. |
| Final checkpoint waiting for a reader | 5 s | Not seen by clients. |

A connection with no transaction has no idle timeout. It keeps its slot until
the client disconnects. Each connection takes one of the `--max-connections`
slots, 128 by default. When all the slots are taken, a new client fails with
`server error 107: too many connections`.

The [wire protocol guide](wire-protocol.md) repeats the times that a driver
needs.

## Snapshot reads

`begin-read` is a `ceiba-client` command. It keeps one snapshot: the database as
it was when the transaction started. Commits by other connections stay hidden
until `commit` or `abort`. Inside it, a write fails with `the transaction is
read-only`. A `begin` or a second `begin-read` fails with `a transaction is
already open`.

### Age limit

A snapshot may live 60 s after it is taken. The first request after that fails
with `the snapshot of the read-only transaction is too old: send Abort`. Later
requests fail with `the transaction timed out and was aborted: send Abort`,
until you send `abort`. The 30 s idle timeout applies too, so a client that
keeps a snapshot past 60 s must send a request at least every 30 s.

A read outside a transaction takes its own snapshot. It fails only when that
one command runs longer than 60 s, with `the snapshot of this read outlived the
maximum snapshot age`. That error is retryable.

Keep read-only transactions short. An old snapshot blocks checkpoints.

## Starting and stopping the server

### Logging

`ceiba-server` logs with `tracing` to standard output. `RUST_LOG` sets the
level, and the default is `info`. For example,
`RUST_LOG=debug cargo run --bin ceiba-server -- --db ./app.db`. The client and
the REPL log nothing.

### Stopping

On Linux and macOS, Ctrl-C (SIGINT) and SIGTERM stop the server. On Windows,
Ctrl-C, Ctrl-Break, closing the console, and a system shutdown stop it. See
[Platforms](#platforms).

A stop runs in this order:

1. The server stops accepting connections.
2. Each connection finishes its running request. An idle connection is told
   `the server is shutting down` and closed, and its open transaction is
   aborted. An idle client shows the message only when you send its next
   command.
3. After 10 s, the connections still running are aborted.
4. The server takes the lock, aborts any transaction still open, and
   checkpoints the WAL. If a reader still holds a snapshot after 5 s, the
   checkpoint is skipped. Then the file is closed and the lock is released.

A clean stop ends the log with `stopped report=ShutdownReport { ...,
checkpointed: true, ... }`.

### What can be skipped

- The final checkpoint, when a reader still holds a snapshot after 5 s. The
  report then says `checkpointed: false`.
- The final checkpoint, after a fatal error: a statement panicked, or a commit
  or a checkpoint failed while it wrote to disk. The state in memory is then not
  trusted, and the server stops itself.

In both cases the WAL keeps every commit, and the next open replays it. Open
transactions are aborted, never committed. On Windows, a console close or a
system shutdown ends the process within a few seconds. The final checkpoint may
not run then either, and the next open replays the WAL.

## When the WAL is lost

Use this only when `app.db-wal` is gone and you cannot restore it.
`--recreate-wal` makes an empty WAL and opens the database. Every commit that
was only in the lost WAL is gone. It is a last resort, not a repair. It fails if
the WAL exists, or if the database does not exist. The server
(`ceiba-server --recreate-wal`) works the same way.

### Procedure

Run these steps in a shell at the root of the repository. They use a throwaway
database in a temporary folder. The REPL prints `$ ` before each line it reads.
That prompt is left out below, and ids are shortened to `<uuid>`.

1. Build the REPL, and make a temporary folder:

   ```bash
   cargo build --bin ceiba-repl
   REPL="$PWD/target/debug/ceiba-repl"
   DIR="$(mktemp -d)"
   cd "$DIR"
   ```

2. Start the REPL on a named pipe, so that you can send it commands. Create a
   model, insert a document, and checkpoint:

   ```bash
   mkfifo cmds
   "$REPL" app.db < cmds > out.txt 2>&1 &
   REPL_PID=$!
   exec 3> cmds
   echo 'create-model books' >&3
   echo 'insert books {"title":"Ubik"}' >&3
   echo 'checkpoint' >&3
   ```

3. Insert a second document, without a checkpoint. Then kill the REPL with
   `-9`:

   ```bash
   echo 'insert books {"title":"Emma"}' >&3
   sleep 1
   kill -9 "$REPL_PID"
   exec 3>&-
   cat out.txt
   ```

   Output:

   ```text
   OK
   <uuid>
   OK wal_bytes=16480->32
   <uuid>
   ```

4. Remove the WAL, and try to open the database. Ceiba refuses:

   ```bash
   rm app.db-wal
   "$REPL" app.db </dev/null
   ```

   Output:

   ```text
   Error: cannot open app.db: The write-ahead log app.db-wal is missing: committed changes may be lost. Restore that file, or start with --recreate-wal to open without it, which accepts losing the commits that were only in the WAL
   ```

5. Run `--recreate-wal`. It makes an empty WAL and opens the database:

   ```bash
   "$REPL" --recreate-wal app.db </dev/null
   ```

   Output:

   ```text
   warning: made a new empty WAL at app.db-wal: commits may be lost, run `verify` to check the database
   ```

6. Run `verify`, and look at the documents. The second document was only in the
   lost WAL, so it is gone:

   ```bash
   printf 'verify\ncount books\nscan books\nexit\n' | "$REPL" app.db
   ```

   Output:

   ```text
   OK height=1 entries=2 node_pages=2 overflow_pages=0
   1
   <uuid> : {"_id":{"$uuid":"<uuid>"},"title":"Ubik"}
   ```

### If it refuses

`--recreate-wal` checks the database file first. If the file is damaged, it
refuses and changes nothing. For example, a database file of the wrong size:

```bash
rm -f app.db-wal
truncate -s 8192 app.db
"$REPL" --recreate-wal app.db </dev/null
```

Output:

```text
Error: Pager error: File size mismatch, expected: 12288 - actual: 8192

Caused by:
    File size mismatch, expected: 12288 - actual: 8192
```

A damaged page 0 gives `Corrupted error, page_id: 0` instead. Both can happen
when the WAL was lost in the middle of a checkpoint. Ceiba's tools cannot open
such a file: restore it from a copy.

A WAL lost in the middle of a checkpoint can also leave old and new pages mixed
in a file that does open. That is why you must run `verify` after
`--recreate-wal`.

When you are done, remove the temporary folder:

```bash
cd - && rm -r "$DIR"
```

### If it is interrupted

If `--recreate-wal` stops after it makes the WAL, the WAL may be incomplete. The
next run then fails with `app.db-wal already exists`. Delete the WAL, and run
`--recreate-wal` again.

## Platforms

Ceiba runs on Linux, macOS and Windows. CI runs the format check, clippy and all
tests on Linux and macOS for every push. On Windows it runs them only for pull
requests to `main`, because that is slow.

| Platform | Flush of a commit | Directory sync on a new WAL | Lock |
|----------|-------------------|-----------------------------|------|
| Linux | `fsync` and `fdatasync` | Yes | Advisory |
| macOS | `F_FULLFSYNC` | Yes | Advisory |
| Windows | `FlushFileBuffers` | No | Mandatory |

Durability after a power cut is not proven on Windows. No test cuts the
power of real or virtual hardware. Ceiba does not sync the directory on
Windows, so a power cut can lose the name of a new WAL file. The next open then
fails with `The write-ahead log ... is missing`. It does not create an empty WAL
in silence. The commits in that WAL are still lost. For that case, see
[When the WAL is lost](#when-the-wal-is-lost).

## Error messages

The messages below are copied from the code. Values that change are shown in
angle brackets.

| Message | What to do |
|---------|------------|
| `Error: database is in use by another process: <path>` | Another REPL, server or `--recreate-wal` has the file open. Stop it, then try again. |
| `Error: cannot open <db>: The write-ahead log <db>-wal is missing: committed changes may be lost. ...` | Restore the WAL. If you cannot, see [When the WAL is lost](#when-the-wal-is-lost). |
| `Error: found <wal> without <db>: remove it to start a new database` | The database file is missing. Restore it. Remove the WAL only if you accept losing its commits. |
| `Error: <wal> already exists: start without --recreate-wal` | The WAL is there. Start without `--recreate-wal`. If an earlier `--recreate-wal` was stopped, delete the WAL first. |
| `Error: no database at <path>: --recreate-wal does not create one` | The path is wrong. `--recreate-wal` needs an existing database. |
| ``warning: made a new empty WAL at <wal>: commits may be lost, run `verify` to check the database`` | Not an error. Run `verify` now. The server logs the same sentence as a warning. |
| `Error: Pager error: File size mismatch, expected: <n> - actual: <m>` | The database file is cut short, or has extra bytes. Restore it from a copy. |
| `Error: Pager error: Corrupted error, page_id: 0, ...` | Page 0 of the database file is damaged. Restore the file from a copy. |
| `recovered <n> operations (<m> pages) from <wal>` | Not an error. The REPL replayed the WAL after a stop that was not clean. |
| `Error: cannot connect to <addr>` | The server is not running, or the address is wrong. The next line gives the cause. |
| `Error: cannot listen on <addr>` | Another program uses the port. The next line says `Address already in use`. Choose another `--listen` address. |
| `Error: the server is shutting down` | The server stopped. Start it again. |
| `Error: the server closed the connection` | The server stopped or crashed. Start it again. Committed changes are kept. |
| `Server error: timed out waiting for the database lock` | Another connection holds a transaction. Retry, or ask it to `commit` or `abort`. |
| `Server error: the transaction timed out and was aborted: send Abort` | The transaction was idle for 30 s. Send `abort`, then run the commands again. |
| `Server error: the snapshot of the read-only transaction is too old: send Abort` | The snapshot is older than 60 s. Send `abort`, then `begin-read` again. |
| `Server error: the transaction is read-only` | A write inside `begin-read`. Send `abort` and write in a normal transaction. |
| `Server error: a transaction is already open` | `begin` or `begin-read` while a transaction is open. Send `commit` or `abort` first. |
| `Server error: Checkpoint busy: a reader snapshot still needs the WAL` | A reader holds an old snapshot. Retry the checkpoint later. |
| `Server error: Cannot checkpoint inside an atomic operation` | A transaction is open. Send `commit` or `abort` first. |
| `Transaction aborted by a failed statement` | The transaction is doomed. Send `abort`, then run the commands again. See [Failed statements](#failed-statements). |
| `Server error: the server is stopping after a fatal error` | A statement panicked, or a write to disk failed, and the server stops. Check the disk space and the log, start it again, and run `verify`. Report the bug. |
