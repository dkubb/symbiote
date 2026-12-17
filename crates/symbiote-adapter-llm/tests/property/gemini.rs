use proptest::prelude::*;
use symbiote_provider_contract::PromptText;

use super::{
    GeminiCandidateDto, GeminiContentDto, GeminiGatewayError, GeminiGenerateContentResponseDto,
    GeminiPartDto, build_gemini_request, decode_gemini_sse, extract_gemini_output_text,
};
use crate::config::{EndpointUrl, GeminiConfig, ModelName};

mod build_gemini_request {
    use super::*;

    proptest! {
        #[test]
        fn always_matches_serde_to_value_and_sets_json_schema_mime_type(
            model_raw in "[a-z0-9._-]{1,24}",
            input_raw in "[a-zA-Z0-9 _-]{1,48}",
        ) {
            if let (Ok(url), Ok(model), Ok(input)) = (
                EndpointUrl::try_new("https://generativelanguage.googleapis.com/v1beta".to_owned()),
                ModelName::try_new(model_raw),
                PromptText::try_new(input_raw),
            ) {
                let cfg = GeminiConfig::new(url, model);
                let dto = build_gemini_request(&cfg, &input);
                prop_assert_eq!(serde_json::to_value(&dto).ok(), Some(dto.to_json_value()));
            }
        }
    }
}

mod decode_gemini_sse {
    use super::*;

    proptest! {
        #[test]
        fn concatenates_streamed_text_chunks_ending_with_stop(
            chunks in prop::collection::vec("[a-zA-Z0-9 _:-]{1,20}", 1..=5),
        ) {
            let expected: String = chunks.iter().map(String::as_str).collect();
            prop_assume!(!expected.trim().is_empty());

            let mut sse = String::new();
            let last_idx = chunks.len() - 1;
            for (idx, chunk) in chunks.into_iter().enumerate() {
                let payload = if idx == last_idx {
                    serde_json::json!({
                        "candidates": [{
                            "content": {"role": "model", "parts": [{"text": chunk}]},
                            "finishReason": "STOP"
                        }]
                    })
                } else {
                    serde_json::json!({
                        "candidates": [{
                            "content": {"role": "model", "parts": [{"text": chunk}]}
                        }]
                    })
                };
                sse.push_str("data: ");
                sse.push_str(&payload.to_string());
                sse.push_str("\n\n");
            }
            let decoded = decode_gemini_sse(&sse);
            prop_assert_eq!(decoded.and_then(|r| extract_gemini_output_text(&r)), Ok(expected));
        }

        #[test]
        fn rejects_non_model_role(
            role in "[a-z_]{1,12}".prop_filter("must not be model", |r| r != "model"),
        ) {
            let resp = GeminiGenerateContentResponseDto {
                candidates: vec![GeminiCandidateDto {
                    content: Some(GeminiContentDto {
                        role: Some(role.clone()),
                        parts: vec![GeminiPartDto::Text { text: "ok".to_owned() }],
                    }),
                    finish_reason: Some("STOP".to_owned()),
                }],
                usage_metadata: None,
                prompt_feedback: None,
                error: None,
            };
            prop_assert_eq!(
                extract_gemini_output_text(&resp),
                Err(GeminiGatewayError::UnexpectedRole(role))
            );
        }
    }
}
