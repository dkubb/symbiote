use core::str::FromStr;

use symbiote_provider_contract::{MAX_PROMPT_BYTES, PromptText};

mod prompt_text {
    use super::*;

    #[test]
    fn enforces_non_empty_and_upper_byte_bounds() {
        let ok = PromptText::from_str("Execute Job 1\nwith details");
        assert_eq!(ok.as_ref().map(PromptText::as_str), Ok("Execute Job 1\nwith details"));
        let max_raw = "a".repeat(MAX_PROMPT_BYTES);
        assert_eq!(
            PromptText::try_new(max_raw.clone()).as_ref().map(PromptText::as_str),
            Ok(max_raw.as_str())
        );
        assert!(PromptText::try_new(String::new()).is_err());
        assert!(PromptText::try_new("a".repeat(MAX_PROMPT_BYTES + 1)).is_err());
        assert!(schemars::schema_for!(PromptText).as_object().is_some());
    }

    #[test]
    fn round_trips_json_and_rejects_empty_or_oversized_wire_values() {
        let prompt = PromptText::try_new("Execute Job 2".to_owned());
        let encoded = prompt.as_ref().ok().and_then(|p| serde_json::to_string(p).ok());
        assert_eq!(encoded.as_deref(), Some("\"Execute Job 2\""));
        assert_eq!(
            encoded.as_deref().and_then(|s| serde_json::from_str::<PromptText>(s).ok()),
            prompt.ok()
        );
        assert!(serde_json::from_str::<PromptText>("\"\"").is_err());
        let too_large = format!("\"{}\"", "a".repeat(MAX_PROMPT_BYTES + 1));
        assert!(serde_json::from_str::<PromptText>(&too_large).is_err());
    }
}
