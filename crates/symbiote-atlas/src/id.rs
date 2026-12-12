//! Bounded identifier types for `symbiote-atlas`.

use alloc::string::String;

/// Normalized, bounded identifier for a `Pattern` stored in a `PatternCatalog`.
///
/// Leading and trailing ASCII whitespace is trimmed on construction. Valid
/// values hold 1 to 64 ASCII bytes containing only lowercase letters, digits,
/// `-`, `_`, and `/`.
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=64),
    each_char(ascii_lowercase | ascii_digit | '-' | '_' | '/')
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PatternId(String);

/// Bounded positive version number for a `Pattern` stored in a `PatternCatalog`.
///
/// Valid values lie in `1..=65535`.
#[verin::domain(1..=65535)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PatternVersion(u16);

verin::verus! {
    impl PatternId {
        /// Return the first ASCII byte of this validated [`PatternId`].
        ///
        /// Verus proves panic-free indexing and alphabet membership with zero
        /// preconditions.
        #[inline]
        #[must_use]
        pub fn first_byte(&self) -> (out: u8)
            ensures
                out == self@[0],
                1 <= self@.len() && self@.len() <= 64,
                self@ == vstd::utf8::encode_utf8(self.spec_chars()),
                forall|i: vstd::prelude::int| 0 <= i < self@.len() ==> (
                    (b'a' <= #[trigger] self@[i] && self@[i] <= b'z')
                        || (b'0' <= self@[i] && self@[i] <= b'9')
                        || self@[i] == b'-'
                        || self@[i] == b'_'
                        || self@[i] == b'/'
                ),
                (b'a' <= out && out <= b'z')
                    || (b'0' <= out && out <= b'9')
                    || out == b'-'
                    || out == b'_'
                    || out == b'/',
        {
            self.as_str().as_bytes()[0]
        }
    }

    impl PatternVersion {
        /// Return the next sequential [`PatternVersion`], or `None` at `65535`.
        ///
        /// Verus proves overflow-free incrementing with zero preconditions.
        #[inline]
        #[must_use]
        pub fn next_version(self) -> (out: Option<Self>)
            ensures
                match out {
                    Some(next) => next@ == self@ + 1 && self@ < 65535,
                    None => self@ == 65535,
                },
        {
            let raw = self.into_inner();
            if raw == u16::MAX {
                None
            } else {
                Self::try_new(raw + 1).ok()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::borrow::ToOwned;
    use alloc::string::ToString;
    use core::str::FromStr;

    use super::{PatternId, PatternVersion};

    mod pattern_id {
        use super::*;

        #[test]
        fn accepts_valid_normalized_identifiers() {
            let trimmed = PatternId::try_new("  core/review_loop-1  ".to_owned());
            assert!(trimmed.is_ok());
            assert_eq!(trimmed.as_ref().map(PatternId::as_str), Ok("core/review_loop-1"));
            assert_eq!(
                trimmed.as_ref().map(ToString::to_string).as_deref(),
                Ok("core/review_loop-1")
            );

            let min_len = PatternId::try_new("a".to_owned());
            assert_eq!(min_len.as_ref().map(PatternId::as_str), Ok("a"));

            let max_str = "a".repeat(64);
            let max_len = PatternId::try_new(max_str.clone());
            assert_eq!(max_len.as_ref().map(PatternId::as_str), Ok(max_str.as_str()));

            let parsed = PatternId::from_str("plan/v1_0-alpha");
            assert_eq!(parsed.as_ref().map(PatternId::as_str), Ok("plan/v1_0-alpha"));

            let from_ref = PatternId::try_from("step_2");
            assert_eq!(from_ref.as_ref().map(PatternId::as_str), Ok("step_2"));
        }

        #[test]
        fn rejects_empty_oversized_and_disallowed_characters() {
            assert!(PatternId::try_new(alloc::string::String::new()).is_err());
            assert!(PatternId::try_new("   \t\n  ".to_owned()).is_err());
            assert!(PatternId::try_new("a".repeat(65)).is_err());
            assert!(PatternId::try_new("Upper".to_owned()).is_err());
            assert!(PatternId::try_new("has space".to_owned()).is_err());
            assert!(PatternId::try_new("bad.dot".to_owned()).is_err());
            assert!(PatternId::try_new("caf\u{00e9}".to_owned()).is_err());
            assert!(PatternId::from_str("BAD").is_err());
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_invalid_wire_values() {
            let id = PatternId::try_new("  alpha/beta_1-2  ".to_owned());
            assert_eq!(
                id.as_ref().ok().and_then(|v| serde_json::to_string(v).ok()).as_deref(),
                Some("\"alpha/beta_1-2\"")
            );
            assert_eq!(serde_json::from_str::<PatternId>("\"  alpha/beta_1-2  \"").ok(), id.ok());
            assert!(serde_json::from_str::<PatternId>("\"\"").is_err());
            assert!(serde_json::from_str::<PatternId>("\"INVALID\"").is_err());
            let oversized = alloc::format!("\"{}\"", "a".repeat(65));
            assert!(serde_json::from_str::<PatternId>(&oversized).is_err());
            assert!(serde_json::from_str::<PatternId>("123").is_err());
        }

        #[cfg(feature = "schemars")]
        #[test]
        fn exports_json_schema() {
            let schema = schemars::schema_for!(PatternId);
            assert!(schema.as_object().is_some());
        }

        mod first_byte {
            use super::*;

            #[test]
            fn returns_leading_ascii_byte() {
                let id = PatternId::try_new("  /core_1-a ".to_owned());
                assert_eq!(id.as_ref().map(PatternId::first_byte), Ok(b'/'));
                let digit = PatternId::try_new("9plan".to_owned());
                assert_eq!(digit.as_ref().map(PatternId::first_byte), Ok(b'9'));
            }
        }
    }

    mod pattern_version {
        use super::*;

        #[test]
        fn accepts_bounds_and_rejects_zero() {
            let min = PatternVersion::const_new::<1>();
            let max = PatternVersion::const_new::<65535>();
            assert_eq!(*min.as_inner(), 1);
            assert_eq!(max.into_inner(), 65535);
            assert_eq!(PatternVersion::try_new(1), Ok(min));
            assert_eq!(PatternVersion::try_new(65535), Ok(max));
            assert_eq!(PatternVersion::try_from(1u16), Ok(min));
            assert_eq!(PatternVersion::from_str("42").ok(), PatternVersion::try_new(42).ok());
            assert!(PatternVersion::try_new(0).is_err());
            assert!(PatternVersion::from_str("0").is_err());
            assert!(PatternVersion::from_str("bad").is_err());
            assert!(min < max);
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_zero() {
            let v = PatternVersion::const_new::<7>();
            assert_eq!(serde_json::to_string(&v).ok().as_deref(), Some("7"));
            assert_eq!(serde_json::from_str::<PatternVersion>("7").ok(), Some(v));
            assert!(serde_json::from_str::<PatternVersion>("0").is_err());
            assert!(serde_json::from_str::<PatternVersion>("\"7\"").is_err());
        }

        #[cfg(feature = "schemars")]
        #[test]
        fn exports_json_schema() {
            let schema = schemars::schema_for!(PatternVersion);
            assert!(schema.as_object().is_some());
        }

        mod next_version {
            use super::*;

            #[test]
            fn increments_until_max_and_stops() {
                let v1 = PatternVersion::const_new::<1>();
                let v2 = PatternVersion::const_new::<2>();
                let max = PatternVersion::const_new::<65535>();
                assert_eq!(v1.next_version(), Some(v2));
                assert_eq!(max.next_version(), None);
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use alloc::borrow::ToOwned;

    use proptest::prelude::*;

    use super::{PatternId, PatternVersion};

    mod pattern_id {
        use super::*;

        fn is_allowed_byte(byte: u8) -> bool {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_' | b'/')
        }

        proptest! {
            #[test]
            fn try_new_matches_trimmed_alphabet_and_length(raw in "[a-zA-Z0-9_./ \\t-]{0,72}") {
                let trimmed = raw.trim_ascii().to_owned();
                let expected_ok = !trimmed.is_empty()
                    && trimmed.len() <= 64
                    && trimmed.bytes().all(is_allowed_byte);
                let result = PatternId::try_new(raw);
                prop_assert_eq!(result.is_ok(), expected_ok);
                if let Ok(id) = result {
                    prop_assert_eq!(id.as_str(), trimmed.as_str());
                }
            }
        }

        mod first_byte {
            use super::*;

            proptest! {
                #[test]
                fn matches_first_byte_of_as_str(raw in "[a-z0-9_/-]{1,64}") {
                    let expected = raw.as_bytes()[0];
                    let id = PatternId::try_new(raw);
                    prop_assert_eq!(id.as_ref().map(PatternId::first_byte), Ok(expected));
                }
            }
        }
    }

    mod pattern_version {
        use super::*;

        proptest! {
            #[test]
            fn try_new_matches_positive_u16_range(raw in any::<u16>()) {
                prop_assert_eq!(PatternVersion::try_new(raw).is_ok(), raw >= 1);
            }
        }

        mod next_version {
            use super::*;

            proptest! {
                #[test]
                fn matches_checked_increment_without_overflow(raw in 1u16..=u16::MAX) {
                    let version = PatternVersion::try_new(raw);
                    let expected = raw.checked_add(1).and_then(|n| PatternVersion::try_new(n).ok());
                    prop_assert_eq!(version.ok().map(PatternVersion::next_version), Some(expected));
                }
            }
        }
    }
}
