//! 1:1 `OpenResponses` `/responses` wire DTOs and fail-closed output extraction.
//!
//! Mirrors the `OpenResponses` HTTP JSON contract (`POST <base_url>/responses`)
//! so request encoding and response decoding stay decoupled from Symbiote's
//! internal domain types.

use core::fmt;
use std::collections::BTreeSet;

use serde_json::{Map, Value};
use symbiote_adapter_cli::{PromptText, provider_response_openai_strict_schema};

use crate::config::OpenResponsesConfig;

/// Canonical JSON Schema identifier sent in `OpenResponses` `text.format.name`.
pub const PROVIDER_RESPONSE_SCHEMA_NAME: &str = "symbiote_provider_response";

/// External 1:1 wire DTO for `POST <base_url>/responses` requests.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponsesRequestDto {
    /// Target model identifier.
    pub model: String,
    /// Structured instruction payload sent as the user input string.
    pub input: String,
    /// Optional top-level system instructions.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub instructions: Option<String>,
    /// Optional output text format configuration (such as strict JSON Schema).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub text: Option<TextConfigDto>,
}

impl ResponsesRequestDto {
    /// Convert this request DTO infallibly into its exact JSON wire [`Value`].
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let mut obj = Map::new();
        drop(obj.insert("model".to_owned(), Value::String(self.model.clone())));
        drop(obj.insert("input".to_owned(), Value::String(self.input.clone())));
        if let Some(instructions) = &self.instructions {
            drop(obj.insert("instructions".to_owned(), Value::String(instructions.clone())));
        }
        if let Some(text) = &self.text {
            drop(obj.insert("text".to_owned(), text.to_json_value()));
        }
        Value::Object(obj)
    }
}

/// External 1:1 wire DTO for the `text` field of [`ResponsesRequestDto`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextConfigDto {
    /// Output text format specification.
    pub format: TextFormatDto,
}

impl TextConfigDto {
    /// Convert this text configuration infallibly into its exact JSON wire [`Value`].
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let mut obj = Map::new();
        drop(obj.insert("format".to_owned(), self.format.to_json_value()));
        Value::Object(obj)
    }
}

/// External 1:1 wire DTO for `text.format` in `OpenResponses` `/responses` requests.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TextFormatDto {
    /// Unconstrained plain text output (`{"type": "text"}`).
    Text,
    /// Strict JSON Schema constrained output (`{"type": "json_schema", ...}`).
    JsonSchema {
        /// Schema name required by `OpenResponses`.
        name: String,
        /// Enforce strict schema conformance on the provider side.
        strict: bool,
        /// Root JSON Schema object returned by [`provider_response_openai_strict_schema`].
        schema: Value,
    },
}

impl TextFormatDto {
    /// Convert this format specification infallibly into its exact JSON wire [`Value`].
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let mut obj = Map::new();
        match self {
            Self::Text => {
                drop(obj.insert("type".to_owned(), Value::String("text".to_owned())));
            }
            Self::JsonSchema { name, strict, schema } => {
                drop(obj.insert("type".to_owned(), Value::String("json_schema".to_owned())));
                drop(obj.insert("name".to_owned(), Value::String(name.clone())));
                drop(obj.insert("strict".to_owned(), Value::Bool(*strict)));
                drop(obj.insert("schema".to_owned(), schema.clone()));
            }
        }
        Value::Object(obj)
    }
}

/// External 1:1 wire DTO for `POST <base_url>/responses` JSON responses.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ResponsesResponseDto {
    /// Provider-assigned response identifier.
    pub id: String,
    /// Lifecycle state reported by the provider (must be `"completed"` to succeed).
    pub status: String,
    /// Ordered output entries emitted by the provider.
    #[serde(default)]
    pub output: Vec<OutputItemDto>,
    /// Optional structured provider error payload.
    #[serde(default)]
    pub error: Option<ApiErrorDto>,
}

/// External 1:1 wire DTO for one element of [`ResponsesResponseDto::output`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutputItemDto {
    /// Assistant message output carrying typed [`ContentPartDto`] entries.
    Message {
        /// Optional message author role (must be absent or `"assistant"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
        /// Optional per-message lifecycle status (must be absent or `"completed"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        /// Ordered content parts inside the assistant message.
        #[serde(default)]
        content: Vec<ContentPartDto>,
    },
    /// Non-message output entry (such as `"reasoning"`) safely ignored by extraction.
    Other,
}

/// External 1:1 wire DTO for one content fragment inside [`OutputItemDto::Message`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPartDto {
    /// Assistant text fragment (`"type": "output_text"`).
    OutputText {
        /// UTF-8 text payload.
        text: String,
    },
    /// Explicit provider refusal (`"type": "refusal"`).
    Refusal {
        /// Refusal reason reported by the provider.
        refusal: String,
    },
    /// Unknown non-text content part ignored during text extraction.
    Other,
}

/// External 1:1 wire DTO for [`ResponsesResponseDto::error`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ApiErrorDto {
    /// Optional provider error code.
    #[serde(default)]
    pub code: Option<String>,
    /// Diagnostic error message reported by the provider.
    pub message: String,
}

struct StrictJsonValue(Value);

impl<'de> serde::Deserialize<'de> for StrictJsonValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct StrictJsonVisitor;

        impl<'de> serde::de::Visitor<'de> for StrictJsonVisitor {
            type Value = StrictJsonValue;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON value without duplicate object keys")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::Bool(v)))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::Number(v.into())))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::Number(v.into())))
            }

            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                serde_json::Number::from_f64(v)
                    .map(|n| StrictJsonValue(Value::Number(n)))
                    .ok_or_else(|| E::custom("non-finite JSON number"))
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::String(v.to_owned())))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::Null))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element::<StrictJsonValue>()? {
                    items.push(item.0);
                }
                Ok(StrictJsonValue(Value::Array(items)))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut obj = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if obj.contains_key(&key) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    let value = map.next_value::<StrictJsonValue>()?;
                    drop(obj.insert(key, value.0));
                }
                Ok(StrictJsonValue(Value::Object(obj)))
            }
        }

        deserializer.deserialize_any(StrictJsonVisitor)
    }
}

fn decode_optional_string_field<E: serde::de::Error>(
    map: &mut Map<String, Value>,
    field: &'static str,
) -> Result<Option<String>, E> {
    match map.remove(field) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(E::custom(format!("expected string for `{field}`"))),
    }
}

fn decode_required_string_field<E: serde::de::Error>(
    map: &mut Map<String, Value>,
    field: &'static str,
) -> Result<String, E> {
    match map.remove(field) {
        Some(Value::String(text)) => Ok(text),
        None => Err(E::missing_field(field)),
        Some(_) => Err(E::custom(format!("expected string for `{field}`"))),
    }
}

impl<'de> serde::Deserialize<'de> for ContentPartDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ContentPartVisitor;

        impl<'de> serde::de::Visitor<'de> for ContentPartVisitor {
            type Value = ContentPartDto;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a ContentPartDto JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut obj = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if obj.contains_key(&key) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    let value = map.next_value::<StrictJsonValue>()?;
                    drop(obj.insert(key, value.0));
                }

                let part_type = decode_required_string_field(&mut obj, "type")?;
                match part_type.as_str() {
                    "output_text" => {
                        let text = decode_required_string_field(&mut obj, "text")?;
                        Ok(ContentPartDto::OutputText { text })
                    }
                    "refusal" => {
                        let refusal = decode_required_string_field(&mut obj, "refusal")?;
                        Ok(ContentPartDto::Refusal { refusal })
                    }
                    _ => Ok(ContentPartDto::Other),
                }
            }
        }

        deserializer.deserialize_map(ContentPartVisitor)
    }
}

impl<'de> serde::Deserialize<'de> for OutputItemDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct OutputItemVisitor;

        impl<'de> serde::de::Visitor<'de> for OutputItemVisitor {
            type Value = OutputItemDto;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an OutputItemDto JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut obj = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if obj.contains_key(&key) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    let value = map.next_value::<StrictJsonValue>()?;
                    drop(obj.insert(key, value.0));
                }

                let item_type = decode_required_string_field(&mut obj, "type")?;
                if item_type != "message" {
                    return Ok(OutputItemDto::Other);
                }

                let role = decode_optional_string_field(&mut obj, "role")?;
                let status = decode_optional_string_field(&mut obj, "status")?;
                let content = match obj.remove("content") {
                    None => Vec::new(),
                    Some(raw_content) => serde_json::from_value::<Vec<ContentPartDto>>(raw_content)
                        .map_err(serde::de::Error::custom)?,
                };

                Ok(OutputItemDto::Message { role, status, content })
            }
        }

        deserializer.deserialize_map(OutputItemVisitor)
    }
}

impl<'de> serde::Deserialize<'de> for ApiErrorDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ApiErrorVisitor;

        impl<'de> serde::de::Visitor<'de> for ApiErrorVisitor {
            type Value = ApiErrorDto;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an ApiErrorDto JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut seen = BTreeSet::new();
                let mut code: Option<Option<String>> = None;
                let mut message: Option<String> = None;

                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    match key.as_str() {
                        "code" => code = Some(map.next_value()?),
                        "message" => message = Some(map.next_value()?),
                        _ => {
                            drop(map.next_value::<StrictJsonValue>()?);
                        }
                    }
                }

                let message = message.ok_or_else(|| serde::de::Error::missing_field("message"))?;
                Ok(ApiErrorDto { code: code.unwrap_or(None), message })
            }
        }

        deserializer.deserialize_map(ApiErrorVisitor)
    }
}

impl<'de> serde::Deserialize<'de> for ResponsesResponseDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ResponsesResponseVisitor;

        impl<'de> serde::de::Visitor<'de> for ResponsesResponseVisitor {
            type Value = ResponsesResponseDto;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a ResponsesResponseDto JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut seen = BTreeSet::new();
                let mut id: Option<String> = None;
                let mut status: Option<String> = None;
                let mut output: Option<Vec<OutputItemDto>> = None;
                let mut error: Option<Option<ApiErrorDto>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    match key.as_str() {
                        "id" => id = Some(map.next_value()?),
                        "status" => status = Some(map.next_value()?),
                        "output" => output = Some(map.next_value()?),
                        "error" => error = Some(map.next_value()?),
                        _ => {
                            drop(map.next_value::<StrictJsonValue>()?);
                        }
                    }
                }

                let id = id.ok_or_else(|| serde::de::Error::missing_field("id"))?;
                let status = status.ok_or_else(|| serde::de::Error::missing_field("status"))?;
                Ok(ResponsesResponseDto {
                    id,
                    status,
                    output: output.unwrap_or_default(),
                    error: error.unwrap_or(None),
                })
            }
        }

        deserializer.deserialize_map(ResponsesResponseVisitor)
    }
}

/// Typed fail-closed error returned when extracting text from [`ResponsesResponseDto`] fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayError {
    /// Response carried a non-null [`ApiErrorDto`].
    ApiError {
        /// Optional provider error code.
        code: Option<String>,
        /// Diagnostic error detail from the provider.
        message: String,
    },
    /// Response reported a `status` other than `"completed"`.
    IncompleteStatus(String),
    /// An output message declared a `role` other than `"assistant"`.
    UnexpectedMessageRole(String),
    /// An output message declared a `status` other than `"completed"`.
    IncompleteMessageStatus(String),
    /// Assistant message contained a [`ContentPartDto::Refusal`] entry.
    Refusal(String),
    /// Completed response contained no non-empty [`ContentPartDto::OutputText`].
    MissingOutputText,
}

impl fmt::Display for GatewayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApiError { code: Some(code), message } => {
                write!(f, "provider API error ({code}): {message}")
            }
            Self::ApiError { code: None, message } => {
                write!(f, "provider API error: {message}")
            }
            Self::IncompleteStatus(status) => {
                write!(f, "provider response status `{status}` is not completed")
            }
            Self::UnexpectedMessageRole(role) => {
                write!(f, "provider output message role `{role}` is not assistant")
            }
            Self::IncompleteMessageStatus(status) => {
                write!(f, "provider output message status `{status}` is not completed")
            }
            Self::Refusal(detail) => write!(f, "provider refused request: {detail}"),
            Self::MissingOutputText => {
                write!(f, "provider response contained no output_text payload")
            }
        }
    }
}

impl core::error::Error for GatewayError {}

/// Build a strict JSON-Schema [`ResponsesRequestDto`] for `config` and `input`.
///
/// Embeds [`provider_response_openai_strict_schema`] under `text.format` with
/// `type = "json_schema"` and `strict = true`.
#[must_use]
pub fn build_responses_request(
    config: &OpenResponsesConfig,
    input: &PromptText,
) -> ResponsesRequestDto {
    ResponsesRequestDto {
        model: config.model.as_str().to_owned(),
        input: input.as_str().to_owned(),
        instructions: config.instructions.as_ref().map(|i| i.as_str().to_owned()),
        text: Some(TextConfigDto {
            format: TextFormatDto::JsonSchema {
                name: PROVIDER_RESPONSE_SCHEMA_NAME.to_owned(),
                strict: true,
                schema: provider_response_openai_strict_schema(),
            },
        }),
    }
}

/// Extract the concatenated assistant `output_text` payload fail-closed.
///
/// Fails on any provider [`ApiErrorDto`], any `status` other than `"completed"`,
/// any [`ContentPartDto::Refusal`], or missing/blank `output_text`. Non-message
/// items such as `"reasoning"` are ignored cleanly.
///
/// # Errors
///
/// Returns [`GatewayError`] whenever the response cannot yield non-empty
/// assistant output text.
pub fn extract_output_text(response: &ResponsesResponseDto) -> Result<String, GatewayError> {
    if let Some(api_error) = &response.error {
        return Err(GatewayError::ApiError {
            code: api_error.code.clone(),
            message: api_error.message.clone(),
        });
    }

    if response.status != "completed" {
        return Err(GatewayError::IncompleteStatus(response.status.clone()));
    }

    let mut combined = String::new();
    for output_entry in &response.output {
        let OutputItemDto::Message { role, status, content } = output_entry else {
            continue;
        };
        if let Some(role) = role
            && role != "assistant"
        {
            return Err(GatewayError::UnexpectedMessageRole(role.clone()));
        }
        if let Some(status) = status
            && status != "completed"
        {
            return Err(GatewayError::IncompleteMessageStatus(status.clone()));
        }
        for part in content {
            match part {
                ContentPartDto::Refusal { refusal } => {
                    return Err(GatewayError::Refusal(refusal.clone()));
                }
                ContentPartDto::OutputText { text } => combined.push_str(text),
                ContentPartDto::Other => {}
            }
        }
    }

    if combined.trim().is_empty() {
        return Err(GatewayError::MissingOutputText);
    }

    Ok(combined)
}

#[cfg(test)]
mod tests {
    use core::str::FromStr;

    use serde_json::json;
    use symbiote_adapter_cli::PromptText;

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
                        wire.pointer("/text/format/schema/type")
                            .and_then(serde_json::Value::as_str),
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
                let standalone =
                    format!(r#"{{"id":"r","status":"completed","output":[{null_msg}]}}"#);
                assert!(
                    serde_json::from_str::<ResponsesResponseDto>(&standalone).is_err(),
                    "expected error decoding standalone explicit-null message: {standalone}"
                );
                let paired = format!(
                    r#"{{"id":"r","status":"completed","output":[{null_msg},{valid_msg}]}}"#
                );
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
                Some(
                    &[OutputItemDto::Message { role: None, status: None, content: Vec::new() }][..]
                )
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
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_adapter_cli::PromptText;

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
                };
                prop_assert_eq!(
                    extract_output_text(&incomplete_msg),
                    Err(GatewayError::IncompleteMessageStatus(msg_status))
                );
            }
        }
    }
}
