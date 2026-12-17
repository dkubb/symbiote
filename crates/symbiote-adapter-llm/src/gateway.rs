//! 1:1 `OpenResponses` `/responses` wire DTOs, SSE streaming event decoding,
//! tool-calling ACL extraction, and fail-closed output/usage validation.
//!
//! Mirrors the `OpenResponses` HTTP JSON and SSE contracts
//! (`POST <base_url>/responses`) so request encoding and response decoding stay
//! decoupled from Symbiote's internal domain types.

use core::fmt;
use std::collections::BTreeSet;

use serde_json::{Map, Value};
use symbiote_provider_contract::{
    PromptText, provider_response_openai_strict_schema, serde_json_error_summary,
};

use crate::accounting::{
    TokenCount, TokenUsage, ToolCall, ToolCallDto, ToolDefinition, parse_tool_call_dto,
};
use crate::config::OpenResponsesConfig;
use crate::sse::parse_sse_events;

/// Canonical JSON Schema identifier sent in `OpenResponses` `text.format.name`.
pub const PROVIDER_RESPONSE_SCHEMA_NAME: &str = "symbiote_provider_response";

/// External 1:1 wire DTO for a function tool entry in [`ResponsesRequestDto::tools`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenResponsesToolDto {
    /// Tool discriminator (`"function"`).
    #[serde(rename = "type")]
    pub kind: String,
    /// Tool/function identifier.
    pub name: String,
    /// Human- and model-facing tool description.
    pub description: String,
    /// JSON Schema object describing function input parameters.
    pub parameters: Value,
    /// Enforce provider-side strict JSON Schema conformance for arguments.
    pub strict: bool,
}

impl OpenResponsesToolDto {
    /// Convert a validated [`ToolDefinition`] into its 1:1 `OpenResponses` wire DTO.
    #[must_use]
    pub fn from_definition(def: &ToolDefinition) -> Self {
        Self {
            kind: "function".to_owned(),
            name: def.name.as_str().to_owned(),
            description: def.description.as_str().to_owned(),
            parameters: def.parameters.clone(),
            strict: def.strict,
        }
    }

    /// Convert this tool DTO infallibly into its exact JSON wire [`Value`].
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let mut obj = Map::new();
        drop(obj.insert("type".to_owned(), Value::String(self.kind.clone())));
        drop(obj.insert("name".to_owned(), Value::String(self.name.clone())));
        drop(obj.insert("description".to_owned(), Value::String(self.description.clone())));
        drop(obj.insert("parameters".to_owned(), self.parameters.clone()));
        drop(obj.insert("strict".to_owned(), Value::Bool(self.strict)));
        Value::Object(obj)
    }
}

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
    /// Optional prompt-cache routing key (`prompt_cache_key`).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub prompt_cache_key: Option<String>,
    /// Optional Server-Sent Events streaming toggle (`stream`).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub stream: Option<bool>,
    /// Optional function tool declarations advertised to the model.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub tools: Vec<OpenResponsesToolDto>,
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
        if let Some(prompt_cache_key) = &self.prompt_cache_key {
            drop(
                obj.insert("prompt_cache_key".to_owned(), Value::String(prompt_cache_key.clone())),
            );
        }
        if let Some(stream) = self.stream {
            drop(obj.insert("stream".to_owned(), Value::Bool(stream)));
        }
        if !self.tools.is_empty() {
            let tools = self.tools.iter().map(OpenResponsesToolDto::to_json_value).collect();
            drop(obj.insert("tools".to_owned(), Value::Array(tools)));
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

/// External 1:1 wire DTO for `usage.input_tokens_details` in `OpenResponses` responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct InputTokensDetailsDto {
    /// Input tokens served from the provider prompt cache.
    pub cached_tokens: u64,
}

/// External 1:1 wire DTO for `usage.output_tokens_details` in `OpenResponses` responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct OutputTokensDetailsDto {
    /// Output tokens consumed by provider reasoning.
    pub reasoning_tokens: u64,
}

/// External 1:1 wire DTO for `usage` in `OpenResponses` responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct ResponsesUsageDto {
    /// Total prompt/input tokens processed (including cached input tokens).
    pub input_tokens: u64,
    /// Optional breakdown of cached input tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens_details: Option<InputTokensDetailsDto>,
    /// Total output tokens generated (including reasoning tokens).
    pub output_tokens: u64,
    /// Optional breakdown of reasoning tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens_details: Option<OutputTokensDetailsDto>,
    /// Optional provider-reported total tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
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
    /// Optional fine-grained token usage telemetry reported by the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ResponsesUsageDto>,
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
    /// Provider tool/function call output (`"type": "function_call"`).
    FunctionCall {
        /// Provider-assigned tool-call identifier (`call_id`).
        call_id: String,
        /// Function name invoked by the model.
        name: String,
        /// Raw JSON-encoded object arguments string.
        arguments: String,
        /// Optional per-item lifecycle status (must be absent or `"completed"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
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

pub(crate) struct StrictJsonValue(pub(crate) Value);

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

pub(crate) fn decode_optional_string_field<E: serde::de::Error>(
    map: &mut Map<String, Value>,
    field: &'static str,
) -> Result<Option<String>, E> {
    match map.remove(field) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(E::custom(format!("expected string for `{field}`"))),
    }
}

pub(crate) fn decode_required_string_field<E: serde::de::Error>(
    map: &mut Map<String, Value>,
    field: &'static str,
) -> Result<String, E> {
    match map.remove(field) {
        Some(Value::String(text)) => Ok(text),
        None => Err(E::missing_field(field)),
        Some(_) => Err(E::custom(format!("expected string for `{field}`"))),
    }
}

impl<'de> serde::Deserialize<'de> for InputTokensDetailsDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = InputTokensDetailsDto;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an InputTokensDetailsDto JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut seen = BTreeSet::new();
                let mut cached_tokens: Option<u64> = None;
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    match key.as_str() {
                        "cached_tokens" => cached_tokens = Some(map.next_value()?),
                        _ => {
                            drop(map.next_value::<StrictJsonValue>()?);
                        }
                    }
                }
                Ok(InputTokensDetailsDto { cached_tokens: cached_tokens.unwrap_or(0) })
            }
        }

        deserializer.deserialize_map(Visitor)
    }
}

impl<'de> serde::Deserialize<'de> for OutputTokensDetailsDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = OutputTokensDetailsDto;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an OutputTokensDetailsDto JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut seen = BTreeSet::new();
                let mut reasoning_tokens: Option<u64> = None;
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    match key.as_str() {
                        "reasoning_tokens" => reasoning_tokens = Some(map.next_value()?),
                        _ => {
                            drop(map.next_value::<StrictJsonValue>()?);
                        }
                    }
                }
                Ok(OutputTokensDetailsDto { reasoning_tokens: reasoning_tokens.unwrap_or(0) })
            }
        }

        deserializer.deserialize_map(Visitor)
    }
}

impl<'de> serde::Deserialize<'de> for ResponsesUsageDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = ResponsesUsageDto;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a ResponsesUsageDto JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut seen = BTreeSet::new();
                let mut input_tokens: Option<u64> = None;
                let mut input_tokens_details: Option<Option<InputTokensDetailsDto>> = None;
                let mut output_tokens: Option<u64> = None;
                let mut output_tokens_details: Option<Option<OutputTokensDetailsDto>> = None;
                let mut total_tokens: Option<Option<u64>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    match key.as_str() {
                        "input_tokens" => input_tokens = Some(map.next_value()?),
                        "input_tokens_details" => input_tokens_details = Some(map.next_value()?),
                        "output_tokens" => output_tokens = Some(map.next_value()?),
                        "output_tokens_details" => output_tokens_details = Some(map.next_value()?),
                        "total_tokens" => total_tokens = Some(map.next_value()?),
                        _ => {
                            drop(map.next_value::<StrictJsonValue>()?);
                        }
                    }
                }

                let input_tokens =
                    input_tokens.ok_or_else(|| serde::de::Error::missing_field("input_tokens"))?;
                let output_tokens = output_tokens
                    .ok_or_else(|| serde::de::Error::missing_field("output_tokens"))?;
                Ok(ResponsesUsageDto {
                    input_tokens,
                    input_tokens_details: input_tokens_details.unwrap_or(None),
                    output_tokens,
                    output_tokens_details: output_tokens_details.unwrap_or(None),
                    total_tokens: total_tokens.unwrap_or(None),
                })
            }
        }

        deserializer.deserialize_map(Visitor)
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
                match item_type.as_str() {
                    "message" => {
                        let role = decode_optional_string_field(&mut obj, "role")?;
                        let status = decode_optional_string_field(&mut obj, "status")?;
                        let content = match obj.remove("content") {
                            None => Vec::new(),
                            Some(raw_content) => {
                                serde_json::from_value::<Vec<ContentPartDto>>(raw_content)
                                    .map_err(serde::de::Error::custom)?
                            }
                        };
                        Ok(OutputItemDto::Message { role, status, content })
                    }
                    "function_call" => {
                        let call_id = decode_required_string_field(&mut obj, "call_id")?;
                        let name = decode_required_string_field(&mut obj, "name")?;
                        let arguments = decode_required_string_field(&mut obj, "arguments")?;
                        let status = decode_optional_string_field(&mut obj, "status")?;
                        Ok(OutputItemDto::FunctionCall { call_id, name, arguments, status })
                    }
                    _ => Ok(OutputItemDto::Other),
                }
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
                let mut usage: Option<Option<ResponsesUsageDto>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    match key.as_str() {
                        "id" => id = Some(map.next_value()?),
                        "status" => status = Some(map.next_value()?),
                        "output" => output = Some(map.next_value()?),
                        "error" => error = Some(map.next_value()?),
                        "usage" => usage = Some(map.next_value()?),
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
                    usage: usage.unwrap_or(None),
                })
            }
        }

        deserializer.deserialize_map(ResponsesResponseVisitor)
    }
}

/// Typed fail-closed error returned when decoding or extracting `OpenResponses` output fails.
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
    /// A `function_call` output item declared a `status` other than `"completed"`.
    IncompleteFunctionCallStatus(String),
    /// A `function_call` output item failed Anti-Corruption Layer validation.
    InvalidToolCall(String),
    /// Provider token usage metadata violated domain bounds or subset invariants.
    InvalidUsage(String),
    /// Assistant message contained a [`ContentPartDto::Refusal`] entry.
    Refusal(String),
    /// Completed response contained no non-empty [`ContentPartDto::OutputText`].
    MissingOutputText,
    /// Server-Sent Events stream framing or event JSON payload was malformed.
    MalformedStreamEvent(String),
    /// Server-Sent Events stream ended before emitting a terminal `response.completed` event.
    IncompleteStream,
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
            Self::IncompleteFunctionCallStatus(status) => {
                write!(f, "provider function_call status `{status}` is not completed")
            }
            Self::InvalidToolCall(detail) => {
                write!(f, "provider tool call failed validation: {detail}")
            }
            Self::InvalidUsage(detail) => {
                write!(f, "provider token usage failed validation: {detail}")
            }
            Self::Refusal(detail) => write!(f, "provider refused request: {detail}"),
            Self::MissingOutputText => {
                write!(f, "provider response contained no output_text payload")
            }
            Self::MalformedStreamEvent(detail) => {
                write!(f, "malformed OpenResponses SSE stream event: {detail}")
            }
            Self::IncompleteStream => {
                f.write_str("OpenResponses SSE stream ended before response.completed")
            }
        }
    }
}

impl core::error::Error for GatewayError {}

/// Validated Anti-Corruption Layer output extracted from an `OpenResponses` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenResponsesOutput {
    /// Concatenated assistant `output_text` payload, when non-empty.
    pub output_text: Option<String>,
    /// Validated domain [`ToolCall`] invocations emitted by the provider.
    pub tool_calls: Vec<ToolCall>,
    /// Optional validated fine-grained [`TokenUsage`] telemetry.
    pub usage: Option<TokenUsage>,
}

/// Decoded Server-Sent Events frame from an `OpenResponses` streaming `/responses` exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenResponsesStreamEvent {
    /// Incremental assistant text delta (`"type": "response.output_text.delta"`).
    OutputTextDelta {
        /// UTF-8 text chunk appended to the assistant output.
        delta: String,
    },
    /// Incremental tool-call arguments delta (`"type": "response.function_call_arguments.delta"`).
    FunctionCallArgumentsDelta {
        /// Provider item identifier for the streaming function call.
        item_id: String,
        /// UTF-8 JSON fragment appended to tool arguments.
        delta: String,
    },
    /// Completed output item (`"type": "response.output_item.done"`).
    OutputItemDone {
        /// Completed [`OutputItemDto`].
        item: OutputItemDto,
    },
    /// Terminal completed response (`"type": "response.completed"`).
    Completed {
        /// Completed [`ResponsesResponseDto`].
        response: ResponsesResponseDto,
    },
    /// Terminal failed or incomplete response (`"type": "response.failed"` or `"response.incomplete"`).
    Failed {
        /// Terminal failed/incomplete [`ResponsesResponseDto`].
        response: ResponsesResponseDto,
    },
    /// Top-level streaming error event (`"type": "error"`).
    Error {
        /// Structured [`ApiErrorDto`].
        error: ApiErrorDto,
    },
    /// Non-terminal lifecycle event safely ignored during accumulation.
    Other {
        /// Event discriminator string.
        event_type: String,
    },
}

/// Build a strict JSON-Schema [`ResponsesRequestDto`] for `config` and `input`.
///
/// Embeds [`provider_response_openai_strict_schema`] under `text.format` with
/// `type = "json_schema"` and `strict = true`, and propagates optional
/// `prompt_cache_key`, `stream`, and `tools` settings from `config`.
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
        prompt_cache_key: config.prompt_cache_key.as_ref().map(|k| k.as_str().to_owned()),
        stream: config.stream.then_some(true),
        tools: config.tools.iter().map(OpenResponsesToolDto::from_definition).collect(),
    }
}

fn parse_token_count(raw: u64, field: &str) -> Result<TokenCount, GatewayError> {
    TokenCount::try_from_u64(raw).ok_or_else(|| {
        GatewayError::InvalidUsage(format!(
            "{field} `{raw}` exceeds maximum token count {}",
            crate::accounting::MAX_TOKEN_COUNT
        ))
    })
}

/// Validate and map `response.usage` into a bounded domain [`TokenUsage`].
///
/// # Errors
///
/// Returns [`GatewayError::InvalidUsage`] if any counter exceeds [`TokenCount`]
/// bounds or violates `cached_tokens <= input_tokens` / `reasoning_tokens <= output_tokens`.
pub fn extract_token_usage(
    response: &ResponsesResponseDto,
) -> Result<Option<TokenUsage>, GatewayError> {
    let Some(raw) = response.usage else {
        return Ok(None);
    };
    let input = parse_token_count(raw.input_tokens, "input_tokens")?;
    let cached = parse_token_count(
        raw.input_tokens_details.map_or(0, |details| details.cached_tokens),
        "cached_tokens",
    )?;
    let output = parse_token_count(raw.output_tokens, "output_tokens")?;
    let reasoning = parse_token_count(
        raw.output_tokens_details.map_or(0, |details| details.reasoning_tokens),
        "reasoning_tokens",
    )?;
    TokenUsage::try_new(input, cached, output, reasoning)
        .map(Some)
        .map_err(|err| GatewayError::InvalidUsage(err.to_string()))
}

fn validate_response_envelope(response: &ResponsesResponseDto) -> Result<(), GatewayError> {
    if let Some(api_error) = &response.error {
        return Err(GatewayError::ApiError {
            code: api_error.code.clone(),
            message: api_error.message.clone(),
        });
    }
    if response.status != "completed" {
        return Err(GatewayError::IncompleteStatus(response.status.clone()));
    }
    Ok(())
}

/// Extract and validate all [`OutputItemDto::FunctionCall`] entries into domain [`ToolCall`] values.
///
/// # Errors
///
/// Returns [`GatewayError`] on any API error, non-completed response/item status,
/// or invalid tool call identifier/arguments payload.
pub fn extract_tool_calls(response: &ResponsesResponseDto) -> Result<Vec<ToolCall>, GatewayError> {
    validate_response_envelope(response)?;
    let mut calls = Vec::new();
    for output_entry in &response.output {
        let OutputItemDto::FunctionCall { call_id, name, arguments, status } = output_entry else {
            continue;
        };
        if let Some(status) = status
            && status != "completed"
        {
            return Err(GatewayError::IncompleteFunctionCallStatus(status.clone()));
        }
        let dto = ToolCallDto {
            call_id: call_id.clone(),
            name: name.clone(),
            arguments: arguments.clone(),
        };
        let validated = parse_tool_call_dto(&dto)
            .map_err(|err| GatewayError::InvalidToolCall(err.to_string()))?;
        calls.push(validated);
    }
    Ok(calls)
}

/// Extract assistant output text, validated tool calls, and optional [`TokenUsage`] fail-closed.
///
/// Succeeds whenever the completed response contains either non-empty assistant
/// `output_text` or at least one validated `function_call`. Fails closed on any
/// API error, non-completed status, unexpected message role, refusal, malformed
/// tool call, invalid usage counters, or completely empty output.
///
/// # Errors
///
/// Returns [`GatewayError`] whenever envelope, message, tool-call, or usage
/// validation fails.
pub fn extract_open_responses_output(
    response: &ResponsesResponseDto,
) -> Result<OpenResponsesOutput, GatewayError> {
    validate_response_envelope(response)?;

    let mut combined = String::new();
    let mut tool_calls = Vec::new();

    for output_entry in &response.output {
        match output_entry {
            OutputItemDto::Message { role, status, content } => {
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
            OutputItemDto::FunctionCall { call_id, name, arguments, status } => {
                if let Some(status) = status
                    && status != "completed"
                {
                    return Err(GatewayError::IncompleteFunctionCallStatus(status.clone()));
                }
                let dto = ToolCallDto {
                    call_id: call_id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                };
                let validated = parse_tool_call_dto(&dto)
                    .map_err(|err| GatewayError::InvalidToolCall(err.to_string()))?;
                tool_calls.push(validated);
            }
            OutputItemDto::Other => {}
        }
    }

    let usage = extract_token_usage(response)?;
    let output_text = (!combined.trim().is_empty()).then_some(combined);
    if output_text.is_none() && tool_calls.is_empty() {
        return Err(GatewayError::MissingOutputText);
    }

    Ok(OpenResponsesOutput { output_text, tool_calls, usage })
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
    validate_response_envelope(response)?;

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

fn require_string_prop(
    map: &mut Map<String, Value>,
    field: &'static str,
) -> Result<String, GatewayError> {
    match map.remove(field) {
        Some(Value::String(text)) => Ok(text),
        _ => Err(GatewayError::MalformedStreamEvent(format!("expected string field `{field}`"))),
    }
}

fn require_nested_dto<T: serde::de::DeserializeOwned>(
    map: &mut Map<String, Value>,
    field: &'static str,
) -> Result<T, GatewayError> {
    let raw = map
        .remove(field)
        .ok_or_else(|| GatewayError::MalformedStreamEvent(format!("missing `{field}` object")))?;
    serde_json::from_value::<T>(raw)
        .map_err(|err| GatewayError::MalformedStreamEvent(serde_json_error_summary(&err)))
}

/// Strictly parse one JSON SSE event payload into an [`OpenResponsesStreamEvent`].
///
/// Rejects malformed JSON, duplicate object keys, non-object payloads, and
/// missing required fields for recognized event types.
///
/// # Errors
///
/// Returns [`GatewayError::MalformedStreamEvent`] when the event JSON cannot be decoded.
pub fn parse_open_responses_stream_event(
    raw_json: &str,
) -> Result<OpenResponsesStreamEvent, GatewayError> {
    let strict = serde_json::from_str::<StrictJsonValue>(raw_json)
        .map_err(|err| GatewayError::MalformedStreamEvent(serde_json_error_summary(&err)))?;
    let Value::Object(mut map) = strict.0 else {
        return Err(GatewayError::MalformedStreamEvent("expected JSON object".to_owned()));
    };
    let event_type = require_string_prop(&mut map, "type")?;
    match event_type.as_str() {
        "response.output_text.delta" => {
            let delta = require_string_prop(&mut map, "delta")?;
            Ok(OpenResponsesStreamEvent::OutputTextDelta { delta })
        }
        "response.function_call_arguments.delta" => {
            let item_id = require_string_prop(&mut map, "item_id")?;
            let delta = require_string_prop(&mut map, "delta")?;
            Ok(OpenResponsesStreamEvent::FunctionCallArgumentsDelta { item_id, delta })
        }
        "response.output_item.done" => {
            let item = require_nested_dto::<OutputItemDto>(&mut map, "item")?;
            Ok(OpenResponsesStreamEvent::OutputItemDone { item })
        }
        "response.completed" => {
            let response = require_nested_dto::<ResponsesResponseDto>(&mut map, "response")?;
            Ok(OpenResponsesStreamEvent::Completed { response })
        }
        "response.failed" | "response.incomplete" => {
            let response = require_nested_dto::<ResponsesResponseDto>(&mut map, "response")?;
            Ok(OpenResponsesStreamEvent::Failed { response })
        }
        "error" => {
            let raw_error = map.remove("error").unwrap_or(Value::Object(map));
            let error = serde_json::from_value::<ApiErrorDto>(raw_error).map_err(|err| {
                GatewayError::MalformedStreamEvent(serde_json_error_summary(&err))
            })?;
            Ok(OpenResponsesStreamEvent::Error { error })
        }
        _ => Ok(OpenResponsesStreamEvent::Other { event_type }),
    }
}

/// Decode a complete `OpenResponses` Server-Sent Events (`text/event-stream`)
/// body into a terminal [`ResponsesResponseDto`].
///
/// Accumulates `response.output_text.delta` and `response.output_item.done`
/// events, fails immediately on `error`, `response.failed`, or
/// `response.incomplete` events, and requires a terminal `response.completed`
/// frame so truncated streams fail closed with [`GatewayError::IncompleteStream`].
///
/// # Errors
///
/// Returns [`GatewayError`] if SSE framing is invalid, any JSON event is
/// malformed, an error/failure event is received, or the stream ends before
/// `response.completed`.
pub fn decode_open_responses_sse(raw_sse: &str) -> Result<ResponsesResponseDto, GatewayError> {
    let events = parse_sse_events(raw_sse)
        .map_err(|err| GatewayError::MalformedStreamEvent(err.to_string()))?;

    let mut streamed_text = String::new();
    let mut streamed_items: Vec<OutputItemDto> = Vec::new();
    let mut completed: Option<ResponsesResponseDto> = None;

    for sse in events {
        let parsed = parse_open_responses_stream_event(&sse.data)?;
        match parsed {
            OpenResponsesStreamEvent::OutputTextDelta { delta } => {
                streamed_text.push_str(&delta);
            }
            OpenResponsesStreamEvent::OutputItemDone { item } => {
                streamed_items.push(item);
            }
            OpenResponsesStreamEvent::Completed { mut response } => {
                if response.output.is_empty() {
                    if !streamed_items.is_empty() {
                        response.output = core::mem::take(&mut streamed_items);
                    } else if !streamed_text.is_empty() {
                        response.output.push(OutputItemDto::Message {
                            role: Some("assistant".to_owned()),
                            status: Some("completed".to_owned()),
                            content: vec![ContentPartDto::OutputText {
                                text: core::mem::take(&mut streamed_text),
                            }],
                        });
                    }
                }
                completed = Some(response);
            }
            OpenResponsesStreamEvent::Failed { response } => {
                if let Some(api_error) = response.error {
                    return Err(GatewayError::ApiError {
                        code: api_error.code,
                        message: api_error.message,
                    });
                }
                return Err(GatewayError::IncompleteStatus(response.status));
            }
            OpenResponsesStreamEvent::Error { error } => {
                return Err(GatewayError::ApiError { code: error.code, message: error.message });
            }
            OpenResponsesStreamEvent::FunctionCallArgumentsDelta { .. }
            | OpenResponsesStreamEvent::Other { .. } => {}
        }
    }

    completed.ok_or(GatewayError::IncompleteStream)
}

#[cfg(test)]
#[path = "../tests/unit/gateway.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/gateway.rs"]
mod proptests;
