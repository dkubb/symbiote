use core::str::FromStr;

use serde_json::json;
use symbiote_provider_contract::PromptText;

use super::{
    GEMINI_JSON_MIME_TYPE, GeminiApiErrorDto, GeminiCandidateDto, GeminiContentDto,
    GeminiFunctionDeclarationDto, GeminiGateway, GeminiGatewayError,
    GeminiGenerateContentRequestDto, GeminiGenerateContentResponseDto, GeminiGenerationConfigDto,
    GeminiPartDto, GeminiPromptFeedbackDto, GeminiToolDto, GeminiUsageMetadataDto,
    build_gemini_request, decode_gemini_sse, extract_gemini_output, extract_gemini_output_text,
    extract_gemini_token_usage, extract_gemini_tool_calls,
};
use crate::accounting::{
    MAX_TOKEN_COUNT, TokenCount, TokenUsage, ToolDefinition, ToolDefinitions, ToolDescription,
    ToolName,
};
use crate::config::{
    EndpointUrl, GeminiCachedContentName, GeminiConfig, ModelName, SystemInstructions,
};

mod gemini_gateway_error {
    use super::*;

    #[test]
    fn displays_all_variants() {
        let variants = [
            GeminiGatewayError::ApiError {
                code: Some(429),
                status: Some("RESOURCE_EXHAUSTED".to_owned()),
                message: "quota exceeded".to_owned(),
            },
            GeminiGatewayError::ApiError {
                code: Some(500),
                status: None,
                message: "internal".to_owned(),
            },
            GeminiGatewayError::ApiError {
                code: None,
                status: Some("INTERNAL".to_owned()),
                message: "internal".to_owned(),
            },
            GeminiGatewayError::ApiError { code: None, status: None, message: "err".to_owned() },
            GeminiGatewayError::PromptBlocked("SAFETY".to_owned()),
            GeminiGatewayError::Refusal("PROHIBITED_CONTENT".to_owned()),
            GeminiGatewayError::IncompleteFinishReason("MAX_TOKENS".to_owned()),
            GeminiGatewayError::UnexpectedRole("user".to_owned()),
            GeminiGatewayError::InvalidToolCall("bad name".to_owned()),
            GeminiGatewayError::InvalidUsage("cached exceeds input".to_owned()),
            GeminiGatewayError::MissingOutput,
            GeminiGatewayError::MalformedStreamEvent("bad json".to_owned()),
            GeminiGatewayError::IncompleteStream,
        ];
        for err in variants {
            assert_ne!(err.to_string(), "");
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
        }
    }
}

mod gemini_generate_content_request_dto {
    use super::*;

    mod to_json_value {
        use super::*;

        #[test]
        fn matches_serde_serialization_with_all_fields_and_minimal_fields() {
            let full = GeminiGenerateContentRequestDto {
                contents: vec![GeminiContentDto {
                    role: Some("user".to_owned()),
                    parts: vec![
                        GeminiPartDto::Text { text: "hello".to_owned() },
                        GeminiPartDto::FunctionCall {
                            id: Some("fc_1".to_owned()),
                            name: "run_check".to_owned(),
                            args: json!({"target": "all"}),
                        },
                        GeminiPartDto::Other,
                    ],
                }],
                system_instruction: Some(GeminiContentDto {
                    role: None,
                    parts: vec![GeminiPartDto::Text { text: "Be strict.".to_owned() }],
                }),
                cached_content: Some("cachedContents/ctx-1".to_owned()),
                tools: vec![GeminiToolDto {
                    function_declarations: vec![GeminiFunctionDeclarationDto {
                        name: "run_check".to_owned(),
                        description: "Run check".to_owned(),
                        parameters: json!({"type": "object"}),
                    }],
                }],
                generation_config: Some(GeminiGenerationConfigDto {
                    response_mime_type: Some(GEMINI_JSON_MIME_TYPE.to_owned()),
                    response_schema: Some(json!({"type": "object"})),
                }),
            };
            let wire = full.to_json_value();
            assert_eq!(serde_json::to_value(&full).ok(), Some(wire.clone()));
            assert_eq!(
                serde_json::from_str::<GeminiGenerateContentRequestDto>(&wire.to_string()).ok(),
                Some(full)
            );

            let minimal = GeminiGenerateContentRequestDto {
                contents: vec![GeminiContentDto { role: None, parts: Vec::new() }],
                system_instruction: None,
                cached_content: None,
                tools: Vec::new(),
                generation_config: None,
            };
            let min_wire = minimal.to_json_value();
            assert_eq!(serde_json::to_value(&minimal).ok(), Some(min_wire.clone()));
            assert_eq!(
                serde_json::from_str::<GeminiGenerateContentRequestDto>(&min_wire.to_string()).ok(),
                Some(minimal)
            );
            let empty_gen_cfg =
                GeminiGenerationConfigDto { response_mime_type: None, response_schema: None };
            assert_eq!(
                serde_json::to_value(&empty_gen_cfg).ok(),
                Some(empty_gen_cfg.to_json_value())
            );
            assert!(
                serde_json::from_str::<GeminiGenerateContentRequestDto>(
                    r#"{"contents":[],"unknown":true}"#
                )
                .is_err()
            );
        }
    }
}

mod build_gemini_request {
    use super::*;

    #[test]
    fn encodes_schema_system_instruction_cached_content_and_tools() {
        let checked = EndpointUrl::from_str("https://generativelanguage.googleapis.com/v1beta")
            .ok()
            .zip(ModelName::from_str("gemini-2.5-pro").ok())
            .zip(SystemInstructions::from_str("Return strict Symbiote JSON.").ok())
            .zip(GeminiCachedContentName::try_new("cachedContents/cache-42".to_owned()).ok())
            .zip(PromptText::from_str("Execute Job 1").ok())
            .zip(ToolName::try_new("verify_step".to_owned()).ok())
            .zip(ToolDescription::try_new("Verify step.".to_owned()).ok())
            .and_then(|((((((url, model), instr), cached), input), tname), tdesc)| {
                let tools = ToolDefinitions::try_new(vec![ToolDefinition::new(
                    tname,
                    tdesc,
                    json!({"type": "object"}),
                    true,
                )])
                .ok()?;
                let base_cfg = GeminiConfig::new(url.clone(), model.clone());
                let bare = build_gemini_request(&base_cfg, &input);
                assert_eq!(bare.tools.len(), 0);
                assert!(bare.system_instruction.is_none());
                assert!(bare.cached_content.is_none());

                let cfg = GeminiConfig::new(url, model)
                    .with_instructions(instr)
                    .with_cached_content(cached)
                    .with_tools(tools);
                let dto = GeminiGateway::build_request(&cfg, &input);
                let wire = dto.to_json_value();
                assert_eq!(serde_json::to_value(&dto).ok(), Some(wire.clone()));
                assert_eq!(
                    wire.pointer("/generationConfig/responseMimeType")
                        .and_then(serde_json::Value::as_str),
                    Some(GEMINI_JSON_MIME_TYPE)
                );
                assert_eq!(
                    wire.pointer("/generationConfig/responseSchema/type")
                        .and_then(serde_json::Value::as_str),
                    Some("object")
                );
                assert_eq!(
                    wire.pointer("/cachedContent").and_then(serde_json::Value::as_str),
                    Some("cachedContents/cache-42")
                );
                assert_eq!(
                    wire.pointer("/tools/0/functionDeclarations/0/name")
                        .and_then(serde_json::Value::as_str),
                    Some("verify_step")
                );
                Some(())
            });
        assert_eq!(checked, Some(()));
    }
}

mod extract_gemini_output {
    use super::*;

    #[test]
    fn extracts_text_function_calls_and_cached_thinking_usage_from_str() {
        let raw = json!({
            "candidates": [
                {
                    "content": {
                        "role": "model",
                        "parts": [
                            {"thought": true},
                            {"text": "{\"outcome\":1,"},
                            {"text": "\"context_delta\":[\"ok\"]}"},
                            {"functionCall": {"id": "call_explicit", "name": "run_check", "args": {"k": 1}}},
                            {"functionCall": {"name": "emit_note"}}
                        ],
                        "extra_content_meta": 1
                    },
                    "finishReason": "STOP",
                    "index": 0
                }
            ],
            "usageMetadata": {
                "promptTokenCount": 1_000,
                "cachedContentTokenCount": 700,
                "candidatesTokenCount": 150,
                "thoughtsTokenCount": 50,
                "totalTokenCount": 1_200,
                "extra_usage_meta": true
            },
            "promptFeedback": { "safetyRatings": [] },
            "modelVersion": "gemini-2.5-pro"
        })
        .to_string();

        let decoded = GeminiGateway::decode_response(&raw);
        assert!(decoded.is_ok());
        if let Ok(resp) = decoded {
            assert!(serde_json::to_value(&resp).is_ok());
            let out = GeminiGateway::extract_output(&resp);
            assert!(out.is_ok());
            if let Ok(out) = out {
                assert_eq!(
                    out.output_text.as_deref(),
                    Some(r#"{"outcome":1,"context_delta":["ok"]}"#)
                );
                assert_eq!(out.tool_calls.len(), 2);
                assert_eq!(out.tool_calls[0].call_id.as_str(), "call_explicit");
                assert_eq!(out.tool_calls[1].call_id.as_str(), "gemini_call_1");
                assert_eq!(out.tool_calls[1].arguments, json!({}));
                assert_eq!(
                    out.usage,
                    TokenUsage::try_new(
                        TokenCount::const_new::<1_000>(),
                        TokenCount::const_new::<700>(),
                        TokenCount::const_new::<200>(),
                        TokenCount::const_new::<50>(),
                    )
                    .ok()
                );
            }
            assert_eq!(
                GeminiGateway::extract_output_text(&resp),
                Ok(r#"{"outcome":1,"context_delta":["ok"]}"#.to_owned())
            );
            assert_eq!(GeminiGateway::extract_tool_calls(&resp).map(|c| c.len()), Ok(2));
            assert!(GeminiGateway::extract_usage(&resp).ok().flatten().is_some());
        }
        assert!(matches!(
            GeminiGateway::decode_response("{bad"),
            Err(GeminiGatewayError::MalformedStreamEvent(_))
        ));
    }

    #[test]
    fn fails_closed_on_api_error_block_refusal_role_tool_usage_and_empty_output() {
        let api_err_raw = r#"{"error":{"code":429,"message":"quota exceeded","status":"RESOURCE_EXHAUSTED","extra":1}}"#;
        let api_err = serde_json::from_str::<GeminiGenerateContentResponseDto>(api_err_raw);
        assert!(api_err.is_ok());
        if let Ok(resp) = api_err {
            assert!(serde_json::to_value(&resp).is_ok());
            assert_eq!(
                extract_gemini_output(&resp),
                Err(GeminiGatewayError::ApiError {
                    code: Some(429),
                    status: Some("RESOURCE_EXHAUSTED".to_owned()),
                    message: "quota exceeded".to_owned(),
                })
            );
            assert!(extract_gemini_tool_calls(&resp).is_err());
        }

        let blocked = GeminiGenerateContentResponseDto {
            candidates: Vec::new(),
            usage_metadata: None,
            prompt_feedback: Some(GeminiPromptFeedbackDto {
                block_reason: Some("SAFETY".to_owned()),
            }),
            error: None,
        };
        assert_eq!(
            extract_gemini_output(&blocked),
            Err(GeminiGatewayError::PromptBlocked("SAFETY".to_owned()))
        );

        let refusal = GeminiGenerateContentResponseDto {
            candidates: vec![GeminiCandidateDto {
                content: None,
                finish_reason: Some("SAFETY".to_owned()),
            }],
            usage_metadata: None,
            prompt_feedback: None,
            error: None,
        };
        assert_eq!(
            extract_gemini_output(&refusal),
            Err(GeminiGatewayError::Refusal("SAFETY".to_owned()))
        );

        let max_tokens = GeminiGenerateContentResponseDto {
            candidates: vec![GeminiCandidateDto {
                content: None,
                finish_reason: Some("MAX_TOKENS".to_owned()),
            }],
            usage_metadata: None,
            prompt_feedback: None,
            error: None,
        };
        assert_eq!(
            extract_gemini_output(&max_tokens),
            Err(GeminiGatewayError::IncompleteFinishReason("MAX_TOKENS".to_owned()))
        );
    }

    #[test]
    fn fails_closed_on_role_tool_and_empty_or_tool_only_outputs() {
        let bad_role = GeminiGenerateContentResponseDto {
            candidates: vec![GeminiCandidateDto {
                content: Some(GeminiContentDto {
                    role: Some("user".to_owned()),
                    parts: vec![GeminiPartDto::Text { text: "spoof".to_owned() }],
                }),
                finish_reason: Some("STOP".to_owned()),
            }],
            usage_metadata: None,
            prompt_feedback: None,
            error: None,
        };
        assert_eq!(
            extract_gemini_output(&bad_role),
            Err(GeminiGatewayError::UnexpectedRole("user".to_owned()))
        );

        let bad_tool = GeminiGenerateContentResponseDto {
            candidates: vec![GeminiCandidateDto {
                content: Some(GeminiContentDto {
                    role: Some("model".to_owned()),
                    parts: vec![GeminiPartDto::FunctionCall {
                        id: None,
                        name: "bad tool!".to_owned(),
                        args: json!({}),
                    }],
                }),
                finish_reason: Some("STOP".to_owned()),
            }],
            usage_metadata: None,
            prompt_feedback: None,
            error: None,
        };
        assert!(matches!(
            extract_gemini_output(&bad_tool),
            Err(GeminiGatewayError::InvalidToolCall(_))
        ));
        assert!(matches!(
            extract_gemini_tool_calls(&bad_tool),
            Err(GeminiGatewayError::InvalidToolCall(_))
        ));

        let empty_candidate = GeminiGenerateContentResponseDto {
            candidates: vec![GeminiCandidateDto { content: None, finish_reason: None }],
            usage_metadata: None,
            prompt_feedback: None,
            error: None,
        };
        assert_eq!(extract_gemini_output(&empty_candidate), Err(GeminiGatewayError::MissingOutput));
        assert_eq!(
            extract_gemini_output_text(&empty_candidate),
            Err(GeminiGatewayError::MissingOutput)
        );
        assert_eq!(extract_gemini_token_usage(&empty_candidate), Ok(None));

        let tool_only = GeminiGenerateContentResponseDto {
            candidates: vec![GeminiCandidateDto {
                content: Some(GeminiContentDto {
                    role: None,
                    parts: vec![GeminiPartDto::FunctionCall {
                        id: None,
                        name: "run_check".to_owned(),
                        args: json!({"a": 1}),
                    }],
                }),
                finish_reason: Some("STOP".to_owned()),
            }],
            usage_metadata: None,
            prompt_feedback: None,
            error: None,
        };
        assert!(extract_gemini_output(&tool_only).is_ok());
        assert_eq!(extract_gemini_output_text(&tool_only), Err(GeminiGatewayError::MissingOutput));
    }

    #[test]
    fn rejects_invalid_usage_bounds_and_malformed_or_duplicate_wire_json() {
        let bad_usages = [
            GeminiUsageMetadataDto {
                prompt_token_count: MAX_TOKEN_COUNT + 1,
                cached_content_token_count: None,
                candidates_token_count: None,
                thoughts_token_count: None,
                total_token_count: None,
            },
            GeminiUsageMetadataDto {
                prompt_token_count: 100,
                cached_content_token_count: Some(MAX_TOKEN_COUNT + 1),
                candidates_token_count: None,
                thoughts_token_count: None,
                total_token_count: None,
            },
            GeminiUsageMetadataDto {
                prompt_token_count: 100,
                cached_content_token_count: None,
                candidates_token_count: Some(u64::MAX),
                thoughts_token_count: Some(1),
                total_token_count: None,
            },
            GeminiUsageMetadataDto {
                prompt_token_count: 100,
                cached_content_token_count: None,
                candidates_token_count: Some(MAX_TOKEN_COUNT + 1),
                thoughts_token_count: None,
                total_token_count: None,
            },
            GeminiUsageMetadataDto {
                prompt_token_count: 100,
                cached_content_token_count: None,
                candidates_token_count: Some(0),
                thoughts_token_count: Some(MAX_TOKEN_COUNT + 1),
                total_token_count: None,
            },
            GeminiUsageMetadataDto {
                prompt_token_count: 10,
                cached_content_token_count: Some(11),
                candidates_token_count: Some(5),
                thoughts_token_count: None,
                total_token_count: None,
            },
        ];
        for bad_usage in bad_usages {
            let resp = GeminiGenerateContentResponseDto {
                candidates: vec![GeminiCandidateDto {
                    content: Some(GeminiContentDto {
                        role: Some("model".to_owned()),
                        parts: vec![GeminiPartDto::Text { text: "ok".to_owned() }],
                    }),
                    finish_reason: Some("STOP".to_owned()),
                }],
                usage_metadata: Some(bad_usage),
                prompt_feedback: None,
                error: None,
            };
            assert!(matches!(
                extract_gemini_output(&resp),
                Err(GeminiGatewayError::InvalidUsage(_))
            ));
        }
    }

    #[test]
    fn rejects_malformed_and_duplicate_gemini_wire_json() {
        for bad_part in [
            "[]",
            "{1:2}",
            r#"{"text":"a","text":"b"}"#,
            r#"{"text":123}"#,
            r#"{"functionCall":123}"#,
            r#"{"functionCall":{"id":123,"name":"f"}}"#,
            r#"{"functionCall":{"args":{}}}"#,
            r#"{"extra":{"k":1,"k":2}}"#,
        ] {
            assert!(serde_json::from_str::<GeminiPartDto>(bad_part).is_err());
        }
        for bad_content in [
            "[]",
            "{1:2}",
            r#"{"role":"model","role":"user"}"#,
            r#"{"role":123}"#,
            r#"{"parts":"bad"}"#,
            r#"{"extra":{"k":1,"k":2}}"#,
        ] {
            assert!(serde_json::from_str::<GeminiContentDto>(bad_content).is_err());
        }
        for bad_cand in [
            "[]",
            "{1:2}",
            r#"{"finishReason":"STOP","finishReason":"MAX_TOKENS"}"#,
            r#"{"content":"bad"}"#,
            r#"{"finishReason":123}"#,
            r#"{"extra":{"k":1,"k":2}}"#,
        ] {
            assert!(serde_json::from_str::<GeminiCandidateDto>(bad_cand).is_err());
        }
        for bad_usage in [
            "[]",
            "{1:2}",
            r#"{"promptTokenCount":1,"promptTokenCount":2}"#,
            r#"{"promptTokenCount":"bad"}"#,
            r#"{"promptTokenCount":1,"cachedContentTokenCount":"bad"}"#,
            r#"{"promptTokenCount":1,"candidatesTokenCount":"bad"}"#,
            r#"{"promptTokenCount":1,"thoughtsTokenCount":"bad"}"#,
            r#"{"promptTokenCount":1,"totalTokenCount":"bad"}"#,
            r#"{"promptTokenCount":1,"extra":{"a":1,"a":2}}"#,
            "{}",
        ] {
            assert!(serde_json::from_str::<GeminiUsageMetadataDto>(bad_usage).is_err());
        }
        for bad_fb in [
            "[]",
            "{1:2}",
            r#"{"blockReason":"SAFETY","blockReason":"OTHER"}"#,
            r#"{"blockReason":123}"#,
            r#"{"extra":{"a":1,"a":2}}"#,
        ] {
            assert!(serde_json::from_str::<GeminiPromptFeedbackDto>(bad_fb).is_err());
        }
        for bad_err in [
            "[]",
            "{1:2}",
            r#"{"message":"a","message":"b"}"#,
            r#"{"code":"bad","message":"a"}"#,
            r#"{"message":123}"#,
            r#"{"message":"a","status":123}"#,
            r#"{"message":"a","extra":{"a":1,"a":2}}"#,
            "{}",
        ] {
            assert!(serde_json::from_str::<GeminiApiErrorDto>(bad_err).is_err());
        }
        for bad_resp in [
            "[]",
            "{1:2}",
            r#"{"candidates":[],"candidates":[]}"#,
            r#"{"candidates":"bad"}"#,
            r#"{"usageMetadata":"bad"}"#,
            r#"{"promptFeedback":"bad"}"#,
            r#"{"error":"bad"}"#,
            r#"{"extra":{"a":1,"a":2}}"#,
        ] {
            assert!(serde_json::from_str::<GeminiGenerateContentResponseDto>(bad_resp).is_err());
        }
    }
}

mod decode_gemini_sse {
    use super::*;

    #[test]
    fn merges_streamed_chunks_and_fails_closed_on_truncation_errors_or_refusals() {
        let stream = concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"{\\\"outcome\\\":1,\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"\\\"context_delta\\\":[\\\"streamed\\\"]}\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":200,\"cachedContentTokenCount\":150,\"candidatesTokenCount\":30,\"thoughtsTokenCount\":10}}\n\n",
        );
        let decoded = GeminiGateway::decode_sse_response(stream);
        assert!(decoded.is_ok());
        if let Ok(resp) = decoded {
            assert_eq!(
                extract_gemini_output_text(&resp),
                Ok(r#"{"outcome":1,"context_delta":["streamed"]}"#.to_owned())
            );
            assert!(extract_gemini_token_usage(&resp).ok().flatten().is_some());
        }

        // Zero-event streams (empty body, comments only, or [DONE] only) fail closed as incomplete.
        for empty in ["", ": keep-alive\n\n", "data: [DONE]\n\n"] {
            assert_eq!(decode_gemini_sse(empty), Err(GeminiGatewayError::IncompleteStream));
        }

        // Malformed SSE framing and malformed JSON chunk fail closed.
        assert!(matches!(
            decode_gemini_sse("not-an-sse-line\n"),
            Err(GeminiGatewayError::MalformedStreamEvent(_))
        ));
        assert!(matches!(
            decode_gemini_sse("data: {not json\n\n"),
            Err(GeminiGatewayError::MalformedStreamEvent(_))
        ));

        // API error chunk fails closed immediately.
        let err_chunk = "data: {\"error\":{\"code\":503,\"message\":\"unavailable\",\"status\":\"UNAVAILABLE\"}}\n\n";
        assert_eq!(
            decode_gemini_sse(err_chunk),
            Err(GeminiGatewayError::ApiError {
                code: Some(503),
                status: Some("UNAVAILABLE".to_owned()),
                message: "unavailable".to_owned(),
            })
        );

        // Unexpected role chunk fails closed.
        let bad_role = "data: {\"candidates\":[{\"content\":{\"role\":\"user\",\"parts\":[{\"text\":\"x\"}]}}]}\n\n";
        assert_eq!(
            decode_gemini_sse(bad_role),
            Err(GeminiGatewayError::UnexpectedRole("user".to_owned()))
        );

        // Safety refusal and MAX_TOKENS chunks fail closed.
        let safety = "data: {\"candidates\":[{\"finishReason\":\"SAFETY\"}]}\n\n";
        assert_eq!(
            decode_gemini_sse(safety),
            Err(GeminiGatewayError::Refusal("SAFETY".to_owned()))
        );
        let max_tokens = "data: {\"candidates\":[{\"finishReason\":\"MAX_TOKENS\"}]}\n\n";
        assert_eq!(
            decode_gemini_sse(max_tokens),
            Err(GeminiGatewayError::IncompleteFinishReason("MAX_TOKENS".to_owned()))
        );

        // Truncated stream lacking finishReason == STOP fails closed.
        let truncated = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"partial\"}]}}]}\n\n";
        assert_eq!(decode_gemini_sse(truncated), Err(GeminiGatewayError::IncompleteStream));
    }

    const STOPPED: &str = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"done\"}]},\"finishReason\":\"STOP\"}]}\n\n";

    #[test]
    fn rejects_model_output_after_stop() {
        for part in [r#"{"text":"unfinished"}"#, r#"{"functionCall":{"name":"f","args":{}}}"#] {
            let late =
                format!("data: {{\"candidates\":[{{\"content\":{{\"parts\":[{part}]}}}}]}}\n\n");
            assert_eq!(
                decode_gemini_sse(&format!("{STOPPED}{late}")),
                Err(GeminiGatewayError::IncompleteStream)
            );
        }
    }

    #[test]
    fn accepts_chunks_without_model_output_after_stop() {
        for late in [
            r#"{"usageMetadata":{"promptTokenCount":7}}"#,
            r#"{"candidates":[{}],"usageMetadata":{"promptTokenCount":7}}"#,
            r#"{"candidates":[{"content":{"parts":[{"text":""}]}}],"usageMetadata":{"promptTokenCount":7}}"#,
            r#"{"candidates":[{"content":{"parts":[{"thoughtSignature":"c2ln"}]}}],"usageMetadata":{"promptTokenCount":7}}"#,
        ] {
            let decoded = decode_gemini_sse(&format!("{STOPPED}data: {late}\n\n"));
            assert_eq!(
                decoded
                    .as_ref()
                    .map(|resp| resp.usage_metadata.map(|usage| usage.prompt_token_count)),
                Ok(Some(7))
            );
            assert_eq!(
                decoded.and_then(|resp| extract_gemini_output_text(&resp)),
                Ok("done".to_owned())
            );
        }
    }

    #[test]
    fn later_stop_covers_output_after_an_earlier_stop() {
        let more = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"more\"}]}}]}\n\n";
        let stop = "data: {\"candidates\":[{\"finishReason\":\"STOP\"}]}\n\n";
        let usage = "data: {\"usageMetadata\":{\"promptTokenCount\":7}}\n\n";
        assert_eq!(
            decode_gemini_sse(&format!("{STOPPED}{more}{stop}"))
                .and_then(|resp| extract_gemini_output_text(&resp)),
            Ok("donemore".to_owned())
        );
        assert_eq!(
            decode_gemini_sse(&format!("{STOPPED}{more}{usage}")),
            Err(GeminiGatewayError::IncompleteStream)
        );
    }

    #[test]
    fn accepts_stop_repeated_on_every_chunk() {
        let decoded = decode_gemini_sse(&STOPPED.repeat(2));
        assert_eq!(
            decoded.and_then(|resp| extract_gemini_output_text(&resp)),
            Ok("donedone".to_owned())
        );
    }
}
