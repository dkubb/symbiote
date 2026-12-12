//! Verus-verified `verin` domain types for `symbiote-runtime`.

/// Content-addressed 128-bit lowercase hexadecimal digest for an artifact payload.
///
/// Valid values contain exactly 32 lowercase ASCII hexadecimal bytes (`0-9`, `a-f`).
#[verin::domain(bytes(32), each_char(ascii_hexdigit_lower))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArtifactDigest(String);

/// Compute the 32-character lowercase hexadecimal FNV-1a 128-bit digest for `bytes`.
#[must_use]
pub fn fnv1a_128_hex(bytes: &[u8]) -> String {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    const HEX_DIGITS: [u8; 16] = *b"0123456789abcdef";

    let mut hash = OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }

    let mut hex = String::with_capacity(32);
    for byte in hash.to_be_bytes() {
        hex.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
    hex
}

impl ArtifactDigest {
    /// Compute the deterministic 128-bit content-addressed [`ArtifactDigest`] of `bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactDigestError`] if the computed hexadecimal string
    /// violates digest domain invariants.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ArtifactDigestError> {
        Self::try_new(fnv1a_128_hex(bytes))
    }
}

verin::verus! {
    impl ArtifactDigest {
        /// Return the leading ASCII hexadecimal byte of this validated [`ArtifactDigest`].
        ///
        /// Verus proves panic-free indexing and lowercase hexadecimal membership
        /// with zero preconditions.
        #[inline]
        #[must_use]
        pub fn first_hex_byte(&self) -> (out: u8)
            ensures
                out == self@[0],
                self@.len() == 32,
                (b'0' <= out && out <= b'9') || (b'a' <= out && out <= b'f'),
        {
            self.as_str().as_bytes()[0]
        }
    }
}

#[cfg(test)]
mod tests {
    use core::str::FromStr;

    use verin::DomainType;

    use super::{ArtifactDigest, fnv1a_128_hex};

    mod fnv1a_128_hex {
        use super::*;

        #[test]
        fn matches_known_fnv1a_128_test_vectors() {
            assert_eq!(fnv1a_128_hex(b""), "6c62272e07bb014262b821756295c58d");
            assert_eq!(fnv1a_128_hex(b"foobar"), "343e1662793c64bf6f0d3597ba446f18");
        }
    }

    mod artifact_digest {
        use super::*;

        #[test]
        fn accepts_valid_hex_and_rejects_invalid_length_or_chars() {
            let valid = "0123456789abcdef0123456789abcdef";
            let parsed = ArtifactDigest::try_new(valid.to_owned());
            assert_eq!(parsed.as_ref().map(ArtifactDigest::as_str), Ok(valid));
            assert_eq!(parsed.as_ref().map(|d| d.as_inner().as_str()), Ok(valid));
            assert_eq!(parsed.as_ref().map(ToString::to_string).as_deref(), Ok(valid));
            assert_eq!(ArtifactDigest::from_str(valid).ok(), parsed.clone().ok());
            assert_eq!(ArtifactDigest::try_from(valid).ok(), parsed.clone().ok());
            assert_eq!(parsed.map(ArtifactDigest::into_inner), Ok(valid.to_owned()));
            let _schema = ArtifactDigest::schema();

            assert!(ArtifactDigest::try_new("0".repeat(31)).is_err());
            assert!(ArtifactDigest::try_new("0".repeat(33)).is_err());
            assert!(ArtifactDigest::try_new("A".repeat(32)).is_err());
            assert!(ArtifactDigest::try_new("g".repeat(32)).is_err());
            assert!(ArtifactDigest::from_str("bad").is_err());
        }

        mod from_bytes {
            use super::*;

            #[test]
            fn hashes_payload_deterministically_into_valid_digest() {
                let empty = ArtifactDigest::from_bytes(b"");
                assert_eq!(
                    empty.as_ref().map(ArtifactDigest::as_str),
                    Ok("6c62272e07bb014262b821756295c58d")
                );
                let first = ArtifactDigest::from_bytes(b"symbiote");
                let second = ArtifactDigest::from_bytes(b"symbiote");
                let other = ArtifactDigest::from_bytes(b"symbiote!");
                assert_eq!(first, second);
                assert_ne!(first, other);
            }
        }

        mod first_hex_byte {
            use super::*;

            #[test]
            fn returns_leading_ascii_hex_byte() {
                let d0 = ArtifactDigest::try_new("0".repeat(32));
                assert_eq!(d0.as_ref().map(ArtifactDigest::first_hex_byte), Ok(b'0'));
                let df = ArtifactDigest::try_new("f".repeat(32));
                assert_eq!(df.as_ref().map(ArtifactDigest::first_hex_byte), Ok(b'f'));
            }
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_invalid_wire_values() {
            let digest = ArtifactDigest::from_bytes(b"payload");
            assert!(digest.is_ok());
            if let Ok(d) = digest {
                let encoded = serde_json::to_string(&d);
                assert!(encoded.is_ok());
                if let Ok(json) = encoded {
                    assert_eq!(serde_json::from_str::<ArtifactDigest>(&json).ok(), Some(d));
                }
            }
            assert!(serde_json::from_str::<ArtifactDigest>("\"short\"").is_err());
            assert!(serde_json::from_str::<ArtifactDigest>("123").is_err());
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{ArtifactDigest, fnv1a_128_hex};

    mod fnv1a_128_hex {
        use super::*;

        proptest! {
            #[test]
            fn always_produces_32_lowercase_hex_bytes(bytes in prop::collection::vec(any::<u8>(), 0..=256)) {
                let hex = fnv1a_128_hex(&bytes);
                prop_assert_eq!(hex.len(), 32);
                prop_assert!(hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
                prop_assert_eq!(hex, fnv1a_128_hex(&bytes));
            }
        }
    }

    mod artifact_digest {
        use super::*;

        proptest! {
            #[test]
            fn try_new_matches_exact_length_and_lowercase_hex(raw in "[0-9a-fA-Fg]{0,40}") {
                let expected_ok = raw.len() == 32
                    && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
                let parsed = ArtifactDigest::try_new(raw.clone());
                prop_assert_eq!(parsed.is_ok(), expected_ok);
                if let Ok(digest) = parsed {
                    prop_assert_eq!(digest.as_str(), raw.as_str());
                }
            }
        }

        mod from_bytes {
            use super::*;

            proptest! {
                #[test]
                fn succeeds_for_any_byte_slice_and_matches_fnv1a_128_hex(
                    bytes in prop::collection::vec(any::<u8>(), 0..=256)
                ) {
                    let digest = ArtifactDigest::from_bytes(&bytes);
                    prop_assert!(digest.is_ok());
                    if let Ok(d) = digest {
                        let expected = fnv1a_128_hex(&bytes);
                        prop_assert_eq!(d.as_str(), expected.as_str());
                    }
                }
            }
        }

        mod first_hex_byte {
            use super::*;

            proptest! {
                #[test]
                fn equals_leading_byte_of_digest_str(raw in "[0-9a-f]{32}") {
                    let expected = raw.as_bytes()[0];
                    let digest = ArtifactDigest::try_new(raw);
                    prop_assert_eq!(digest.as_ref().map(ArtifactDigest::first_hex_byte), Ok(expected));
                }
            }
        }
    }
}
