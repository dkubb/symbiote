use proptest::prelude::*;

use symbiote_provider_contract::{MAX_PROMPT_BYTES, PromptText};

mod prompt_text {
    use super::*;

    proptest! {
        #[test]
        fn accepts_any_non_empty_utf8_payload_within_byte_limit(raw in "[^\\x00]{0,256}") {
            let expected_ok = !raw.is_empty() && raw.len() <= MAX_PROMPT_BYTES;
            let parsed = PromptText::try_new(raw.clone());
            prop_assert_eq!(parsed.is_ok(), expected_ok);
            if let Ok(prompt) = parsed {
                prop_assert_eq!(prompt.as_str(), raw.as_str());
            }
        }
    }
}
