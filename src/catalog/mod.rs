//! Catalog layer: databases hold named models (collections) of documents.
//!
//! See ADR 0010 (`docs/decisions/0010-catalog-and-models.md`) and ADR 0011.
//! This layer sits above `storage` and `document` and does not change the
//! pager, the WAL or the engine trait.

pub mod database;
pub mod descriptor;
pub mod error;
pub(crate) mod indexing;
pub mod name;
pub mod schema;
pub mod view;

pub use database::Database;
pub use error::CatalogError;
pub use name::{MAX_NAME_LEN, ModelName};
pub use view::{ReadSource, ReadView};
