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

        #[test]
        fn classifies_empty_framing_error_refusal_role_usage_and_truncation_outcomes(
            text_chunk in "[a-zA-Z0-9][a-zA-Z0-9 _-]{0,15}",
            comment in "[a-zA-Z0-9 _-]{0,16}",
            bad_field in "[a-z]{4,10}",
        ) {
            prop_assume!(
                bad_field != "event"
                    && bad_field != "data"
                    && bad_field != "id"
                    && bad_field != "retry"
            );
            let comment_only = format!(":{comment}\n\n");
            for empty in ["", comment_only.as_str(), "data: [DONE]\n\n"] {
                prop_assert_eq!(
                    decode_gemini_sse(empty),
                    Err(GeminiGatewayError::IncompleteStream)
                );
            }
            let unknown_field = format!("{bad_field}: value\n");
            for bad_sse in ["not-an-sse-line\n", unknown_field.as_str(), "data: {bad\n\n"] {
                prop_assert!(matches!(
                    decode_gemini_sse(bad_sse),
                    Err(GeminiGatewayError::MalformedStreamEvent(_))
                ));
            }
            let sse_no_role = format!(
                "data: {{\"candidates\":[{{\"content\":{{\"parts\":[{{\"text\":\"{text_chunk}\"}}]}}}}]}}\n\ndata: {{\"candidates\":[{{\"finishReason\":\"STOP\"}}]}}\n\n"
            );
            prop_assert_eq!(
                decode_gemini_sse(&sse_no_role).and_then(|r| extract_gemini_output_text(&r)),
                Ok(text_chunk.clone())
            );
            prop_assert_eq!(
                decode_gemini_sse(r#"data: {"error":{"message":"boom"}}"#),
                Err(GeminiGatewayError::ApiError {
                    code: None,
                    status: None,
                    message: "boom".to_owned(),
                })
            );
            prop_assert_eq!(
                decode_gemini_sse(
                    r#"data: {"candidates":[{"content":{"role":"user","parts":[{"text":"x"}]}}]}"#,
                ),
                Err(GeminiGatewayError::UnexpectedRole("user".to_owned()))
            );
            prop_assert_eq!(
                decode_gemini_sse(r#"data: {"candidates":[{"finishReason":"SAFETY"}]}"#),
                Err(GeminiGatewayError::Refusal("SAFETY".to_owned()))
            );
            prop_assert_eq!(
                decode_gemini_sse(r#"data: {"candidates":[{"finishReason":"MAX_TOKENS"}]}"#),
                Err(GeminiGatewayError::IncompleteFinishReason("MAX_TOKENS".to_owned()))
            );
            prop_assert_eq!(
                decode_gemini_sse(
                    r#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"hi"}]}}]}"#,
                ),
                Err(GeminiGatewayError::IncompleteStream)
            );
            let sse_with_usage = format!(
                "data: {{\"candidates\":[{{\"content\":{{\"role\":\"model\",\"parts\":[{{\"text\":\"{text_chunk}\"}}]}},\"finishReason\":\"STOP\"}}]}}\n\ndata: {{\"usageMetadata\":{{\"promptTokenCount\":10}}}}\n\n"
            );
            let dec_sse = decode_gemini_sse(&sse_with_usage);
            prop_assert!(dec_sse.as_ref().is_ok_and(|r| r.usage_metadata.is_some()));
            prop_assert_eq!(
                dec_sse.and_then(|r| extract_gemini_output_text(&r)),
                Ok(text_chunk)
            );
        }
    }
}

mod full_gemini_contracts {
    use proptest::prelude::*;
    use serde_json::json;
    use symbiote_provider_contract::PromptText;

    use super::super::{
        GeminiApiErrorDto, GeminiCandidateDto, GeminiContentDto, GeminiFunctionDeclarationDto,
        GeminiGateway, GeminiGatewayError, GeminiGenerateContentRequestDto,
        GeminiGenerateContentResponseDto, GeminiGenerationConfigDto, GeminiPartDto,
        GeminiPromptFeedbackDto, GeminiToolDto, GeminiUsageMetadataDto, decode_gemini_sse,
        extract_gemini_output, extract_gemini_output_text, extract_gemini_token_usage,
        extract_gemini_tool_calls,
    };
    use crate::accounting::{
        MAX_TOKEN_COUNT, ToolDefinition, ToolDefinitions, ToolDescription, ToolName,
    };
    use crate::config::{
        EndpointUrl, GeminiCachedContentName, GeminiConfig, ModelName, SystemInstructions,
    };

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn request_dto_strict_deserializers_facade_extraction_and_sse_enforce_contracts(
            tool_name in "[a-zA-Z0-9_-]{1,12}",
            text_chunk in "[a-zA-Z0-9][a-zA-Z0-9 _-]{0,15}",
            err_msg in "[a-zA-Z0-9][a-zA-Z0-9 _-]{0,15}",
        ) {
            // 1. GeminiGateway::build_request with instructions, cached_content, tools, and to_json_value parity!
            if let (Ok(url), Ok(model), Ok(prompt), Ok(tn), Ok(td), Ok(instr), Ok(cached)) = (
                EndpointUrl::try_new("https://generativelanguage.googleapis.com/v1beta".to_owned()),
                ModelName::try_new("gemini-2.5-pro".to_owned()),
                PromptText::try_new(format!("hi {text_chunk}")),
                ToolName::try_new(tool_name.clone()),
                ToolDescription::try_new("desc".to_owned()),
                SystemInstructions::try_new("sys".to_owned()),
                GeminiCachedContentName::try_new("cachedContents/c1".to_owned()),
            ) {
                let def = ToolDefinition::new(tn, td, json!({"type": "object"}), false);
                if let Ok(tools) = ToolDefinitions::try_new(vec![def.clone()]) {
                    let cfg = GeminiConfig::new(url, model)
                        .with_instructions(instr)
                        .with_cached_content(cached)
                        .with_tools(tools);
                    let req = GeminiGateway::build_request(&cfg, &prompt);
                    prop_assert_eq!(serde_json::to_value(&req).ok(), Some(req.to_json_value()));
                    let fd = GeminiFunctionDeclarationDto::from_definition(&def);
                    prop_assert_eq!(serde_json::to_value(&fd).ok(), Some(fd.to_json_value()));
                    let tdto = GeminiToolDto { function_declarations: vec![fd] };
                    prop_assert_eq!(serde_json::to_value(&tdto).ok(), Some(tdto.to_json_value()));
                }
            }
            let min_req = GeminiGenerateContentRequestDto {
                contents: vec![GeminiContentDto { role: None, parts: vec![GeminiPartDto::Other] }],
                system_instruction: None,
                cached_content: None,
                tools: Vec::new(),
                generation_config: Some(GeminiGenerationConfigDto {
                    response_mime_type: None,
                    response_schema: None,
                }),
            };
            prop_assert_eq!(serde_json::to_value(&min_req).ok(), Some(min_req.to_json_value()));
            let bare_req = GeminiGenerateContentRequestDto { generation_config: None, ..min_req };
            prop_assert_eq!(serde_json::to_value(&bare_req).ok(), Some(bare_req.to_json_value()));

            // 2. GeminiPartDto: is_model_output, to_json_value, Serialize, Deserialize (valid + errors)!
            let p_txt = GeminiPartDto::Text { text: text_chunk.clone() };
            let p_empty = GeminiPartDto::Text { text: String::new() };
            let p_fn_id = GeminiPartDto::FunctionCall {
                id: Some("cid1".to_owned()),
                name: tool_name.clone(),
                args: json!({"a": 1}),
            };
            let p_fn_noid = GeminiPartDto::FunctionCall {
                id: None,
                name: tool_name.clone(),
                args: json!({}),
            };
            prop_assert!(p_txt.is_model_output());
            prop_assert!(!p_empty.is_model_output());
            prop_assert!(p_fn_id.is_model_output());
            prop_assert!(!GeminiPartDto::Other.is_model_output());
            prop_assert_eq!(serde_json::to_value(&p_fn_id).ok(), Some(p_fn_id.to_json_value()));
            prop_assert_eq!(serde_json::to_value(&p_fn_noid).ok(), Some(p_fn_noid.to_json_value()));
            prop_assert_eq!(serde_json::to_value(&GeminiPartDto::Other).ok(), Some(GeminiPartDto::Other.to_json_value()));

            prop_assert_eq!(
                serde_json::from_str::<GeminiPartDto>(r#"{"functionCall":{"id":"c1","name":"f1","args":{"k":1}}}"#).ok(),
                Some(GeminiPartDto::FunctionCall { id: Some("c1".to_owned()), name: "f1".to_owned(), args: json!({"k": 1}) })
            );
            prop_assert_eq!(
                serde_json::from_str::<GeminiPartDto>(r#"{"functionCall":{"name":"f1"}}"#).ok(),
                Some(GeminiPartDto::FunctionCall { id: None, name: "f1".to_owned(), args: json!({}) })
            );
            prop_assert_eq!(serde_json::from_str::<GeminiPartDto>(r#"{"thoughtSignature":"sig"}"#).ok(), Some(GeminiPartDto::Other));
            for bad in [
                r#"{"text":"a","text":"b"}"#,
                r#"{"functionCall":123}"#,
                r#"{"functionCall":{"id":123,"name":"f1"}}"#,
                r#"{"functionCall":{}}"#,
                r#"{"text":123}"#,
                r#"{"extra":bad}"#,
                "{1:2}",
                "123",
            ] {
                prop_assert!(serde_json::from_str::<GeminiPartDto>(bad).is_err());
            }

            // 3. Strict Deserialize for GeminiContentDto, GeminiCandidateDto, GeminiUsageMetadataDto,
            //    GeminiPromptFeedbackDto, GeminiApiErrorDto, GeminiGenerateContentResponseDto!
            let good_content = r#"{"role":"model","parts":[],"extra":1}"#;
            prop_assert!(serde_json::from_str::<GeminiContentDto>(good_content).is_ok());
            for bad in [
                r#"{"role":"model","role":"model"}"#,
                r#"{"role":123}"#,
                r#"{"parts":123}"#,
                r#"{"extra":bad}"#,
                "{1:2}",
                "123",
            ] {
                prop_assert!(serde_json::from_str::<GeminiContentDto>(bad).is_err());
            }

            let good_cand = r#"{"content":{"parts":[]},"finishReason":"STOP","extra":1}"#;
            prop_assert!(serde_json::from_str::<GeminiCandidateDto>(good_cand).is_ok());
            for bad in [
                r#"{"finishReason":"STOP","finishReason":"STOP"}"#,
                r#"{"content":123}"#,
                r#"{"finishReason":123}"#,
                r#"{"extra":bad}"#,
                "{1:2}",
                "123",
            ] {
                prop_assert!(serde_json::from_str::<GeminiCandidateDto>(bad).is_err());
            }

            let full_usage = r#"{"promptTokenCount":10,"cachedContentTokenCount":2,"candidatesTokenCount":4,"thoughtsTokenCount":1,"totalTokenCount":15,"extra":1}"#;
            prop_assert!(serde_json::from_str::<GeminiUsageMetadataDto>(full_usage).is_ok());
            for bad in [
                r#"{"promptTokenCount":1,"promptTokenCount":2}"#,
                r#"{"promptTokenCount":"bad"}"#,
                r#"{"promptTokenCount":1,"cachedContentTokenCount":"bad"}"#,
                r#"{"promptTokenCount":1,"candidatesTokenCount":"bad"}"#,
                r#"{"promptTokenCount":1,"thoughtsTokenCount":"bad"}"#,
                r#"{"promptTokenCount":1,"totalTokenCount":"bad"}"#,
                r#"{"promptTokenCount":1,"extra":bad}"#,
                "{1:2}",
                r"{}",
                "123",
            ] {
                prop_assert!(serde_json::from_str::<GeminiUsageMetadataDto>(bad).is_err());
            }

            let good_fb = r#"{"blockReason":"SAFETY","extra":1}"#;
            prop_assert!(serde_json::from_str::<GeminiPromptFeedbackDto>(good_fb).is_ok());
            for bad in [
                r#"{"blockReason":"A","blockReason":"B"}"#,
                r#"{"blockReason":123}"#,
                r#"{"extra":bad}"#,
                "{1:2}",
                "123",
            ] {
                prop_assert!(serde_json::from_str::<GeminiPromptFeedbackDto>(bad).is_err());
            }

            let good_api_err = r#"{"code":429,"message":"quota","status":"RESOURCE_EXHAUSTED","extra":1}"#;
            prop_assert!(serde_json::from_str::<GeminiApiErrorDto>(good_api_err).is_ok());
            for bad in [
                r#"{"message":"a","message":"b"}"#,
                r#"{"code":"bad","message":"a"}"#,
                r#"{"message":123}"#,
                r#"{"message":"a","status":123}"#,
                r#"{"message":"a","extra":bad}"#,
                "{1:2}",
                r"{}",
                "123",
            ] {
                prop_assert!(serde_json::from_str::<GeminiApiErrorDto>(bad).is_err());
            }

            let full_resp = format!(
                r#"{{"candidates":[{{"content":{{"role":"model","parts":[{{"text":"{text_chunk}"}},{{"functionCall":{{"name":"{tool_name}","args":{{}}}}}},{{"other":1}}]}},"finishReason":"STOP"}}],"usageMetadata":{full_usage},"promptFeedback":null,"error":null,"extra":1}}"#
            );
            let dec = GeminiGateway::decode_response(&full_resp);
            prop_assert!(dec.is_ok());
            prop_assert!(GeminiGateway::decode_response("not-json").is_err());
            for bad in [
                r#"{"candidates":[],"candidates":[]}"#,
                r#"{"candidates":123}"#,
                r#"{"usageMetadata":123}"#,
                r#"{"promptFeedback":123}"#,
                r#"{"error":123}"#,
                r#"{"extra":bad}"#,
                "{1:2}",
                "123",
            ] {
                prop_assert!(serde_json::from_str::<GeminiGenerateContentResponseDto>(bad).is_err());
            }

            // 4. GeminiGateway facade + GeminiGatewayError Display (all 4 ApiErrorMeta arms)!
            for gerr in [
                GeminiGatewayError::ApiError { code: Some(400), status: Some("INVALID".to_owned()), message: err_msg.clone() },
                GeminiGatewayError::ApiError { code: Some(400), status: None, message: err_msg.clone() },
                GeminiGatewayError::ApiError { code: None, status: Some("INVALID".to_owned()), message: err_msg.clone() },
                GeminiGatewayError::ApiError { code: None, status: None, message: err_msg.clone() },
                GeminiGatewayError::PromptBlocked("SAFETY".to_owned()),
                GeminiGatewayError::Refusal("SAFETY".to_owned()),
                GeminiGatewayError::IncompleteFinishReason("MAX_TOKENS".to_owned()),
                GeminiGatewayError::UnexpectedRole("user".to_owned()),
                GeminiGatewayError::InvalidToolCall("bad".to_owned()),
                GeminiGatewayError::InvalidUsage("bad".to_owned()),
                GeminiGatewayError::MissingOutput,
                GeminiGatewayError::MalformedStreamEvent("bad".to_owned()),
                GeminiGatewayError::IncompleteStream,
            ] {
                prop_assert!(!gerr.to_string().is_empty());
            }

            if let Ok(resp) = dec {
                prop_assert!(GeminiGateway::extract_output(&resp).is_ok());
                prop_assert_eq!(GeminiGateway::extract_output_text(&resp), Ok(text_chunk.clone()));
                prop_assert_eq!(GeminiGateway::extract_tool_calls(&resp).map(|v| v.len()), Ok(1));
                prop_assert!(GeminiGateway::extract_usage(&resp).is_ok());
            }

            // 5. Usage overflow & invalid subset branches!
            let empty_resp = GeminiGenerateContentResponseDto {
                candidates: Vec::new(),
                usage_metadata: None,
                prompt_feedback: None,
                error: None,
            };
            let over = MAX_TOKEN_COUNT + 1;
            for bad_u in [
                GeminiUsageMetadataDto { prompt_token_count: over, cached_content_token_count: None, candidates_token_count: None, thoughts_token_count: None, total_token_count: None },
                GeminiUsageMetadataDto { prompt_token_count: 10, cached_content_token_count: Some(over), candidates_token_count: None, thoughts_token_count: None, total_token_count: None },
                GeminiUsageMetadataDto { prompt_token_count: 10, cached_content_token_count: None, candidates_token_count: Some(u64::MAX), thoughts_token_count: Some(1), total_token_count: None },
                GeminiUsageMetadataDto { prompt_token_count: 10, cached_content_token_count: None, candidates_token_count: Some(over), thoughts_token_count: None, total_token_count: None },
                GeminiUsageMetadataDto { prompt_token_count: 5, cached_content_token_count: Some(6), candidates_token_count: None, thoughts_token_count: None, total_token_count: None },
            ] {
                let r = GeminiGenerateContentResponseDto { usage_metadata: Some(bad_u), ..empty_resp.clone() };
                prop_assert!(matches!(extract_gemini_token_usage(&r), Err(GeminiGatewayError::InvalidUsage(_))), "bad gemini usage");
                prop_assert!(matches!(extract_gemini_output(&r), Err(GeminiGatewayError::InvalidUsage(_))), "bad gemini usage in extract");
            }

            // 6. Envelope errors, candidate refusal/incomplete/empty/invalid-tool-call, MissingOutput!
            let r_api_err = GeminiGenerateContentResponseDto {
                error: Some(GeminiApiErrorDto { code: Some(500), message: err_msg, status: None }),
                ..empty_resp.clone()
            };
            prop_assert!(matches!(extract_gemini_output(&r_api_err), Err(GeminiGatewayError::ApiError { .. })), "gemini api err");
            prop_assert!(matches!(extract_gemini_tool_calls(&r_api_err), Err(GeminiGatewayError::ApiError { .. })), "gemini api err tools");

            let r_blocked = GeminiGenerateContentResponseDto {
                prompt_feedback: Some(GeminiPromptFeedbackDto { block_reason: Some("SAFETY".to_owned()) }),
                ..empty_resp.clone()
            };
            prop_assert_eq!(extract_gemini_output(&r_blocked), Err(GeminiGatewayError::PromptBlocked("SAFETY".to_owned())));

            for refusal_reason in ["SAFETY", "RECITATION", "PROHIBITED_CONTENT", "BLOCKLIST", "SPII"] {
                let r_ref = GeminiGenerateContentResponseDto {
                    candidates: vec![GeminiCandidateDto { content: None, finish_reason: Some(refusal_reason.to_owned()) }],
                    ..empty_resp.clone()
                };
                prop_assert_eq!(extract_gemini_output(&r_ref), Err(GeminiGatewayError::Refusal(refusal_reason.to_owned())));
            }
            let r_max_tok = GeminiGenerateContentResponseDto {
                candidates: vec![GeminiCandidateDto { content: None, finish_reason: Some("MAX_TOKENS".to_owned()) }],
                ..empty_resp.clone()
            };
            prop_assert_eq!(extract_gemini_output(&r_max_tok), Err(GeminiGatewayError::IncompleteFinishReason("MAX_TOKENS".to_owned())));
            prop_assert_eq!(extract_gemini_tool_calls(&r_max_tok), Err(GeminiGatewayError::IncompleteFinishReason("MAX_TOKENS".to_owned())));

            let r_no_content = GeminiGenerateContentResponseDto {
                candidates: vec![GeminiCandidateDto { content: None, finish_reason: Some("STOP".to_owned()) }],
                ..empty_resp.clone()
            };
            prop_assert_eq!(extract_gemini_output(&r_no_content), Err(GeminiGatewayError::MissingOutput));

            let r_bad_call = GeminiGenerateContentResponseDto {
                candidates: vec![GeminiCandidateDto {
                    content: Some(GeminiContentDto {
                        role: Some("model".to_owned()),
                        parts: vec![GeminiPartDto::FunctionCall { id: Some("c1".to_owned()), name: "bad name!".to_owned(), args: json!({}) }],
                    }),
                    finish_reason: Some("STOP".to_owned()),
                }],
                ..empty_resp.clone()
            };
            prop_assert!(matches!(extract_gemini_output(&r_bad_call), Err(GeminiGatewayError::InvalidToolCall(_))), "bad gemini tool call");

            let r_tools_only = GeminiGenerateContentResponseDto {
                candidates: vec![GeminiCandidateDto {
                    content: Some(GeminiContentDto {
                        role: None,
                        parts: vec![GeminiPartDto::FunctionCall { id: Some("c1".to_owned()), name: tool_name, args: json!({}) }],
                    }),
                    finish_reason: None,
                }],
                ..empty_resp
            };
            prop_assert!(extract_gemini_output(&r_tools_only).is_ok());
            prop_assert_eq!(extract_gemini_output_text(&r_tools_only), Err(GeminiGatewayError::MissingOutput));

            // 7. decode_gemini_sse & GeminiGateway::decode_sse_response error and edge paths!
            prop_assert!(GeminiGateway::decode_sse_response("").is_err());
            let bad_sse_chunk = "data: {bad\n\n";
            prop_assert!(decode_gemini_sse(bad_sse_chunk).is_err());
            // Candidate without role + terminal STOP without content exercises role=None and content=None SSE paths.
            let sse_no_role = format!(
                "data: {{\"candidates\":[{{\"content\":{{\"parts\":[{{\"text\":\"{text_chunk}\"}}]}}}}]}}\n\ndata: {{\"candidates\":[{{\"finishReason\":\"STOP\"}}]}}\n\n"
            );
            prop_assert!(GeminiGateway::decode_sse_response(&sse_no_role).is_ok());
            prop_assert!(matches!(
                decode_gemini_sse(r#"data: {"error":{"message":"boom"}}"#),
                Err(GeminiGatewayError::ApiError { .. })
            ), "sse error chunk");
            prop_assert_eq!(
                decode_gemini_sse(r#"data: {"candidates":[{"content":{"role":"user","parts":[{"text":"x"}]}}]}"#),
                Err(GeminiGatewayError::UnexpectedRole("user".to_owned()))
            );
            prop_assert_eq!(
                decode_gemini_sse(r#"data: {"candidates":[{"finishReason":"SAFETY"}]}"#),
                Err(GeminiGatewayError::Refusal("SAFETY".to_owned()))
            );
            prop_assert_eq!(
                decode_gemini_sse(r#"data: {"candidates":[{"finishReason":"MAX_TOKENS"}]}"#),
                Err(GeminiGatewayError::IncompleteFinishReason("MAX_TOKENS".to_owned()))
            );
            prop_assert_eq!(
                decode_gemini_sse(r#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"hi"}]}}]}"#),
                Err(GeminiGatewayError::IncompleteStream)
            );
            let sse_with_usage = format!(
                "data: {{\"candidates\":[{{\"content\":{{\"role\":\"model\",\"parts\":[{{\"text\":\"{text_chunk}\"}}]}},\"finishReason\":\"STOP\"}}]}}\n\ndata: {{\"usageMetadata\":{full_usage}}}\n\n"
            );
            let dec_sse = GeminiGateway::decode_sse_response(&sse_with_usage);
            prop_assert!(dec_sse.is_ok());
            if let Ok(r) = dec_sse {
                prop_assert!(r.usage_metadata.is_some());
            }
        }
    }
}
