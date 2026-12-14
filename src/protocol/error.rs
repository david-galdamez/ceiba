//! Typed errors for the protocol codec (ADR 0018).

use crate::document::DocumentError;

/// Why a frame or a body is malformed. Each reason maps to the wire error
/// `MalformedFrame` (101) in a later step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MalformedReason {
    /// The input ends before the field is complete.
    #[error("input is truncated")]
    Truncated,
    /// A header flag bit other than `MORE` is set.
    #[error("unknown flag bits are set")]
    UnknownFlags,
    /// The reserved header field is not 0.
    #[error("reserved field is not zero")]
    ReservedNotZero,
    /// A `bool` byte is neither 0 nor 1.
    #[error("bool is not 0 or 1")]
    InvalidBool,
    /// An `opt` tag byte is neither 0 nor 1.
    #[error("option tag is not 0 or 1")]
    InvalidTag,
    /// A `str` is not valid UTF-8.
    #[error("string is not valid UTF-8")]
    InvalidUtf8,
    /// Bytes remain after the last field of a body.
    #[error("trailing bytes after the last field")]
    TrailingBytes,
}

/// Errors from encoding and decoding frames and bodies.
#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    /// The frame or body breaks a rule of ADR 0018.
    #[error("Malformed frame: {0}")]
    MalformedFrame(#[from] MalformedReason),
    /// `body_len` is larger than `MAX_FRAME_BODY`. The reader cannot find the
    /// next frame, so the connection must be closed.
    #[error("Frame body of {len} bytes is larger than {max}")]
    FrameTooLarge {
        /// The announced body length.
        len: u32,
        /// The limit, `MAX_FRAME_BODY`.
        max: usize,
    },
    /// A `doc` field does not parse as an ADR 0008 document.
    #[error("Invalid document: {0}")]
    InvalidDocument(#[from] DocumentError),
    /// The opcode of a request frame is not in ADR 0018. The frame is intact,
    /// so the server answers `UnknownOpcode` (103) and keeps the connection.
    #[error("Unknown opcode {0:#04x}")]
    UnknownOpcode(u8),
    /// A value is too long for its length prefix (a `str` or `strs` over
    /// `u16::MAX`, a `doc` over `u32::MAX`). Only the writer returns this.
    #[error("Value too long for its length prefix")]
    LengthOverflow,
}
