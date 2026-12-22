# Inspecting a pager file and its WAL with `xxd`

This guide walks through a real database file written by the pager, and its
write-ahead log, and explains every byte that matters. The layouts come from
[ADR 0003](../decisions/0003-pager-file-format.md) and
[ADR 0006](../decisions/0006-wal-and-recovery.md) (the WAL); the compaction
layout is explained further in
[ADR 0004](../decisions/0004-compaction-scratch-buffer.md). The offsets below
were checked against the code (`src/storage/pager/`), not only the ADR, and the
WAL offsets against `src/storage/wal/format.rs`.

## Run the example

```bash
cargo run --example pager_demo -- --force
```

Options: `[PATH]` (default `target/pager-demo.db`), `--page-size N` (default
512, a power of two from 512 to 65536) and `--force` (delete `PATH` and
`PATH-wal` first; the pager refuses to overwrite an existing file). The demo
also creates the WAL, `target/pager-demo.db-wal`; it is covered in
[The WAL file](#the-wal-file-db-wal).

The file has five 512-byte pages:

| Page | File offset | What it holds |
|------|-------------|---------------|
| 0    | `0x000`     | file header: `page_count` 5, `freelist_head` 4, `freelist_count` 2 |
| 1    | `0x200`     | slotted page with `apple`, `banana`; `cherry` was removed, leaving a hole |
| 2    | `0x400`     | the same page after `compact()`: no hole, `banana` moved |
| 3    | `0x600`     | free page, `next_free` = 0 (end of list) |
| 4    | `0x800`     | free page, `next_free` = 3 |

Pages 3 and 4 were allocated and then freed in the order 3, 4. The free list is
LIFO: head 4 -> 3 -> none.

Then dump the file:

```bash
xxd -a target/pager-demo.db                       # whole file
xxd -s 0x200 -l 512 target/pager-demo.db          # one page
```

`-a` collapses runs of zero lines into a single `*`. All numbers are stored
**little-endian**: the least significant byte comes first. The four bytes
`00 02 00 00` are the u32 `0x00000200` = 512, not `0x00020000`.

## The common header (every page, bytes 0-15)

| Offset | Size | Field |
|--------|------|-------|
| 0      | 4    | checksum (u32) |
| 4      | 1    | page type: 1 = file header, 2 = free, 3 = slotted, 4 = B+Tree leaf, 5 = internal, 6 = overflow |
| 5      | 3    | reserved, 0 |
| 8      | 8    | page LSN (u64): LSN of the WAL operation that last wrote the page (ADR 0006); 0 = written without the WAL |

The checksum is a CRC32 (IEEE) of bytes `[4, page_size)`: everything in the page
**except** the checksum field itself. The pager stamps it on every write and
checks it on every read. For page 0 below, the bytes `88 0a 43 32` are the
little-endian u32 `0x32430a88`, and the CRC32 of the other 508 bytes of page 0
is exactly that value. (The checksum of every page changes whenever its page LSN changes, because the
LSN is inside the checksummed bytes.)

## Page 0: the file header (offset `0x000`)

The file header layout is format version 2. It adds `catalog_root` at offset 44
and moves the reserved bytes to offset 48. See
[ADR 0005](../decisions/0005-btree-node-format.md) (section "File header, format
version 2").

```
00000000: 880a 4332 0100 0000 e810 0000 0000 0000  ..C2............
00000010: 5354 454e 4744 4200 0200 0000 0002 0000  STENGDB.........
00000020: 0500 0000 0400 0000 0200 0000 0000 0000  ................
00000030: 0000 0000 0000 0000 0000 0000 0000 0000  ................
*
```

| Bytes (hex)               | Offset | Field |
|---------------------------|--------|-------|
| `88 0a 43 32`             | 0      | checksum = `0x32430a88` |
| `01`                      | 4      | page type 1 = file header |
| `00 00 00`                | 5      | reserved |
| `e8 10 00 00 00 00 00 00` | 8      | page LSN = `0x10e8` = 4328 (the last operation that wrote page 0, `free_page(4)`) |
| `53 54 45 4e 47 44 42 00` | 16     | magic `STENGDB\0` |
| `02 00`                   | 24     | format version = 2 |
| `00 00`                   | 26     | reserved |
| `00 02 00 00`             | 28     | page size = `0x200` = 512 |
| `05 00 00 00`             | 32     | page count = 5 (including page 0) |
| `04 00 00 00`             | 36     | free list head = page 4 |
| `02 00 00 00`             | 40     | free list count = 2 |
| `00 00 00 00`             | 44     | catalog root = 0 (none: this demo has no catalog; a REPL file has `01 00 00 00`, see the WAL section) |
| zeros                     | 48-511 | reserved |

## Page 1: slotted page with a hole (offset `0x200`)

The words were inserted in the order `cherry`, `apple`, `banana`, each at its
sorted position, then `cherry` was removed. Cells grow backward from the end of
the page, so the physical order is the reverse of the insert order, while the
slot directory keeps the logical (sorted) order.

```
00000200: 5b13 b429 0300 0000 3c02 0000 0000 0000  [..)....<.......
00000210: 0200 0600 ef01 0000 0000 0000 0000 0000  ................
00000220: f501 0500 ef01 0600 0000 0000 0000 0000  ................
00000230: 0000 0000 0000 0000 0000 0000 0000 0000  ................
*
000003e0: 0000 0000 0000 0000 0000 0000 0000 0062  ...............b
000003f0: 616e 616e 6161 7070 6c65 0000 0000 0000  ananaapple......
```

Offsets are relative to the start of the page (add `0x200` for the file
offset).

| Bytes (hex)     | Offset | Field |
|-----------------|--------|-------|
| `5b 13 b4 29`   | 0      | checksum = `0x29b4135b` |
| `03`            | 4      | page type 3 = slotted |
| `3c 02 00 00 00 00 00 00` | 8 | page LSN = `0x23c` = 572 (the `write_page(1)` operation) |
| `02 00`         | 16     | cell count = 2 |
| `06 00`         | 18     | fragmented bytes = 6 (the dead `cherry`) |
| `ef 01 00 00`   | 20     | free_end = `0x1ef` = 495, where the cell area starts (u32) |
| `00`            | 24     | flags, reserved |
| zeros           | 25-31  | reserved |
| `f5 01` `05 00` | 32     | slot 0: offset 501, length 5 -> `apple` |
| `ef 01` `06 00` | 36     | slot 1: offset 495, length 6 -> `banana` |
| zeros           | 40-494 | free space: from `free_start` = 32 + 4 * 2 = 40 up to `free_end` |
| `banana`        | 495    | cell, file offset `0x3ef` |
| `apple`         | 501    | cell, file offset `0x3f5` |
| `00` x 6        | 506    | the hole left by `cherry`, zeroed (counted in fragmented bytes) |

The invariant `page_size - free_end == sum(len) + fragmented_bytes` holds:
`512 - 495 = 17 = 6 + 5 + 6`. Removing a cell never moves `free_end`; only
compaction reclaims the hole.

## Page 2: after compaction (offset `0x400`)

Same steps, then `compact()`. Live cells are rewritten in logical order from low
to high addresses, ending at the end of the page.

```
00000400: d265 f8b2 0300 0000 7406 0000 0000 0000  .e......t.......
00000410: 0200 0000 f501 0000 0000 0000 0000 0000  ................
00000420: f501 0500 fa01 0600 0000 0000 0000 0000  ................
00000430: 0000 0000 0000 0000 0000 0000 0000 0000  ................
*
000005f0: 0000 0000 0061 7070 6c65 6261 6e61 6e61  .....applebanana
```

| Bytes (hex)     | Offset | Field |
|-----------------|--------|-------|
| `d2 65 f8 b2`   | 0      | checksum = `0xb2f865d2` |
| `74 06 00 00 00 00 00 00` | 8 | page LSN = `0x674` = 1652 (the `write_page(2)` operation) |
| `02 00`         | 16     | cell count = 2 |
| `00 00`         | 18     | fragmented bytes = 0 |
| `f5 01 00 00`   | 20     | free_end = 501 |
| `f5 01` `05 00` | 32     | slot 0: offset 501, length 5 -> `apple` |
| `fa 01` `06 00` | 36     | slot 1: offset 506, length 6 -> `banana` |

Compare with page 1: `banana` moved from 495 to 506, `free_end` went from 495
to 501, and the hole is gone. Slot order and cell contents did not change.

## Pages 3 and 4: free pages (offsets `0x600` and `0x800`)

```
00000600: 8936 39b4 0200 0000 c80c 0000 0000 0000  .69.............
00000610: 0000 0000 0000 0000 0000 0000 0000 0000  ................
*
00000800: b234 673a 0200 0000 e810 0000 0000 0000  .4g:............
00000810: 0300 0000 0000 0000 0000 0000 0000 0000  ................
```

| Bytes (hex)   | Offset | Field |
|---------------|--------|-------|
| checksum      | 0      | `89 36 39 b4` = `0xb4393689` (page 3), `b2 34 67 3a` = `0x3a6734b2` (page 4) |
| `02`          | 4      | page type 2 = free |
| page LSN      | 8      | `c8 0c 00 00 00 00 00 00` = `0xcc8` = 3272 (page 3, `free_page(3)`); `e8 10 00 00 00 00 00 00` = `0x10e8` = 4328 (page 4, `free_page(4)`) |
| `00 00 00 00` | 16     | `next_free`: page 3 -> 0 (end of list) |
| `03 00 00 00` | 16     | `next_free`: page 4 -> 3 |
| zeros         | 20-511 | unused |

The chain starts at the file header (offset 36, head = 4): page 4 -> page 3 ->
none. A `next_free` of 0 means "none", because page 0 is never free.

## The WAL file (`<db>-wal`)

Every database has a second file, `<db>-wal`, the write-ahead log
([ADR 0006](../decisions/0006-wal-and-recovery.md)). Each operation that changes
the database (an `allocate_page`, a `write_page`, a B+Tree `put`...) is first
appended to the WAL as **one record holding full images of every page it
changed**. Only after the record is durable are the pages installed in the
buffer pool as dirty frames ([ADR 0007](../decisions/0007-buffer-pool.md)). The
database file gets them later, on eviction, at a checkpoint or at a clean exit,
so until then it does not show the committed change (with the pool capacity set
to 0 it does); the WAL holds it meanwhile. After a crash, recovery replays the
valid records ("redo only").

### The demo's WAL: a bare header

`pager_demo` ends with a checkpoint, which writes the logged pages into the
database file and empties the WAL. What is left is only the 32-byte header:

```
00000000: 5354 454e 4757 414c 0100 0000 0002 0000  STENGWAL........
00000010: 0815 0000 0000 0000 0000 0000 52e7 b3f3  ............R...
```

```bash
xxd target/pager-demo.db-wal
```

| Bytes (hex)               | Offset | Field |
|---------------------------|--------|-------|
| `53 54 45 4e 47 57 41 4c` | 0      | magic `STENGWAL` |
| `01 00`                   | 8      | version = 1 |
| `00 00`                   | 10     | reserved |
| `00 02 00 00`             | 12     | page size = `0x200` = 512 (must equal the database's) |
| `08 15 00 00 00 00 00 00` | 16     | `base_lsn` = `0x1508` = 5384: the LSN of byte 0 of this WAL |
| `00 00 00 00`             | 24     | reserved |
| `52 e7 b3 f3`             | 28     | CRC32 of bytes `[0, 28)` = `0xf3b3e752` |

The **LSN** (log sequence number) of a record is `base_lsn + its offset in the
WAL`, so it never goes below 32 (the header size), and 0 is reserved for pages
written without the WAL. A checkpoint empties the file but sets
`base_lsn` to the old `base_lsn` plus the old length, so LSNs only increase.

`base_lsn` = 5384 explains the page LSNs seen above. The demo ran these
operations, each its own record (sizes are `24 + n * (4 + 512)`; `{..}` are the
pages in the record):

| Operation       | Pages in record | Record size | LSN (= WAL offset, the demo's WAL started at `base_lsn` 0) |
|-----------------|-----------------|-------------|---------------------------|
| `allocate_page` (page 1) | {0}    | 540         | 32                        |
| `write_page(1)` | {1}             | 540         | 572 (`0x23c`, page 1's LSN) |
| `allocate_page` (page 2) | {0}    | 540         | 1112                      |
| `write_page(2)` | {2}             | 540         | 1652 (`0x674`, page 2's LSN) |
| `allocate_page` (page 3) | {0}    | 540         | 2192                      |
| `allocate_page` (page 4) | {0}    | 540         | 2732                      |
| `free_page(3)`  | {0, 3}          | 1056        | 3272 (`0xcc8`, page 3's LSN) |
| `free_page(4)`  | {0, 4}          | 1056        | 4328 (`0x10e8`, LSN of pages 0 and 4) |
| (end of records)|                 |             | 5384 = `base_lsn` after the checkpoint |

The last record ends at 4328 + 1056 = 5384, and the checkpoint set `base_lsn`
to that value.

### Record layout

| Offset | Size | Field |
|--------|------|-------|
| 0      | 4    | CRC32 of bytes `[4, total_len)` |
| 4      | 4    | `total_len` = `24 + n * (4 + page_size)` |
| 8      | 8    | `lsn` = `base_lsn` + offset of the record |
| 16     | 1    | `kind` = 1 (page images) |
| 17     | 3    | reserved |
| 20     | 4    | `n`, the number of images, at least 1 |
| 24     | n * (4 + page_size) | pairs of (`page_id` u32, image of `page_size` bytes) |

Recovery reads records from offset 32 and accepts a record only if all of these
hold, checked in this order:

1. `n` is not 0, and `total_len` equals `24 + n * (4 + page_size)`.
2. The whole record fits in the file.
3. `lsn` equals `base_lsn` + the record's offset.
4. The CRC32 matches.
5. `kind` is 1.
6. Every image has a valid page checksum, and its page LSN equals the record's `lsn`.

The first record that fails any check **ends the log**: it and everything after
it are ignored. There is no separate commit record. The CRC makes the record
atomic: a record is either whole and valid, or the operation never happened.

### Watching records with the REPL

The demo has no records left, so use the REPL (4096-byte pages). In a REPL
file the catalog is at page 1: `catalog_root` (offset 44 of the file header)
is `01 00 00 00`. The catalog maps each model name to the root page of the
model's own tree. Terminal 1:

```bash
cargo build
rm -f target/wal-demo.db target/wal-demo.db-wal
./target/debug/ceiba-repl target/wal-demo.db
```

```
$ create-model users
OK
$ insert users {"a": 1}
01a23350-cc33-7acb-b9d0-e512fcdc9e2e
```

The UUID you see will differ. Terminal 2, while the REPL is still running:

```bash
ls -l target/wal-demo.db-wal
xxd -l 32 target/wal-demo.db-wal
xxd -s 32 -l 32 target/wal-demo.db-wal
xxd -s 12356 -l 32 target/wal-demo.db-wal
```

```
-rw-r--r-- 1 ... 16480 ... target/wal-demo.db-wal
00000000: 5354 454e 4757 414c 0100 0000 0010 0000  STENGWAL........
00000010: 4020 0000 0000 0000 0000 0000 dcef 0570  @ .............p
00000020: 2dc7 3654 2430 0000 6020 0000 0000 0000  -.6T$0..` ......
00000030: 0100 0000 0300 0000 0000 0000 da27 fdfb  .............'..
00003044: b2a9 70b5 1c10 0000 8450 0000 0000 0000  ..p......P......
00003054: 0100 0000 0100 0000 0200 0000 e8ee c54b  ...............K
```

The page size at offset 12 is `00 10 00 00` = 4096. `base_lsn` is
`40 20 00 00 ...` = `0x2040` = 8256, not 0: when the REPL created the file,
the bootstrap record (pages 0 and 1, 8224 bytes) was checkpointed, so the WAL
starts after it (32 + 8224).

The first record is at WAL offset 32. Its fields are the same as in the table
above (CRC, `total_len`, `lsn`, `kind`, `n`), with these values:

| Record offset | Value | Meaning |
|---------------|-------|---------|
| 4             | `24 30 00 00` = 12324 | `total_len` = 24 + 3 * (4 + 4096) |
| 8             | `60 20 ...` = 8288    | `lsn` = 8256 + 32 |
| 20            | 3                     | `n`, three page images |
| 24, 4124, 8224 | page ids 0, 1, 2 | `create-model users`: the file header (page count), the catalog page (the new descriptor of `users`) and the new, empty model tree at page 2 |

The second record starts at WAL offset 12356 (`0x3044`). It has one image,
page 2, the leaf of the `users` tree. Its `lsn` is `0x5084` = 20612 = 8256 +
12356. That is the `insert`: one page changed, and it is the model's page, not
page 1.

The database file is not forced to follow (no-force). While the REPL runs,
page 2 of `target/wal-demo.db` is still all zeros, and the catalog page still
has the LSN of the bootstrap record:

```bash
xxd -s 0x2000 -l 16 target/wal-demo.db      # page 2: still zeros
```

Both operations are only in the WAL and in the buffer pool as dirty frames. If
the machine lost power now, recovery would replay the two records from the WAL.

To capture this yourself, the REPL must stay alive while you run `xxd` in the
second terminal, as above; `exit` checkpoints and empties the WAL.

### Checkpoint

```
$ checkpoint
OK wal_bytes=16480->32
```

`checkpoint` writes the dirty pages of the buffer pool to the database file,
fsyncs it, then writes a new WAL header and truncates the file to 32 bytes. The
records are gone, but nothing is lost: the pages are in the database file.

```bash
xxd target/wal-demo.db-wal
```

```
00000000: 5354 454e 4757 414c 0100 0000 0010 0000  STENGWAL........
00000010: a060 0000 0000 0000 0000 0000 dbf5 d8ee  .`..............
```

`base_lsn` is now `a0 60 ...` = `0x60a0` = 24736 = 8256 + 16480 (the old base
plus the old length). If a crash happens after the new header is written but
before the file is truncated, the old records are still there. They do not
replay: their LSNs are `old_base + offset`, but recovery expects
`new_base + offset`, and `old_base + offset < new_base + offset`, so the first
record fails the LSN check and ends the log.

### Crash and recovery with `kill -9`

With the REPL running on a database that has just been checkpointed (WAL of 32
bytes), insert one more document:

```
$ insert users {"b": 2}
01a23350-d3fc-78ce-88e4-a1922bb1af19
```

The WAL is now 4156 bytes: 32 + one record of 4124 (one page image, page 2).
From another terminal, kill the REPL without letting it exit:

```bash
pgrep -af '^./target/debug/ceiba-repl'           # find the process id
kill -9 <pid>
ls -l target/wal-demo.db-wal                     # still 4156 bytes
```

(`pkill -x` matches the process name, which Linux truncates to 15 characters.
`ceiba-repl` has 10, so `pkill -x ceiba-repl` matches it: `pgrep -x ceiba-repl`
finds a REPL started with `./target/debug/ceiba-repl`. Do not use `pkill -f`
with a pattern that also appears in your own command line. If you started the
REPL with `cargo run`, killing `cargo` may not kill the child process.)

Start the REPL again and list the model:

```
$ ./target/debug/ceiba-repl target/wal-demo.db
recovered 1 operation (1 page) from target/wal-demo.db-wal
$ scan users
01a23350-cc33-7acb-b9d0-e512fcdc9e2e : {"_id":{"$uuid":"01a23350-cc33-7acb-b9d0-e512fcdc9e2e"},"a":1}
01a23350-d3fc-78ce-88e4-a1922bb1af19 : {"_id":{"$uuid":"01a23350-d3fc-78ce-88e4-a1922bb1af19"},"b":2}
```

Recovery found one valid record, wrote its page into the database file, and
reset the WAL. The page of the second document existed only in the WAL and in
the killed process's buffer pool, so recovery is what brought it back. The
first document was already in the file, from the checkpoint.

`kill -9` only tests a **process** crash: the operating system still holds the
pages the process wrote and flushes them to disk afterwards. Real power-loss
states (pages that never reached the disk, torn pages) are simulated by
`tests/crash.rs` and `tests/crash_model.rs`.

Delete the demo files when you are done:

```bash
rm -f target/wal-demo.db target/wal-demo.db-wal
```

## Other page sizes

`--page-size 4096` (the default page size of the engine, ADR 0001) changes
only the numbers that depend on the size:

- Pages start at multiples of `0x1000`: page 1 at `0x1000`, page 4 at `0x4000`.
- The file header stores `00 10 00 00` at offset 28 (0x1000 = 4096).
- `free_end` of an empty slotted page is 4096, and the cells sit at the end of
  the page: here page 1 has `free_end` = 4079 (`ef 0f`) and `apple` at 4085.
- The checksum covers `[4, 4096)`, so every checksum differs.
- The WAL header stores the page size (`00 10 00 00` at offset 12), and each
  record's `total_len` is `24 + n * (4 + 4096)`: 4124 bytes for one image.
- The common header, file header and slotted header offsets are the same.

Sizes 1024 and 65536 also work. At 65536 an empty page has `free_end` = 65536,
which is why `free_end` is a u32 (ADR 0003, decision 6). Sizes that are not a
power of two in `[512, 65536]` are rejected.
