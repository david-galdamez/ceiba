//! Document layer: binary document format, `_id` generation, JSON in and out.
//!
//! See ADR 0008 (`docs/decisions/0008-document-format.md`). This layer sits
//! above `storage` and does not change the pager, the WAL or the engine trait.

pub mod builder;
pub mod error;
pub mod json;
pub mod order;
pub mod reader;
pub mod uuid;

pub use builder::DocumentBuilder;
pub use error::DocumentError;
pub use reader::{ArrayIter, ArrayRef, DocumentRef, ObjectIter, ObjectRef, Value};
pub use uuid::Uuid;

/// Largest document in bytes (16 MiB), version byte included.
pub const MAX_DOCUMENT_SIZE: usize = 16 * 1024 * 1024;

/// Deepest container nesting; the root object is depth 1.
pub const MAX_DEPTH: usize = 100;

/// The only format version `parse` accepts.
pub const FORMAT_VERSION: u8 = 1;

/// The ten type names of ADR 0008, as used by schemas and [`Value::type_name`].
pub const TYPE_NAMES: [&str; 10] = [
    "null", "bool", "int64", "float64", "string", "binary", "array", "object", "uuid", "datetime",
];
