# 0021. File I/O, durability and locking per platform

- Status: accepted
- Date: 2026-12-22

## Context

Ceiba targets Linux, macOS and Windows, but until Phase 12 it builds only on
unix. The pager, the WAL and recovery use `std::os::unix::fs::FileExt` for
positional reads and writes. Creating a database also fsyncs the parent
directory through `File::open(dir)`, which does not work on Windows.

Four questions depend on the platform: how to read and write at an offset, what
an fsync guarantees, how to make a new file name durable, and how the file lock
of ADR 0015 behaves. Statements marked *(std)* were checked in the source of the
standard library, Rust 1.100. Statements marked *(not verified)* were not tested.

## Options considered

### Positional I/O

- **A small private module** with `read_exact_at` and `write_all_at`. Only the
  primitive differs: `read_at`/`write_at` on unix, `seek_read`/`seek_write` on
  Windows. One loop, shared by all platforms, handles short counts. Safe code,
  no dependency.
- **A crate** such as `positioned-io`: a runtime dependency for two functions.
- **`seek` then `read` behind a mutex**: one code path, but every reader would
  wait for the others on every platform, which undoes ADR 0019.

`seek_read` and `seek_write` move the file cursor, and the unix calls do not.
That is harmless here: no code in `src/` reads a database or WAL file through
the cursor.

### A new file name on Windows

On unix, the fsync of the directory makes the name of a new file durable.

- **Skip the directory fsync on Windows**, and document the gap.
- **Open the directory with `FILE_FLAG_BACKUP_SEMANTICS` and flush it.** We found
  no documentation that says that this makes the name durable *(not verified)*,
  so it could look like a guarantee without being one.
- **Refuse to create databases on Windows**: no gap, and no port.

### File lock

- **Keep the lock of the whole file** (`File::try_lock`).
- **Lock a small region**, as SQLite does, so that other programs can read the
  rest of the file. It needs a direct system call, so `unsafe`.

## Decision

1. **Positional I/O:** a private module, `src/storage/file_io.rs`. The shared loop
   retries `Interrupted`, returns `UnexpectedEof` when a read gives 0 bytes and
   `WriteZero` when a write does. Callers rely on `UnexpectedEof` to detect
   short files.
2. **fsync:** keep `sync_all` and `sync_data`.

   | Platform | What std calls *(std)*                        |
   |----------|-----------------------------------------------|
   | Linux    | `fsync` and `fdatasync`                       |
   | macOS    | `fcntl(F_FULLFSYNC)` for both, no fallback    |
   | Windows  | `FlushFileBuffers` for both                   |

   macOS needs no code of ours. If a drive does not support `F_FULLFSYNC`, the
   commit returns an error, which is the safe result.
3. **Directory fsync:** skipped on Windows.
4. **Lock:** keep the lock of the whole file. On Windows it maps to `LockFileEx`,
   and a conflict becomes `WouldBlock` *(std)*, so `PagerError::Locked` works
   without changes. The WAL file is not locked, as before.

## Consequences

- **Windows can lose the name of a new WAL file in a power cut.** `open` treats a
  missing WAL as an old database without one, and creates an empty WAL. Commits
  that were only in the lost WAL would disappear, **with no error**. NTFS probably
  makes the name durable when the file itself is flushed *(not verified)*. The
  real fix is a marker in the file header that says that a WAL must exist. It
  belongs to file header v3, which is an open decision in AGENTS.md.
- **Windows is supported, but its durability after a power cut is not proven.** The
  README says so. File header v3 comes before Ceiba is called ready for
  production on Windows.
- **No file copy while the database is open on Windows.** The lock is mandatory
  there: other handles cannot read the database file, not even from the same
  process. Tests that read or change the file of an open database must go
  through the pager handle, or close the database first.
- **Crash tests prove the recovery logic, on every platform.** They work on
  simulated file states and killed processes. They do not prove that a drive
  honours a flush. That needs power-cut tests on real or virtual hardware.
- Readers on Windows may run one after another inside the operating system,
  because they share one file handle *(not verified)*. That affects speed, not
  results.

## Amendment 1 (2026-12-28): the lost WAL name is detected

File header v3 (ADR 0023) adds the marker that the first consequence asks for.
If a power cut on Windows loses the name of the WAL, the next `open` fails with
`MissingWal` instead of creating an empty WAL. The commits in the lost WAL are
still lost, so durability after a power cut on Windows is still not proven.
