use alloc::borrow::ToOwned;

use proptest::prelude::*;

use symbiote_atlas::{ModelName, PatternId, PatternVersion};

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
        fn try_from_u16_matches_positive_u16_range(raw in prop_oneof![Just(0u16), any::<u16>()]) {
            let expected = PatternVersion::try_from_u16(raw);
            prop_assert_eq!(expected.is_some(), raw >= 1);
            let raw_str = alloc::format!("{raw}");
            prop_assert_eq!(raw_str.parse::<PatternVersion>().ok(), expected);
            let non_numeric = alloc::format!("x{raw}");
            prop_assert!(non_numeric.parse::<PatternVersion>().is_err());
        }
    }

    mod next_version {
        use super::*;

        proptest! {
            #[test]
            fn matches_checked_increment_without_overflow(
                raw in prop_oneof![Just(u16::MAX), 1u16..=u16::MAX],
            ) {
                let version = PatternVersion::try_from_u16(raw);
                let expected = raw.checked_add(1).and_then(PatternVersion::try_from_u16);
                prop_assert_eq!(version.map(PatternVersion::next_version), Some(expected));
            }
        }
    }
}

mod model_name {
    use super::*;

    fn is_identifier_byte(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/')
    }

    proptest! {
        #[test]
        fn try_new_matches_trimmed_charset_and_length(raw in "[a-zA-Z0-9._:/ \\t-]{0,140}") {
            let trimmed = raw.trim_ascii().to_owned();
            let expected_ok = !trimmed.is_empty()
                && trimmed.len() <= 128
                && trimmed.bytes().all(is_identifier_byte);
            let result = ModelName::try_new(raw);
            prop_assert_eq!(result.is_ok(), expected_ok);
            if let Ok(name) = result {
                prop_assert_eq!(name.as_str(), trimmed.as_str());
            }
        }
    }

    #[cfg(feature = "proptest")]
    proptest! {
        #[test]
        fn arbitrary_values_satisfy_model_name_bounds(name in any::<ModelName>()) {
            prop_assert!(!name.as_str().is_empty());
            prop_assert!(name.as_str().len() <= 128);
        }
    }
}
