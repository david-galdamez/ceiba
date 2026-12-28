//! Secondary indexes (Phase 8, ADR 0014).
//!
//! This layer sits above `document` and below `catalog`. It does not change
//! the pager, the WAL, the node format, the document format or the
//! `StorageEngine` trait. [`key`] holds the key encoding and [`spec`] the index specs and the keys
//! built from documents.

pub mod key;
pub mod spec;

pub use key::{KeyError, encode_value};
