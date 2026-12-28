//! Typed errors for the query layer (ADR 0012). Path strings are built only on
//! failure, and errors never hold document values.

use crate::catalog::CatalogError;
use crate::document::DocumentError;
use crate::index::KeyError;
use crate::storage::btree::error::BTreeError;
use crate::storage::pager::error::PagerError;

/// Errors from parsing and running queries.
#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    /// A filter breaks the grammar. `path` locates the clause.
    #[error("Invalid filter at '{path}': {reason}")]
    InvalidFilter {
        /// Location in the filter.
        path: String,
        /// Which rule was broken.
        reason: &'static str,
    },
    /// A projection breaks the rules.
    #[error("Invalid projection at '{path}': {reason}")]
    InvalidProjection {
        /// Location in the projection.
        path: String,
        /// Which rule was broken.
        reason: &'static str,
    },
    /// An aggregation pipeline breaks the rules. `path` locates the stage and
    /// field, for example `2.$sort.a`.
    #[error("Invalid pipeline at '{path}': {reason}")]
    InvalidPipeline {
        /// Location in the pipeline.
        path: String,
        /// Which rule was broken.
        reason: &'static str,
    },
    /// An update breaks the rules.
    #[error("Invalid update at '{path}': {reason}")]
    InvalidUpdate {
        /// Location in the update.
        path: String,
        /// Which rule was broken.
        reason: &'static str,
    },
    /// An update tries to change `_id`.
    #[error("The _id field cannot be changed")]
    ImmutableId,
    /// An operator met a value of the wrong type.
    #[error("Type mismatch at '{path}': {reason}")]
    TypeMismatch {
        /// Location of the value.
        path: String,
        /// What was expected.
        reason: &'static str,
    },
    /// Integer arithmetic overflowed.
    #[error("Integer overflow at '{path}'")]
    Overflow {
        /// Location of the value.
        path: String,
    },
    /// A blocking stage needed more than `MAX_STAGE_BYTES` of memory.
    #[error("Stage {stage} exceeded the memory limit")]
    MemoryLimit {
        /// The stage name, for example `$sort`.
        stage: &'static str,
    },
    /// Error from the catalog.
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    /// Error from the document layer.
    #[error(transparent)]
    Document(#[from] DocumentError),
    /// A `$group` `_id` could not be encoded as a key. Never happens for
    /// valid documents.
    #[error(transparent)]
    Key(#[from] KeyError),
    /// Error from the B+Tree.
    #[error(transparent)]
    Engine(#[from] BTreeError),
    /// Error from the pager.
    #[error(transparent)]
    Pager(#[from] PagerError),
}
