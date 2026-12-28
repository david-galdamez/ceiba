//! Response bodies of ADR 0018, one [`Response`] variant per response opcode.
//!
//! A decoded response borrows its strings and documents from the frame body.
//! The `MORE` flag lives in the frame header, not in the body, and only a
//! `Batch` may carry it. [`Response::decode`] takes it as an argument and
//! stores it in `Batch { more, .. }`; [`Response::more`] gives it back for the
//! header. The variant is the single place that holds it.

use super::body::{BodyReader, BodyWriter};
use super::error::{ErrorCode, MalformedReason, ProtocolError, TxnState};
use crate::document::{DocumentRef, Uuid};

/// Response opcodes of ADR 0018.
pub mod response_opcode {
    /// `Ok`.
    pub const OK: u8 = 0x80;
    /// `HelloOk`.
    pub const HELLO_OK: u8 = 0x81;
    /// `Pong`.
    pub const PONG: u8 = 0x82;
    /// `Id`.
    pub const ID: u8 = 0x83;
    /// `Found`.
    pub const FOUND: u8 = 0x84;
    /// `Deleted`.
    pub const DELETED: u8 = 0x85;
    /// `Count`.
    pub const COUNT: u8 = 0x86;
    /// `WriteResult`.
    pub const WRITE_RESULT: u8 = 0x87;
    /// `Batch`.
    pub const BATCH: u8 = 0x88;
    /// `Done`.
    pub const DONE: u8 = 0x89;
    /// `Text`.
    pub const TEXT: u8 = 0x8A;
    /// `Info`.
    pub const INFO: u8 = 0x8B;
    /// `Error`.
    pub const ERROR: u8 = 0xFF;
}

use response_opcode as op;

/// The documents of a `Batch`: `n` length-prefixed documents, borrowed from the
/// body. Documents are lent one at a time by [`BatchRef::docs`].
#[derive(Debug, Clone, Copy)]
pub struct BatchRef<'a> {
    count: u32,
    /// The `n` `doc` fields back to back (each with its `u32` length).
    bytes: &'a [u8],
}

impl<'a> BatchRef<'a> {
    /// Checks that `bytes` holds exactly `count` documents (each a `u32` length
    /// and an ADR 0008 document) and keeps them. This is the one validation
    /// pass; later iteration parses each document again to lend it.
    ///
    /// # Errors
    /// `MalformedFrame` for a truncated field or trailing bytes;
    /// `InvalidDocument` when a document does not parse.
    pub fn parse(count: u32, bytes: &'a [u8]) -> Result<Self, ProtocolError> {
        let mut r = BodyReader::new(bytes);
        for _ in 0..count {
            r.doc()?;
        }
        r.finish()?;
        Ok(Self { count, bytes })
    }

    /// Number of documents.
    #[must_use]
    pub const fn len(&self) -> u32 {
        self.count
    }

    /// Whether the batch has no documents.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Lends the documents one at a time, in order.
    #[must_use]
    pub const fn docs(&self) -> BatchDocs<'a> {
        BatchDocs {
            reader: BodyReader::new(self.bytes),
            left: self.count,
        }
    }
}

/// Iterator over the documents of a [`BatchRef`].
#[derive(Debug, Clone)]
pub struct BatchDocs<'a> {
    reader: BodyReader<'a>,
    left: u32,
}

impl<'a> Iterator for BatchDocs<'a> {
    type Item = Result<DocumentRef<'a>, ProtocolError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.left = self.left.checked_sub(1)?;
        Some(self.reader.doc())
    }
}

/// A server response. Each variant matches one opcode of ADR 0018.
#[derive(Debug, Clone)]
pub enum Response<'a> {
    /// The request succeeded and has nothing to return.
    Ok,
    /// Answer to `Hello`.
    HelloOk {
        /// The chosen protocol version.
        version: u16,
        /// Largest body the server accepts (`MAX_FRAME_BODY`).
        max_frame_body: u32,
        /// Size in bytes at which the server closes a batch.
        batch_target: u32,
        /// Server name, for logs.
        server: &'a str,
    },
    /// Answer to `Ping`.
    Pong,
    /// The `_id` of an inserted document.
    Id(Uuid),
    /// Answer to `FindById`: the document, if there is one.
    Found(Option<DocumentRef<'a>>),
    /// Answer to `DeleteById`: whether a document was deleted.
    Deleted(bool),
    /// A number of documents.
    Count(u64),
    /// Answer to `UpdateMany` and `UpdateOne`.
    WriteResult {
        /// Documents that matched the filter.
        matched: u64,
        /// Documents that were rewritten.
        modified: u64,
    },
    /// A group of documents of a stream.
    Batch {
        /// More batches follow: the `MORE` flag of the header.
        more: bool,
        /// The documents.
        docs: BatchRef<'a>,
    },
    /// The end of a stream.
    Done {
        /// Documents sent in the whole stream.
        total: u64,
    },
    /// A line of text (a plan).
    Text(&'a str),
    /// Key-value results of a maintenance command, as a document.
    Info(DocumentRef<'a>),
    /// The request failed.
    Error {
        /// The wire number. It is kept raw because a newer server may send a
        /// number this build does not know; see [`Response::error_code`].
        code: u16,
        /// Whether the client may retry the same request.
        retryable: bool,
        /// State of the connection's transaction.
        txn_state: TxnState,
        /// Text for people; never holds document values (ADR 0012).
        message: &'a str,
    },
}

impl<'a> Response<'a> {
    /// Builds an `Error` for a known code, with `retryable` taken from it.
    #[must_use]
    pub const fn error(code: ErrorCode, txn_state: TxnState, message: &'a str) -> Self {
        Self::Error {
            code: code.to_u16(),
            retryable: code.retryable(),
            txn_state,
            message,
        }
    }

    /// The code of an `Error`, or `None` for another variant or an unknown
    /// number.
    #[must_use]
    pub const fn error_code(&self) -> Option<ErrorCode> {
        match self {
            Self::Error { code, .. } => ErrorCode::from_u16(*code),
            _ => None,
        }
    }

    /// The opcode of this response.
    #[must_use]
    pub const fn opcode(&self) -> u8 {
        match self {
            Self::Ok => op::OK,
            Self::HelloOk { .. } => op::HELLO_OK,
            Self::Pong => op::PONG,
            Self::Id(_) => op::ID,
            Self::Found(_) => op::FOUND,
            Self::Deleted(_) => op::DELETED,
            Self::Count(_) => op::COUNT,
            Self::WriteResult { .. } => op::WRITE_RESULT,
            Self::Batch { .. } => op::BATCH,
            Self::Done { .. } => op::DONE,
            Self::Text(_) => op::TEXT,
            Self::Info(_) => op::INFO,
            Self::Error { .. } => op::ERROR,
        }
    }

    /// The `MORE` flag for the frame header: true only for a `Batch` that is
    /// not the last.
    #[must_use]
    pub const fn more(&self) -> bool {
        matches!(self, Self::Batch { more: true, .. })
    }

    /// Decodes the body of a response frame. The body must be read exactly.
    /// `more` is the `MORE` flag of the header.
    ///
    /// # Errors
    /// `UnknownOpcode` when `opcode` is not a response opcode; `MalformedFrame`
    /// for a truncated body, bad UTF-8, a bad `bool`, tag or `txn_state`,
    /// trailing bytes, or `more` on a response that is not a `Batch`;
    /// `InvalidDocument` when a `doc` does not parse.
    pub fn decode(opcode: u8, more: bool, body: &'a [u8]) -> Result<Self, ProtocolError> {
        if more && opcode != op::BATCH {
            return Err(MalformedReason::UnexpectedMore.into());
        }
        let mut r = BodyReader::new(body);
        let resp = match opcode {
            op::OK => Self::Ok,
            op::HELLO_OK => Self::HelloOk {
                version: r.u16()?,
                max_frame_body: r.u32()?,
                batch_target: r.u32()?,
                server: r.str()?,
            },
            op::PONG => Self::Pong,
            op::ID => Self::Id(r.uuid()?),
            op::FOUND => Self::Found(if r.opt_tag()? { Some(r.doc()?) } else { None }),
            op::DELETED => Self::Deleted(r.bool()?),
            op::COUNT => Self::Count(r.u64()?),
            op::WRITE_RESULT => Self::WriteResult {
                matched: r.u64()?,
                modified: r.u64()?,
            },
            op::BATCH => {
                let count = r.u32()?;
                let docs = Self::batch_docs(&mut r, body, count)?;
                Self::Batch { more, docs }
            }
            op::DONE => Self::Done { total: r.u64()? },
            op::TEXT => Self::Text(r.str()?),
            op::INFO => Self::Info(r.doc()?),
            op::ERROR => Self::Error {
                code: r.u16()?,
                retryable: r.bool()?,
                txn_state: TxnState::from_u8(r.u8()?).ok_or(MalformedReason::InvalidTxnState)?,
                message: r.str()?,
            },
            other => return Err(ProtocolError::UnknownOpcode(other)),
        };
        r.finish()?;
        Ok(resp)
    }

    /// Reads `count` documents from `r` and returns them as a [`BatchRef`] that
    /// borrows the same bytes from `body`.
    fn batch_docs(
        r: &mut BodyReader<'a>,
        body: &'a [u8],
        count: u32,
    ) -> Result<BatchRef<'a>, ProtocolError> {
        let before = r.remaining();
        let start = body
            .len()
            .checked_sub(before)
            .ok_or(MalformedReason::Truncated)?;
        for _ in 0..count {
            r.doc()?;
        }
        let used = before
            .checked_sub(r.remaining())
            .ok_or(MalformedReason::Truncated)?;
        let end = start.checked_add(used).ok_or(MalformedReason::Truncated)?;
        let bytes = body.get(start..end).ok_or(MalformedReason::Truncated)?;
        Ok(BatchRef { count, bytes })
    }

    /// Appends the body of this response and returns its opcode. The caller
    /// sets the header `MORE` flag from [`Response::more`].
    ///
    /// # Errors
    /// `LengthOverflow` when a `str` or `doc` is too long for its length prefix.
    pub fn encode(&self, w: &mut BodyWriter<'_>) -> Result<u8, ProtocolError> {
        match self {
            Self::Ok | Self::Pong => {}
            Self::HelloOk {
                version,
                max_frame_body,
                batch_target,
                server,
            } => {
                w.u16(*version);
                w.u32(*max_frame_body);
                w.u32(*batch_target);
                w.str(server)?;
            }
            Self::Id(id) => w.uuid(id),
            Self::Found(doc) => {
                w.opt_tag(doc.is_some());
                if let Some(d) = doc {
                    w.doc(d)?;
                }
            }
            Self::Deleted(b) => w.bool(*b),
            Self::Count(n) => w.u64(*n),
            Self::WriteResult { matched, modified } => {
                w.u64(*matched);
                w.u64(*modified);
            }
            Self::Batch { docs, .. } => {
                w.u32(docs.count);
                for d in docs.docs() {
                    w.doc(&d?)?;
                }
            }
            Self::Done { total } => w.u64(*total),
            Self::Text(s) => w.str(s)?,
            Self::Info(d) => w.doc(d)?,
            Self::Error {
                code,
                retryable,
                txn_state,
                message,
            } => {
                w.u16(*code);
                w.bool(*retryable);
                w.u8(txn_state.to_u8());
                w.str(message)?;
            }
        }
        Ok(self.opcode())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::DocumentBuilder;
    use anyhow::ensure;

    fn doc_bytes(n: i64) -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut b = DocumentBuilder::new(&mut out);
        b.key("a")?;
        b.int64(n)?;
        b.finish()?;
        Ok(out)
    }

    fn encode(resp: &Response<'_>) -> anyhow::Result<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        let op = resp.encode(&mut BodyWriter::new(&mut out))?;
        Ok((op, out))
    }

    fn batch_bytes(docs: &[Vec<u8>]) -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut w = BodyWriter::new(&mut out);
        for d in docs {
            w.doc(&DocumentRef::parse(d)?)?;
        }
        Ok(out)
    }

    #[test]
    fn every_variant_round_trips_and_truncation_fails() -> anyhow::Result<()> {
        let d1 = doc_bytes(1)?;
        let d2 = doc_bytes(2)?;
        let doc = DocumentRef::parse(&d1)?;
        let packed = batch_bytes(&[d1.clone(), d2])?;
        let batch = BatchRef::parse(2, &packed)?;
        let samples = [
            Response::Ok,
            Response::HelloOk {
                version: 1,
                max_frame_body: 77,
                batch_target: 88,
                server: "s",
            },
            Response::Pong,
            Response::Id(Uuid::from_bytes([5; 16])),
            Response::Found(None),
            Response::Found(Some(doc)),
            Response::Deleted(true),
            Response::Count(9),
            Response::WriteResult {
                matched: 3,
                modified: 2,
            },
            Response::Batch {
                more: true,
                docs: batch,
            },
            Response::Batch {
                more: false,
                docs: BatchRef::parse(0, &[])?,
            },
            Response::Done { total: 4 },
            Response::Text("plan"),
            Response::Info(doc),
            Response::error(ErrorCode::LockTimeout, TxnState::Open, "busy"),
            // An unknown number must survive decode and encode.
            Response::Error {
                code: 999,
                retryable: false,
                txn_state: TxnState::Lost,
                message: "",
            },
        ];
        let mut seen = std::collections::BTreeSet::new();
        for resp in &samples {
            let (op, body) = encode(resp)?;
            ensure!(op == resp.opcode());
            seen.insert(op);
            let back = Response::decode(op, resp.more(), &body)?;
            let (op2, body2) = encode(&back)?;
            ensure!(op2 == op && body2 == body && back.more() == resp.more());
            for cut in 0..body.len() {
                let prefix = body.get(..cut).unwrap_or_default();
                ensure!(
                    Response::decode(op, resp.more(), prefix).is_err(),
                    "prefix {cut} of {resp:?} decoded"
                );
            }
            let mut longer = body.clone();
            longer.push(0);
            ensure!(matches!(
                Response::decode(op, resp.more(), &longer),
                Err(ProtocolError::MalformedFrame(
                    MalformedReason::TrailingBytes
                ))
            ));
        }
        ensure!(seen.len() == 13, "every opcode is covered");
        Ok(())
    }

    #[test]
    fn known_bytes() -> anyhow::Result<()> {
        let (op, body) = encode(&Response::HelloOk {
            version: 1,
            max_frame_body: 2,
            batch_target: 3,
            server: "ab",
        })?;
        ensure!(op == 0x81);
        ensure!(body == [1, 0, 2, 0, 0, 0, 3, 0, 0, 0, 2, 0, b'a', b'b']);

        let (op, body) = encode(&Response::error(
            ErrorCode::LockTimeout,
            TxnState::Doomed,
            "x",
        ))?;
        ensure!(op == 0xFF);
        // 405 = 0x0195, retryable, doomed, "x".
        ensure!(body == [0x95, 0x01, 1, 2, 1, 0, b'x']);

        let (op, body) = encode(&Response::WriteResult {
            matched: 1,
            modified: 2,
        })?;
        ensure!(op == 0x87);
        ensure!(body == [1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0]);
        Ok(())
    }

    #[test]
    fn batch_lends_documents_in_order() -> anyhow::Result<()> {
        let docs = [doc_bytes(1)?, doc_bytes(2)?, doc_bytes(3)?];
        let mut body = 3u32.to_le_bytes().to_vec();
        body.extend_from_slice(&batch_bytes(&docs)?);
        let resp = Response::decode(response_opcode::BATCH, true, &body)?;
        let Response::Batch { more, docs: batch } = resp else {
            anyhow::bail!("not a batch");
        };
        ensure!(more && batch.len() == 3 && !batch.is_empty());
        let got: Vec<&[u8]> = batch
            .docs()
            .map(|d| d.map(|d| d.as_bytes()))
            .collect::<Result<_, _>>()?;
        ensure!(got.len() == 3);
        for (g, want) in got.iter().zip(&docs) {
            ensure!(*g == want.as_slice());
        }
        Ok(())
    }

    #[test]
    fn batch_count_larger_than_body_is_truncated() {
        // Claims 1000 documents with none present: no allocation, just an error.
        let body = 1000u32.to_le_bytes();
        assert!(matches!(
            Response::decode(response_opcode::BATCH, false, &body),
            Err(ProtocolError::MalformedFrame(MalformedReason::Truncated))
        ));
    }

    #[test]
    fn batch_with_an_invalid_document_is_rejected() {
        let mut body = 1u32.to_le_bytes().to_vec();
        body.extend_from_slice(&[1, 0, 0, 0, 9]);
        assert!(matches!(
            Response::decode(response_opcode::BATCH, false, &body),
            Err(ProtocolError::InvalidDocument(_))
        ));
    }

    #[test]
    fn more_is_only_valid_on_a_batch() -> anyhow::Result<()> {
        for op in [op::OK, op::PONG, op::DONE, op::ERROR, op::TEXT] {
            ensure!(matches!(
                Response::decode(op, true, &[]),
                Err(ProtocolError::MalformedFrame(
                    MalformedReason::UnexpectedMore
                ))
            ));
        }
        ensure!(Response::decode(op::BATCH, true, &[0, 0, 0, 0]).is_ok());
        Ok(())
    }

    #[test]
    fn bad_tags_bools_utf8_and_states() {
        // Found with tag 2.
        assert!(matches!(
            Response::decode(op::FOUND, false, &[2]),
            Err(ProtocolError::MalformedFrame(MalformedReason::InvalidTag))
        ));
        // Deleted with bool 2.
        assert!(matches!(
            Response::decode(op::DELETED, false, &[2]),
            Err(ProtocolError::MalformedFrame(MalformedReason::InvalidBool))
        ));
        // Text with invalid UTF-8.
        assert!(matches!(
            Response::decode(op::TEXT, false, &[2, 0, 0xC3, 0x28]),
            Err(ProtocolError::MalformedFrame(MalformedReason::InvalidUtf8))
        ));
        // Info with a document that does not parse.
        assert!(matches!(
            Response::decode(op::INFO, false, &[1, 0, 0, 0, 9]),
            Err(ProtocolError::InvalidDocument(_))
        ));
        // Error with txn_state 4, and with retryable 2.
        assert!(matches!(
            Response::decode(op::ERROR, false, &[1, 0, 0, 4, 0, 0]),
            Err(ProtocolError::MalformedFrame(
                MalformedReason::InvalidTxnState
            ))
        ));
        assert!(matches!(
            Response::decode(op::ERROR, false, &[1, 0, 2, 0, 0, 0]),
            Err(ProtocolError::MalformedFrame(MalformedReason::InvalidBool))
        ));
    }

    #[test]
    fn unknown_opcode_is_typed() {
        for o in [0x00, 0x01, 0x7F, 0x8C, 0xFE] {
            assert!(matches!(
                Response::decode(o, false, &[]),
                Err(ProtocolError::UnknownOpcode(x)) if x == o
            ));
        }
    }

    #[test]
    fn error_helper_and_code_lookup() -> anyhow::Result<()> {
        let r = Response::error(ErrorCode::NotFound, TxnState::None, "m");
        ensure!(r.error_code() == Some(ErrorCode::NotFound));
        ensure!(matches!(
            r,
            Response::Error {
                retryable: false,
                ..
            }
        ));
        let r = Response::error(ErrorCode::LockTimeout, TxnState::None, "m");
        ensure!(matches!(
            r,
            Response::Error {
                retryable: true,
                ..
            }
        ));
        ensure!(Response::Ok.error_code().is_none());
        Ok(())
    }
}
