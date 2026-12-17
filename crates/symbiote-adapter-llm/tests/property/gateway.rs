use proptest::prelude::*;
use symbiote_provider_contract::PromptText;

use super::{
    ContentPartDto, GatewayError, OutputItemDto, ResponsesRequestDto, ResponsesResponseDto,
    TextConfigDto, TextFormatDto, build_responses_request, extract_output_text,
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
