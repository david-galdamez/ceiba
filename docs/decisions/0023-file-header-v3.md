# 0023. File header v3: the WAL-required flag

- Status: accepted
- Date: 2026-12-28

## Context

Committed operations live in the WAL until a checkpoint copies them to the
database file (ADR 0006, ADR 0019). `Pager::open` treats a missing WAL as a file
from before the WAL existed, or as a crash in the middle of `create`. It makes an
empty WAL and goes on. If the lost WAL held commits, they disappear **with no
error**.

A WAL can go missing in two ways:

- On Windows, a power cut can lose the name of a new WAL file, because Ceiba
  does not fsync the directory there (ADR 0021).
- On any platform, a person or a program can delete the `-wal` file, or copy
  the database file without it.

ADR 0006 and ADR 0019 (Q12) left the fix to a new version of the file header.

A second problem is related. `open` replays the WAL before it checks the format
version, so a file that this build cannot read is changed before it is refused.

## Options considered

### 1. What the header records

- **A "WAL required" flag.** Written once, when the database is created. A
  missing WAL is then an error. It does not say if the lost WAL held commits.
- **The flag plus the LSN of the last checkpoint.** It also detects an old WAL
  next to a newer database file, for example after a partial restore. Every
  checkpoint must rewrite page 0 in place, also when the WAL holds no image of
  page 0. A torn write there could not be repaired, unless page 0 is logged
  again after each reset.
- **A "clean shutdown" flag.** It lets a database that was closed cleanly open
  without its WAL. The flag must be cleared, with an fsync, before the first
  commit after each checkpoint. That is again a write of page 0 outside the WAL.

**Chosen:** the flag alone. After creation, page 0 is written only from the WAL,
as today. The checkpoint LSN is studied again with backups (Phase 15).

### 2. Where the flag goes

- **The reserved `u16` at offset 26.** No field moves, and the header still ends
  at offset 48.
- **A new field at offset 48.** The header grows for one bit.

**Chosen:** offset 26.

### 3. Files of version 2

- **Reject them**, as version 2 did with version 1 (ADR 0005).
- **Upgrade them when they are opened.** More code and more crash states, for
  files that are only test and demo files.

**Chosen:** reject. The version must change even though no field moves: a
version 2 build ignores the flag, and clears it when it rewrites the header.

## Decision

### Format

| Offset | Size | Field                                         |
|--------|------|-----------------------------------------------|
| 24     | 2    | `format_version: u16` = 3                     |
| 26     | 2    | `flags: u16`, bit 0 = `WAL_REQUIRED`          |

The other fields do not change. A header with an unknown flag bit is rejected
with `CorruptHeader`. The WAL format does not change.

### Creating a database

1. Write page 0 without the flag, and fsync it.
2. Create the WAL and fsync it. Fsync the directory (not on Windows).
3. Write page 0 with the flag, and fsync it.

`create` returns after step 3, so no commit can exist while the flag is not set.

### Opening a database

The version is checked first. If the magic matches and the version is another
one, `open` fails before it touches the WAL. This is safe on a torn page 0,
because the magic and the version never change after the file is created.

| Flag    | WAL     | Result                                                     |
|---------|---------|------------------------------------------------------------|
| not set | missing | A creation that did not finish. Create the WAL, set the flag |
| not set | present | A creation that did not finish. Recover, set the flag      |
| set     | present | Recover, as today                                          |
| set     | missing | `PagerError::MissingWal`. Nothing is created or changed    |

### Recreating the WAL by hand

`--recreate-wal`, in `ceiba-server` and `ceiba-repl`, creates an empty WAL and
opens the database. It accepts that commits may be lost. It fails if the WAL
exists, so it cannot stay in a start script and hide the next loss.

## Consequences

- **A lost WAL is an error, not a silent loss.** The flag detects the loss. It
  does not prevent it, and it does not bring the commits back. Durability after
  a power cut on Windows is still not proven (ADR 0021).
- **The database file alone does not open.** Copying only the `.db` file of a
  database that was closed cleanly worked before. Now it needs the `-wal` file
  too, or `--recreate-wal`.
- **After `--recreate-wal`, run `verify`.** If the WAL was lost in the middle of a
  checkpoint, the file can hold a mix of old and new pages. LSNs can also go
  backwards, as in ADR 0006.
- **`--recreate-wal` does not always work.** It refuses a file whose page 0 was
  damaged, or does not match the file length, because the WAL was lost in the
  middle of a checkpoint. If `--recreate-wal` itself is interrupted, it can
  leave an incomplete WAL, which must be deleted before trying again.
- **A damaged page 0 can hide `MissingWal`.** The flag is read after the header
  fields are decoded. If they do not decode, `open` returns `Corrupted`. Nothing
  is created or changed in that case either.
- **An old WAL next to a newer database file is not detected.** Neither is the
  WAL of another database with the same page size.
- **One more fsync when a database is created.** Commits and checkpoints cost
  the same.
- **Setting the flag rewrites page 0 in place.** Only bytes in the first 512
  change. If a crash tears that write, the database has no commits yet.
- Version 2 files are refused with `UnsupportedVersion`. There is no migration.
- Amends ADR 0003 (bytes 26 to 28 are no longer reserved), ADR 0006 (a missing
  WAL) and ADR 0021 (the Windows gap).
