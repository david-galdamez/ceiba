//! Ceiba: a document database, as a library.
//!
//! [`storage`] holds the pager, the WAL and the B+Tree; [`document`] the
//! binary documents; [`catalog`] the models and [`index`] their secondary
//! indexes; [`query`] filters, updates and aggregation. [`protocol`], [`server`]
//! and [`client`] serve it over TCP, and [`cli`] parses the command syntax.

pub mod catalog;
pub mod cli;
pub mod client;
pub mod document;
pub mod index;
pub mod protocol;
pub mod query;
pub mod server;
pub mod storage;

/// Runs the Rust blocks of the library guide as doctests.
#[cfg(doctest)]
#[doc = include_str!("../docs/guides/rust-library.md")]
struct LibraryGuide;
