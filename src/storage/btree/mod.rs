//! B+Tree: node views over pager pages.
//!
//! The node format is described in ADR 0005
//! (`docs/decisions/0005-btree-node-format.md`). This module has the node
//! level (borrowed read and write views of one leaf or internal node, and the
//! cell encodings) and the tree handle with lookup, insert with leaf and
//! internal splits, and delete with rebalancing of leaves and internal nodes.
//! Overflow chains for large values live in [`overflow`], and
//! ordered range scans in [`cursor`]. Rebalancing lives in
//! `rebalance`.
//!
//! - [`node`]: size limits, [`node::ValueRef`] and the leaf cell codec.
//! - [`leaf`]: [`leaf::LeafNode`] and [`leaf::LeafNodeMut`].
//! - [`internal`]: [`internal::InternalNode`] and [`internal::InternalNodeMut`].
//! - [`overflow`]: overflow page views and chain read, write and free.
//! - [`cursor`]: [`cursor::Cursor`] and a re-export of
//!   [`Direction`], range scans.
//! - `rebalance`: merge, redistribution, parent split and root collapse of leaves
//!   and internal nodes after a delete.
//! - [`tree`]: [`tree::BTree`], the handle of one tree.
//! - [`engine`]: [`engine::BTreeEngine`], the `StorageEngine` implementation.
//! - [`error`]: [`error::NodeError`] and [`error::BTreeError`].
//! - [`verify`]: [`verify::verify_tree`] and [`verify::verify_file`],
//!   whole-tree and whole-file structural checks.

pub mod cursor;
pub mod engine;
pub mod error;
pub mod internal;
pub mod leaf;
pub mod node;
pub mod overflow;
mod rebalance;
pub mod tree;
pub mod verify;

pub use cursor::{Cursor, Direction};
pub use engine::{BTreeEngine, BTreeScan};
pub use error::Violation;
pub use tree::BTree;
pub use verify::{TreeStats, verify_file, verify_tree};
