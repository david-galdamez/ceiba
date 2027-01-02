# 0009. JSON input through serde_json

- Status: accepted (Phase 5, step 6, 2026-12-01)
- Date: 2026-11-30

## Context

ADR 0008 chose a hand-written JSON parser (section 10). It is about 300 lines
in `src/document/json.rs` and must get every JSON rule right: all escapes,
surrogate pairs, the number rules (`i64` first, then `f64`, with non-finite
values rejected), the depth limit, and trailing bytes. Each rule is a place
where a bug can hide, and the owner must read and review all of it.

The writer is smaller. Its output is a fixed set of cases (the extended forms
`$uuid`, `$binary`, `$date` and `$float`), and no JSON library writes them
without an owned tree.

Facts that constrain the choice:

- The builder is the only way values enter a document. Whatever reads JSON
  must call the builder in order and must not build an intermediate tree
  (AGENTS.md 5.1).
- `serde_json` can drive a visitor over a `&str` without building a tree.
  Strings with no escape are passed as slices of the input. Strings with an
  escape are decoded into a scratch buffer that `serde_json` reuses within one
  parse.
- ADR 0003 says "No serialization crates" for the pager codecs. That rule is
  about on-disk binary formats. JSON is a text format at the edge of the
  system, so this ADR is a scoped exception for JSON text only.
- Phase 7 filters are JSON stored as documents and reuse the input path (ADR
  0008, section 10). The input must stay a function of `DocumentBuilder`, so
  that reuse still works.

## Options considered

### 1. Keep the hand-written parser

- No new dependency. Full control of error messages and positions.
- About 300 lines to own, review and test. Every JSON rule is code we wrote.

### 2. `serde_json::Value`, then convert into the builder

- Simple: parse to an owned tree, walk it, call the builder.
- Two passes and an allocation per node. Needs an owned-data ADR (AGENTS.md
  5.1) and a dependency ADR. Rejected.

### 3. serde `Visitor` that streams into the builder

- A `DeserializeSeed` and `Visitor` pair calls `DocumentBuilder` methods as
  `serde_json` reports each token. There is no tree and no owned string on
  the input path.
- Needs `serde` and `serde_json`. The error type is `serde_json::Error`, and
  it appears in the public `DocumentError`.
- **Chosen.**

### 4. `simd-json` or `sonic-rs`

- Faster on large inputs, but they use `unsafe` SIMD code, and `simd-json`
  needs a mutable input buffer. Speed is not the bottleneck of this phase:
  the builder splice and the eager parse cost more. Rejected.

### 5. `jiter` or `struson`

- Streaming parsers with a smaller API than serde. Fewer users, a shorter
  audit history, and more crates to add. Rejected.

## Decision

- Add `serde` and `serde_json` as runtime dependencies. Do not enable
  `serde_derive`, and do not enable any `serde_json` feature except
  `float_roundtrip`, which makes float parsing correctly rounded.
- `json::parse_into` runs `serde_json::Deserializer` with a `DeserializeSeed`
  and `Visitor` that call `DocumentBuilder` directly. Its signature does not
  change. The hand-written parser is removed.
- The writer (`Display` for `DocumentRef`) stays hand-written, because it
  writes the extended forms that serde does not produce.

## Consequences

- New crates in the lock file: `serde_json`, `itoa` and `zmij`. `serde`,
  `serde_core` and `memchr` were already there through other crates.
  `cargo tree -e normal` must show no `serde_derive` and no `indexmap`.
- The dependencies contain `unsafe` code. AGENTS.md 5.3 governs our own
  code; for these crates we rely on their wide use and fuzzing, not on our
  own audit.
- The input path has no owned `String` and no tree. The only reused buffer is
  the scratch buffer for escaped strings, which lives within one parse.
- `-0` becomes the float `-0.0`. `serde_json` reports `-0` and `-0.0` the same
  way, so the integer `0` is no longer produced for it. Integers above
  `i64::MAX` still become a lossy `f64`.
- `DocumentError::Json` now wraps `serde_json::Error`. It reports the line and
  column and the serde message. The old `pos` and `reason` fields are gone.
  Errors raised by the builder (duplicate key, too deep, too large) keep their
  own variants. `Json` is not `#[from]`, so the conversion is explicit.
- `serde_json` stops at 128 levels of nesting. That is a backstop behind
  `MAX_DEPTH` (100), which the builder checks. The `depth` integration
  test (`tests/document_json.rs`) fails if `MAX_DEPTH` is ever raised to 127
  or more.
- The public error type now exposes a `serde_json` type. A major change in
  `serde_json` would reach the document API.

## Amendment 1 (2026-12-01): extended JSON input

- Status: accepted (Phase 7, step 10, 2026-12-02)

Phase 7 filters, projections and updates are JSON text. They must accept the
same typed values that `Display` writes (`$uuid`, `$date`, `$binary`,
`$float`), so that output can be sent back in. This amendment makes the
extended forms an input mode. It does not change the default input or the
writer.

- `json::JsonMode` has two values: `Plain` (the current behavior) and
  `Extended`. `json::parse_into_mode(input, b, mode)` takes the mode.
  `parse_into` keeps its signature and calls it with `Plain`.
- In `Extended` mode, an object whose first key is `$uuid`, `$date`, `$binary`
  or `$float` must have exactly that one key. The value is then checked:
  - `$uuid`: a string in the 8-4-4-4-12 hex form;
  - `$date`: an `i64` number of milliseconds;
  - `$binary`: a hex string (either case);
  - `$float`: one of `"NaN"`, `"Infinity"`, `"-Infinity"`.
- Any other `$` key is an ordinary key. `{"$foo": 1}` stays an object in both
  modes. The root object is never an extended form.
- The mode is still streaming. The visitor reads the first key before it calls
  `begin_object`, so no owned string is built.
- Errors use a new variant, `DocumentError::Extended(&'static str)`, which
  names the rule that failed.
- Users: filters, projections, updates, and the REPL `insert` and `replace`
  (owner decision 6). That change lets the output of `scan` and `query` be
  inserted again. The catalog schema parse (`src/catalog/descriptor.rs`) stays
  `Plain`.

Owned data: the extended path allocates no `String`. Marker keys are matched
on the borrowed `&str`, so an escaped key such as `"\u0024date"` matches after
unescaping, and a non-marker first key goes straight to the builder from the
seed. The only owned buffer is a `Vec<u8>` scratch for decoded `$binary` bytes,
because `DocumentBuilder::binary` takes a contiguous slice. It is allocated on
the first `$binary` read and reused within the same parse. An empty nested `{}`
stays an ordinary object.

Consequence: in `Extended` mode, a user object such as `{"$date": 5}` cannot
be stored as an ordinary object. This is accepted, because `$` keys are
reserved for operators (ADR 0012).

## Amendment 2 (2027-01-01): `_id` in REPL insert and replace

- Status: accepted (correction to the Users list of amendment 1, 2027-01-01)

The Users list of amendment 1 says that the output of `scan` and `query` can be
inserted again. That is true only for the extended forms. It is not true for
`_id`. The REPL `insert` and `replace` write `_id` first, then parse the JSON
(`src/cmd/repl.rs`, `insert` and `replace`). An `_id` key in the input is a
second `_id`, so it gives `DuplicateKey` (test `insert_with_user_id_fails`).

- The extended forms are read, as amendment 1 says.
- To insert a line of `scan` output again, copy only the document after ` : `
  and remove its `_id` first.
- `insert` and `replace` keep their behaviour. They do not accept a client
  `_id`. Changing that needs its own decision.
