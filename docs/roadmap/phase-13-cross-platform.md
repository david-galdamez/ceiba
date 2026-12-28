# Phase 13: macOS and Windows

Status: done. ADRs 0021 (files, durability and locking) and 0022
(`getrandom`) are accepted. The steps below were done in order on
`feat/cross-platform`. Most are one commit; steps 7, 8, 9 and 11 took more.

Goal: Ceiba builds, and passes the same test suite, on Linux, macOS and Windows.
CI runs the three on every push.
Later, to save time, Windows was limited to pull requests to `main`.

## Non-goals

- No change to the file format, the WAL format or the wire protocol.
- No file header v3. Without it, durability after a power cut on Windows is not
  proven (ADR 0021).
- No power-cut tests on real or virtual hardware.
- No installers or release binaries.
- No `unsafe`.

## Steps

| Step | Change                                                                     | Status |
|------|----------------------------------------------------------------------------|--------|
| 0    | ADRs 0021 and 0022, and this file                                          | Done   |
| 1    | macOS in CI, as a baseline before the code changes                         | Done   |
| 2    | `src/storage/file_io.rs`: positional I/O in one module                     | Done   |
| 3    | Skip the directory fsync on Windows                                        | Done   |
| 4    | UUID randomness with `getrandom`                                           | Done   |
| 5    | `ceiba-server` stops cleanly on Windows console events                     | Done   |
| 6    | Test helpers that patch files without unix-only calls                      | Done   |
| 7    | Tests read the file of an open database through the pager handle           | Done   |
| 8    | Tests that change the file of an open database close it first              | Done   |
| 9    | Tests for the Windows lock, closed sockets and deep documents              | Done   |
| 10   | `.gitattributes`: LF line endings everywhere                               | Done   |
| 11   | Windows in CI                                                              | Done   |
| 12   | Close the phase: README, AGENTS.md, amendments to ADRs 0008, 0015 and 0017 | Done   |

Steps 7 and 8 are the largest. Many tests read or change the database file while
a pager has it open, and the Windows lock does not allow that. Their assertions
must stay as strong as they are. Four of the eight step 8 tests now close the
database first. Three moved into the test module of `src/storage/pager/disk.rs`
and write through the pager's own handle, because they need the pager open; one
was rewritten so that it does not change the file at all.

## How Windows is checked

There is no Windows machine. From Linux,
`cargo clippy --all-targets --target x86_64-pc-windows-msvc` checks types and
lints without linking. The Windows tests run only in CI (step 11). Wine is not
used, because its locks and flushes say nothing about NTFS.

## Risks to watch

- **Lost WAL on Windows** after a power cut (ADR 0021, consequences).
- **Weaker tests.** Review steps 7 and 8 assertion by assertion.
- **Slow release of the lock.** Windows may release it shortly after a killed
  process ends. If CI shows that, the test retries, not the engine.
- **Timing.** Some server tests have limits of 2 s, and CI machines with macOS and
  Windows are slower.
- **Stack size.** The main thread has 1 MiB on Windows by default, and documents
  can nest 100 levels. Measured on Linux in debug, documents at the limit work
  with a 512 KiB stack and overflow with 256 KiB in the binaries. A test runs
  them on a 1 MiB stack.
- **Lost rejections on Windows:** when the server refuses a connection while
  bytes of the client are still unread, closing the socket resets it, and
  Windows may drop the reply before the client reads it. The client would see a
  closed connection instead of `TooManyConnections`. The test
  `a_refused_client_that_already_sent_hello_gets_the_reason` (in
  `tests/server_handshake.rs`) checks this with 200 refused clients in a row
  over loopback. No reply was lost on the Windows CI. It does not prove the same
  for real networks.
