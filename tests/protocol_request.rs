//! Tests for `protocol::request` (phase 11, step 2): round trip of every
//! request through an owned model, and robustness on arbitrary bytes.

use proptest::prelude::*;
use storage_engine_rs::document::{DocumentBuilder, DocumentRef, Uuid};
use storage_engine_rs::protocol::{BodyWriter, FindRequest, Request, opcode};

fn fail(e: impl std::fmt::Display) -> TestCaseError {
    TestCaseError::fail(e.to_string())
}

/// A document `{k0: i0, ...}` with unique keys, as ADR 0008 bytes.
fn doc_bytes() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::btree_map("[a-z]{1,6}", any::<i64>(), 0..5).prop_map(|m| {
        let mut out = Vec::new();
        let mut b = DocumentBuilder::new(&mut out);
        for (k, v) in &m {
            b.key(k).and_then(|()| b.int64(*v)).ok();
        }
        b.finish().ok();
        out
    })
}

fn name() -> impl Strategy<Value = String> {
    ".{0,12}"
}

/// Owned mirror of [`Request`]: strings and documents are owned, so the
/// strategy can build it and the test can borrow a `Request` from it.
#[derive(Debug, Clone)]
enum Owned {
    Hello([u8; 4], u16, u16, String),
    Plain(u8),
    CreateModel(String, Option<Vec<u8>>),
    DropModel(String),
    Insert(String, Vec<u8>),
    Replace(String, Vec<u8>),
    FindById(String, [u8; 16]),
    DeleteById(String, [u8; 16]),
    Find(Find),
    Explain(Find),
    Count(String, Option<Vec<u8>>),
    Aggregate(String, Vec<u8>, bool),
    UpdateMany(String, Vec<u8>, Vec<u8>),
    UpdateOne(String, Vec<u8>, Vec<u8>),
    DeleteMany(String, Vec<u8>),
    CreateIndex(String, String, Vec<String>, bool),
    DropIndex(String, String),
    ListIndexes(String),
}

#[derive(Debug, Clone)]
struct Find {
    model: String,
    filter: Vec<u8>,
    projection: Option<Vec<u8>>,
    skip: u64,
    limit: Option<u64>,
    reverse: bool,
}

fn find() -> impl Strategy<Value = Find> {
    (
        name(),
        doc_bytes(),
        prop::option::of(doc_bytes()),
        any::<u64>(),
        prop::option::of(any::<u64>()),
        any::<bool>(),
    )
        .prop_map(|(model, filter, projection, skip, limit, reverse)| Find {
            model,
            filter,
            projection,
            skip,
            limit,
            reverse,
        })
}

fn owned() -> impl Strategy<Value = Owned> {
    let plain = prop::sample::select(vec![
        opcode::PING,
        opcode::LIST_MODELS,
        opcode::BEGIN,
        opcode::COMMIT,
        opcode::ABORT,
        opcode::BEGIN_READ,
        opcode::CHECKPOINT,
        opcode::STATS,
        opcode::VERIFY,
    ])
    .prop_map(Owned::Plain);
    prop_oneof![
        plain,
        (any::<[u8; 4]>(), any::<u16>(), any::<u16>(), name())
            .prop_map(|(a, b, c, d)| Owned::Hello(a, b, c, d)),
        (name(), prop::option::of(doc_bytes())).prop_map(|(a, b)| Owned::CreateModel(a, b)),
        name().prop_map(Owned::DropModel),
        (name(), doc_bytes()).prop_map(|(a, b)| Owned::Insert(a, b)),
        (name(), doc_bytes()).prop_map(|(a, b)| Owned::Replace(a, b)),
        (name(), any::<[u8; 16]>()).prop_map(|(a, b)| Owned::FindById(a, b)),
        (name(), any::<[u8; 16]>()).prop_map(|(a, b)| Owned::DeleteById(a, b)),
        find().prop_map(Owned::Find),
        find().prop_map(Owned::Explain),
        (name(), prop::option::of(doc_bytes())).prop_map(|(a, b)| Owned::Count(a, b)),
        (name(), doc_bytes(), any::<bool>()).prop_map(|(a, b, c)| Owned::Aggregate(a, b, c)),
        (name(), doc_bytes(), doc_bytes()).prop_map(|(a, b, c)| Owned::UpdateMany(a, b, c)),
        (name(), doc_bytes(), doc_bytes()).prop_map(|(a, b, c)| Owned::UpdateOne(a, b, c)),
        (name(), doc_bytes()).prop_map(|(a, b)| Owned::DeleteMany(a, b)),
        (
            name(),
            name(),
            prop::collection::vec(name(), 0..5),
            any::<bool>()
        )
            .prop_map(|(a, b, c, d)| Owned::CreateIndex(a, b, c, d)),
        (name(), name()).prop_map(|(a, b)| Owned::DropIndex(a, b)),
        name().prop_map(Owned::ListIndexes),
    ]
}

fn parse(b: &[u8]) -> Result<DocumentRef<'_>, TestCaseError> {
    DocumentRef::parse(b).map_err(fail)
}

fn opt_parse(b: Option<&Vec<u8>>) -> Result<Option<DocumentRef<'_>>, TestCaseError> {
    b.map(|b| parse(b)).transpose()
}

fn find_ref(f: &Find) -> Result<FindRequest<'_>, TestCaseError> {
    Ok(FindRequest {
        model: &f.model,
        filter: parse(&f.filter)?,
        projection: opt_parse(f.projection.as_ref())?,
        skip: f.skip,
        limit: f.limit,
        reverse: f.reverse,
    })
}

/// Borrows a `Request` from the owned model.
fn borrow(o: &Owned) -> Result<Request<'_>, TestCaseError> {
    Ok(match o {
        Owned::Hello(magic, min, max, client) => Request::Hello {
            magic: *magic,
            min_version: *min,
            max_version: *max,
            client,
        },
        Owned::Plain(op) => match *op {
            opcode::PING => Request::Ping,
            opcode::LIST_MODELS => Request::ListModels,
            opcode::BEGIN => Request::Begin,
            opcode::COMMIT => Request::Commit,
            opcode::ABORT => Request::Abort,
            opcode::BEGIN_READ => Request::BeginRead,
            opcode::CHECKPOINT => Request::Checkpoint,
            opcode::STATS => Request::Stats,
            _ => Request::Verify,
        },
        Owned::CreateModel(n, s) => Request::CreateModel {
            name: n,
            schema: opt_parse(s.as_ref())?,
        },
        Owned::DropModel(n) => Request::DropModel { name: n },
        Owned::Insert(m, d) => Request::Insert {
            model: m,
            doc: parse(d)?,
        },
        Owned::Replace(m, d) => Request::Replace {
            model: m,
            doc: parse(d)?,
        },
        Owned::FindById(m, id) => Request::FindById {
            model: m,
            id: Uuid::from_bytes(*id),
        },
        Owned::DeleteById(m, id) => Request::DeleteById {
            model: m,
            id: Uuid::from_bytes(*id),
        },
        Owned::Find(f) => Request::Find(find_ref(f)?),
        Owned::Explain(f) => Request::Explain(find_ref(f)?),
        Owned::Count(m, f) => Request::Count {
            model: m,
            filter: opt_parse(f.as_ref())?,
        },
        Owned::Aggregate(m, p, e) => Request::Aggregate {
            model: m,
            pipeline: parse(p)?,
            explain: *e,
        },
        Owned::UpdateMany(m, f, u) => Request::UpdateMany {
            model: m,
            filter: parse(f)?,
            update: parse(u)?,
        },
        Owned::UpdateOne(m, f, u) => Request::UpdateOne {
            model: m,
            filter: parse(f)?,
            update: parse(u)?,
        },
        Owned::DeleteMany(m, f) => Request::DeleteMany {
            model: m,
            filter: parse(f)?,
        },
        Owned::CreateIndex(model, name, fields, unique) => Request::CreateIndex {
            model,
            name,
            fields: fields.iter().map(String::as_str).collect(),
            unique: *unique,
        },
        Owned::DropIndex(m, n) => Request::DropIndex { model: m, name: n },
        Owned::ListIndexes(m) => Request::ListIndexes { model: m },
    })
}

fn encode(r: &Request<'_>) -> Result<(u8, Vec<u8>), TestCaseError> {
    let mut out = Vec::new();
    let op = r.encode(&mut BodyWriter::new(&mut out)).map_err(fail)?;
    Ok((op, out))
}

proptest! {
    /// Encode, decode, encode again: same opcode and same bytes. The body is
    /// the whole value, so equal bytes mean an equal request.
    #[test]
    fn round_trip(o in owned()) {
        let req = borrow(&o)?;
        let (op, body) = encode(&req)?;
        let back = Request::decode(op, &body).map_err(fail)?;
        prop_assert_eq!(back.opcode(), op);
        let (op2, body2) = encode(&back)?;
        prop_assert_eq!(op2, op);
        prop_assert_eq!(body2, body);
    }

    /// Any appended byte is rejected as trailing bytes.
    #[test]
    fn trailing_byte_is_rejected(o in owned(), extra in any::<u8>()) {
        let (op, mut body) = encode(&borrow(&o)?)?;
        body.push(extra);
        prop_assert!(Request::decode(op, &body).is_err());
    }

    /// Arbitrary opcode and bytes: an error or a request, never a panic, and a
    /// request re-encodes to the same opcode and the same bytes.
    #[test]
    fn arbitrary_bytes_never_panic_and_reencode(
        op in prop_oneof![any::<u8>(), 0x01u8..=0x52],
        bytes in prop::collection::vec(any::<u8>(), 0..96),
    ) {
        if let Ok(req) = Request::decode(op, &bytes) {
            let (op2, body) = encode(&req)?;
            prop_assert_eq!(op2, op);
            prop_assert_eq!(body, bytes);
        }
    }
}
