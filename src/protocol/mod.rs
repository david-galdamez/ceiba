//! Wire protocol, version 1 (ADR 0018): the frame header and the body
//! primitives, requests, responses and error codes.

pub mod body;
pub mod error;
pub mod frame;
pub mod request;
pub mod response;

pub use body::{BodyReader, BodyWriter};
pub use error::{
    ErrorCode, MalformedReason, ProtocolError, TxnState, classify_btree, classify_catalog,
    classify_document, classify_pager, classify_query, classify_wal,
};
pub use frame::{FLAG_MORE, FrameHeader, HEADER_LEN, MAX_FRAME_BODY};
pub use request::{FindRequest, Request, opcode};
pub use response::{BatchDocs, BatchRef, Response, response_opcode};
