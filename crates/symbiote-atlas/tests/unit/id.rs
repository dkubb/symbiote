use alloc::borrow::ToOwned;
use alloc::string::ToString;
use core::num::NonZeroU16;
use core::str::FromStr;

use symbiote_atlas::{ModelName, PatternId, PatternVersion};

mod pattern_id {
    use super::*;

    #[test]
    fn accepts_valid_normalized_identifiers() {
        let trimmed = PatternId::try_new("  core/review_loop-1  ".to_owned());
        assert!(trimmed.is_ok());
        assert_eq!(trimmed.as_ref().map(PatternId::as_str), Ok("core/review_loop-1"));
        assert_eq!(trimmed.as_ref().map(ToString::to_string).as_deref(), Ok("core/review_loop-1"));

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
        assert_eq!(min.as_u16(), 1);
        assert_eq!(min.as_inner().get(), 1);
        assert_eq!(max.into_inner().get(), 65535);
        assert_eq!(PatternVersion::try_from_u16(1), Some(min));
        assert_eq!(PatternVersion::try_from_u16(65535), Some(max));
        assert_eq!(PatternVersion::try_from_u16(0), None);
        assert_eq!(PatternVersion::try_new(NonZeroU16::MIN), Ok(min));
        assert_eq!(PatternVersion::try_new(NonZeroU16::MAX), Ok(max));
        assert_eq!(PatternVersion::try_from(NonZeroU16::MIN), Ok(min));
        assert_eq!(PatternVersion::from_str("42").ok(), PatternVersion::try_from_u16(42));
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

mod model_name {
    use super::*;

    #[test]
    fn trims_and_enforces_ascii_charset_and_length() {
        let trimmed = ModelName::try_new("  openai/gpt-5.4:latest_1  ".to_owned());
        assert_eq!(trimmed.as_ref().map(ModelName::as_str), Ok("openai/gpt-5.4:latest_1"));
        assert_eq!(
            trimmed.as_ref().map(ToString::to_string).as_deref(),
            Ok("openai/gpt-5.4:latest_1")
        );
        assert_eq!(
            ModelName::from_str("gemini-2.5-pro").as_ref().map(ModelName::as_str),
            Ok("gemini-2.5-pro")
        );
        assert_eq!(
            ModelName::try_from("claude-sonnet-4-6").as_ref().map(ModelName::as_str),
            Ok("claude-sonnet-4-6")
        );
        let max_raw = "m".repeat(128);
        assert_eq!(
            ModelName::try_new(max_raw.clone()).as_ref().map(ModelName::as_str),
            Ok(max_raw.as_str())
        );

        assert!(ModelName::try_new(alloc::string::String::new()).is_err());
        assert!(ModelName::try_new("   \t\n ".to_owned()).is_err());
        assert!(ModelName::try_new("m".repeat(129)).is_err());
        assert!(ModelName::try_new("has space".to_owned()).is_err());
        assert!(ModelName::try_new("bad\nline".to_owned()).is_err());
        assert!(ModelName::try_new("bad\u{0000}nul".to_owned()).is_err());
        assert!(ModelName::try_new("caf\u{00e9}".to_owned()).is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_invalid_values() {
        let name = ModelName::try_new("  gpt-5.4  ".to_owned());
        assert_eq!(
            name.as_ref().ok().and_then(|v| serde_json::to_string(v).ok()).as_deref(),
            Some("\"gpt-5.4\"")
        );
        assert_eq!(serde_json::from_str::<ModelName>("\"  gpt-5.4  \"").ok(), name.ok());
        assert!(serde_json::from_str::<ModelName>("\"\"").is_err());
        assert!(serde_json::from_str::<ModelName>("\"has space\"").is_err());
        assert!(serde_json::from_str::<ModelName>("42").is_err());
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn exports_json_schema() {
        let schema = schemars::schema_for!(ModelName);
        assert!(schema.as_object().is_some());
    }
}
