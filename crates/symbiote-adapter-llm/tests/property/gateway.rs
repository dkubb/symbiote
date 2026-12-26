use proptest::prelude::*;
use symbiote_provider_contract::PromptText;

use super::{
    ContentPartDto, GatewayError, OutputItemDto, ResponsesRequestDto, ResponsesResponseDto,
    TextConfigDto, TextFormatDto, build_responses_request, decode_open_responses_sse,
    extract_output_text,
};
use crate::config::{EndpointUrl, ModelName, OpenResponsesConfig, SystemInstructions};

mod responses_request_dto {
    use super::*;

    mod to_json_value {
        use super::*;

        proptest! {
            #[test]
            fn always_matches_serde_to_value(
                model in "[a-z0-9._:/-]{1,24}",
                input in "[a-zA-Z0-9 _:{}\",.-]{0,48}",
                instructions in prop::option::of("[a-zA-Z0-9 ._-]{0,32}"),
                use_schema in any::<bool>(),
            ) {
                let format = if use_schema {
                    TextFormatDto::JsonSchema {
                        name: "schema_a".to_owned(),
                        strict: true,
                        schema: serde_json::json!({"type": "object"}),
                    }
                } else {
                    TextFormatDto::Text
                };
                let dto = ResponsesRequestDto {
                    model,
                    input,
                    instructions,
                    text: Some(TextConfigDto { format }),
                    prompt_cache_key: None,
                    stream: None,
                    tools: Vec::new(),
                };
                prop_assert_eq!(serde_json::to_value(&dto).ok(), Some(dto.to_json_value()));
            }
        }
    }
}

mod build_responses_request {
    use super::*;

    proptest! {
        #[test]
        fn propagates_model_input_and_instructions_with_strict_schema(
            model_raw in "[a-z0-9._:-]{1,24}",
            input_raw in "[a-zA-Z0-9 _-]{1,48}",
            instructions_raw in prop::option::of("[a-zA-Z0-9._-]{1,24}"),
        ) {
            if let (Ok(url), Ok(model), Ok(input)) = (
                EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                ModelName::try_new(model_raw.clone()),
                PromptText::try_new(input_raw.clone()),
            ) {
                let mut cfg = OpenResponsesConfig::new(url, model);
                cfg.instructions = instructions_raw
                    .as_ref()
                    .and_then(|s| SystemInstructions::try_new(s.clone()).ok());
                let dto = build_responses_request(&cfg, &input);
                prop_assert_eq!(dto.model, model_raw);
                prop_assert_eq!(dto.input, input_raw);
                prop_assert_eq!(dto.instructions, instructions_raw);
                let is_strict_schema = matches!(
                    dto.text,
                    Some(TextConfigDto {
                        format: TextFormatDto::JsonSchema { strict: true, .. }
                    })
                );
                prop_assert!(is_strict_schema);
            }
        }
    }
}

mod extract_output_text {
    use super::*;

    proptest! {
        #[test]
        fn concatenates_output_text_ignoring_non_message_entries(
            leading_other in 0usize..=3,
            parts in prop::collection::vec("[a-zA-Z0-9_{}\":, -]{1,24}", 1..=4),
        ) {
            let expected: String = parts.iter().map(String::as_str).collect();
            prop_assume!(!expected.trim().is_empty());

            let mut output = vec![OutputItemDto::Other; leading_other];
            output.push(OutputItemDto::Message {
                role: Some("assistant".to_owned()),
                status: Some("completed".to_owned()),
                content: parts
                    .into_iter()
                    .map(|text| ContentPartDto::OutputText { text })
                    .collect(),
            });
            let response = ResponsesResponseDto {
                id: "resp_prop".to_owned(),
                status: "completed".to_owned(),
                output,
                error: None,
                usage: None,
            };
            prop_assert_eq!(extract_output_text(&response), Ok(expected));
        }

        #[test]
        fn rejects_any_non_completed_status(
            status in "[a-z_]{1,16}".prop_filter("must not be completed", |s| s != "completed"),
        ) {
            let response = ResponsesResponseDto {
                id: "resp_status".to_owned(),
                status: status.clone(),
                output: vec![OutputItemDto::Message {
                    role: Some("assistant".to_owned()),
                    status: Some("completed".to_owned()),
                    content: vec![ContentPartDto::OutputText { text: "ok".to_owned() }],
                }],
                error: None,
                usage: None,
            };
            prop_assert_eq!(
                extract_output_text(&response),
                Err(GatewayError::IncompleteStatus(status))
            );
        }

        #[test]
        fn rejects_any_non_assistant_role_and_non_completed_message_status(
            role in "[a-z_]{1,16}".prop_filter("must not be assistant", |r| r != "assistant"),
            msg_status in "[a-z_]{1,16}".prop_filter("must not be completed", |s| s != "completed"),
        ) {
            let wrong_role = ResponsesResponseDto {
                id: "resp_role".to_owned(),
                status: "completed".to_owned(),
                output: vec![OutputItemDto::Message {
                    role: Some(role.clone()),
                    status: Some("completed".to_owned()),
                    content: vec![ContentPartDto::OutputText { text: "ok".to_owned() }],
                }],
                error: None,
                usage: None,
            };
            prop_assert_eq!(
                extract_output_text(&wrong_role),
                Err(GatewayError::UnexpectedMessageRole(role))
            );

            let incomplete_msg = ResponsesResponseDto {
                id: "resp_msg_status".to_owned(),
                status: "completed".to_owned(),
                output: vec![OutputItemDto::Message {
                    role: Some("assistant".to_owned()),
                    status: Some(msg_status.clone()),
                    content: vec![ContentPartDto::OutputText { text: "ok".to_owned() }],
                }],
                error: None,
                usage: None,
            };
            prop_assert_eq!(
                extract_output_text(&incomplete_msg),
                Err(GatewayError::IncompleteMessageStatus(msg_status))
            );
        }
    }
}

mod decode_open_responses_sse {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn reassembles_streams_and_classifies_empty_framing_and_error_outcomes(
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
                    decode_open_responses_sse(empty),
                    Err(GatewayError::IncompleteStream)
                );
            }
            let unknown_field = format!("{bad_field}: value\n");
            for bad_sse in ["not-an-sse-line\n", unknown_field.as_str(), "data: {bad\n\n"] {
                prop_assert!(matches!(
                    decode_open_responses_sse(bad_sse),
                    Err(GatewayError::MalformedStreamEvent(_))
                ));
            }
            // Streamed text delta fallback + ignored function-call deltas and other lifecycle events.
            let sse_text = format!(
                "data: {{\"type\":\"response.created\"}}\n\ndata: {{\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc1\",\"delta\":\"{{\"}}\n\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"{text_chunk}\"}}\n\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"r1\",\"status\":\"completed\",\"output\":[]}}}}\n\n"
            );
            prop_assert_eq!(
                decode_open_responses_sse(&sse_text).and_then(|r| extract_output_text(&r)),
                Ok(text_chunk.clone())
            );
            // Streamed output_item.done fallback.
            let sse_item = format!(
                "data: {{\"type\":\"response.output_item.done\",\"item\":{{\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{{\"type\":\"output_text\",\"text\":\"{text_chunk}\"}}]}}}}\n\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"r1\",\"status\":\"completed\",\"output\":[]}}}}\n\n"
            );
            prop_assert_eq!(
                decode_open_responses_sse(&sse_item).and_then(|r| extract_output_text(&r)),
                Ok(text_chunk)
            );
            // Completed with empty output + no deltas/items, and completed with non-empty output.
            let sse_empty_done = "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"output\":[]}}\n\n";
            prop_assert!(decode_open_responses_sse(sse_empty_done).is_ok());
            let sse_nonempty_done = "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"output\":[{\"type\":\"reasoning\"}]}}\n\n";
            prop_assert!(decode_open_responses_sse(sse_nonempty_done).is_ok());
            // Failed with error, failed without error, error event, and non-empty truncated stream.
            let sse_fail_err = "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"r1\",\"status\":\"failed\",\"error\":{\"code\":\"c\",\"message\":\"boom\"}}}\n\n";
            prop_assert_eq!(
                decode_open_responses_sse(sse_fail_err),
                Err(GatewayError::ApiError {
                    code: Some("c".to_owned()),
                    message: "boom".to_owned(),
                })
            );
            let sse_fail_noerr = "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"r1\",\"status\":\"incomplete\"}}\n\n";
            prop_assert_eq!(
                decode_open_responses_sse(sse_fail_noerr),
                Err(GatewayError::IncompleteStatus("incomplete".to_owned()))
            );
            let sse_err_ev = "data: {\"type\":\"error\",\"error\":{\"code\":\"x\",\"message\":\"err\"}}\n\n";
            prop_assert_eq!(
                decode_open_responses_sse(sse_err_ev),
                Err(GatewayError::ApiError {
                    code: Some("x".to_owned()),
                    message: "err".to_owned(),
                })
            );
            let sse_trunc = "data: {\"type\":\"response.created\"}\n\n";
            prop_assert_eq!(decode_open_responses_sse(sse_trunc), Err(GatewayError::IncompleteStream));
        }
    }
}

mod full_gateway_contracts {
    use proptest::prelude::*;
    use serde::Deserialize as _;
    use serde_json::{Value, json};
    use symbiote_provider_contract::PromptText;

    use super::super::{
        ApiErrorDto, ContentPartDto, GatewayError, InputTokensDetailsDto, OpenResponsesStreamEvent,
        OpenResponsesToolDto, OutputItemDto, OutputTokensDetailsDto, ResponsesRequestDto,
        ResponsesResponseDto, ResponsesUsageDto, StrictJsonValue, TextConfigDto, TextFormatDto,
        build_responses_request, decode_open_responses_sse, extract_open_responses_output,
        extract_output_text, extract_token_usage, extract_tool_calls,
        parse_open_responses_stream_event,
    };
    use crate::accounting::{
        MAX_TOKEN_COUNT, ToolDefinition, ToolDefinitions, ToolDescription, ToolName,
    };
    use crate::config::{
        EndpointUrl, ModelName, OpenResponsesConfig, PromptCacheKey, SystemInstructions,
    };

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn request_dto_strict_deserializers_extraction_and_sse_enforce_fail_closed_contracts(
            tool_name in "[a-zA-Z0-9_-]{1,12}",
            call_id in "[a-zA-Z0-9_-]{1,12}",
            text_chunk in "[a-zA-Z0-9][a-zA-Z0-9 _-]{0,15}",
            err_msg in "[a-zA-Z0-9][a-zA-Z0-9 _-]{0,15}",
        ) {
            // 1. OpenResponsesToolDto, ResponsesRequestDto::to_json_value (all optional fields set), build_responses_request!
            if let (Ok(url), Ok(model), Ok(prompt), Ok(tn), Ok(td), Ok(instr), Ok(ckey)) = (
                EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                ModelName::try_new("gpt-5.4".to_owned()),
                PromptText::try_new(format!("prompt {text_chunk}")),
                ToolName::try_new(tool_name.clone()),
                ToolDescription::try_new("tool desc".to_owned()),
                SystemInstructions::try_new("sys".to_owned()),
                PromptCacheKey::try_new("ck-1".to_owned()),
            ) {
                let def = ToolDefinition::new(tn, td, json!({"type": "object"}), true);
                if let Ok(tools) = ToolDefinitions::try_new(vec![def.clone()]) {
                    let cfg = OpenResponsesConfig::new(url, model)
                        .with_instructions(instr)
                        .with_prompt_cache_key(ckey)
                        .with_streaming(true)
                        .with_tools(tools);
                    let req = build_responses_request(&cfg, &prompt);
                    prop_assert_eq!(serde_json::to_value(&req).ok(), Some(req.to_json_value()));
                    let tool_dto = OpenResponsesToolDto::from_definition(&def);
                    prop_assert_eq!(serde_json::to_value(&tool_dto).ok(), Some(tool_dto.to_json_value()));
                }
            }

            // 2. StrictJsonValue custom Deserialize across every JSON primitive, nested array/object,
            //    duplicate key rejection, and non-finite f64 rejection!
            let rich_json = r#"{"b":true,"i":-5,"u":42,"f":1.5,"s":"hi","n":null,"a":[1,{"k":2}]}"#;
            prop_assert!(serde_json::from_str::<StrictJsonValue>(rich_json).is_ok());
            for bad_strict in [
                r#"{"a":1,"a":2}"#,
                r#"[{"a":1,"a":2}]"#,
                r#"{"a":{"x":1,"x":2}}"#,
            ] {
                prop_assert!(serde_json::from_str::<StrictJsonValue>(bad_strict).is_err());
            }
            // Exercise visit_f64 non-finite error arm via serde::de::value::F64Deserializer.
            let nan_res = StrictJsonValue::deserialize(
                serde::de::value::F64Deserializer::<serde::de::value::Error>::new(f64::NAN),
            );
            prop_assert!(nan_res.is_err());
            // Exercise StrictJsonVisitor::expecting via serde::de::value::BytesDeserializer.
            let bytes_res = StrictJsonValue::deserialize(
                serde::de::value::BytesDeserializer::<serde::de::value::Error>::new(b"x"),
            );
            prop_assert!(bytes_res.is_err());

            // 3. Custom Deserialize for InputTokensDetailsDto, OutputTokensDetailsDto, ResponsesUsageDto,
            //    ContentPartDto, OutputItemDto, ApiErrorDto, ResponsesResponseDto (valid + extras + dup + bad type + missing)!
            prop_assert_eq!(
                serde_json::from_str::<InputTokensDetailsDto>(r#"{"cached_tokens":5,"extra":1}"#).ok(),
                Some(InputTokensDetailsDto { cached_tokens: 5 })
            );
            prop_assert_eq!(
                serde_json::from_str::<InputTokensDetailsDto>(r"{}").ok(),
                Some(InputTokensDetailsDto { cached_tokens: 0 })
            );
            for bad in [
                r#"{"cached_tokens":1,"cached_tokens":2}"#,
                r#"{"cached_tokens":"bad"}"#,
                r#"{"extra":bad}"#,
                "{1:2}",
                "123",
            ] {
                prop_assert!(serde_json::from_str::<InputTokensDetailsDto>(bad).is_err());
            }

            prop_assert_eq!(
                serde_json::from_str::<OutputTokensDetailsDto>(r#"{"reasoning_tokens":7,"extra":true}"#).ok(),
                Some(OutputTokensDetailsDto { reasoning_tokens: 7 })
            );
            prop_assert_eq!(
                serde_json::from_str::<OutputTokensDetailsDto>(r"{}").ok(),
                Some(OutputTokensDetailsDto { reasoning_tokens: 0 })
            );
            for bad in [
                r#"{"reasoning_tokens":1,"reasoning_tokens":2}"#,
                r#"{"reasoning_tokens":"bad"}"#,
                r#"{"extra":bad}"#,
                "{1:2}",
                "[]",
            ] {
                prop_assert!(serde_json::from_str::<OutputTokensDetailsDto>(bad).is_err());
            }

            let full_usage_json = r#"{"input_tokens":10,"input_tokens_details":{"cached_tokens":2},"output_tokens":6,"output_tokens_details":{"reasoning_tokens":1},"total_tokens":16,"x":1}"#;
            prop_assert!(serde_json::from_str::<ResponsesUsageDto>(full_usage_json).is_ok());
            for bad in [
                r#"{"input_tokens":1,"input_tokens":2,"output_tokens":1}"#,
                r#"{"input_tokens":"bad","output_tokens":1}"#,
                r#"{"input_tokens":1,"input_tokens_details":"bad","output_tokens":1}"#,
                r#"{"input_tokens":1,"output_tokens":"bad"}"#,
                r#"{"input_tokens":1,"output_tokens":1,"output_tokens_details":"bad"}"#,
                r#"{"input_tokens":1,"output_tokens":1,"total_tokens":"bad"}"#,
                r#"{"input_tokens":1,"output_tokens":1,"extra":bad}"#,
                "{1:2}",
                r#"{"output_tokens":1}"#,
                r#"{"input_tokens":1}"#,
                "123",
            ] {
                prop_assert!(serde_json::from_str::<ResponsesUsageDto>(bad).is_err());
            }

            prop_assert_eq!(
                serde_json::from_str::<ContentPartDto>(r#"{"type":"output_text","text":"hi"}"#).ok(),
                Some(ContentPartDto::OutputText { text: "hi".to_owned() })
            );
            prop_assert_eq!(
                serde_json::from_str::<ContentPartDto>(r#"{"type":"refusal","refusal":"no"}"#).ok(),
                Some(ContentPartDto::Refusal { refusal: "no".to_owned() })
            );
            prop_assert_eq!(
                serde_json::from_str::<ContentPartDto>(r#"{"type":"audio"}"#).ok(),
                Some(ContentPartDto::Other)
            );
            for bad in [
                r#"{"type":"output_text","type":"output_text"}"#,
                r#"{"type":123}"#,
                r#"{"type":"output_text","text":123}"#,
                r#"{"type":"refusal","refusal":123}"#,
                r#"{"extra":bad}"#,
                "{1:2}",
                r"{}",
                r#"{"type":"output_text"}"#,
                r#"{"type":"refusal"}"#,
                "123",
            ] {
                prop_assert!(serde_json::from_str::<ContentPartDto>(bad).is_err());
            }

            for good_item in [
                r#"{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"x"}]}"#,
                r#"{"type":"message"}"#,
                r#"{"type":"function_call","call_id":"c1","name":"fn1","arguments":"{}","status":"completed"}"#,
            ] {
                prop_assert!(serde_json::from_str::<OutputItemDto>(good_item).is_ok());
            }
            for bad_item in [
                r#"{"type":"message","role":123}"#,
                r#"{"type":"message","status":123}"#,
                r#"{"type":"message","content":123}"#,
                r#"{"type":"function_call","call_id":123,"name":"f","arguments":"{}"}"#,
                r#"{"type":"function_call","call_id":"c","name":123,"arguments":"{}"}"#,
                r#"{"type":"function_call","call_id":"c","name":"f","arguments":123}"#,
                r#"{"type":"function_call","call_id":"c","name":"f","arguments":"{}","status":123}"#,
                r#"{"type":"function_call","call_id":"c1"}"#,
                r#"{"type":123}"#,
                r#"{"extra":bad}"#,
                "{1:2}",
                r#"{"type":"reasoning","type":"reasoning"}"#,
                "123",
            ] {
                prop_assert!(serde_json::from_str::<OutputItemDto>(bad_item).is_err());
            }
            prop_assert_eq!(serde_json::from_str::<OutputItemDto>(r#"{"type":"reasoning"}"#).ok(), Some(OutputItemDto::Other));

            prop_assert_eq!(
                serde_json::from_str::<ApiErrorDto>(r#"{"code":"rate_limit","message":"slow","extra":1}"#).ok(),
                Some(ApiErrorDto { code: Some("rate_limit".to_owned()), message: "slow".to_owned() })
            );
            for bad in [
                r#"{"message":"a","message":"b"}"#,
                r#"{"code":123,"message":"a"}"#,
                r#"{"message":123}"#,
                r#"{"extra":bad}"#,
                "{1:2}",
                r"{}",
                "123",
            ] {
                prop_assert!(serde_json::from_str::<ApiErrorDto>(bad).is_err());
            }

            let full_resp_json = format!(
                r#"{{"id":"r1","status":"completed","output":[{{"type":"message","role":"assistant","status":"completed","content":[{{"type":"output_text","text":"{text_chunk}"}},{{"type":"other"}}]}}],"error":null,"usage":{full_usage_json},"extra":1}}"#
            );
            prop_assert!(serde_json::from_str::<ResponsesResponseDto>(&full_resp_json).is_ok());
            for bad in [
                r#"{"id":"1","id":"2","status":"completed"}"#,
                r#"{"id":123,"status":"completed"}"#,
                r#"{"id":"1","status":123}"#,
                r#"{"id":"1","status":"completed","output":123}"#,
                r#"{"id":"1","status":"completed","error":123}"#,
                r#"{"id":"1","status":"completed","usage":123}"#,
                r#"{"id":"1","status":"completed","extra":bad}"#,
                "{1:2}",
                r#"{"status":"completed"}"#,
                r#"{"id":"1"}"#,
                "123",
            ] {
                prop_assert!(serde_json::from_str::<ResponsesResponseDto>(bad).is_err());
            }

            // 4. GatewayError Display (with code Some and None).
            for gerr in [
                GatewayError::ApiError { code: Some("c1".to_owned()), message: err_msg.clone() },
                GatewayError::ApiError { code: None, message: err_msg.clone() },
                GatewayError::IncompleteStatus("failed".to_owned()),
                GatewayError::UnexpectedMessageRole("user".to_owned()),
                GatewayError::IncompleteMessageStatus("in_progress".to_owned()),
                GatewayError::IncompleteFunctionCallStatus("in_progress".to_owned()),
                GatewayError::InvalidToolCall("bad".to_owned()),
                GatewayError::InvalidUsage("bad".to_owned()),
                GatewayError::Refusal("no".to_owned()),
                GatewayError::MissingOutputText,
                GatewayError::MalformedStreamEvent("bad".to_owned()),
                GatewayError::IncompleteStream,
            ] {
                prop_assert!(!gerr.to_string().is_empty());
            }

            // 5. extract_token_usage, extract_tool_calls, extract_open_responses_output, extract_output_text!
            let base_ok = ResponsesResponseDto {
                id: "r1".to_owned(),
                status: "completed".to_owned(),
                output: vec![
                    OutputItemDto::Other,
                    OutputItemDto::Message {
                        role: Some("assistant".to_owned()),
                        status: Some("completed".to_owned()),
                        content: vec![
                            ContentPartDto::OutputText { text: text_chunk.clone() },
                            ContentPartDto::Other,
                        ],
                    },
                    OutputItemDto::FunctionCall {
                        call_id: call_id.clone(),
                        name: tool_name.clone(),
                        arguments: r#"{"x":1}"#.to_owned(),
                        status: Some("completed".to_owned()),
                    },
                ],
                error: None,
                usage: Some(ResponsesUsageDto {
                    input_tokens: 10,
                    input_tokens_details: Some(InputTokensDetailsDto { cached_tokens: 3 }),
                    output_tokens: 5,
                    output_tokens_details: Some(OutputTokensDetailsDto { reasoning_tokens: 2 }),
                    total_tokens: Some(15),
                }),
            };
            prop_assert!(extract_token_usage(&base_ok).is_ok());
            prop_assert_eq!(extract_tool_calls(&base_ok).map(|v| v.len()), Ok(1));
            prop_assert!(extract_open_responses_output(&base_ok).is_ok());
            prop_assert_eq!(extract_output_text(&base_ok), Ok(text_chunk.clone()));

            // Usage error branches: input > max, cached > max, output > max, reasoning > max, cached > input.
            let over = MAX_TOKEN_COUNT + 1;
            for bad_usage in [
                ResponsesUsageDto { input_tokens: over, input_tokens_details: None, output_tokens: 0, output_tokens_details: None, total_tokens: None },
                ResponsesUsageDto { input_tokens: 10, input_tokens_details: Some(InputTokensDetailsDto { cached_tokens: over }), output_tokens: 0, output_tokens_details: None, total_tokens: None },
                ResponsesUsageDto { input_tokens: 10, input_tokens_details: None, output_tokens: over, output_tokens_details: None, total_tokens: None },
                ResponsesUsageDto { input_tokens: 10, input_tokens_details: None, output_tokens: 5, output_tokens_details: Some(OutputTokensDetailsDto { reasoning_tokens: over }), total_tokens: None },
                ResponsesUsageDto { input_tokens: 5, input_tokens_details: Some(InputTokensDetailsDto { cached_tokens: 6 }), output_tokens: 0, output_tokens_details: None, total_tokens: None },
            ] {
                let r = ResponsesResponseDto { usage: Some(bad_usage), ..base_ok.clone() };
                prop_assert!(matches!(extract_token_usage(&r), Err(GatewayError::InvalidUsage(_))), "bad usage fails");
                prop_assert!(matches!(extract_open_responses_output(&r), Err(GatewayError::InvalidUsage(_))), "bad usage fails extract_open_responses_output");
            }

            // Envelope ApiError, Refusal, MissingOutputText, bad role/status/fn status/invalid tool call!
            let r_api_err = ResponsesResponseDto {
                error: Some(ApiErrorDto { code: Some("e1".to_owned()), message: err_msg.clone() }),
                ..base_ok.clone()
            };
            prop_assert!(matches!(extract_output_text(&r_api_err), Err(GatewayError::ApiError { .. })), "api err");
            prop_assert!(matches!(extract_tool_calls(&r_api_err), Err(GatewayError::ApiError { .. })), "api err calls");
            prop_assert!(matches!(extract_open_responses_output(&r_api_err), Err(GatewayError::ApiError { .. })), "api err out");

            let r_refusal = ResponsesResponseDto {
                id: "rf".to_owned(),
                status: "completed".to_owned(),
                output: vec![OutputItemDto::Message {
                    role: None,
                    status: None,
                    content: vec![ContentPartDto::Refusal { refusal: "nope".to_owned() }],
                }],
                error: None,
                usage: None,
            };
            prop_assert_eq!(extract_output_text(&r_refusal), Err(GatewayError::Refusal("nope".to_owned())));
            prop_assert_eq!(extract_open_responses_output(&r_refusal), Err(GatewayError::Refusal("nope".to_owned())));

            let r_empty = ResponsesResponseDto {
                id: "em".to_owned(),
                status: "completed".to_owned(),
                output: Vec::new(),
                error: None,
                usage: None,
            };
            prop_assert_eq!(extract_output_text(&r_empty), Err(GatewayError::MissingOutputText));
            prop_assert_eq!(extract_open_responses_output(&r_empty), Err(GatewayError::MissingOutputText));

            let r_bad_role = ResponsesResponseDto {
                output: vec![OutputItemDto::Message { role: Some("user".to_owned()), status: None, content: Vec::new() }],
                ..r_empty.clone()
            };
            prop_assert_eq!(extract_open_responses_output(&r_bad_role), Err(GatewayError::UnexpectedMessageRole("user".to_owned())));

            let r_bad_mstat = ResponsesResponseDto {
                output: vec![OutputItemDto::Message { role: Some("assistant".to_owned()), status: Some("incomplete".to_owned()), content: Vec::new() }],
                ..r_empty.clone()
            };
            prop_assert_eq!(extract_open_responses_output(&r_bad_mstat), Err(GatewayError::IncompleteMessageStatus("incomplete".to_owned())));

            let r_bad_fstat = ResponsesResponseDto {
                output: vec![OutputItemDto::FunctionCall {
                    call_id: call_id.clone(),
                    name: tool_name.clone(),
                    arguments: "{}".to_owned(),
                    status: Some("in_progress".to_owned()),
                }],
                ..r_empty.clone()
            };
            prop_assert_eq!(extract_tool_calls(&r_bad_fstat), Err(GatewayError::IncompleteFunctionCallStatus("in_progress".to_owned())));
            prop_assert_eq!(extract_open_responses_output(&r_bad_fstat), Err(GatewayError::IncompleteFunctionCallStatus("in_progress".to_owned())));

            let r_bad_fn = ResponsesResponseDto {
                output: vec![OutputItemDto::FunctionCall {
                    call_id: String::new(),
                    name: tool_name,
                    arguments: "{}".to_owned(),
                    status: None,
                }],
                ..r_empty.clone()
            };
            prop_assert!(matches!(extract_tool_calls(&r_bad_fn), Err(GatewayError::InvalidToolCall(_))), "bad tool call");
            prop_assert!(matches!(extract_open_responses_output(&r_bad_fn), Err(GatewayError::InvalidToolCall(_))), "bad tool call out");

            // Tool-call-only response succeeds in extract_open_responses_output (output_text=None, tool_calls non-empty)!
            let r_tools_only = ResponsesResponseDto {
                output: vec![OutputItemDto::FunctionCall {
                    call_id,
                    name: "ok_tool".to_owned(),
                    arguments: "{}".to_owned(),
                    status: None,
                }],
                ..r_empty
            };
            prop_assert!(matches!(extract_open_responses_output(&r_tools_only), Ok(ref o) if o.output_text.is_none() && o.tool_calls.len() == 1), "tools only ok");

            // 6. parse_open_responses_stream_event & decode_open_responses_sse!
            for bad_ev in [
                "not-json",
                "[1,2]",
                "{}",
                r#"{"type":"response.output_text.delta"}"#,
                r#"{"type":"response.function_call_arguments.delta","item_id":"i1"}"#,
                r#"{"type":"response.function_call_arguments.delta"}"#,
                r#"{"type":"response.output_item.done"}"#,
                r#"{"type":"response.output_item.done","item":123}"#,
                r#"{"type":"response.completed"}"#,
                r#"{"type":"response.failed"}"#,
                r#"{"type":"error","error":{}}"#,
            ] {
                prop_assert!(parse_open_responses_stream_event(bad_ev).is_err());
            }
            prop_assert!(matches!(
                parse_open_responses_stream_event(r#"{"type":"error","message":"flat"}"#),
                Ok(OpenResponsesStreamEvent::Error { .. })
            ), "flat error event");
            prop_assert!(matches!(
                parse_open_responses_stream_event(r#"{"type":"response.created"}"#),
                Ok(OpenResponsesStreamEvent::Other { .. })
            ), "other event");

            for bad_sse in ["", "data: {bad\n\n"] {
                prop_assert!(decode_open_responses_sse(bad_sse).is_err());
            }
            // Streamed text fallback + ignored deltas/other events!
            let sse_text = format!(
                "data: {{\"type\":\"response.created\"}}\n\ndata: {{\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc1\",\"delta\":\"{{\"}}\n\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"{text_chunk}\"}}\n\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"r1\",\"status\":\"completed\",\"output\":[]}}}}\n\n"
            );
            prop_assert_eq!(decode_open_responses_sse(&sse_text).and_then(|r| extract_output_text(&r)), Ok(text_chunk.clone()));
            // Streamed output_item.done fallback!
            let sse_item = format!(
                "data: {{\"type\":\"response.output_item.done\",\"item\":{{\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{{\"type\":\"output_text\",\"text\":\"{text_chunk}\"}}]}}}}\n\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"r1\",\"status\":\"completed\",\"output\":[]}}}}\n\n"
            );
            prop_assert_eq!(decode_open_responses_sse(&sse_item).and_then(|r| extract_output_text(&r)), Ok(text_chunk));
            // Completed response with non-empty output (preserves response.output directly) AND empty output with no deltas!
            let sse_empty_done = "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"output\":[]}}\n\n";
            prop_assert!(decode_open_responses_sse(sse_empty_done).is_ok());
            let sse_nonempty_done = "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"output\":[{\"type\":\"reasoning\"}]}}\n\n";
            prop_assert!(decode_open_responses_sse(sse_nonempty_done).is_ok());
            // Failed with error, Failed without error, Error event, and IncompleteStream!
            let sse_fail_err = "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"r1\",\"status\":\"failed\",\"error\":{\"code\":\"c\",\"message\":\"boom\"}}}\n\n";
            prop_assert!(matches!(decode_open_responses_sse(sse_fail_err), Err(GatewayError::ApiError { .. })), "failed with error");
            let sse_fail_noerr = "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"r1\",\"status\":\"incomplete\"}}\n\n";
            prop_assert_eq!(decode_open_responses_sse(sse_fail_noerr), Err(GatewayError::IncompleteStatus("incomplete".to_owned())));
            let sse_err_ev = "data: {\"type\":\"error\",\"error\":{\"code\":\"x\",\"message\":\"err\"}}\n\n";
            prop_assert!(matches!(decode_open_responses_sse(sse_err_ev), Err(GatewayError::ApiError { .. })), "error event");
            let sse_trunc = "data: {\"type\":\"response.created\"}\n\n";
            prop_assert_eq!(decode_open_responses_sse(sse_trunc), Err(GatewayError::IncompleteStream));

            drop(TextFormatDto::Text.to_json_value());
            drop(TextConfigDto { format: TextFormatDto::Text }.to_json_value());
            drop(
                ResponsesRequestDto {
                    model: "m".to_owned(),
                    input: "i".to_owned(),
                    instructions: None,
                    text: None,
                    prompt_cache_key: None,
                    stream: None,
                    tools: Vec::new(),
                }
                .to_json_value(),
            );
            drop(Value::Null);
        }
    }
}
