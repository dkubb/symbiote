//! 1:1 `OpenResponses` `/responses` wire DTOs and fail-closed output extraction.
//!
//! Mirrors the `OpenResponses` HTTP JSON contract (`POST <base_url>/responses`)
//! so request encoding and response decoding stay decoupled from Symbiote's
//! internal domain types.

use core::fmt;
use std::collections::BTreeSet;

use serde_json::{Map, Value};
use symbiote_provider_contract::{PromptText, provider_response_openai_strict_schema};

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
#[path = "../tests/unit/gateway.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/gateway.rs"]
mod proptests;
