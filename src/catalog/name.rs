//! Model names (ADR 0010).
//!
//! A name matches `[A-Za-z][A-Za-z0-9_-]{0,63}`: ASCII, 1 to 64 bytes,
//! case-sensitive. A leading `_` and any `.` are rejected: they are reserved
//! for system models and index names.

use std::fmt;

use crate::catalog::error::CatalogError;

/// Longest model name in bytes. Below `max_key_len` at 512-byte pages, so a
/// name always fits as a catalog key.
pub const MAX_NAME_LEN: usize = 64;

/// A validated model name that borrows its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelName<'a>(&'a str);

impl<'a> ModelName<'a> {
    /// Checks `name` against the naming rules.
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`] if the name is empty, longer than
    /// [`MAX_NAME_LEN`] bytes, does not start with an ASCII letter, or has a
    /// character other than an ASCII letter, digit, `_` or `-`.
    pub fn parse(name: &'a str) -> Result<Self, CatalogError> {
        let bytes = name.as_bytes();
        let Some(first) = bytes.first() else {
            return Err(CatalogError::InvalidName("name is empty"));
        };
        if bytes.len() > MAX_NAME_LEN {
            return Err(CatalogError::InvalidName("name is longer than 64 bytes"));
        }
        if !first.is_ascii_alphabetic() {
            return Err(CatalogError::InvalidName(
                "name must start with an ASCII letter",
            ));
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
        {
            return Err(CatalogError::InvalidName(
                "name may only have ASCII letters, digits, '_' and '-'",
            ));
        }

        Ok(Self(name))
    }

    /// The name as text.
    #[must_use]
    pub const fn as_str(self) -> &'a str {
        self.0
    }

    /// The name as bytes: the key of its descriptor in the catalog tree.
    #[must_use]
    pub const fn as_bytes(self) -> &'a [u8] {
        self.0.as_bytes()
    }
}

impl fmt::Display for ModelName<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
