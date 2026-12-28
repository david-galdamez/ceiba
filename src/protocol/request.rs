//! Request bodies of ADR 0018, one [`Request`] variant per request opcode.
//!
//! A decoded request borrows its strings and documents from the frame body, so
//! it lives no longer than the buffer it was read from. Decoding only parses:
//! checking the `Hello` magic and version range is the handshake's job.

use super::body::{BodyReader, BodyWriter};
use super::error::ProtocolError;
use crate::document::{DocumentRef, Uuid};

/// Request opcodes of ADR 0018.
pub mod opcode {
    /// `Hello`.
    pub const HELLO: u8 = 0x01;
    /// `Ping`.
    pub const PING: u8 = 0x02;
    /// `CreateModel`.
    pub const CREATE_MODEL: u8 = 0x10;
    /// `DropModel`.
    pub const DROP_MODEL: u8 = 0x11;
    /// `ListModels`.
    pub const LIST_MODELS: u8 = 0x12;
    /// `Insert`.
    pub const INSERT: u8 = 0x20;
    /// `Replace`.
    pub const REPLACE: u8 = 0x21;
    /// `FindById`.
    pub const FIND_BY_ID: u8 = 0x22;
    /// `DeleteById`.
    pub const DELETE_BY_ID: u8 = 0x23;
    /// `Find`.
    pub const FIND: u8 = 0x24;
    /// `Count`.
    pub const COUNT: u8 = 0x25;
    /// `Explain`.
    pub const EXPLAIN: u8 = 0x26;
    /// `Aggregate`.
    pub const AGGREGATE: u8 = 0x27;
    /// `UpdateMany`.
    pub const UPDATE_MANY: u8 = 0x28;
    /// `UpdateOne`.
    pub const UPDATE_ONE: u8 = 0x29;
    /// `DeleteMany`.
    pub const DELETE_MANY: u8 = 0x2A;
    /// `CreateIndex`.
    pub const CREATE_INDEX: u8 = 0x30;
    /// `DropIndex`.
    pub const DROP_INDEX: u8 = 0x31;
    /// `ListIndexes`.
    pub const LIST_INDEXES: u8 = 0x32;
    /// `Begin`.
    pub const BEGIN: u8 = 0x40;
    /// `Commit`.
    pub const COMMIT: u8 = 0x41;
    /// `Abort`.
    pub const ABORT: u8 = 0x42;
    /// `BeginRead`.
    pub const BEGIN_READ: u8 = 0x43;
    /// `Checkpoint`.
    pub const CHECKPOINT: u8 = 0x50;
    /// `Stats`.
    pub const STATS: u8 = 0x51;
    /// `Verify`.
    pub const VERIFY: u8 = 0x52;
}

/// The body shared by `Find` and `Explain`.
#[derive(Debug, Clone, Copy)]
pub struct FindRequest<'a> {
    /// Model name.
    pub model: &'a str,
    /// Filter document.
    pub filter: DocumentRef<'a>,
    /// Optional projection document.
    pub projection: Option<DocumentRef<'a>>,
    /// Documents to skip.
    pub skip: u64,
    /// Optional maximum number of documents.
    pub limit: Option<u64>,
    /// Scan in reverse order.
    pub reverse: bool,
}

impl<'a> FindRequest<'a> {
    fn decode(r: &mut BodyReader<'a>) -> Result<Self, ProtocolError> {
        let model = r.str()?;
        let filter = r.doc()?;
        let projection = if r.opt_tag()? { Some(r.doc()?) } else { None };
        let skip = r.u64()?;
        let limit = if r.opt_tag()? { Some(r.u64()?) } else { None };
        let reverse = r.bool()?;
        Ok(Self {
            model,
            filter,
            projection,
            skip,
            limit,
            reverse,
        })
    }

    fn encode(&self, w: &mut BodyWriter<'_>) -> Result<(), ProtocolError> {
        w.str(self.model)?;
        w.doc(&self.filter)?;
        w.opt_tag(self.projection.is_some());
        if let Some(p) = &self.projection {
            w.doc(p)?;
        }
        w.u64(self.skip);
        w.opt_tag(self.limit.is_some());
        if let Some(l) = self.limit {
            w.u64(l);
        }
        w.bool(self.reverse);
        Ok(())
    }
}

/// A client request. Each variant matches one opcode of ADR 0018.
#[derive(Debug, Clone)]
pub enum Request<'a> {
    /// Opens the connection and proposes a version range.
    Hello {
        /// Must be `b"CEIB"`; the handshake checks it.
        magic: [u8; 4],
        /// Lowest version the client speaks.
        min_version: u16,
        /// Highest version the client speaks.
        max_version: u16,
        /// Client name, for logs.
        client: &'a str,
    },
    /// Liveness check.
    Ping,
    /// Creates a model, with an optional schema.
    CreateModel {
        /// Model name.
        name: &'a str,
        /// Optional schema document.
        schema: Option<DocumentRef<'a>>,
    },
    /// Drops a model.
    DropModel {
        /// Model name.
        name: &'a str,
    },
    /// Lists the models.
    ListModels,
    /// Inserts a document that already has a uuid `_id`.
    Insert {
        /// Model name.
        model: &'a str,
        /// The document.
        doc: DocumentRef<'a>,
    },
    /// Replaces the document with the same `_id`.
    Replace {
        /// Model name.
        model: &'a str,
        /// The new document; its `_id` selects the target.
        doc: DocumentRef<'a>,
    },
    /// Reads one document by `_id`.
    FindById {
        /// Model name.
        model: &'a str,
        /// The `_id`.
        id: Uuid,
    },
    /// Deletes one document by `_id`.
    DeleteById {
        /// Model name.
        model: &'a str,
        /// The `_id`.
        id: Uuid,
    },
    /// Streams the documents that match a filter.
    Find(FindRequest<'a>),
    /// Counts the documents that match an optional filter.
    Count {
        /// Model name.
        model: &'a str,
        /// Optional filter; absent counts every document.
        filter: Option<DocumentRef<'a>>,
    },
    /// Returns the plan of a `Find` without running it.
    Explain(FindRequest<'a>),
    /// Runs an aggregation pipeline.
    Aggregate {
        /// Model name.
        model: &'a str,
        /// Document `{"pipeline": [...]}`.
        pipeline: DocumentRef<'a>,
        /// Return the plan instead of the documents.
        explain: bool,
    },
    /// Updates every matching document.
    UpdateMany {
        /// Model name.
        model: &'a str,
        /// Filter document.
        filter: DocumentRef<'a>,
        /// Update document.
        update: DocumentRef<'a>,
    },
    /// Updates the first matching document.
    UpdateOne {
        /// Model name.
        model: &'a str,
        /// Filter document.
        filter: DocumentRef<'a>,
        /// Update document.
        update: DocumentRef<'a>,
    },
    /// Deletes every matching document.
    DeleteMany {
        /// Model name.
        model: &'a str,
        /// Filter document.
        filter: DocumentRef<'a>,
    },
    /// Creates an index.
    CreateIndex {
        /// Model name.
        model: &'a str,
        /// Index name.
        name: &'a str,
        /// Indexed field paths.
        fields: Vec<&'a str>,
        /// Reject duplicate keys.
        unique: bool,
    },
    /// Drops an index.
    DropIndex {
        /// Model name.
        model: &'a str,
        /// Index name.
        name: &'a str,
    },
    /// Lists the indexes of a model.
    ListIndexes {
        /// Model name.
        model: &'a str,
    },
    /// Starts a transaction.
    Begin,
    /// Commits the transaction.
    Commit,
    /// Aborts the transaction.
    Abort,
    /// Starts a read-only transaction that holds one snapshot (ADR 0019).
    BeginRead,
    /// Forces a WAL checkpoint.
    Checkpoint,
    /// Returns buffer pool counters.
    Stats,
    /// Verifies the B+Tree invariants.
    Verify,
}

impl<'a> Request<'a> {
    /// The opcode of this request.
    #[must_use]
    pub const fn opcode(&self) -> u8 {
        match self {
            Self::Hello { .. } => opcode::HELLO,
            Self::Ping => opcode::PING,
            Self::CreateModel { .. } => opcode::CREATE_MODEL,
            Self::DropModel { .. } => opcode::DROP_MODEL,
            Self::ListModels => opcode::LIST_MODELS,
            Self::Insert { .. } => opcode::INSERT,
            Self::Replace { .. } => opcode::REPLACE,
            Self::FindById { .. } => opcode::FIND_BY_ID,
            Self::DeleteById { .. } => opcode::DELETE_BY_ID,
            Self::Find(_) => opcode::FIND,
            Self::Count { .. } => opcode::COUNT,
            Self::Explain(_) => opcode::EXPLAIN,
            Self::Aggregate { .. } => opcode::AGGREGATE,
            Self::UpdateMany { .. } => opcode::UPDATE_MANY,
            Self::UpdateOne { .. } => opcode::UPDATE_ONE,
            Self::DeleteMany { .. } => opcode::DELETE_MANY,
            Self::CreateIndex { .. } => opcode::CREATE_INDEX,
            Self::DropIndex { .. } => opcode::DROP_INDEX,
            Self::ListIndexes { .. } => opcode::LIST_INDEXES,
            Self::Begin => opcode::BEGIN,
            Self::Commit => opcode::COMMIT,
            Self::Abort => opcode::ABORT,
            Self::BeginRead => opcode::BEGIN_READ,
            Self::Checkpoint => opcode::CHECKPOINT,
            Self::Stats => opcode::STATS,
            Self::Verify => opcode::VERIFY,
        }
    }

    /// Decodes the body of a request frame. The body must be read exactly.
    ///
    /// # Errors
    /// `UnknownOpcode` when `op` is not a request opcode; `MalformedFrame` for
    /// a truncated body, bad UTF-8, a bad `bool` or tag, or trailing bytes;
    /// `InvalidDocument` when a `doc` does not parse.
    pub fn decode(op: u8, body: &'a [u8]) -> Result<Self, ProtocolError> {
        let mut r = BodyReader::new(body);
        let req = match op {
            opcode::HELLO => Self::Hello {
                magic: [r.u8()?, r.u8()?, r.u8()?, r.u8()?],
                min_version: r.u16()?,
                max_version: r.u16()?,
                client: r.str()?,
            },
            opcode::PING => Self::Ping,
            opcode::CREATE_MODEL => Self::CreateModel {
                name: r.str()?,
                schema: if r.opt_tag()? { Some(r.doc()?) } else { None },
            },
            opcode::DROP_MODEL => Self::DropModel { name: r.str()? },
            opcode::LIST_MODELS => Self::ListModels,
            opcode::INSERT => Self::Insert {
                model: r.str()?,
                doc: r.doc()?,
            },
            opcode::REPLACE => Self::Replace {
                model: r.str()?,
                doc: r.doc()?,
            },
            opcode::FIND_BY_ID => Self::FindById {
                model: r.str()?,
                id: r.uuid()?,
            },
            opcode::DELETE_BY_ID => Self::DeleteById {
                model: r.str()?,
                id: r.uuid()?,
            },
            opcode::FIND => Self::Find(FindRequest::decode(&mut r)?),
            opcode::COUNT => Self::Count {
                model: r.str()?,
                filter: if r.opt_tag()? { Some(r.doc()?) } else { None },
            },
            opcode::EXPLAIN => Self::Explain(FindRequest::decode(&mut r)?),
            opcode::AGGREGATE => Self::Aggregate {
                model: r.str()?,
                pipeline: r.doc()?,
                explain: r.bool()?,
            },
            opcode::UPDATE_MANY => Self::UpdateMany {
                model: r.str()?,
                filter: r.doc()?,
                update: r.doc()?,
            },
            opcode::UPDATE_ONE => Self::UpdateOne {
                model: r.str()?,
                filter: r.doc()?,
                update: r.doc()?,
            },
            opcode::DELETE_MANY => Self::DeleteMany {
                model: r.str()?,
                filter: r.doc()?,
            },
            opcode::CREATE_INDEX => Self::CreateIndex {
                model: r.str()?,
                name: r.str()?,
                fields: r.strs()?,
                unique: r.bool()?,
            },
            opcode::DROP_INDEX => Self::DropIndex {
                model: r.str()?,
                name: r.str()?,
            },
            opcode::LIST_INDEXES => Self::ListIndexes { model: r.str()? },
            opcode::BEGIN => Self::Begin,
            opcode::COMMIT => Self::Commit,
            opcode::ABORT => Self::Abort,
            opcode::BEGIN_READ => Self::BeginRead,
            opcode::CHECKPOINT => Self::Checkpoint,
            opcode::STATS => Self::Stats,
            opcode::VERIFY => Self::Verify,
            other => return Err(ProtocolError::UnknownOpcode(other)),
        };
        r.finish()?;
        Ok(req)
    }

    /// Appends the body of this request and returns its opcode.
    ///
    /// # Errors
    /// `LengthOverflow` when a `str`, `strs` or `doc` is too long for its
    /// length prefix.
    pub fn encode(&self, w: &mut BodyWriter<'_>) -> Result<u8, ProtocolError> {
        match self {
            Self::Hello {
                magic,
                min_version,
                max_version,
                client,
            } => {
                for b in magic {
                    w.u8(*b);
                }
                w.u16(*min_version);
                w.u16(*max_version);
                w.str(client)?;
            }
            Self::Ping
            | Self::ListModels
            | Self::Begin
            | Self::Commit
            | Self::Abort
            | Self::BeginRead
            | Self::Checkpoint
            | Self::Stats
            | Self::Verify => {}
            Self::CreateModel { name, schema } => {
                w.str(name)?;
                w.opt_tag(schema.is_some());
                if let Some(s) = schema {
                    w.doc(s)?;
                }
            }
            Self::DropModel { name } => w.str(name)?,
            Self::Insert { model, doc } | Self::Replace { model, doc } => {
                w.str(model)?;
                w.doc(doc)?;
            }
            Self::FindById { model, id } | Self::DeleteById { model, id } => {
                w.str(model)?;
                w.uuid(id);
            }
            Self::Find(f) | Self::Explain(f) => f.encode(w)?,
            Self::Count { model, filter } => {
                w.str(model)?;
                w.opt_tag(filter.is_some());
                if let Some(f) = filter {
                    w.doc(f)?;
                }
            }
            Self::Aggregate {
                model,
                pipeline,
                explain,
            } => {
                w.str(model)?;
                w.doc(pipeline)?;
                w.bool(*explain);
            }
            Self::UpdateMany {
                model,
                filter,
                update,
            }
            | Self::UpdateOne {
                model,
                filter,
                update,
            } => {
                w.str(model)?;
                w.doc(filter)?;
                w.doc(update)?;
            }
            Self::DeleteMany { model, filter } => {
                w.str(model)?;
                w.doc(filter)?;
            }
            Self::CreateIndex {
                model,
                name,
                fields,
                unique,
            } => {
                w.str(model)?;
                w.str(name)?;
                w.strs(fields)?;
                w.bool(*unique);
            }
            Self::DropIndex { model, name } => {
                w.str(model)?;
                w.str(name)?;
            }
            Self::ListIndexes { model } => w.str(model)?,
        }
        Ok(self.opcode())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::DocumentBuilder;
    use crate::protocol::error::MalformedReason;
    use anyhow::ensure;

    /// `{}` as ADR 0008 bytes.
    fn empty_doc() -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        DocumentBuilder::new(&mut out).finish()?;
        Ok(out)
    }

    fn encode(req: &Request<'_>) -> anyhow::Result<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        let op = req.encode(&mut BodyWriter::new(&mut out))?;
        Ok((op, out))
    }

    /// Every request, with a known set of fields.
    fn samples(doc: DocumentRef<'_>) -> Vec<Request<'_>> {
        let id = Uuid::from_bytes([7; 16]);
        let find = FindRequest {
            model: "m",
            filter: doc,
            projection: Some(doc),
            skip: 3,
            limit: Some(9),
            reverse: true,
        };
        vec![
            Request::Hello {
                magic: *b"CEIB",
                min_version: 1,
                max_version: 2,
                client: "c",
            },
            Request::Ping,
            Request::CreateModel {
                name: "m",
                schema: Some(doc),
            },
            Request::CreateModel {
                name: "m",
                schema: None,
            },
            Request::DropModel { name: "m" },
            Request::ListModels,
            Request::Insert { model: "m", doc },
            Request::Replace { model: "m", doc },
            Request::FindById { model: "m", id },
            Request::DeleteById { model: "m", id },
            Request::Find(find),
            Request::Count {
                model: "m",
                filter: None,
            },
            Request::Count {
                model: "m",
                filter: Some(doc),
            },
            Request::Explain(find),
            Request::Aggregate {
                model: "m",
                pipeline: doc,
                explain: true,
            },
            Request::UpdateMany {
                model: "m",
                filter: doc,
                update: doc,
            },
            Request::UpdateOne {
                model: "m",
                filter: doc,
                update: doc,
            },
            Request::DeleteMany {
                model: "m",
                filter: doc,
            },
            Request::CreateIndex {
                model: "m",
                name: "i",
                fields: vec!["a", "b"],
                unique: true,
            },
            Request::DropIndex {
                model: "m",
                name: "i",
            },
            Request::ListIndexes { model: "m" },
            Request::Begin,
            Request::Commit,
            Request::Abort,
            Request::BeginRead,
            Request::Checkpoint,
            Request::Stats,
            Request::Verify,
        ]
    }

    #[test]
    fn every_variant_round_trips_and_truncation_fails() -> anyhow::Result<()> {
        let bytes = empty_doc()?;
        let doc = DocumentRef::parse(&bytes)?;
        let samples = samples(doc);
        let mut seen = std::collections::BTreeSet::new();
        for req in &samples {
            let (op, body) = encode(req)?;
            ensure!(op == req.opcode());
            seen.insert(op);
            let back = Request::decode(op, &body)?;
            let (op2, body2) = encode(&back)?;
            ensure!(op2 == op && body2 == body, "round trip of {req:?}");
            // Every proper prefix is malformed, never a panic or a success.
            for cut in 0..body.len() {
                let prefix = body.get(..cut).unwrap_or_default();
                ensure!(
                    Request::decode(op, prefix).is_err(),
                    "prefix {cut} of {req:?} decoded"
                );
            }
            // One extra byte is trailing bytes.
            let mut longer = body.clone();
            longer.push(0);
            ensure!(matches!(
                Request::decode(op, &longer),
                Err(ProtocolError::MalformedFrame(
                    MalformedReason::TrailingBytes
                ))
            ));
        }
        ensure!(seen.len() == 26, "every opcode is covered");
        Ok(())
    }

    #[test]
    fn known_bytes() -> anyhow::Result<()> {
        let hello = Request::Hello {
            magic: *b"CEIB",
            min_version: 1,
            max_version: 2,
            client: "ab",
        };
        let (op, body) = encode(&hello)?;
        ensure!(op == 0x01);
        ensure!(body == [b'C', b'E', b'I', b'B', 1, 0, 2, 0, 2, 0, b'a', b'b']);

        let (op, body) = encode(&Request::CreateIndex {
            model: "m",
            name: "i",
            fields: vec!["f"],
            unique: true,
        })?;
        ensure!(op == 0x30);
        ensure!(body == [1, 0, b'm', 1, 0, b'i', 1, 0, 1, 0, b'f', 1]);

        let id = Uuid::from_bytes([9; 16]);
        let (op, body) = encode(&Request::DeleteById { model: "m", id })?;
        ensure!(op == 0x23);
        let mut want = vec![1, 0, b'm'];
        want.extend_from_slice(&[9; 16]);
        ensure!(body == want);

        let bytes = empty_doc()?;
        let doc = DocumentRef::parse(&bytes)?;
        let (op, body) = encode(&Request::Find(FindRequest {
            model: "m",
            filter: doc,
            projection: None,
            skip: 2,
            limit: None,
            reverse: false,
        }))?;
        ensure!(op == 0x24);
        let mut want = vec![1, 0, b'm'];
        want.extend_from_slice(&u32::try_from(bytes.len())?.to_le_bytes());
        want.extend_from_slice(&bytes);
        want.push(0); // projection absent
        want.extend_from_slice(&2u64.to_le_bytes());
        want.push(0); // limit absent
        want.push(0); // reverse
        ensure!(body == want);

        let (op, body) = encode(&Request::Ping)?;
        ensure!(op == 0x02 && body.is_empty());

        let (op, body) = encode(&Request::BeginRead)?;
        ensure!(op == 0x43 && body.is_empty());
        Ok(())
    }

    #[test]
    fn unknown_opcode_is_typed() {
        for op in [0x00, 0x03, 0x0F, 0x2B, 0x80, 0xFF] {
            assert!(matches!(
                Request::decode(op, &[]),
                Err(ProtocolError::UnknownOpcode(o)) if o == op
            ));
        }
    }

    #[test]
    fn bad_tags_bools_utf8_and_documents() -> anyhow::Result<()> {
        // opt tag 2 in CreateModel.
        ensure!(matches!(
            Request::decode(opcode::CREATE_MODEL, &[1, 0, b'm', 2]),
            Err(ProtocolError::MalformedFrame(MalformedReason::InvalidTag))
        ));
        // bool 2 in CreateIndex.
        ensure!(matches!(
            Request::decode(opcode::CREATE_INDEX, &[1, 0, b'm', 1, 0, b'i', 0, 0, 2]),
            Err(ProtocolError::MalformedFrame(MalformedReason::InvalidBool))
        ));
        // Invalid UTF-8 model name.
        ensure!(matches!(
            Request::decode(opcode::DROP_MODEL, &[2, 0, 0xC3, 0x28]),
            Err(ProtocolError::MalformedFrame(MalformedReason::InvalidUtf8))
        ));
        // A doc that does not parse.
        ensure!(matches!(
            Request::decode(opcode::INSERT, &[1, 0, b'm', 1, 0, 0, 0, 9]),
            Err(ProtocolError::InvalidDocument(_))
        ));
        Ok(())
    }
}
