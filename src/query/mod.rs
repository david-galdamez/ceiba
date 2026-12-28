//! Query layer: filters, projections, updates and field paths over borrowed documents.
//!
//! See ADR 0012 (`docs/decisions/0012-query-language.md`). This layer sits
//! above `catalog` and does not change the pager, the WAL, the node format,
//! the document format or the `StorageEngine` trait.

pub mod aggregate;
pub mod error;
pub mod exec;
pub mod filter;
pub mod group;
pub mod path;
pub mod pipeline;
pub mod plan;
pub mod projection;
pub mod update;

pub use aggregate::{aggregate, explain_aggregate};
pub use error::QueryError;
pub use pipeline::Pipeline;

use crate::document::DocumentBuilder;
use crate::document::json::{JsonMode, parse_into_mode, parse_value_into_mode};

/// Longest field path in segments (`document::MAX_DEPTH`): a deeper path can
/// never match.
pub const MAX_PATH_SEGMENTS: usize = crate::document::MAX_DEPTH;

/// Most operators plus logical branches in one filter.
pub const MAX_FILTER_CLAUSES: usize = 512;

/// Most elements in a `$in` or `$nin` list.
pub const MAX_IN_LEN: usize = 10_000;

/// Most paths in one projection.
pub const MAX_PROJECTION_PATHS: usize = 256;

/// Most paths in one update (the conflict check is O(n^2)).
pub const MAX_UPDATE_PATHS: usize = 256;

/// Most stages in one aggregation pipeline.
pub const MAX_PIPELINE_STAGES: usize = 64;

/// Most keys in one `$sort`.
pub const MAX_SORT_KEYS: usize = 32;

/// Most memory one blocking stage may hold (document bytes plus bookkeeping).
pub const MAX_STAGE_BYTES: usize = 100 * 1024 * 1024;

/// Most output fields in one `$group`.
pub const MAX_GROUP_FIELDS: usize = 256;

/// Parses a filter, projection or update from JSON text (extended input mode)
/// into the caller's buffer. `out` is cleared first.
///
/// # Errors
/// `Document` for malformed JSON, bad extended forms, duplicate keys or a
/// document that is too large or too deep.
pub fn parse_json(text: &str, out: &mut Vec<u8>) -> Result<(), QueryError> {
    out.clear();
    let mut b = DocumentBuilder::new(out);
    parse_into_mode(text, &mut b, JsonMode::Extended)?;
    b.finish()?;
    Ok(())
}

/// Parses an aggregation pipeline from JSON text.
///
/// The text is a JSON array in extended input mode. It is written into the
/// caller's buffer as the root document `{"pipeline": [...]}`, and `out` is
/// cleared first. Validate the `pipeline` array with [`Pipeline::new`].
///
/// # Errors
/// `InvalidPipeline` when the text is not a JSON array. `Document` for
/// malformed JSON, bad extended forms, duplicate keys or a document that is
/// too large or too deep.
pub fn parse_pipeline(text: &str, out: &mut Vec<u8>) -> Result<(), QueryError> {
    out.clear();
    if !text.trim_start().starts_with('[') {
        return Err(QueryError::InvalidPipeline {
            path: String::new(),
            reason: "a pipeline must be an array",
        });
    }
    let mut b = DocumentBuilder::new(out);
    b.key("pipeline")?;
    parse_value_into_mode(text, &mut b, JsonMode::Extended)?;
    b.finish()?;
    Ok(())
}
