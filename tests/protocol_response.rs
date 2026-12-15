//! Tests for `protocol::response` (phase 11, step 3): round trip of every
//! response through an owned model, and robustness on arbitrary bytes.

use proptest::prelude::*;
use storage_engine_rs::document::{DocumentBuilder, DocumentRef, Uuid};
use storage_engine_rs::protocol::{
    BatchRef, BodyWriter, ErrorCode, Response, TxnState, response_opcode,
};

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

fn text() -> impl Strategy<Value = String> {
    ".{0,12}"
}

fn txn_state() -> impl Strategy<Value = TxnState> {
    prop::sample::select(vec![
        TxnState::None,
        TxnState::Open,
        TxnState::Doomed,
        TxnState::Lost,
    ])
}

/// Owned mirror of [`Response`].
#[derive(Debug, Clone)]
enum Owned {
    Plain(u8),
    HelloOk(u16, u32, u32, String),
    Id([u8; 16]),
    Found(Option<Vec<u8>>),
    Deleted(bool),
    Count(u64),
    WriteResult(u64, u64),
    Batch(bool, Vec<Vec<u8>>),
    Done(u64),
    Text(String),
    Info(Vec<u8>),
    Error(u16, bool, TxnState, String),
}

fn owned() -> impl Strategy<Value = Owned> {
    let plain = prop::sample::select(vec![response_opcode::OK, response_opcode::PONG])
        .prop_map(Owned::Plain);
    prop_oneof![
        plain,
        (any::<u16>(), any::<u32>(), any::<u32>(), text())
            .prop_map(|(a, b, c, d)| Owned::HelloOk(a, b, c, d)),
        any::<[u8; 16]>().prop_map(Owned::Id),
        prop::option::of(doc_bytes()).prop_map(Owned::Found),
        any::<bool>().prop_map(Owned::Deleted),
        any::<u64>().prop_map(Owned::Count),
        (any::<u64>(), any::<u64>()).prop_map(|(a, b)| Owned::WriteResult(a, b)),
        (any::<bool>(), prop::collection::vec(doc_bytes(), 0..5))
            .prop_map(|(m, d)| Owned::Batch(m, d)),
        any::<u64>().prop_map(Owned::Done),
        text().prop_map(Owned::Text),
        doc_bytes().prop_map(Owned::Info),
        (any::<u16>(), any::<bool>(), txn_state(), text())
            .prop_map(|(a, b, c, d)| Owned::Error(a, b, c, d)),
    ]
}

fn parse(b: &[u8]) -> Result<DocumentRef<'_>, TestCaseError> {
    DocumentRef::parse(b).map_err(fail)
}

/// The packed `doc` fields of a batch.
fn pack(docs: &[Vec<u8>]) -> Result<Vec<u8>, TestCaseError> {
    let mut out = Vec::new();
    let mut w = BodyWriter::new(&mut out);
    for d in docs {
        w.doc(&parse(d)?).map_err(fail)?;
    }
    Ok(out)
}

fn encode(r: &Response<'_>) -> Result<(u8, Vec<u8>), TestCaseError> {
    let mut out = Vec::new();
    let op = r.encode(&mut BodyWriter::new(&mut out)).map_err(fail)?;
    Ok((op, out))
}

/// Encodes the owned model, decodes it, and runs `check` on both.
fn with_response(
    o: &Owned,
    check: impl FnOnce(&Response<'_>) -> Result<(), TestCaseError>,
) -> Result<(), TestCaseError> {
    match o {
        Owned::Plain(op) => check(&if *op == response_opcode::OK {
            Response::Ok
        } else {
            Response::Pong
        }),
        Owned::HelloOk(version, max, target, server) => check(&Response::HelloOk {
            version: *version,
            max_frame_body: *max,
            batch_target: *target,
            server,
        }),
        Owned::Id(id) => check(&Response::Id(Uuid::from_bytes(*id))),
        Owned::Found(d) => check(&Response::Found(d.as_ref().map(|d| parse(d)).transpose()?)),
        Owned::Deleted(b) => check(&Response::Deleted(*b)),
        Owned::Count(n) => check(&Response::Count(*n)),
        Owned::WriteResult(a, b) => check(&Response::WriteResult {
            matched: *a,
            modified: *b,
        }),
        Owned::Batch(more, docs) => {
            let packed = pack(docs)?;
            let count = u32::try_from(docs.len()).map_err(fail)?;
            let batch = BatchRef::parse(count, &packed).map_err(fail)?;
            check(&Response::Batch {
                more: *more,
                docs: batch,
            })
        }
        Owned::Done(n) => check(&Response::Done { total: *n }),
        Owned::Text(s) => check(&Response::Text(s)),
        Owned::Info(d) => check(&Response::Info(parse(d)?)),
        Owned::Error(code, retryable, txn_state, msg) => check(&Response::Error {
            code: *code,
            retryable: *retryable,
            txn_state: *txn_state,
            message: msg,
        }),
    }
}

proptest! {
    /// Encode, decode, encode again: same opcode, same `more` and same bytes.
    #[test]
    fn round_trip(o in owned()) {
        with_response(&o, |resp| {
            let (op, body) = encode(resp)?;
            let back = Response::decode(op, resp.more(), &body).map_err(fail)?;
            prop_assert_eq!(back.opcode(), op);
            prop_assert_eq!(back.more(), resp.more());
            let (op2, body2) = encode(&back)?;
            prop_assert_eq!(op2, op);
            prop_assert_eq!(body2, body);
            Ok(())
        })?;
    }

    /// A batch lends back exactly the documents it was built from.
    #[test]
    fn batch_lends_the_same_documents(
        docs in prop::collection::vec(doc_bytes(), 0..6),
        more in any::<bool>(),
    ) {
        let packed = pack(&docs)?;
        let count = u32::try_from(docs.len()).map_err(fail)?;
        let resp = Response::Batch { more, docs: BatchRef::parse(count, &packed).map_err(fail)? };
        let (op, body) = encode(&resp)?;
        let Response::Batch { docs: back, .. } = Response::decode(op, more, &body).map_err(fail)? else {
            return Err(TestCaseError::fail("not a batch"));
        };
        let got: Vec<Vec<u8>> = back
            .docs()
            .map(|d| d.map(|d| d.as_bytes().to_vec()))
            .collect::<Result<_, _>>()
            .map_err(fail)?;
        prop_assert_eq!(got, docs);
    }

    /// Any appended byte is rejected as trailing bytes.
    #[test]
    fn trailing_byte_is_rejected(o in owned(), extra in any::<u8>()) {
        with_response(&o, |resp| {
            let (op, mut body) = encode(resp)?;
            body.push(extra);
            prop_assert!(Response::decode(op, resp.more(), &body).is_err());
            Ok(())
        })?;
    }

    /// Arbitrary opcode, flag and bytes: an error or a response, never a
    /// panic, and a response re-encodes to the same opcode, flag and bytes.
    #[test]
    fn arbitrary_bytes_never_panic_and_reencode(
        op in prop_oneof![any::<u8>(), 0x80u8..=0x8B, Just(0xFFu8)],
        more in any::<bool>(),
        bytes in prop::collection::vec(any::<u8>(), 0..96),
    ) {
        if let Ok(resp) = Response::decode(op, more, &bytes) {
            let (op2, body) = encode(&resp)?;
            prop_assert_eq!(op2, op);
            prop_assert_eq!(resp.more(), more);
            prop_assert_eq!(body, bytes);
        }
    }

    /// Unknown error numbers decode; known ones map back to their code.
    #[test]
    fn error_numbers_survive(code in any::<u16>()) {
        let resp = Response::Error { code, retryable: false, txn_state: TxnState::None, message: "" };
        let (op, body) = encode(&resp)?;
        let back = Response::decode(op, false, &body).map_err(fail)?;
        prop_assert_eq!(back.error_code(), ErrorCode::from_u16(code));
    }
}
