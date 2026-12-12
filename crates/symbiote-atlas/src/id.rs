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
                (b'a' <= out && out <= b'z')
                    || (b'0' <= out && out <= b'9')
                    || out == b'-'
                    || out == b'_'
                    || out == b'/',
        {
            self.as_str().as_bytes()[0]
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::borrow::ToOwned;
    use alloc::string::ToString;
    use core::str::FromStr;

    use super::PatternId;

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
}

#[cfg(test)]
mod proptests {
    use alloc::borrow::ToOwned;

    use proptest::prelude::*;

    use super::PatternId;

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
}
