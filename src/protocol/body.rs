//! Body primitives of ADR 0018: positional typed fields, little endian.
//!
//! [`BodyReader`] borrows the frame body and returns borrowed `&str` and
//! [`DocumentRef`] values. [`BodyWriter`] appends to a `Vec<u8>` owned by the
//! caller.

use super::error::{MalformedReason, ProtocolError};
use crate::document::{DocumentRef, Uuid};

/// Reads fields from a body slice, front to back.
#[derive(Debug, Clone)]
pub struct BodyReader<'a> {
    rest: &'a [u8],
}

impl<'a> BodyReader<'a> {
    /// Starts reading at the first byte of `body`.
    #[must_use]
    pub const fn new(body: &'a [u8]) -> Self {
        Self { rest: body }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], ProtocolError> {
        let (head, tail) = self
            .rest
            .split_at_checked(n)
            .ok_or(MalformedReason::Truncated)?;
        self.rest = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], ProtocolError> {
        let bytes = self.take(N)?;
        <[u8; N]>::try_from(bytes).map_err(|_| MalformedReason::Truncated.into())
    }

    /// Reads one byte.
    ///
    /// # Errors
    /// `MalformedFrame(Truncated)` when no byte is left.
    pub fn u8(&mut self) -> Result<u8, ProtocolError> {
        Ok(u8::from_le_bytes(self.array()?))
    }

    /// Reads a `bool`: one byte, 0 or 1.
    ///
    /// # Errors
    /// `MalformedFrame` when truncated or the byte is not 0 or 1.
    pub fn bool(&mut self) -> Result<bool, ProtocolError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(MalformedReason::InvalidBool.into()),
        }
    }

    /// Reads a little-endian `u16`.
    ///
    /// # Errors
    /// `MalformedFrame(Truncated)`.
    pub fn u16(&mut self) -> Result<u16, ProtocolError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    /// Reads a little-endian `u32`.
    ///
    /// # Errors
    /// `MalformedFrame(Truncated)`.
    pub fn u32(&mut self) -> Result<u32, ProtocolError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    /// Reads a little-endian `u64`.
    ///
    /// # Errors
    /// `MalformedFrame(Truncated)`.
    pub fn u64(&mut self) -> Result<u64, ProtocolError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    /// Reads a `str`: `u16` length, then UTF-8 bytes, borrowed from the body.
    ///
    /// # Errors
    /// `MalformedFrame` when truncated or not valid UTF-8.
    pub fn str(&mut self) -> Result<&'a str, ProtocolError> {
        let len = usize::from(self.u16()?);
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes).map_err(|_| MalformedReason::InvalidUtf8.into())
    }

    /// Reads a `doc`: `u32` length, then an ADR 0008 document validated with
    /// [`DocumentRef::parse`].
    ///
    /// # Errors
    /// `MalformedFrame(Truncated)` or `InvalidDocument`.
    pub fn doc(&mut self) -> Result<DocumentRef<'a>, ProtocolError> {
        let len = self.u32()?;
        let len = usize::try_from(len).map_err(|_| MalformedReason::Truncated)?;
        let bytes = self.take(len)?;
        Ok(DocumentRef::parse(bytes)?)
    }

    /// Reads a `uuid`: 16 bytes in the ADR 0008 order.
    ///
    /// # Errors
    /// `MalformedFrame(Truncated)`.
    pub fn uuid(&mut self) -> Result<Uuid, ProtocolError> {
        Ok(Uuid::from_bytes(self.array()?))
    }

    /// Reads the tag of an `opt<T>`: `false` for absent, `true` when a `T`
    /// follows. The caller reads the `T`.
    ///
    /// # Errors
    /// `MalformedFrame` when truncated or the tag is not 0 or 1.
    pub fn opt_tag(&mut self) -> Result<bool, ProtocolError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(MalformedReason::InvalidTag.into()),
        }
    }

    /// Reads `strs`: `u16` count, then that many `str`.
    ///
    /// # Errors
    /// Any error of [`BodyReader::str`].
    pub fn strs(&mut self) -> Result<Vec<&'a str>, ProtocolError> {
        let count = self.u16()?;
        // Not pre-sized: the count is untrusted, each str needs 2 bytes at least.
        let mut out = Vec::new();
        for _ in 0..count {
            out.push(self.str()?);
        }
        Ok(out)
    }

    /// Number of unread bytes.
    #[must_use]
    pub const fn remaining(&self) -> usize {
        self.rest.len()
    }

    /// Ends the body: it must have been read exactly.
    ///
    /// # Errors
    /// `MalformedFrame(TrailingBytes)` when bytes remain.
    pub const fn finish(self) -> Result<(), ProtocolError> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(ProtocolError::MalformedFrame(
                MalformedReason::TrailingBytes,
            ))
        }
    }
}

/// Appends fields to a body buffer owned by the caller.
#[derive(Debug)]
pub struct BodyWriter<'a> {
    out: &'a mut Vec<u8>,
}

impl<'a> BodyWriter<'a> {
    /// Appends to `out`, keeping what it already holds.
    pub const fn new(out: &'a mut Vec<u8>) -> Self {
        Self { out }
    }

    /// Writes one byte.
    pub fn u8(&mut self, v: u8) {
        self.out.push(v);
    }

    /// Writes a `bool` as 0 or 1.
    pub fn bool(&mut self, v: bool) {
        self.out.push(u8::from(v));
    }

    /// Writes a little-endian `u16`.
    pub fn u16(&mut self, v: u16) {
        self.out.extend_from_slice(&v.to_le_bytes());
    }

    /// Writes a little-endian `u32`.
    pub fn u32(&mut self, v: u32) {
        self.out.extend_from_slice(&v.to_le_bytes());
    }

    /// Writes a little-endian `u64`.
    pub fn u64(&mut self, v: u64) {
        self.out.extend_from_slice(&v.to_le_bytes());
    }

    /// Writes a `str`.
    ///
    /// # Errors
    /// `LengthOverflow` when `v` is longer than `u16::MAX` bytes.
    pub fn str(&mut self, v: &str) -> Result<(), ProtocolError> {
        let len = u16::try_from(v.len()).map_err(|_| ProtocolError::LengthOverflow)?;
        self.u16(len);
        self.out.extend_from_slice(v.as_bytes());
        Ok(())
    }

    /// Writes a `doc`. The document is already validated, so it is copied as is.
    ///
    /// # Errors
    /// `LengthOverflow` when the document is longer than `u32::MAX` bytes.
    pub fn doc(&mut self, v: &DocumentRef<'_>) -> Result<(), ProtocolError> {
        let bytes = v.as_bytes();
        let len = u32::try_from(bytes.len()).map_err(|_| ProtocolError::LengthOverflow)?;
        self.u32(len);
        self.out.extend_from_slice(bytes);
        Ok(())
    }

    /// Writes a `uuid`.
    pub fn uuid(&mut self, v: &Uuid) {
        self.out.extend_from_slice(v.as_bytes());
    }

    /// Writes the tag of an `opt<T>`; the caller writes the `T` when `true`.
    pub fn opt_tag(&mut self, present: bool) {
        self.out.push(u8::from(present));
    }

    /// Writes `strs`.
    ///
    /// # Errors
    /// `LengthOverflow` for more than `u16::MAX` items or an item too long.
    pub fn strs<S: AsRef<str>>(&mut self, v: &[S]) -> Result<(), ProtocolError> {
        let count = u16::try_from(v.len()).map_err(|_| ProtocolError::LengthOverflow)?;
        self.u16(count);
        for s in v {
            self.str(s.as_ref())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::DocumentBuilder;
    use anyhow::ensure;

    fn truncated<T>(r: &Result<T, ProtocolError>) -> bool {
        matches!(
            r,
            Err(ProtocolError::MalformedFrame(MalformedReason::Truncated))
        )
    }

    #[test]
    fn integers_are_little_endian() -> anyhow::Result<()> {
        let mut r = BodyReader::new(&[1, 2, 1, 1, 2, 3, 4, 1, 2, 3, 4, 5, 6, 7, 8]);
        ensure!(r.u8()? == 1);
        ensure!(r.u16()? == 0x0102);
        ensure!(r.u32()? == 0x0403_0201);
        ensure!(r.u64()? == 0x0807_0605_0403_0201);
        r.finish()?;
        Ok(())
    }

    #[test]
    fn truncation_on_every_primitive() {
        assert!(truncated(&BodyReader::new(&[]).u8()));
        assert!(truncated(&BodyReader::new(&[0]).u16()));
        assert!(truncated(&BodyReader::new(&[0; 3]).u32()));
        assert!(truncated(&BodyReader::new(&[0; 7]).u64()));
        assert!(truncated(&BodyReader::new(&[0; 15]).uuid()));
        assert!(truncated(&BodyReader::new(&[3, 0, b'a']).str()));
        assert!(truncated(&BodyReader::new(&[4, 0, 0, 0, 1]).doc()));
        assert!(truncated(&BodyReader::new(&[2, 0, 0, 0, b'a']).strs()));
    }

    #[test]
    fn bool_and_tag_accept_only_0_and_1() {
        assert_eq!(BodyReader::new(&[0]).bool().ok(), Some(false));
        assert_eq!(BodyReader::new(&[1]).bool().ok(), Some(true));
        assert!(matches!(
            BodyReader::new(&[2]).bool(),
            Err(ProtocolError::MalformedFrame(MalformedReason::InvalidBool))
        ));
        assert_eq!(BodyReader::new(&[1]).opt_tag().ok(), Some(true));
        assert!(matches!(
            BodyReader::new(&[2]).opt_tag(),
            Err(ProtocolError::MalformedFrame(MalformedReason::InvalidTag))
        ));
    }

    #[test]
    fn str_rejects_invalid_utf8() {
        assert!(matches!(
            BodyReader::new(&[2, 0, 0xC3, 0x28]).str(),
            Err(ProtocolError::MalformedFrame(MalformedReason::InvalidUtf8))
        ));
    }

    #[test]
    fn trailing_bytes_are_rejected() -> anyhow::Result<()> {
        let mut r = BodyReader::new(&[1, 2]);
        r.u8()?;
        ensure!(matches!(
            r.finish(),
            Err(ProtocolError::MalformedFrame(
                MalformedReason::TrailingBytes
            ))
        ));
        Ok(())
    }

    #[test]
    fn doc_is_validated() -> anyhow::Result<()> {
        ensure!(matches!(
            BodyReader::new(&[1, 0, 0, 0, 9]).doc(),
            Err(ProtocolError::InvalidDocument(_))
        ));
        let mut bytes = Vec::new();
        let mut b = DocumentBuilder::new(&mut bytes);
        b.key("a")?;
        b.int64(1)?;
        b.finish()?;
        let doc = DocumentRef::parse(&bytes)?;
        let mut body = Vec::new();
        BodyWriter::new(&mut body).doc(&doc)?;
        let mut r = BodyReader::new(&body);
        ensure!(r.doc()?.as_bytes() == bytes.as_slice());
        r.finish()?;
        Ok(())
    }

    #[test]
    fn writer_rejects_overlong_str() {
        let long = "a".repeat(usize::from(u16::MAX) + 1);
        let mut out = Vec::new();
        assert!(matches!(
            BodyWriter::new(&mut out).str(&long),
            Err(ProtocolError::LengthOverflow)
        ));
        let fits = "a".repeat(usize::from(u16::MAX));
        assert!(BodyWriter::new(&mut out).str(&fits).is_ok());
    }
}
