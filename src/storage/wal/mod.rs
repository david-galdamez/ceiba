//! Write-ahead log: on-disk format of the WAL file (ADR 0006).
//!
//! `format` is the byte-level codec; `log` is the WAL file itself; `recovery`
//! replays it on `Pager::open`.

pub mod error;
pub mod format;
pub mod log;
pub mod recovery;
