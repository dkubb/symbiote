use core::str::FromStr;

use serde_json::json;
use symbiote_provider_contract::PromptText;

use super::{
    ApiErrorDto, ContentPartDto, GatewayError, InputTokensDetailsDto, OpenResponsesStreamEvent,
    OpenResponsesToolDto, OutputItemDto, OutputTokensDetailsDto, PROVIDER_RESPONSE_SCHEMA_NAME,
    ResponsesRequestDto, ResponsesResponseDto, ResponsesUsageDto, TextConfigDto, TextFormatDto,
    build_responses_request, decode_open_responses_sse, extract_open_responses_output,
    extract_output_text, extract_token_usage, extract_tool_calls,
    parse_open_responses_stream_event,
};
use crate::accounting::{
    MAX_TOKEN_COUNT, TokenCount, TokenUsage, ToolDefinition, ToolDefinitions, ToolDescription,
    ToolName,
};
use crate::config::{
    EndpointUrl, ModelName, OpenResponsesConfig, PromptCacheKey, SystemInstructions,
};

mod gateway_error {
    use super::*;

    #[test]
    fn displays_all_variants() {
        let variants = [
            GatewayError::ApiError {
                code: Some("rate_limit_exceeded".to_owned()),
                message: "slow down".to_owned(),
            },
            GatewayError::ApiError { code: None, message: "internal failure".to_owned() },
            GatewayError::IncompleteStatus("incomplete".to_owned()),
            GatewayError::UnexpectedMessageRole("user".to_owned()),
            GatewayError::IncompleteMessageStatus("incomplete".to_owned()),
            GatewayError::IncompleteFunctionCallStatus("in_progress".to_owned()),
            GatewayError::InvalidToolCall("bad args".to_owned()),
            GatewayError::InvalidUsage("cached exceeds input".to_owned()),
            GatewayError::Refusal("policy".to_owned()),
            GatewayError::MissingOutputText,
            GatewayError::MalformedStreamEvent("bad json".to_owned()),
            GatewayError::IncompleteStream,
        ];
        for err in variants {
            assert_ne!(err.to_string(), "");
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
        }
    }
}

mod responses_request_dto {
    use super::*;

    mod to_json_value {
        use super::*;

        #[test]
        fn matches_serde_serialization_for_text_and_json_schema_formats() {
            let plain = ResponsesRequestDto {
                model: "gpt-5.4".to_owned(),
                input: "hello".to_owned(),
                instructions: None,
                text: Some(TextConfigDto { format: TextFormatDto::Text }),
                prompt_cache_key: Some("cache-key-1".to_owned()),
                stream: Some(true),
                tools: vec![OpenResponsesToolDto {
                    kind: "function".to_owned(),
                    name: "run_check".to_owned(),
                    description: "Run check".to_owned(),
                    parameters: json!({"type": "object"}),
                    strict: true,
                }],
            };
            assert_eq!(serde_json::to_value(&plain).ok(), Some(plain.to_json_value()));
            assert_eq!(
                serde_json::from_value::<ResponsesRequestDto>(plain.to_json_value()).ok(),
                Some(plain.clone())
            );
            assert_eq!(
                plain.to_json_value(),
                json!({
                    "model": "gpt-5.4",
                    "input": "hello",
                    "text": { "format": { "type": "text" } },
                    "prompt_cache_key": "cache-key-1",
                    "stream": true,
                    "tools": [{
                        "type": "function",
                        "name": "run_check",
                        "description": "Run check",
                        "parameters": {"type": "object"},
                        "strict": true
                    }]
                })
            );

            let minimal = ResponsesRequestDto {
                model: "gpt-5.4".to_owned(),
                input: "hi".to_owned(),
                instructions: Some("be concise".to_owned()),
                text: None,
                prompt_cache_key: None,
                stream: None,
                tools: Vec::new(),
            };
            assert_eq!(serde_json::to_value(&minimal).ok(), Some(minimal.to_json_value()));
            let round_tripped =
                serde_json::from_value::<ResponsesRequestDto>(minimal.to_json_value()).ok();
            assert_eq!(round_tripped, Some(minimal));

            assert!(
                serde_json::from_str::<ResponsesRequestDto>(
                    r#"{"model":"gpt-5.4","input":"x","unknown":true}"#
                )
                .is_err()
            );
            assert!(
                serde_json::from_str::<OpenResponsesToolDto>(
                    r#"{"type":"function","name":"f","description":"d","parameters":{},"strict":true,"extra":1}"#
                )
                .is_err()
            );
            assert!(serde_json::from_str::<OpenResponsesToolDto>("{}").is_err());
        }
    }
}

mod build_responses_request {
    use super::*;

    #[test]
    fn embeds_strict_provider_response_json_schema_and_instructions() {
        let built = EndpointUrl::from_str("https://api.example.com/v1")
            .ok()
            .zip(ModelName::from_str("gpt-5.4").ok())
            .zip(SystemInstructions::from_str("Follow strict JSON schema.").ok())
            .zip(PromptText::from_str("Execute Job 1").ok())
            .zip(PromptCacheKey::try_new("symbiote-plan-key".to_owned()).ok())
            .zip(ToolName::try_new("verify_step".to_owned()).ok())
            .zip(ToolDescription::try_new("Verify step output.".to_owned()).ok())
            .and_then(|((((((url, model), instructions), input), cache_key), tname), tdesc)| {
                let tools = ToolDefinitions::try_new(vec![ToolDefinition::new(
                    tname,
                    tdesc,
                    json!({"type": "object"}),
                    true,
                )])
                .ok()?;
                let cfg = OpenResponsesConfig::new(url, model)
                    .with_instructions(instructions)
                    .with_prompt_cache_key(cache_key)
                    .with_streaming(true)
                    .with_tools(tools);
                let dto = build_responses_request(&cfg, &input);
                assert_eq!(dto.model, "gpt-5.4");
                assert_eq!(dto.input, "Execute Job 1");
                assert_eq!(dto.instructions.as_deref(), Some("Follow strict JSON schema."));
                assert_eq!(dto.prompt_cache_key.as_deref(), Some("symbiote-plan-key"));
                assert_eq!(dto.stream, Some(true));
                assert_eq!(dto.tools.len(), 1);
                let wire = dto.to_json_value();
                assert_eq!(serde_json::to_value(&dto).ok(), Some(wire.clone()));
                assert_eq!(
                    wire.pointer("/text/format/type").and_then(serde_json::Value::as_str),
                    Some("json_schema")
                );
                assert_eq!(
                    wire.pointer("/text/format/name").and_then(serde_json::Value::as_str),
                    Some(PROVIDER_RESPONSE_SCHEMA_NAME)
                );
                assert_eq!(
                    wire.pointer("/text/format/strict").and_then(serde_json::Value::as_bool),
                    Some(true)
                );
                assert_eq!(
                    wire.pointer("/text/format/schema/type").and_then(serde_json::Value::as_str),
                    Some("object")
                );
                assert_eq!(
                    wire.pointer("/text/format/schema/additionalProperties")
                        .and_then(serde_json::Value::as_bool),
                    Some(false)
                );
                assert_eq!(
                    wire.pointer("/text/format/schema/required"),
                    Some(&serde_json::json!(["context_delta", "expansion", "outcome"]))
                );
                assert!(wire.pointer("/text/format/schema/$defs/ExpansionDto/anyOf").is_some());
                assert!(wire.pointer("/text/format/schema/$defs/ExpansionDto/oneOf").is_none());
                assert!(wire.pointer("/text/format/schema/$defs/WorkflowNet").is_some());
                Some(())
            });
        assert_eq!(built, Some(()));
    }
}

mod extract_output_text {
    use super::*;

    #[test]
    fn ignores_reasoning_items_and_concatenates_output_text_parts() {
        let wire = json!({
            "id": "resp_001",
            "object": "response",
            "status": "completed",
            "output": [
                {
                    "id": "rs_001",
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "internal thought"}]
                },
                {
                    "id": "msg_001",
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        {"type": "metadata_part", "ignored": true},
                        {"type": "output_text", "text": "{\"outcome\":1,"},
                        {"type": "output_text", "text": "\"context_delta\":[\"ok\"]}"}
                    ]
                }
            ],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });

        let decoded_str = serde_json::from_str::<ResponsesResponseDto>(&wire.to_string());
        assert!(decoded_str.is_ok());
        let decoded = serde_json::from_value::<ResponsesResponseDto>(wire);
        assert_eq!(decoded.as_ref().ok(), decoded_str.as_ref().ok());
        assert!(decoded.is_ok());
        assert_eq!(
            decoded.ok().map(|resp| extract_output_text(&resp)),
            Some(Ok("{\"outcome\":1,\"context_delta\":[\"ok\"]}".to_owned()))
        );
    }

    #[test]
    fn fails_closed_on_api_error_non_completed_status_refusal_and_missing_text() {
        let api_err_resp = ResponsesResponseDto {
            id: "resp_err".to_owned(),
            status: "failed".to_owned(),
            output: Vec::new(),
            error: Some(ApiErrorDto {
                code: Some("server_error".to_owned()),
                message: "upstream failed".to_owned(),
            }),
            usage: None,
        };
        assert_eq!(
            extract_output_text(&api_err_resp),
            Err(GatewayError::ApiError {
                code: Some("server_error".to_owned()),
                message: "upstream failed".to_owned(),
            })
        );

        let incomplete_resp = ResponsesResponseDto {
            id: "resp_inc".to_owned(),
            status: "incomplete".to_owned(),
            output: vec![OutputItemDto::Message {
                role: Some("assistant".to_owned()),
                status: Some("completed".to_owned()),
                content: vec![ContentPartDto::OutputText { text: "partial".to_owned() }],
            }],
            error: None,
            usage: None,
        };
        assert_eq!(
            extract_output_text(&incomplete_resp),
            Err(GatewayError::IncompleteStatus("incomplete".to_owned()))
        );

        let user_role_resp = ResponsesResponseDto {
            id: "resp_user".to_owned(),
            status: "completed".to_owned(),
            output: vec![OutputItemDto::Message {
                role: Some("user".to_owned()),
                status: Some("completed".to_owned()),
                content: vec![ContentPartDto::OutputText { text: "spoof".to_owned() }],
            }],
            error: None,
            usage: None,
        };
        assert_eq!(
            extract_output_text(&user_role_resp),
            Err(GatewayError::UnexpectedMessageRole("user".to_owned()))
        );

        let incomplete_msg_resp = ResponsesResponseDto {
            id: "resp_msg_inc".to_owned(),
            status: "completed".to_owned(),
            output: vec![OutputItemDto::Message {
                role: Some("assistant".to_owned()),
                status: Some("incomplete".to_owned()),
                content: vec![ContentPartDto::OutputText { text: "partial".to_owned() }],
            }],
            error: None,
            usage: None,
        };
        assert_eq!(
            extract_output_text(&incomplete_msg_resp),
            Err(GatewayError::IncompleteMessageStatus("incomplete".to_owned()))
        );

        let refusal_resp = ResponsesResponseDto {
            id: "resp_ref".to_owned(),
            status: "completed".to_owned(),
            output: vec![OutputItemDto::Message {
                role: None,
                status: None,
                content: vec![ContentPartDto::Refusal { refusal: "cannot comply".to_owned() }],
            }],
            error: None,
            usage: None,
        };
        assert_eq!(
            extract_output_text(&refusal_resp),
            Err(GatewayError::Refusal("cannot comply".to_owned()))
        );

        let reasoning_only = ResponsesResponseDto {
            id: "resp_empty".to_owned(),
            status: "completed".to_owned(),
            output: vec![
                OutputItemDto::Other,
                OutputItemDto::Message {
                    role: None,
                    status: None,
                    content: vec![
                        ContentPartDto::Other,
                        ContentPartDto::OutputText { text: "   \n  ".to_owned() },
                    ],
                },
            ],
            error: None,
            usage: None,
        };
        assert_eq!(extract_output_text(&reasoning_only), Err(GatewayError::MissingOutputText));
    }

    #[test]
    fn rejects_positional_arrays_duplicate_keys_and_invalid_item_shapes() {
        // Positional arrays for ResponsesResponseDto, OutputItemDto, ContentPartDto, ApiErrorDto.
        for bad_json in [
            r#"["r","completed",[],null]"#,
            r#"{"id":"r","status":"completed","output":[["message",[]]]}"#,
            r#"{"id":"r","status":"completed","output":[{"type":"message","content":[["output_text","hi"]]}]}"#,
            r#"{"id":"r","status":"failed","error":["code","msg"]}"#,
            r#"{"id":"r","id":"r2","status":"completed"}"#,
            r#"{"id":"r","status":"completed","meta":{"a":1,"a":2}}"#,
            r#"{"id":"r","status":"completed","output":[{"type":"message","role":"user","role":"assistant","content":[]}]}"#,
            r#"{"id":"r","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"a","text":"b"}]}]}"#,
            r#"{"id":"r","status":"failed","error":{"message":"a","message":"b"}}"#,
            r#"{"id":"r","status":"failed","error":{"code":null,"message":"a","extra":{"x":1,"x":2}}}"#,
            r#"{"id":"r","status":"failed","error":{}}"#,
            r#"{"status":"completed"}"#,
            r#"{"id":"r"}"#,
            r#"{"id":"r","status":"completed","output":[{"content":[]}]}"#,
            r#"{"id":"r","status":"completed","output":[{"type":123}]}"#,
            r#"{"id":"r","status":"completed","output":[{"type":"message","role":123}]}"#,
            r#"{"id":"r","status":"completed","output":[{"type":"message","status":123}]}"#,
            r#"{"id":"r","status":"completed","output":[{"type":"message","content":"not-array"}]}"#,
            r#"{"id":"r","status":"completed","output":[{"type":"message","content":[{"text":"missing-type"}]}]}"#,
            r#"{"id":"r","status":"completed","output":[{"type":"message","content":[{"type":"output_text"}]}]}"#,
            r#"{"id":"r","status":"completed","output":[{"type":"message","content":[{"type":"refusal","refusal":42}]}]}"#,
        ] {
            assert!(
                serde_json::from_str::<ResponsesResponseDto>(bad_json).is_err(),
                "expected error decoding {bad_json}"
            );
        }

        // Explicit JSON null for role, status, or content must fail closed even alongside a valid message.
        let valid_msg = r#"{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"ok"}]}"#;
        for null_msg in [
            r#"{"type":"message","role":null,"content":[{"type":"output_text","text":"bad"}]}"#,
            r#"{"type":"message","status":null,"content":[{"type":"output_text","text":"bad"}]}"#,
            r#"{"type":"message","role":"assistant","status":"completed","content":null}"#,
        ] {
            let standalone = format!(r#"{{"id":"r","status":"completed","output":[{null_msg}]}}"#);
            assert!(
                serde_json::from_str::<ResponsesResponseDto>(&standalone).is_err(),
                "expected error decoding standalone explicit-null message: {standalone}"
            );
            let paired =
                format!(r#"{{"id":"r","status":"completed","output":[{null_msg},{valid_msg}]}}"#);
            assert!(
                serde_json::from_str::<ResponsesResponseDto>(&paired).is_err(),
                "expected error decoding explicit-null message alongside valid message: {paired}"
            );
        }

        // Minimal proxy fixtures omitting role, status, and content still decode cleanly.
        let minimal_msg = r#"{"id":"r","status":"completed","output":[{"type":"message"}]}"#;
        let decoded_minimal = serde_json::from_str::<ResponsesResponseDto>(minimal_msg);
        assert_eq!(
            decoded_minimal.as_ref().ok().map(|resp| resp.output.as_slice()),
            Some(&[OutputItemDto::Message { role: None, status: None, content: Vec::new() }][..])
        );
        assert_eq!(
            decoded_minimal.ok().map(|resp| extract_output_text(&resp)),
            Some(Err(GatewayError::MissingOutputText))
        );

        // Explicit assistant/completed metadata round-trips and unknown primitives pass StrictJsonValue.
        let wire = r#"{"id":"r","status":"completed","meta":{"b":true,"i":-2,"u":5,"f":1.25,"s":"v","n":null,"a":[1]},"output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"ok"}]}],"error":{"code":"c","message":"m","extra":1}}"#;
        let decoded = serde_json::from_str::<ResponsesResponseDto>(wire);
        assert!(decoded.is_ok());
        if let Ok(dto) = decoded {
            let encoded = serde_json::to_value(&dto);
            assert!(encoded.is_ok());
            if let Ok(val) = encoded {
                assert_eq!(
                    val.pointer("/output/0/role").and_then(serde_json::Value::as_str),
                    Some("assistant")
                );
                assert_eq!(
                    val.pointer("/output/0/status").and_then(serde_json::Value::as_str),
                    Some("completed")
                );
            }
        }
    }

    #[test]
    fn rejects_malformed_map_entries_direct_dto_duplicates_and_non_finite_strict_json() {
        use serde::de::Deserialize as _;
        use serde::de::value::{Error as ValueError, F64Deserializer};

        use super::super::StrictJsonValue;

        // Direct ContentPartDto deserialization must reject duplicate keys, bad keys, and bad nested values.
        assert_eq!(
            serde_json::from_str::<ContentPartDto>(r#"{"type":"output_text","text":"hi"}"#).ok(),
            Some(ContentPartDto::OutputText { text: "hi".to_owned() })
        );
        assert_eq!(
            serde_json::from_str::<ContentPartDto>(r#"{"type":"refusal","refusal":"no"}"#).ok(),
            Some(ContentPartDto::Refusal { refusal: "no".to_owned() })
        );
        assert_eq!(
            serde_json::from_str::<ContentPartDto>(r#"{"type":"unknown"}"#).ok(),
            Some(ContentPartDto::Other)
        );
        for bad_part in [
            "{1:2}",
            r#"{"type":"output_text","text":"a","text":"b"}"#,
            r#"{"type":"output_text","extra":{"k":1,"k":2}}"#,
            r#"{"text":"missing-type"}"#,
            r#"{"type":"output_text"}"#,
            r#"{"type":"refusal","refusal":42}"#,
        ] {
            assert!(serde_json::from_str::<ContentPartDto>(bad_part).is_err());
        }

        // Malformed map keys and mismatched field types on StrictJsonValue, OutputItemDto, ApiErrorDto, ResponsesResponseDto.
        for bad_strict in ["{1:2}", r#"{"a":{"k":1,"k":2}}"#] {
            assert!(serde_json::from_str::<StrictJsonValue>(bad_strict).is_err());
        }
        assert!(serde_json::from_str::<OutputItemDto>("{1:2}").is_err());
        for bad_api_err in ["{1:2}", r#"{"code":123,"message":"m"}"#, r#"{"message":123}"#] {
            assert!(serde_json::from_str::<ApiErrorDto>(bad_api_err).is_err());
        }
        for bad_resp in
            ["{1:2}", r#"{"id":123,"status":"completed"}"#, r#"{"id":"r1","status":123}"#]
        {
            assert!(serde_json::from_str::<ResponsesResponseDto>(bad_resp).is_err());
        }

        // StrictJsonValue rejects non-finite f64 values and formats expecting() on unsupported visitor input.
        let nan_err = StrictJsonValue::deserialize(F64Deserializer::<ValueError>::new(f64::NAN));
        assert!(nan_err.is_err());
        let bytes_err = StrictJsonValue::deserialize(serde::de::value::BytesDeserializer::<
            ValueError,
        >::new(b"raw"));
        assert!(bytes_err.err().is_some_and(|e| e.to_string().contains("duplicate object keys")));
    }
}

mod extract_token_usage {
    use super::*;

    #[test]
    fn decodes_cached_and_reasoning_usage_and_rejects_invalid_or_duplicate_fields() {
        let wire = json!({
            "id": "resp_usage",
            "status": "completed",
            "output": [],
            "usage": {
                "input_tokens": 1_000,
                "input_tokens_details": { "cached_tokens": 600, "extra": 1 },
                "output_tokens": 250,
                "output_tokens_details": { "reasoning_tokens": 50, "extra": 2 },
                "total_tokens": 1_250,
                "unknown_usage_meta": true
            }
        });
        let decoded_str = serde_json::from_str::<ResponsesResponseDto>(&wire.to_string());
        assert!(decoded_str.is_ok());
        let decoded = serde_json::from_value::<ResponsesResponseDto>(wire);
        assert_eq!(decoded.as_ref().ok(), decoded_str.as_ref().ok());
        assert!(decoded.is_ok());
        if let Ok(resp) = decoded {
            assert_eq!(
                extract_token_usage(&resp),
                Ok(TokenUsage::try_new(
                    TokenCount::const_new::<1_000>(),
                    TokenCount::const_new::<600>(),
                    TokenCount::const_new::<250>(),
                    TokenCount::const_new::<50>(),
                )
                .ok())
            );
        }

        let no_usage = ResponsesResponseDto {
            id: "resp_none".to_owned(),
            status: "completed".to_owned(),
            output: Vec::new(),
            error: None,
            usage: None,
        };
        assert_eq!(extract_token_usage(&no_usage), Ok(None));

        let bad_cases = [
            ResponsesUsageDto {
                input_tokens: MAX_TOKEN_COUNT + 1,
                input_tokens_details: None,
                output_tokens: 0,
                output_tokens_details: None,
                total_tokens: None,
            },
            ResponsesUsageDto {
                input_tokens: 100,
                input_tokens_details: Some(InputTokensDetailsDto {
                    cached_tokens: MAX_TOKEN_COUNT + 1,
                }),
                output_tokens: 0,
                output_tokens_details: None,
                total_tokens: None,
            },
            ResponsesUsageDto {
                input_tokens: 100,
                input_tokens_details: None,
                output_tokens: MAX_TOKEN_COUNT + 1,
                output_tokens_details: None,
                total_tokens: None,
            },
            ResponsesUsageDto {
                input_tokens: 100,
                input_tokens_details: None,
                output_tokens: 10,
                output_tokens_details: Some(OutputTokensDetailsDto {
                    reasoning_tokens: MAX_TOKEN_COUNT + 1,
                }),
                total_tokens: None,
            },
            ResponsesUsageDto {
                input_tokens: 100,
                input_tokens_details: Some(InputTokensDetailsDto { cached_tokens: 101 }),
                output_tokens: 10,
                output_tokens_details: None,
                total_tokens: None,
            },
        ];
        for bad_usage in bad_cases {
            let resp = ResponsesResponseDto {
                id: "resp_bad_usage".to_owned(),
                status: "completed".to_owned(),
                output: Vec::new(),
                error: None,
                usage: Some(bad_usage),
            };
            assert!(matches!(extract_token_usage(&resp), Err(GatewayError::InvalidUsage(_))));
        }
    }

    #[test]
    fn rejects_malformed_and_duplicate_usage_dto_json() {
        for bad_usage_json in [
            "[]",
            "{1:2}",
            r#"{"input_tokens":1,"input_tokens":2,"output_tokens":1}"#,
            r#"{"input_tokens":"bad","output_tokens":1}"#,
            r#"{"input_tokens":1,"output_tokens":"bad"}"#,
            r#"{"input_tokens":1}"#,
            r#"{"output_tokens":1}"#,
            r#"{"input_tokens":1,"output_tokens":1,"input_tokens_details":"bad"}"#,
            r#"{"input_tokens":1,"output_tokens":1,"output_tokens_details":"bad"}"#,
            r#"{"input_tokens":1,"output_tokens":1,"total_tokens":"bad"}"#,
            r#"{"input_tokens":1,"output_tokens":1,"extra":{"a":1,"a":2}}"#,
        ] {
            assert!(serde_json::from_str::<ResponsesUsageDto>(bad_usage_json).is_err());
        }
        for bad_details in [
            "[]",
            "{1:2}",
            r#"{"cached_tokens":1,"cached_tokens":2}"#,
            r#"{"cached_tokens":"bad"}"#,
            r#"{"extra":{"a":1,"a":2}}"#,
        ] {
            assert!(serde_json::from_str::<InputTokensDetailsDto>(bad_details).is_err());
        }
        for bad_out_details in [
            "[]",
            "{1:2}",
            r#"{"reasoning_tokens":1,"reasoning_tokens":2}"#,
            r#"{"reasoning_tokens":"bad"}"#,
            r#"{"extra":{"a":1,"a":2}}"#,
        ] {
            assert!(serde_json::from_str::<OutputTokensDetailsDto>(bad_out_details).is_err());
        }
        assert!(
            serde_json::from_str::<ResponsesResponseDto>(
                r#"{"id":"r","status":"completed","usage":"bad"}"#
            )
            .is_err()
        );
    }
}

mod extract_tool_calls {
    use super::*;

    #[test]
    fn decodes_function_calls_and_rejects_incomplete_or_invalid_calls() {
        let wire = json!({
            "id": "resp_tools",
            "status": "completed",
            "output": [
                {"type": "reasoning", "summary": []},
                {
                    "type": "function_call",
                    "call_id": "call_01",
                    "name": "run_check",
                    "arguments": "{\"target\":\"crate\"}",
                    "status": "completed"
                }
            ]
        });
        let decoded_str = serde_json::from_str::<ResponsesResponseDto>(&wire.to_string());
        assert!(decoded_str.is_ok());
        let decoded = serde_json::from_value::<ResponsesResponseDto>(wire);
        assert_eq!(decoded.as_ref().ok(), decoded_str.as_ref().ok());
        assert!(decoded.is_ok());
        if let Ok(resp) = decoded {
            let calls = extract_tool_calls(&resp);
            assert!(calls.is_ok());
            if let Ok(calls) = calls {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].call_id.as_str(), "call_01");
                assert_eq!(calls[0].name.as_str(), "run_check");
                assert_eq!(calls[0].arguments, json!({"target": "crate"}));
            }
        }

        let incomplete_call = ResponsesResponseDto {
            id: "resp_inc_call".to_owned(),
            status: "completed".to_owned(),
            output: vec![OutputItemDto::FunctionCall {
                call_id: "call_1".to_owned(),
                name: "run_check".to_owned(),
                arguments: "{}".to_owned(),
                status: Some("in_progress".to_owned()),
            }],
            error: None,
            usage: None,
        };
        assert_eq!(
            extract_tool_calls(&incomplete_call),
            Err(GatewayError::IncompleteFunctionCallStatus("in_progress".to_owned()))
        );

        let bad_args_call = ResponsesResponseDto {
            id: "resp_bad_call".to_owned(),
            status: "completed".to_owned(),
            output: vec![OutputItemDto::FunctionCall {
                call_id: "call_1".to_owned(),
                name: "run_check".to_owned(),
                arguments: "[1,2]".to_owned(),
                status: None,
            }],
            error: None,
            usage: None,
        };
        assert!(matches!(
            extract_tool_calls(&bad_args_call),
            Err(GatewayError::InvalidToolCall(_))
        ));

        let failed_env = ResponsesResponseDto {
            id: "resp_fail".to_owned(),
            status: "failed".to_owned(),
            output: Vec::new(),
            error: None,
            usage: None,
        };
        assert_eq!(
            extract_tool_calls(&failed_env),
            Err(GatewayError::IncompleteStatus("failed".to_owned()))
        );

        for bad_item in [
            r#"{"type":"function_call","name":"f","arguments":"{}"}"#,
            r#"{"type":"function_call","call_id":"c","arguments":"{}"}"#,
            r#"{"type":"function_call","call_id":"c","name":"f"}"#,
            r#"{"type":"function_call","call_id":"c","name":"f","arguments":"{}","status":123}"#,
        ] {
            assert!(serde_json::from_str::<OutputItemDto>(bad_item).is_err());
        }
    }
}

mod extract_open_responses_output {
    use super::*;

    #[test]
    fn extracts_combined_text_tools_and_usage_and_fails_closed_on_violations() {
        let combined = ResponsesResponseDto {
            id: "resp_all".to_owned(),
            status: "completed".to_owned(),
            output: vec![
                OutputItemDto::Other,
                OutputItemDto::Message {
                    role: Some("assistant".to_owned()),
                    status: Some("completed".to_owned()),
                    content: vec![
                        ContentPartDto::Other,
                        ContentPartDto::OutputText { text: "hello".to_owned() },
                    ],
                },
                OutputItemDto::FunctionCall {
                    call_id: "call_1".to_owned(),
                    name: "run_check".to_owned(),
                    arguments: r#"{"ok":true}"#.to_owned(),
                    status: Some("completed".to_owned()),
                },
            ],
            error: None,
            usage: Some(ResponsesUsageDto {
                input_tokens: 100,
                input_tokens_details: Some(InputTokensDetailsDto { cached_tokens: 40 }),
                output_tokens: 20,
                output_tokens_details: Some(OutputTokensDetailsDto { reasoning_tokens: 5 }),
                total_tokens: Some(120),
            }),
        };
        let out = extract_open_responses_output(&combined);
        assert!(out.is_ok());
        assert!(serde_json::to_value(&combined).is_ok());
        if let Ok(out) = out {
            assert_eq!(out.output_text.as_deref(), Some("hello"));
            assert_eq!(out.tool_calls.len(), 1);
            assert!(out.usage.is_some());
        }

        // Tool-call-only response succeeds with output_text: None.
        let tool_only = ResponsesResponseDto {
            id: "resp_tool_only".to_owned(),
            status: "completed".to_owned(),
            output: vec![OutputItemDto::FunctionCall {
                call_id: "call_1".to_owned(),
                name: "run_check".to_owned(),
                arguments: r#"{"ok":true}"#.to_owned(),
                status: None,
            }],
            error: None,
            usage: None,
        };
        let tool_out = extract_open_responses_output(&tool_only);
        assert!(
            tool_out.as_ref().is_ok_and(|o| o.output_text.is_none() && o.tool_calls.len() == 1)
        );
        assert!(serde_json::to_value(&tool_only).is_ok());
        assert!(
            serde_json::to_value(ResponsesUsageDto {
                input_tokens: 10,
                input_tokens_details: None,
                output_tokens: 5,
                output_tokens_details: None,
                total_tokens: None,
            })
            .is_ok()
        );
    }

    #[test]
    fn fails_closed_on_envelope_message_tool_and_usage_violations() {
        // Failure paths.
        assert_eq!(
            extract_open_responses_output(&ResponsesResponseDto {
                id: "r".to_owned(),
                status: "incomplete".to_owned(),
                output: Vec::new(),
                error: None,
                usage: None,
            }),
            Err(GatewayError::IncompleteStatus("incomplete".to_owned()))
        );
        assert_eq!(
            extract_open_responses_output(&ResponsesResponseDto {
                id: "r".to_owned(),
                status: "completed".to_owned(),
                output: vec![OutputItemDto::Message {
                    role: Some("user".to_owned()),
                    status: None,
                    content: Vec::new(),
                }],
                error: None,
                usage: None,
            }),
            Err(GatewayError::UnexpectedMessageRole("user".to_owned()))
        );
        assert_eq!(
            extract_open_responses_output(&ResponsesResponseDto {
                id: "r".to_owned(),
                status: "completed".to_owned(),
                output: vec![OutputItemDto::Message {
                    role: Some("assistant".to_owned()),
                    status: Some("incomplete".to_owned()),
                    content: Vec::new(),
                }],
                error: None,
                usage: None,
            }),
            Err(GatewayError::IncompleteMessageStatus("incomplete".to_owned()))
        );
        assert_eq!(
            extract_open_responses_output(&ResponsesResponseDto {
                id: "r".to_owned(),
                status: "completed".to_owned(),
                output: vec![OutputItemDto::Message {
                    role: None,
                    status: None,
                    content: vec![ContentPartDto::Refusal { refusal: "nope".to_owned() }],
                }],
                error: None,
                usage: None,
            }),
            Err(GatewayError::Refusal("nope".to_owned()))
        );
    }

    #[test]
    fn fails_closed_on_tool_usage_and_empty_output_violations() {
        assert_eq!(
            extract_open_responses_output(&ResponsesResponseDto {
                id: "r".to_owned(),
                status: "completed".to_owned(),
                output: vec![OutputItemDto::FunctionCall {
                    call_id: "c".to_owned(),
                    name: "f".to_owned(),
                    arguments: "{}".to_owned(),
                    status: Some("incomplete".to_owned()),
                }],
                error: None,
                usage: None,
            }),
            Err(GatewayError::IncompleteFunctionCallStatus("incomplete".to_owned()))
        );
        assert!(matches!(
            extract_open_responses_output(&ResponsesResponseDto {
                id: "r".to_owned(),
                status: "completed".to_owned(),
                output: vec![OutputItemDto::FunctionCall {
                    call_id: "c".to_owned(),
                    name: "bad name!".to_owned(),
                    arguments: "{}".to_owned(),
                    status: None,
                }],
                error: None,
                usage: None,
            }),
            Err(GatewayError::InvalidToolCall(_))
        ));
        assert!(matches!(
            extract_open_responses_output(&ResponsesResponseDto {
                id: "r".to_owned(),
                status: "completed".to_owned(),
                output: vec![OutputItemDto::Message {
                    role: None,
                    status: None,
                    content: vec![ContentPartDto::OutputText { text: "ok".to_owned() }],
                }],
                error: None,
                usage: Some(ResponsesUsageDto {
                    input_tokens: 1,
                    input_tokens_details: Some(InputTokensDetailsDto { cached_tokens: 5 }),
                    output_tokens: 1,
                    output_tokens_details: None,
                    total_tokens: None,
                }),
            }),
            Err(GatewayError::InvalidUsage(_))
        ));
        assert_eq!(
            extract_open_responses_output(&ResponsesResponseDto {
                id: "r".to_owned(),
                status: "completed".to_owned(),
                output: Vec::new(),
                error: None,
                usage: None,
            }),
            Err(GatewayError::MissingOutputText)
        );
    }
}

mod parse_open_responses_stream_event {
    use super::*;

    #[test]
    fn parses_all_event_variants_and_rejects_malformed_json() {
        assert_eq!(
            parse_open_responses_stream_event(
                r#"{"type":"response.output_text.delta","delta":"hi"}"#
            ),
            Ok(OpenResponsesStreamEvent::OutputTextDelta { delta: "hi".to_owned() })
        );
        assert_eq!(
            parse_open_responses_stream_event(
                r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"a\":1}"}"#
            ),
            Ok(OpenResponsesStreamEvent::FunctionCallArgumentsDelta {
                item_id: "fc_1".to_owned(),
                delta: "{\"a\":1}".to_owned(),
            })
        );
        assert!(matches!(
            parse_open_responses_stream_event(
                r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"c1","name":"f","arguments":"{}"}}"#
            ),
            Ok(OpenResponsesStreamEvent::OutputItemDone { .. })
        ));
        assert!(matches!(
            parse_open_responses_stream_event(
                r#"{"type":"response.completed","response":{"id":"r1","status":"completed","output":[]}}"#
            ),
            Ok(OpenResponsesStreamEvent::Completed { .. })
        ));
        assert!(matches!(
            parse_open_responses_stream_event(
                r#"{"type":"response.failed","response":{"id":"r1","status":"failed","output":[]}}"#
            ),
            Ok(OpenResponsesStreamEvent::Failed { .. })
        ));
        assert_eq!(
            parse_open_responses_stream_event(
                r#"{"type":"error","error":{"code":"rate_limit","message":"slow"}}"#
            ),
            Ok(OpenResponsesStreamEvent::Error {
                error: ApiErrorDto {
                    code: Some("rate_limit".to_owned()),
                    message: "slow".to_owned(),
                },
            })
        );
        assert_eq!(
            parse_open_responses_stream_event(r#"{"type":"error","message":"flat error"}"#),
            Ok(OpenResponsesStreamEvent::Error {
                error: ApiErrorDto { code: None, message: "flat error".to_owned() },
            })
        );
        assert_eq!(
            parse_open_responses_stream_event(r#"{"type":"response.created"}"#),
            Ok(OpenResponsesStreamEvent::Other { event_type: "response.created".to_owned() })
        );

        for bad in [
            "not json",
            "[]",
            r#"{"type":123}"#,
            r#"{"type":"response.output_text.delta"}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"x"}"#,
            r#"{"type":"response.function_call_arguments.delta","delta":"x"}"#,
            r#"{"type":"response.output_item.done"}"#,
            r#"{"type":"response.output_item.done","item":"bad"}"#,
            r#"{"type":"response.completed"}"#,
            r#"{"type":"response.failed","response":"bad"}"#,
            r#"{"type":"error","error":"bad"}"#,
            r#"{"type":"error"}"#,
            r#"{"type":"response.created","a":1,"a":2}"#,
        ] {
            assert!(
                matches!(
                    parse_open_responses_stream_event(bad),
                    Err(GatewayError::MalformedStreamEvent(_))
                ),
                "expected MalformedStreamEvent for `{bad}`"
            );
        }
    }
}

mod decode_open_responses_sse {
    use super::*;

    #[test]
    fn reassembles_deltas_items_and_completed_response_and_fails_closed_on_errors() {
        // Delta fallback when response.completed omits output array.
        let delta_stream = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"outcome\\\":1,\"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"\\\"context_delta\\\":[]}\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r_delta\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":50,\"input_tokens_details\":{\"cached_tokens\":25},\"output_tokens\":10}}}\n\n",
            "data: [DONE]\n\n",
        );
        let decoded = decode_open_responses_sse(delta_stream);
        assert!(decoded.is_ok());
        if let Ok(resp) = decoded {
            assert_eq!(
                extract_output_text(&resp),
                Ok(r#"{"outcome":1,"context_delta":[]}"#.to_owned())
            );
            assert!(extract_token_usage(&resp).ok().flatten().is_some());
        }

        // Output item done fallback when response.completed omits output array.
        let item_stream = concat!(
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{\\\"k\\\":1}\"}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"run_check\",\"arguments\":\"{\\\"k\\\":1}\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r_item\",\"status\":\"completed\",\"output\":[]}}\n\n",
        );
        let item_decoded = decode_open_responses_sse(item_stream);
        assert!(
            item_decoded.as_ref().is_ok_and(|r| extract_tool_calls(r).is_ok_and(|c| c.len() == 1))
        );

        // Completed response with non-empty output preserves provider output directly.
        let full_completed = "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r_full\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"full\"}]}]}}\n\n";
        assert_eq!(
            decode_open_responses_sse(full_completed).and_then(|r| extract_output_text(&r)),
            Ok("full".to_owned())
        );

        // Completed response with empty output and no deltas/items yields empty output.
        let empty_completed = "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r_empty\",\"status\":\"completed\",\"output\":[]}}\n\n";
        assert_eq!(
            decode_open_responses_sse(empty_completed).and_then(|r| extract_output_text(&r)),
            Err(GatewayError::MissingOutputText)
        );

        // Error and failed/incomplete events fail closed.
        let error_stream = "data: {\"type\":\"error\",\"error\":{\"code\":\"server_error\",\"message\":\"boom\"}}\n\n";
        assert_eq!(
            decode_open_responses_sse(error_stream),
            Err(GatewayError::ApiError {
                code: Some("server_error".to_owned()),
                message: "boom".to_owned(),
            })
        );
        let failed_with_err = "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"r\",\"status\":\"failed\",\"error\":{\"code\":\"c\",\"message\":\"m\"}}}\n\n";
        assert_eq!(
            decode_open_responses_sse(failed_with_err),
            Err(GatewayError::ApiError { code: Some("c".to_owned()), message: "m".to_owned() })
        );
        let failed_without_err = "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"r\",\"status\":\"incomplete\"}}\n\n";
        assert_eq!(
            decode_open_responses_sse(failed_without_err),
            Err(GatewayError::IncompleteStatus("incomplete".to_owned()))
        );

        // Truncated stream without response.completed fails closed.
        let truncated = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n";
        assert_eq!(decode_open_responses_sse(truncated), Err(GatewayError::IncompleteStream));

        // Zero-event streams (empty body, comments only, or [DONE] only) fail closed as incomplete.
        for empty in ["", ": keep-alive\n\n", "data: [DONE]\n\n"] {
            assert_eq!(decode_open_responses_sse(empty), Err(GatewayError::IncompleteStream));
        }

        // Malformed SSE framing and malformed JSON event fail closed.
        assert!(matches!(
            decode_open_responses_sse("not-an-sse-line\n"),
            Err(GatewayError::MalformedStreamEvent(_))
        ));
        assert!(matches!(
            decode_open_responses_sse("data: {bad json\n\n"),
            Err(GatewayError::MalformedStreamEvent(_))
        ));
    }
}
