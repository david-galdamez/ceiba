//! The 12-byte frame header of ADR 0018.
//!
//! ```text
//! offset size field
//!      0    4 body_len   u32 LE, body length without the header
//!      4    1 opcode     u8
//!      5    1 flags      u8, bit 0 is MORE
//!      6    2 reserved   u16, must be 0
//!      8    4 request_id u32 LE
//! ```

use super::error::{MalformedReason, ProtocolError};
use crate::document::MAX_DOCUMENT_SIZE;

/// Size of the frame header in bytes.
pub const HEADER_LEN: usize = 12;

/// Largest body a frame may carry: a maximum document plus 64 KiB for the
/// other fields.
pub const MAX_FRAME_BODY: usize = MAX_DOCUMENT_SIZE + 64 * 1024;

/// Flag bit 0: more frames of the same reply follow (responses only).
pub const FLAG_MORE: u8 = 0b0000_0001;

/// A decoded frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    /// Length of the body that follows, at most `MAX_FRAME_BODY`.
    pub body_len: u32,
    /// Request or response opcode. Unknown opcodes are decided by a later layer.
    pub opcode: u8,
    /// The `MORE` flag.
    pub more: bool,
    /// Chosen by the client and echoed by the server; 0 means unsolicited.
    pub request_id: u32,
}

impl FrameHeader {
    /// Encodes the header into its 12 bytes.
    #[must_use]
    pub const fn encode(&self) -> [u8; HEADER_LEN] {
        let [l0, l1, l2, l3] = self.body_len.to_le_bytes();
        let [i0, i1, i2, i3] = self.request_id.to_le_bytes();
        let flags = if self.more { FLAG_MORE } else { 0 };
        [l0, l1, l2, l3, self.opcode, flags, 0, 0, i0, i1, i2, i3]
    }

    /// Decodes a header from the first 12 bytes of `bytes`. Extra bytes are
    /// ignored. The length is checked here, before the caller allocates a body.
    ///
    /// # Errors
    /// `MalformedFrame` for short input, unknown flag bits or a nonzero
    /// reserved field; `FrameTooLarge` when `body_len` exceeds `MAX_FRAME_BODY`.
    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let head = bytes.get(..HEADER_LEN).ok_or(MalformedReason::Truncated)?;
        let &[l0, l1, l2, l3, opcode, flags, r0, r1, i0, i1, i2, i3] = head else {
            return Err(MalformedReason::Truncated.into());
        };
        if flags & !FLAG_MORE != 0 {
            return Err(MalformedReason::UnknownFlags.into());
        }
        if r0 != 0 || r1 != 0 {
            return Err(MalformedReason::ReservedNotZero.into());
        }
        let body_len = u32::from_le_bytes([l0, l1, l2, l3]);
        if usize::try_from(body_len).map_or(true, |n| n > MAX_FRAME_BODY) {
            return Err(ProtocolError::FrameTooLarge {
                len: body_len,
                max: MAX_FRAME_BODY,
            });
        }
        Ok(Self {
            body_len,
            opcode,
            more: flags & FLAG_MORE != 0,
            request_id: u32::from_le_bytes([i0, i1, i2, i3]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(len: u32, opcode: u8, flags: u8, reserved: u16, id: u32) -> Vec<u8> {
        let mut v = len.to_le_bytes().to_vec();
        v.push(opcode);
        v.push(flags);
        v.extend(reserved.to_le_bytes());
        v.extend(id.to_le_bytes());
        v
    }

    #[test]
    fn layout_is_fixed() {
        let h = FrameHeader {
            body_len: 0x0003_0201,
            opcode: 0x24,
            more: true,
            request_id: 0x0807_0605,
        };
        let bytes = h.encode();
        assert_eq!(bytes, [1, 2, 3, 0, 0x24, 1, 0, 0, 5, 6, 7, 8]);
        assert_eq!(FrameHeader::decode(&bytes).ok(), Some(h));
    }

    #[test]
    fn max_frame_body_value() {
        assert_eq!(MAX_FRAME_BODY, 16 * 1024 * 1024 + 64 * 1024);
    }

    #[test]
    fn body_limit_boundary() {
        let max = u32::try_from(MAX_FRAME_BODY).unwrap_or(u32::MAX);
        assert!(FrameHeader::decode(&raw(max, 1, 0, 0, 0)).is_ok());
        assert!(matches!(
            FrameHeader::decode(&raw(max + 1, 1, 0, 0, 0)),
            Err(ProtocolError::FrameTooLarge { .. })
        ));
        assert!(matches!(
            FrameHeader::decode(&raw(u32::MAX, 1, 0, 0, 0)),
            Err(ProtocolError::FrameTooLarge { .. })
        ));
    }

    #[test]
    fn rejects_unknown_flag_bits() {
        for bit in 1..8 {
            let r = FrameHeader::decode(&raw(0, 1, 1 << bit, 0, 0));
            assert!(matches!(
                r,
                Err(ProtocolError::MalformedFrame(MalformedReason::UnknownFlags))
            ));
        }
    }

    #[test]
    fn rejects_reserved_bits() {
        for reserved in [1u16, 0x0100, 0xFFFF] {
            let r = FrameHeader::decode(&raw(0, 1, 0, reserved, 0));
            assert!(matches!(
                r,
                Err(ProtocolError::MalformedFrame(
                    MalformedReason::ReservedNotZero
                ))
            ));
        }
    }

    #[test]
    fn rejects_short_input() {
        let full = raw(0, 1, 0, 0, 7);
        for n in 0..HEADER_LEN {
            let r = FrameHeader::decode(full.get(..n).unwrap_or(&[]));
            assert!(matches!(
                r,
                Err(ProtocolError::MalformedFrame(MalformedReason::Truncated))
            ));
        }
    }

    #[test]
    fn ignores_bytes_after_the_header() {
        let mut v = raw(3, 2, 0, 0, 9);
        v.extend([1, 2, 3]);
        assert_eq!(FrameHeader::decode(&v).map(|h| h.body_len).ok(), Some(3));
    }
}
