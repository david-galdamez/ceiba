//! Wire protocol, version 1 (ADR 0018): the frame header and the body
//! primitives. Requests, responses and error codes are added by later steps.

pub mod body;
pub mod error;
pub mod frame;

pub use body::{BodyReader, BodyWriter};
pub use error::{MalformedReason, ProtocolError};
pub use frame::{FLAG_MORE, FrameHeader, HEADER_LEN, MAX_FRAME_BODY};
