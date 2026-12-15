use core::str::FromStr;

use serde_json::json;
use symbiote_provider_contract::PromptText;

use super::{
    ApiErrorDto, ContentPartDto, GatewayError, OutputItemDto, PROVIDER_RESPONSE_SCHEMA_NAME,
    ResponsesRequestDto, ResponsesResponseDto, TextConfigDto, TextFormatDto,
    build_responses_request, extract_output_text,
};
use crate::config::{EndpointUrl, ModelName, OpenResponsesConfig, SystemInstructions};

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
            GatewayError::Refusal("policy".to_owned()),
            GatewayError::MissingOutputText,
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
            };
            assert_eq!(serde_json::to_value(&plain).ok(), Some(plain.to_json_value()));
            assert_eq!(
                plain.to_json_value(),
                json!({
                    "model": "gpt-5.4",
                    "input": "hello",
                    "text": { "format": { "type": "text" } }
                })
            );

            let minimal = ResponsesRequestDto {
                model: "gpt-5.4".to_owned(),
                input: "hi".to_owned(),
                instructions: Some("be concise".to_owned()),
                text: None,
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
            .map(|(((url, model), instructions), input)| {
                let cfg = OpenResponsesConfig::new(url, model).with_instructions(instructions);
                let dto = build_responses_request(&cfg, &input);
                assert_eq!(dto.model, "gpt-5.4");
                assert_eq!(dto.input, "Execute Job 1");
                assert_eq!(dto.instructions.as_deref(), Some("Follow strict JSON schema."));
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

        let decoded = serde_json::from_value::<ResponsesResponseDto>(wire);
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
