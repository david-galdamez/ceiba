//! UUID version 7 (ADR 0008): a 48-bit big-endian millisecond timestamp
//! followed by random bits. Big-endian makes `memcmp` order equal time order,
//! so new `_id`s append at the right edge of the B+Tree.

use std::{
    fmt,
    str::FromStr,
    time::{SystemTime, UNIX_EPOCH},
};

use super::error::DocumentError;

/// A 128-bit UUID in RFC 4122 byte order. `Ord` is byte-wise (`memcmp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Uuid([u8; 16]);

impl Uuid {
    /// Wraps raw bytes without checking version or variant.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// The 16 raw bytes, usable directly as a B+Tree key.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// Builds a v7 UUID from a millisecond timestamp and random bytes (pure).
    ///
    /// Layout: bytes 0-5 are `ms` big-endian; byte 6 is `0x70` plus the low 4
    /// bits of `rand[0]`; byte 7 is `rand[1]`; byte 8 is `0b10` plus the low 6
    /// bits of `rand[2]`; bytes 9-15 are `rand[3..10]`. That is 74 random bits;
    /// the high 4 bits of `rand[0]` and the high 2 bits of `rand[2]` are
    /// dropped.
    ///
    /// # Errors
    /// `BadUuid` if `ms >= 2^48` (it would not fit; we reject rather than
    /// silently wrap, which would break time ordering).
    pub const fn v7_from_parts(ms: u64, rand: [u8; 10]) -> Result<Self, DocumentError> {
        let [_, _, m0, m1, m2, m3, m4, m5] = ms.to_be_bytes();
        if ms >> 48 != 0 {
            return Err(DocumentError::BadUuid);
        }
        let [r0, r1, r2, r3, r4, r5, r6, r7, r8, r9] = rand;
        Ok(Self([
            m0,
            m1,
            m2,
            m3,
            m4,
            m5,
            0x70 | (r0 & 0x0f),
            r1,
            0x80 | (r2 & 0x3f),
            r3,
            r4,
            r5,
            r6,
            r7,
            r8,
            r9,
        ]))
    }

    /// A new v7 UUID from the system clock and the random source of the
    /// operating system (`getrandom`, ADR 0022).
    ///
    /// # Errors
    /// `Io` if the clock is before the Unix epoch or randomness cannot be
    /// read; `BadUuid` if the clock is past year 10889.
    pub fn now_v7() -> Result<Self, DocumentError> {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(std::io::Error::other)?
            .as_millis();
        let ms = u64::try_from(ms).map_err(|_| DocumentError::BadUuid)?;
        let mut rand = [0u8; 10];
        getrandom::fill(&mut rand).map_err(std::io::Error::from)?;
        Self::v7_from_parts(ms, rand)
    }

    /// The millisecond timestamp in bytes 0-5.
    #[must_use]
    pub const fn timestamp_ms(&self) -> u64 {
        let [t0, t1, t2, t3, t4, t5, ..] = self.0;
        u64::from_be_bytes([0, 0, t0, t1, t2, t3, t4, t5])
    }

    /// The version nibble (7 for ids made here).
    #[must_use]
    pub const fn version(&self) -> u8 {
        let [_, _, _, _, _, _, v, ..] = self.0;
        v >> 4
    }
}

impl fmt::Display for Uuid {
    /// Lowercase `8-4-4-4-12` hex.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, byte) in self.0.iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                f.write_str("-")?;
            }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl FromStr for Uuid {
    type Err = DocumentError;

    /// Accepts exactly `8-4-4-4-12` hex; digits may be upper or lower case.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bytes = s.as_bytes();
        if bytes.len() != 36 {
            return Err(DocumentError::BadUuid);
        }
        let mut out = [0u8; 16];
        let mut nibbles = 0usize;
        for (i, &c) in bytes.iter().enumerate() {
            if matches!(i, 8 | 13 | 18 | 23) {
                if c != b'-' {
                    return Err(DocumentError::BadUuid);
                }
                continue;
            }
            let digit = char::from(c)
                .to_digit(16)
                .and_then(|d| u8::try_from(d).ok())
                .ok_or(DocumentError::BadUuid)?;
            let slot = out.get_mut(nibbles / 2).ok_or(DocumentError::BadUuid)?;
            *slot = if nibbles.is_multiple_of(2) {
                digit << 4
            } else {
                *slot | digit
            };
            nibbles = nibbles.saturating_add(1);
        }
        Ok(Self(out))
    }
}
