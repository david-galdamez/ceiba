//! Tests for `ModelName::parse` (Phase 6, step 3): the rules of ADR 0010,
//! `[A-Za-z][A-Za-z0-9_-]{0,63}`.

use ceiba::catalog::{CatalogError, MAX_NAME_LEN, ModelName};
use proptest::prelude::*;

fn reason(name: &str) -> Option<&'static str> {
    match ModelName::parse(name) {
        Err(CatalogError::InvalidName(reason)) => Some(reason),
        _ => None,
    }
}

/// The rule, written by hand.
fn matches_rule(name: &str) -> bool {
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
    first_ok
        && name.len() <= MAX_NAME_LEN
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

#[test]
fn empty_is_rejected() {
    assert_eq!(reason(""), Some("name is empty"));
}

#[test]
fn length_limit_is_64_bytes() {
    assert!(reason(&"a".repeat(64)).is_none());
    assert_eq!(
        reason(&"a".repeat(65)),
        Some("name is longer than 64 bytes")
    );
}

#[test]
fn bad_first_character_is_rejected() {
    for name in ["1a", "_a", "-a", ".a", " a"] {
        assert_eq!(
            reason(name),
            Some("name must start with an ASCII letter"),
            "{name}"
        );
    }
}

#[test]
fn dot_is_rejected_anywhere() {
    for name in ["a.b", "ab.", ".ab"] {
        assert!(reason(name).is_some(), "{name}");
    }
}

#[test]
fn non_ascii_is_rejected() {
    assert!(reason("café").is_some());
    assert!(reason("éa").is_some());
    // 63 ASCII bytes plus a 2-byte character: 65 bytes.
    assert!(reason(&format!("{}é", "a".repeat(63))).is_some());
    // 62 ASCII bytes plus a 2-byte character: 64 bytes, still not ASCII.
    assert!(reason(&format!("{}é", "a".repeat(62))).is_some());
}

#[test]
fn valid_names_are_accepted() {
    for name in [
        "a",
        "Z",
        "users",
        "Users",
        "user_events",
        "user-events",
        "a1",
        "a_",
        "a-9_Z",
    ] {
        let parsed = ModelName::parse(name).ok();
        assert_eq!(parsed.map(ModelName::as_str), Some(name));
        assert_eq!(parsed.map(ModelName::as_bytes), Some(name.as_bytes()));
        assert_eq!(parsed.map(|p| p.to_string()), Some(name.to_owned()));
    }
}

#[test]
fn names_are_case_sensitive() {
    let upper = ModelName::parse("Users").ok();
    let lower = ModelName::parse("users").ok();
    assert!(upper.is_some() && lower.is_some());
    assert_ne!(upper, lower);
}

proptest! {
    #[test]
    fn parse_never_panics_and_accepts_only_the_rule(name in any::<String>()) {
        prop_assert_eq!(ModelName::parse(&name).is_ok(), matches_rule(&name));
    }

    #[test]
    fn generated_names_are_accepted(name in "[A-Za-z][A-Za-z0-9_-]{0,63}") {
        prop_assert!(ModelName::parse(&name).is_ok());
    }
}
