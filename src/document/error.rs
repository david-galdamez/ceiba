//! Typed errors for the document layer (ADR 0008). Variants are added as the
//! steps that need them land.

/// Errors from building, parsing and generating documents and ids.
#[derive(Debug, thiserror::Error)]
pub enum DocumentError {
    /// A UUID string is malformed, or a UUID field is out of range.
    #[error("Invalid UUID")]
    BadUuid,
    /// An I/O error, for example reading the system randomness source.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// The bytes end before a header, table, key or value range is complete.
    #[error("Truncated document")]
    Truncated,
    /// The version byte is not a supported version.
    #[error("Unsupported document version {0}")]
    BadVersion(u8),
    /// An entry has a type tag that is not in the ADR 0008 table.
    #[error("Unknown type tag {0}")]
    BadTag(u8),
    /// The bytes break a structural rule (length, key order, bool value...).
    #[error("Malformed document: {0}")]
    Malformed(&'static str),
    /// A string value or a key is not valid UTF-8.
    #[error("Invalid UTF-8 in document")]
    InvalidUtf8,
    /// Two object keys are equal (parse requires strictly increasing keys).
    #[error("Duplicate key")]
    DuplicateKey,
    /// The document is larger than `MAX_DOCUMENT_SIZE`.
    #[error("Document too large")]
    TooLarge,
    /// Containers are nested deeper than `MAX_DEPTH`.
    #[error("Document nested too deeply")]
    TooDeep,
    /// The builder was used out of order (value without key, unbalanced
    /// `end`, key too long...). The text says which rule was broken.
    #[error("Builder misuse: {0}")]
    Builder(&'static str),
    /// The JSON text is not valid input (syntax, EOF, or a non-object root).
    #[error("Invalid JSON: {0}")]
    Json(#[source] serde_json::Error),
    /// An extended JSON form (`$uuid`, `$date`, `$binary`, `$float`) is
    /// malformed. The text names the rule that failed.
    #[error("Invalid extended JSON: {0}")]
    Extended(&'static str),
}
