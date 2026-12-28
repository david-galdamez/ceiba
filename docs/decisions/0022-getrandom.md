# 0022. `getrandom` for UUID randomness

- Status: accepted
- Date: 2026-12-22

## Context

`Uuid::now_v7` needs 10 random bytes for each id. It reads them from
`/dev/urandom`, which does not exist on Windows. ADR 0008 (section 9) chose that
as a temporary shortcut, and it named `getrandom` or a `cfg(windows)` path as
the replacement for the port.

AGENTS.md section 7 requires an ADR for every new dependency.

## Options considered

- **`getrandom`**: one function that fills a buffer from the source of randomness
  of the operating system. It is small, widely used, and it keeps the `unsafe`
  calls out of our code. Version 0.4.3 is already in `Cargo.lock`, but only
  through dev-dependencies (`proptest`, `tempfile`).
- **The `uuid` crate**: it would also replace our UUID v7 layout, which is code
  that this project writes in order to learn.
- **A direct Windows API call** (`BCryptGenRandom` or `ProcessPrng`): no
  dependency, but `unsafe`, and one more path per platform to maintain.
- **`std::random`**: still unstable in Rust 1.100.
- **Hashing with `RandomState`**: rejected in ADR 0008. It is not a source of
  randomness.

## Decision

Add `getrandom = { version = "0.4", features = ["std"] }` to `[dependencies]` and
use it on every platform. The `std` feature lets its error become a
`std::io::Error`, so `now_v7` keeps returning `DocumentError::Io`. The UUID v7
layout stays in `src/document/uuid.rs`.

## Consequences

- One new runtime dependency. No new crate has to be downloaded for the tests.
- One code path for the three platforms, and the `shortcut:` note goes away.
- On Linux it uses the `getrandom` system call instead of opening a file for each
  id, so it does not fail when the process has no free file descriptors.
