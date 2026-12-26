//! Tests for `document::uuid` (phase 5, step 1): v7 bit layout, big-endian
//! timestamp prefix, ordering, Display/FromStr, and `now_v7`.

use anyhow::ensure;
use ceiba::document::Uuid;
use proptest::prelude::*;
use std::time::{SystemTime, UNIX_EPOCH};

fn fail(e: impl std::fmt::Display) -> TestCaseError {
    TestCaseError::fail(e.to_string())
}

const MAX_MS: u64 = (1 << 48) - 1;

#[test]
fn version_and_variant_bits() -> anyhow::Result<()> {
    for fill in [0x00, 0xff] {
        let u = Uuid::v7_from_parts(1, [fill; 10])?;
        ensure!(u.version() == 7);
        ensure!(u.as_bytes()[8] >> 6 == 0b10);
    }
    Ok(())
}

#[test]
fn ms_prefix_is_big_endian() -> anyhow::Result<()> {
    let u = Uuid::v7_from_parts(0x0102_0304_0506, [0; 10])?;
    ensure!(u.as_bytes()[..6] == [1, 2, 3, 4, 5, 6]);
    ensure!(u.timestamp_ms() == 0x0102_0304_0506);
    Ok(())
}

#[test]
fn ms_out_of_range_is_rejected() -> anyhow::Result<()> {
    ensure!(Uuid::v7_from_parts(MAX_MS, [0; 10]).is_ok());
    ensure!(Uuid::v7_from_parts(MAX_MS + 1, [0; 10]).is_err());
    ensure!(Uuid::v7_from_parts(u64::MAX, [0; 10]).is_err());
    Ok(())
}

#[test]
fn known_fixture() -> anyhow::Result<()> {
    let s = "01020304-0506-7abc-8def-0123456789ab";
    let u: Uuid = s.parse()?;
    ensure!(
        *u.as_bytes()
            == [
                0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x7a, 0xbc, 0x8d, 0xef, 0x01, 0x23, 0x45, 0x67,
                0x89, 0xab
            ]
    );
    ensure!(u.to_string() == s);
    let upper: Uuid = s.to_uppercase().parse()?;
    ensure!(upper == u);
    Ok(())
}

#[test]
fn malformed_strings_are_rejected() {
    for s in [
        "",
        "01020304-0506-7abc-8def-0123456789a",
        "01020304005060-7abc-8def-0123456789ab",
        "0102030405067abc8def0123456789ab----",
        "0102030g-0506-7abc-8def-0123456789ab",
        "é1020304-0506-7abc-8def-0123456789a",
    ] {
        assert!(s.parse::<Uuid>().is_err(), "{s:?}");
    }
}

#[test]
fn now_v7_is_distinct_and_current() -> anyhow::Result<()> {
    let before = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
    let ids = [Uuid::now_v7()?, Uuid::now_v7()?, Uuid::now_v7()?];
    let after = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
    for (i, u) in ids.iter().enumerate() {
        ensure!(u.version() == 7);
        ensure!((before..=after).contains(&u.timestamp_ms()));
        for v in ids.iter().skip(i + 1) {
            // The random half differs, not only the timestamp.
            ensure!(u.as_bytes()[8..] != v.as_bytes()[8..]);
        }
    }
    Ok(())
}

proptest! {
    #[test]
    fn larger_ms_sorts_later(
        a in 0..=MAX_MS, b in 0..=MAX_MS, ra: [u8; 10], rb: [u8; 10],
    ) {
        prop_assume!(a < b);
        let ua = Uuid::v7_from_parts(a, ra).map_err(fail)?;
        let ub = Uuid::v7_from_parts(b, rb).map_err(fail)?;
        prop_assert!(ua < ub);
        prop_assert!(ua.as_bytes() < ub.as_bytes());
    }

    #[test]
    fn display_fromstr_round_trip(bytes: [u8; 16]) {
        let u = Uuid::from_bytes(bytes);
        let s = u.to_string();
        prop_assert_eq!(s.len(), 36);
        prop_assert_eq!(s.parse::<Uuid>().map_err(fail)?, u);
    }

    #[test]
    fn fromstr_never_panics(s in ".*") {
        let _ = s.parse::<Uuid>();
    }

    #[test]
    fn fromstr_never_panics_near_valid(s in "[0-9a-fA-F-é]{30,40}") {
        let _ = s.parse::<Uuid>();
    }
}
