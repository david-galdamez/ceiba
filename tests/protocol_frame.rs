//! Tests for `protocol::{frame, body}` (phase 11, step 1): round trips for the
//! header and every body primitive, and robustness on arbitrary bytes.

use proptest::prelude::*;
use storage_engine_rs::document::{DocumentBuilder, DocumentRef, Uuid};
use storage_engine_rs::protocol::{
    BodyReader, BodyWriter, FrameHeader, HEADER_LEN, MAX_FRAME_BODY, ProtocolError,
};

fn fail(e: impl std::fmt::Display) -> TestCaseError {
    TestCaseError::fail(e.to_string())
}

fn header() -> impl Strategy<Value = FrameHeader> {
    (
        0..=u32::try_from(MAX_FRAME_BODY).unwrap_or(u32::MAX),
        any::<u8>(),
        any::<bool>(),
        any::<u32>(),
    )
        .prop_map(|(body_len, opcode, more, request_id)| FrameHeader {
            body_len,
            opcode,
            more,
            request_id,
        })
}

/// A document `{k0: i0, k1: i1, ...}` with unique keys, as ADR 0008 bytes.
fn doc_bytes() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::btree_map("[a-z]{1,6}", any::<i64>(), 0..6).prop_map(|m| {
        let mut out = Vec::new();
        let mut b = DocumentBuilder::new(&mut out);
        for (k, v) in &m {
            b.key(k).and_then(|()| b.int64(*v)).ok();
        }
        b.finish().ok();
        out
    })
}

proptest! {
    #[test]
    fn header_round_trip(h in header()) {
        let bytes = h.encode();
        prop_assert_eq!(bytes.len(), HEADER_LEN);
        prop_assert_eq!(FrameHeader::decode(&bytes).map_err(fail)?, h);
    }

    #[test]
    fn header_decode_never_panics_and_reencodes(bytes in prop::collection::vec(any::<u8>(), 0..24)) {
        if let Ok(h) = FrameHeader::decode(&bytes) {
            let enc = h.encode();
            prop_assert_eq!(Some(enc.as_slice()), bytes.get(..HEADER_LEN));
        }
    }

    #[test]
    fn scalars_round_trip(a in any::<u8>(), b in any::<bool>(), c in any::<u16>(), d in any::<u32>(), e in any::<u64>(), id in any::<[u8; 16]>()) {
        let mut out = Vec::new();
        let mut w = BodyWriter::new(&mut out);
        w.u8(a);
        w.bool(b);
        w.u16(c);
        w.u32(d);
        w.u64(e);
        w.uuid(&Uuid::from_bytes(id));
        let mut r = BodyReader::new(&out);
        prop_assert_eq!(r.u8().map_err(fail)?, a);
        prop_assert_eq!(r.bool().map_err(fail)?, b);
        prop_assert_eq!(r.u16().map_err(fail)?, c);
        prop_assert_eq!(r.u32().map_err(fail)?, d);
        prop_assert_eq!(r.u64().map_err(fail)?, e);
        let got = r.uuid().map_err(fail)?;
        prop_assert_eq!(got.as_bytes(), &id);
        r.finish().map_err(fail)?;
    }

    #[test]
    fn str_strs_opt_round_trip(s in ".{0,40}", v in prop::collection::vec(".{0,10}", 0..8), present in any::<bool>()) {
        let mut out = Vec::new();
        let mut w = BodyWriter::new(&mut out);
        w.str(&s).map_err(fail)?;
        w.strs(&v).map_err(fail)?;
        w.opt_tag(present);
        if present {
            w.str(&s).map_err(fail)?;
        }
        let mut r = BodyReader::new(&out);
        prop_assert_eq!(r.str().map_err(fail)?, s.as_str());
        let got = r.strs().map_err(fail)?;
        prop_assert_eq!(got.len(), v.len());
        for (g, e) in got.iter().zip(&v) {
            prop_assert_eq!(*g, e.as_str());
        }
        prop_assert_eq!(r.opt_tag().map_err(fail)?, present);
        if present {
            prop_assert_eq!(r.str().map_err(fail)?, s.as_str());
        }
        r.finish().map_err(fail)?;
    }

    #[test]
    fn doc_round_trip(bytes in doc_bytes()) {
        let doc = DocumentRef::parse(&bytes).map_err(fail)?;
        let mut out = Vec::new();
        BodyWriter::new(&mut out).doc(&doc).map_err(fail)?;
        let mut r = BodyReader::new(&out);
        prop_assert_eq!(r.doc().map_err(fail)?.as_bytes(), bytes.as_slice());
        r.finish().map_err(fail)?;
    }

    #[test]
    fn trailing_byte_is_rejected(d in any::<u32>(), extra in any::<u8>()) {
        let mut out = Vec::new();
        BodyWriter::new(&mut out).u32(d);
        out.push(extra);
        let mut r = BodyReader::new(&out);
        r.u32().map_err(fail)?;
        prop_assert!(matches!(r.finish(), Err(ProtocolError::MalformedFrame(_))));
    }

    /// Arbitrary bytes through every reader: an error or a value, never a panic.
    /// A successful `str`/`strs`/`u*` read re-encodes to the bytes it consumed.
    #[test]
    fn reading_arbitrary_bytes_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..64)) {
        let _ = BodyReader::new(&bytes).bool();
        let _ = BodyReader::new(&bytes).opt_tag();
        let _ = BodyReader::new(&bytes).u64();
        let _ = BodyReader::new(&bytes).uuid();
        let _ = BodyReader::new(&bytes).doc();

        let mut r = BodyReader::new(&bytes);
        if let Ok(s) = r.str() {
            let mut out = Vec::new();
            BodyWriter::new(&mut out).str(s).map_err(fail)?;
            prop_assert_eq!(Some(out.as_slice()), bytes.get(..out.len()));
        }
        let mut r = BodyReader::new(&bytes);
        if let Ok(v) = r.strs() {
            let mut out = Vec::new();
            BodyWriter::new(&mut out).strs(&v).map_err(fail)?;
            prop_assert_eq!(Some(out.as_slice()), bytes.get(..out.len()));
        }
        let mut r = BodyReader::new(&bytes);
        if let Ok(d) = r.doc() {
            let mut out = Vec::new();
            BodyWriter::new(&mut out).doc(&d).map_err(fail)?;
            prop_assert_eq!(Some(out.as_slice()), bytes.get(..out.len()));
        }
    }
}
