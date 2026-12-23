//! 1:1 native Gemini `generateContent` / `streamGenerateContent` HTTP wire DTOs,
//! SSE streaming event decoding, tool-calling ACL extraction, and fail-closed
//! output/usage validation.
//!
//! Mirrors the Gemini REST JSON and SSE contracts
//! (`POST <base_url>/models/<model>:generateContent` and
//! `POST <base_url>/models/<model>:streamGenerateContent?alt=sse`) so request
//! encoding and response decoding stay decoupled from Symbiote's internal
//! domain types.

use core::fmt;
use std::collections::BTreeSet;

use serde_json::{Map, Value};
use symbiote_provider_contract::{
    PromptText, provider_response_json_schema, serde_json_error_summary,
};

use crate::accounting::{
    TokenCount, TokenUsage, ToolCall, ToolCallDto, ToolDefinition, parse_tool_call_dto,
};
use crate::config::GeminiConfig;
use crate::gateway::{StrictJsonValue, decode_optional_string_field, decode_required_string_field};
use crate::output_cover::StreamedOutput;
use crate::sse::parse_sse_events;

/// Canonical JSON media type sent in Gemini `generationConfig.responseMimeType`.
pub const GEMINI_JSON_MIME_TYPE: &str = "application/json";

/// External 1:1 wire DTO for one content part inside [`GeminiContentDto::parts`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeminiPartDto {
    /// UTF-8 text fragment (`{"text": "..."}`).
    Text {
        /// UTF-8 text payload.
        text: String,
    },
    /// Function/tool invocation emitted by Gemini (`{"functionCall": {"name": "...", "args": {...}}}`).
    FunctionCall {
        /// Optional provider-assigned call identifier.
        id: Option<String>,
        /// Function name invoked by the model.
        name: String,
        /// JSON value arguments payload (validated as a JSON object by the ACL).
        args: Value,
    },
    /// Non-text, non-function part (such as thought signatures or metadata) ignored during extraction.
    Other,
}

impl GeminiPartDto {
    /// Return `true` when this part contributes non-empty text or a function call to model output.
    pub(crate) const fn is_model_output(&self) -> bool {
        match self {
            Self::Text { text } => !text.is_empty(),
            Self::FunctionCall { .. } => true,
            Self::Other => false,
        }
    }

    /// Convert this part infallibly into its exact JSON wire [`Value`].
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let mut obj = Map::new();
        match self {
            Self::Text { text } => {
                drop(obj.insert("text".to_owned(), Value::String(text.clone())));
            }
            Self::FunctionCall { id, name, args } => {
                let mut call = Map::new();
                if let Some(call_id) = id {
                    drop(call.insert("id".to_owned(), Value::String(call_id.clone())));
                }
                drop(call.insert("name".to_owned(), Value::String(name.clone())));
                drop(call.insert("args".to_owned(), args.clone()));
                drop(obj.insert("functionCall".to_owned(), Value::Object(call)));
            }
            Self::Other => {}
        }
        Value::Object(obj)
    }
}

impl serde::Serialize for GeminiPartDto {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.to_json_value().serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for GeminiPartDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct PartVisitor;

        impl<'de> serde::de::Visitor<'de> for PartVisitor {
            type Value = GeminiPartDto;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a GeminiPartDto JSON object")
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

                if let Some(raw_call) = obj.remove("functionCall") {
                    let Value::Object(mut call_map) = raw_call else {
                        return Err(serde::de::Error::custom("expected object for `functionCall`"));
                    };
                    let id = decode_optional_string_field(&mut call_map, "id")?;
                    let name = decode_required_string_field(&mut call_map, "name")?;
                    let args = call_map.remove("args").unwrap_or_else(|| Value::Object(Map::new()));
                    return Ok(GeminiPartDto::FunctionCall { id, name, args });
                }

                if let Some(raw_text) = obj.remove("text") {
                    let Value::String(text) = raw_text else {
                        return Err(serde::de::Error::custom("expected string for `text`"));
                    };
                    return Ok(GeminiPartDto::Text { text });
                }

                Ok(GeminiPartDto::Other)
            }
        }

        deserializer.deserialize_map(PartVisitor)
    }
}

/// External 1:1 wire DTO for a Gemini `Content` object (`role` + `parts`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GeminiContentDto {
    /// Optional content author role (`"user"` or `"model"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Ordered content parts.
    #[serde(default)]
    pub parts: Vec<GeminiPartDto>,
}

impl GeminiContentDto {
    /// Convert this content object infallibly into its exact JSON wire [`Value`].
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let mut obj = Map::new();
        if let Some(role) = &self.role {
            drop(obj.insert("role".to_owned(), Value::String(role.clone())));
        }
        let parts = self.parts.iter().map(GeminiPartDto::to_json_value).collect();
        drop(obj.insert("parts".to_owned(), Value::Array(parts)));
        Value::Object(obj)
    }
}

impl<'de> serde::Deserialize<'de> for GeminiContentDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ContentVisitor;

        impl<'de> serde::de::Visitor<'de> for ContentVisitor {
            type Value = GeminiContentDto;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a GeminiContentDto JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut seen = BTreeSet::new();
                let mut role: Option<Option<String>> = None;
                let mut parts: Option<Vec<GeminiPartDto>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    match key.as_str() {
                        "role" => role = Some(map.next_value()?),
                        "parts" => parts = Some(map.next_value()?),
                        _ => {
                            drop(map.next_value::<StrictJsonValue>()?);
                        }
                    }
                }

                Ok(GeminiContentDto {
                    role: role.unwrap_or(None),
                    parts: parts.unwrap_or_default(),
                })
            }
        }

        deserializer.deserialize_map(ContentVisitor)
    }
}

/// External 1:1 wire DTO for one Gemini `functionDeclarations` entry.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeminiFunctionDeclarationDto {
    /// Function identifier.
    pub name: String,
    /// Human- and model-facing function description.
    pub description: String,
    /// JSON Schema object describing function input parameters.
    pub parameters: Value,
}

impl GeminiFunctionDeclarationDto {
    /// Convert a validated [`ToolDefinition`] into its 1:1 Gemini wire DTO.
    #[must_use]
    pub fn from_definition(def: &ToolDefinition) -> Self {
        Self {
            name: def.name.as_str().to_owned(),
            description: def.description.as_str().to_owned(),
            parameters: def.parameters.clone(),
        }
    }

    /// Convert this function declaration infallibly into its exact JSON wire [`Value`].
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let mut obj = Map::new();
        drop(obj.insert("name".to_owned(), Value::String(self.name.clone())));
        drop(obj.insert("description".to_owned(), Value::String(self.description.clone())));
        drop(obj.insert("parameters".to_owned(), self.parameters.clone()));
        Value::Object(obj)
    }
}

/// External 1:1 wire DTO for one entry of [`GeminiGenerateContentRequestDto::tools`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeminiToolDto {
    /// Ordered function declarations exposed to Gemini.
    #[serde(rename = "functionDeclarations")]
    pub function_declarations: Vec<GeminiFunctionDeclarationDto>,
}

impl GeminiToolDto {
    /// Convert this tool wrapper infallibly into its exact JSON wire [`Value`].
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let mut obj = Map::new();
        let decls = self
            .function_declarations
            .iter()
            .map(GeminiFunctionDeclarationDto::to_json_value)
            .collect();
        drop(obj.insert("functionDeclarations".to_owned(), Value::Array(decls)));
        Value::Object(obj)
    }
}

/// External 1:1 wire DTO for `generationConfig` in Gemini requests.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeminiGenerationConfigDto {
    /// Output MIME type (typically `"application/json"`).
    #[serde(rename = "responseMimeType", skip_serializing_if = "Option::is_none", default)]
    pub response_mime_type: Option<String>,
    /// Structured JSON Schema enforced by Gemini.
    #[serde(rename = "responseSchema", skip_serializing_if = "Option::is_none", default)]
    pub response_schema: Option<Value>,
}

impl GeminiGenerationConfigDto {
    /// Convert this generation configuration infallibly into its exact JSON wire [`Value`].
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let mut obj = Map::new();
        if let Some(mime) = &self.response_mime_type {
            drop(obj.insert("responseMimeType".to_owned(), Value::String(mime.clone())));
        }
        if let Some(schema) = &self.response_schema {
            drop(obj.insert("responseSchema".to_owned(), schema.clone()));
        }
        Value::Object(obj)
    }
}

/// External 1:1 wire DTO for `POST <base_url>/models/<model>:(stream)generateContent`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeminiGenerateContentRequestDto {
    /// Ordered user/model content turns sent to Gemini.
    pub contents: Vec<GeminiContentDto>,
    /// Optional top-level system instruction (`systemInstruction`).
    #[serde(rename = "systemInstruction", skip_serializing_if = "Option::is_none", default)]
    pub system_instruction: Option<GeminiContentDto>,
    /// Optional Gemini prompt-cache resource reference (`cachedContent`).
    #[serde(rename = "cachedContent", skip_serializing_if = "Option::is_none", default)]
    pub cached_content: Option<String>,
    /// Optional tool declarations (`tools`).
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub tools: Vec<GeminiToolDto>,
    /// Optional structured output generation configuration (`generationConfig`).
    #[serde(rename = "generationConfig", skip_serializing_if = "Option::is_none", default)]
    pub generation_config: Option<GeminiGenerationConfigDto>,
}

impl GeminiGenerateContentRequestDto {
    /// Convert this request DTO infallibly into its exact JSON wire [`Value`].
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let mut obj = Map::new();
        let contents = self.contents.iter().map(GeminiContentDto::to_json_value).collect();
        drop(obj.insert("contents".to_owned(), Value::Array(contents)));
        if let Some(sys) = &self.system_instruction {
            drop(obj.insert("systemInstruction".to_owned(), sys.to_json_value()));
        }
        if let Some(cached) = &self.cached_content {
            drop(obj.insert("cachedContent".to_owned(), Value::String(cached.clone())));
        }
        if !self.tools.is_empty() {
            let tools = self.tools.iter().map(GeminiToolDto::to_json_value).collect();
            drop(obj.insert("tools".to_owned(), Value::Array(tools)));
        }
        if let Some(gen_cfg) = &self.generation_config {
            drop(obj.insert("generationConfig".to_owned(), gen_cfg.to_json_value()));
        }
        Value::Object(obj)
    }
}

/// External 1:1 wire DTO for one element of [`GeminiGenerateContentResponseDto::candidates`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GeminiCandidateDto {
    /// Optional candidate content payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<GeminiContentDto>,
    /// Optional Gemini terminal finish reason (e.g. `"STOP"`, `"MAX_TOKENS"`, `"SAFETY"`).
    #[serde(rename = "finishReason", default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
}

impl<'de> serde::Deserialize<'de> for GeminiCandidateDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct CandidateVisitor;

        impl<'de> serde::de::Visitor<'de> for CandidateVisitor {
            type Value = GeminiCandidateDto;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a GeminiCandidateDto JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut seen = BTreeSet::new();
                let mut content: Option<Option<GeminiContentDto>> = None;
                let mut finish_reason: Option<Option<String>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    match key.as_str() {
                        "content" => content = Some(map.next_value()?),
                        "finishReason" => finish_reason = Some(map.next_value()?),
                        _ => {
                            drop(map.next_value::<StrictJsonValue>()?);
                        }
                    }
                }

                Ok(GeminiCandidateDto {
                    content: content.unwrap_or(None),
                    finish_reason: finish_reason.unwrap_or(None),
                })
            }
        }

        deserializer.deserialize_map(CandidateVisitor)
    }
}

/// External 1:1 wire DTO for `usageMetadata` in Gemini responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct GeminiUsageMetadataDto {
    /// Total input prompt tokens (including cached content tokens).
    #[serde(rename = "promptTokenCount")]
    pub prompt_token_count: u64,
    /// Optional cached input prompt tokens (`cachedContentTokenCount`).
    #[serde(rename = "cachedContentTokenCount", default, skip_serializing_if = "Option::is_none")]
    pub cached_content_token_count: Option<u64>,
    /// Optional candidate output tokens (`candidatesTokenCount`).
    #[serde(rename = "candidatesTokenCount", default, skip_serializing_if = "Option::is_none")]
    pub candidates_token_count: Option<u64>,
    /// Optional thinking/reasoning tokens (`thoughtsTokenCount`).
    #[serde(rename = "thoughtsTokenCount", default, skip_serializing_if = "Option::is_none")]
    pub thoughts_token_count: Option<u64>,
    /// Optional total tokens (`totalTokenCount`).
    #[serde(rename = "totalTokenCount", default, skip_serializing_if = "Option::is_none")]
    pub total_token_count: Option<u64>,
}

impl<'de> serde::Deserialize<'de> for GeminiUsageMetadataDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct UsageVisitor;

        impl<'de> serde::de::Visitor<'de> for UsageVisitor {
            type Value = GeminiUsageMetadataDto;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a GeminiUsageMetadataDto JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut seen = BTreeSet::new();
                let mut prompt_token_count: Option<u64> = None;
                let mut cached_content_token_count: Option<Option<u64>> = None;
                let mut candidates_token_count: Option<Option<u64>> = None;
                let mut thoughts_token_count: Option<Option<u64>> = None;
                let mut total_token_count: Option<Option<u64>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    match key.as_str() {
                        "promptTokenCount" => prompt_token_count = Some(map.next_value()?),
                        "cachedContentTokenCount" => {
                            cached_content_token_count = Some(map.next_value()?);
                        }
                        "candidatesTokenCount" => {
                            candidates_token_count = Some(map.next_value()?);
                        }
                        "thoughtsTokenCount" => thoughts_token_count = Some(map.next_value()?),
                        "totalTokenCount" => total_token_count = Some(map.next_value()?),
                        _ => {
                            drop(map.next_value::<StrictJsonValue>()?);
                        }
                    }
                }

                let prompt_token_count = prompt_token_count
                    .ok_or_else(|| serde::de::Error::missing_field("promptTokenCount"))?;
                Ok(GeminiUsageMetadataDto {
                    prompt_token_count,
                    cached_content_token_count: cached_content_token_count.unwrap_or(None),
                    candidates_token_count: candidates_token_count.unwrap_or(None),
                    thoughts_token_count: thoughts_token_count.unwrap_or(None),
                    total_token_count: total_token_count.unwrap_or(None),
                })
            }
        }

        deserializer.deserialize_map(UsageVisitor)
    }
}

/// External 1:1 wire DTO for `promptFeedback` in Gemini responses.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GeminiPromptFeedbackDto {
    /// Optional Gemini safety block reason (`blockReason`).
    #[serde(rename = "blockReason", default, skip_serializing_if = "Option::is_none")]
    pub block_reason: Option<String>,
}

impl<'de> serde::Deserialize<'de> for GeminiPromptFeedbackDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct FeedbackVisitor;

        impl<'de> serde::de::Visitor<'de> for FeedbackVisitor {
            type Value = GeminiPromptFeedbackDto;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a GeminiPromptFeedbackDto JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut seen = BTreeSet::new();
                let mut block_reason: Option<Option<String>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    match key.as_str() {
                        "blockReason" => block_reason = Some(map.next_value()?),
                        _ => {
                            drop(map.next_value::<StrictJsonValue>()?);
                        }
                    }
                }

                Ok(GeminiPromptFeedbackDto { block_reason: block_reason.unwrap_or(None) })
            }
        }

        deserializer.deserialize_map(FeedbackVisitor)
    }
}

/// External 1:1 wire DTO for Gemini error objects (`{"error": {"code": ..., "message": ..., "status": ...}}`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GeminiApiErrorDto {
    /// Optional HTTP/RPC error code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<u16>,
    /// Diagnostic error message reported by Gemini.
    pub message: String,
    /// Optional canonical RPC status string (e.g. `"RESOURCE_EXHAUSTED"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

impl<'de> serde::Deserialize<'de> for GeminiApiErrorDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ErrorVisitor;

        impl<'de> serde::de::Visitor<'de> for ErrorVisitor {
            type Value = GeminiApiErrorDto;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a GeminiApiErrorDto JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut seen = BTreeSet::new();
                let mut code: Option<Option<u16>> = None;
                let mut message: Option<String> = None;
                let mut status: Option<Option<String>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    match key.as_str() {
                        "code" => code = Some(map.next_value()?),
                        "message" => message = Some(map.next_value()?),
                        "status" => status = Some(map.next_value()?),
                        _ => {
                            drop(map.next_value::<StrictJsonValue>()?);
                        }
                    }
                }

                let message = message.ok_or_else(|| serde::de::Error::missing_field("message"))?;
                Ok(GeminiApiErrorDto {
                    code: code.unwrap_or(None),
                    message,
                    status: status.unwrap_or(None),
                })
            }
        }

        deserializer.deserialize_map(ErrorVisitor)
    }
}

/// External 1:1 wire DTO for Gemini `generateContent` / `streamGenerateContent` JSON responses.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GeminiGenerateContentResponseDto {
    /// Ordered candidate completions returned by Gemini.
    #[serde(default)]
    pub candidates: Vec<GeminiCandidateDto>,
    /// Optional fine-grained token usage metadata (`usageMetadata`).
    #[serde(rename = "usageMetadata", default, skip_serializing_if = "Option::is_none")]
    pub usage_metadata: Option<GeminiUsageMetadataDto>,
    /// Optional safety/block feedback (`promptFeedback`).
    #[serde(rename = "promptFeedback", default, skip_serializing_if = "Option::is_none")]
    pub prompt_feedback: Option<GeminiPromptFeedbackDto>,
    /// Optional structured provider error payload (`error`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<GeminiApiErrorDto>,
}

impl<'de> serde::Deserialize<'de> for GeminiGenerateContentResponseDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ResponseVisitor;

        impl<'de> serde::de::Visitor<'de> for ResponseVisitor {
            type Value = GeminiGenerateContentResponseDto;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a GeminiGenerateContentResponseDto JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut seen = BTreeSet::new();
                let mut candidates: Option<Vec<GeminiCandidateDto>> = None;
                let mut usage_metadata: Option<Option<GeminiUsageMetadataDto>> = None;
                let mut prompt_feedback: Option<Option<GeminiPromptFeedbackDto>> = None;
                let mut error: Option<Option<GeminiApiErrorDto>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    match key.as_str() {
                        "candidates" => candidates = Some(map.next_value()?),
                        "usageMetadata" => usage_metadata = Some(map.next_value()?),
                        "promptFeedback" => prompt_feedback = Some(map.next_value()?),
                        "error" => error = Some(map.next_value()?),
                        _ => {
                            drop(map.next_value::<StrictJsonValue>()?);
                        }
                    }
                }

                Ok(GeminiGenerateContentResponseDto {
                    candidates: candidates.unwrap_or_default(),
                    usage_metadata: usage_metadata.unwrap_or(None),
                    prompt_feedback: prompt_feedback.unwrap_or(None),
                    error: error.unwrap_or(None),
                })
            }
        }

        deserializer.deserialize_map(ResponseVisitor)
    }
}

/// Typed fail-closed error returned when decoding or extracting Gemini output fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeminiGatewayError {
    /// Response carried a structured [`GeminiApiErrorDto`].
    ApiError {
        /// Optional HTTP/RPC error code.
        code: Option<u16>,
        /// Optional RPC status label.
        status: Option<String>,
        /// Diagnostic error detail from Gemini.
        message: String,
    },
    /// Gemini blocked the input via `promptFeedback.blockReason`.
    PromptBlocked(String),
    /// Candidate finished with a safety or policy refusal reason.
    Refusal(String),
    /// Candidate finished with a non-`"STOP"` reason (such as `"MAX_TOKENS"`).
    IncompleteFinishReason(String),
    /// Candidate content declared a `role` other than `"model"`.
    UnexpectedRole(String),
    /// A `functionCall` part failed Anti-Corruption Layer validation.
    InvalidToolCall(String),
    /// `usageMetadata` counters violated domain bounds or subset invariants.
    InvalidUsage(String),
    /// Completed response contained neither non-empty text nor tool calls.
    MissingOutput,
    /// SSE stream framing or chunk JSON payload was malformed.
    MalformedStreamEvent(String),
    /// SSE stream ended without a terminal `"STOP"` candidate finish reason.
    IncompleteStream,
}

impl fmt::Display for GeminiGatewayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApiError { code: Some(code), status: Some(status), message } => {
                write!(f, "Gemini API error ({code} {status}): {message}")
            }
            Self::ApiError { code: Some(code), status: None, message } => {
                write!(f, "Gemini API error ({code}): {message}")
            }
            Self::ApiError { code: None, status: Some(status), message } => {
                write!(f, "Gemini API error ({status}): {message}")
            }
            Self::ApiError { code: None, status: None, message } => {
                write!(f, "Gemini API error: {message}")
            }
            Self::PromptBlocked(reason) => write!(f, "Gemini blocked input: {reason}"),
            Self::Refusal(reason) => write!(f, "Gemini refused candidate: {reason}"),
            Self::IncompleteFinishReason(reason) => {
                write!(f, "Gemini candidate finishReason `{reason}` is not STOP")
            }
            Self::UnexpectedRole(role) => {
                write!(f, "Gemini candidate content role `{role}` is not model")
            }
            Self::InvalidToolCall(detail) => {
                write!(f, "Gemini functionCall failed validation: {detail}")
            }
            Self::InvalidUsage(detail) => {
                write!(f, "Gemini usageMetadata failed validation: {detail}")
            }
            Self::MissingOutput => f.write_str("Gemini response contained no text or tool calls"),
            Self::MalformedStreamEvent(detail) => {
                write!(f, "malformed Gemini SSE stream event: {detail}")
            }
            Self::IncompleteStream => {
                f.write_str("Gemini SSE stream ended without terminal STOP finishReason")
            }
        }
    }
}

impl core::error::Error for GeminiGatewayError {}

/// Validated Anti-Corruption Layer output extracted from a Gemini response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiOutput {
    /// Concatenated model text payload, when non-empty.
    pub output_text: Option<String>,
    /// Validated domain [`ToolCall`] invocations extracted from `functionCall` parts.
    pub tool_calls: Vec<ToolCall>,
    /// Optional validated fine-grained [`TokenUsage`] telemetry.
    pub usage: Option<TokenUsage>,
}

/// Stateless gateway facade grouping Gemini request encoding, SSE decoding,
/// and Anti-Corruption Layer extraction helpers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GeminiGateway;

impl GeminiGateway {
    /// Build a structured [`GeminiGenerateContentRequestDto`] for `config` and `input`.
    #[must_use]
    pub fn build_request(
        config: &GeminiConfig,
        input: &PromptText,
    ) -> GeminiGenerateContentRequestDto {
        build_gemini_request(config, input)
    }

    /// Strictly decode a single non-streaming Gemini JSON response body.
    ///
    /// # Errors
    ///
    /// Returns [`GeminiGatewayError::MalformedStreamEvent`] when JSON decoding fails.
    pub fn decode_response(
        raw_json: &str,
    ) -> Result<GeminiGenerateContentResponseDto, GeminiGatewayError> {
        serde_json::from_str::<GeminiGenerateContentResponseDto>(raw_json)
            .map_err(|err| GeminiGatewayError::MalformedStreamEvent(serde_json_error_summary(&err)))
    }

    /// Strictly decode a Gemini `streamGenerateContent?alt=sse` response body.
    ///
    /// # Errors
    ///
    /// Returns [`GeminiGatewayError`] when SSE framing or chunk payloads fail validation.
    pub fn decode_sse_response(
        raw_sse: &str,
    ) -> Result<GeminiGenerateContentResponseDto, GeminiGatewayError> {
        decode_gemini_sse(raw_sse)
    }

    /// Extract validated text, tool calls, and token usage from `response`.
    ///
    /// # Errors
    ///
    /// Returns [`GeminiGatewayError`] whenever response validation fails.
    pub fn extract_output(
        response: &GeminiGenerateContentResponseDto,
    ) -> Result<GeminiOutput, GeminiGatewayError> {
        extract_gemini_output(response)
    }

    /// Extract only non-empty concatenated model text from `response`.
    ///
    /// # Errors
    ///
    /// Returns [`GeminiGatewayError`] if the response fails validation or yields no text.
    pub fn extract_output_text(
        response: &GeminiGenerateContentResponseDto,
    ) -> Result<String, GeminiGatewayError> {
        extract_gemini_output_text(response)
    }

    /// Extract validated [`ToolCall`] invocations from `response`.
    ///
    /// # Errors
    ///
    /// Returns [`GeminiGatewayError`] if the response or any `functionCall` fails validation.
    pub fn extract_tool_calls(
        response: &GeminiGenerateContentResponseDto,
    ) -> Result<Vec<ToolCall>, GeminiGatewayError> {
        extract_gemini_tool_calls(response)
    }

    /// Extract validated [`TokenUsage`] from `response.usage_metadata`.
    ///
    /// # Errors
    ///
    /// Returns [`GeminiGatewayError::InvalidUsage`] if usage metadata violates bounds.
    pub fn extract_usage(
        response: &GeminiGenerateContentResponseDto,
    ) -> Result<Option<TokenUsage>, GeminiGatewayError> {
        extract_gemini_token_usage(response)
    }
}

/// Build a structured JSON-Schema [`GeminiGenerateContentRequestDto`] for `config` and `input`.
///
/// Sets `generationConfig.responseMimeType = "application/json"` with
/// [`provider_response_json_schema`], attaches `systemInstruction` and
/// `cachedContent` when configured, and encodes configured [`ToolDefinition`]
/// entries under `tools[0].functionDeclarations`.
#[must_use]
pub fn build_gemini_request(
    config: &GeminiConfig,
    input: &PromptText,
) -> GeminiGenerateContentRequestDto {
    let contents = vec![GeminiContentDto {
        role: Some("user".to_owned()),
        parts: vec![GeminiPartDto::Text { text: input.as_str().to_owned() }],
    }];
    let system_instruction = config.instructions.as_ref().map(|instructions| GeminiContentDto {
        role: None,
        parts: vec![GeminiPartDto::Text { text: instructions.as_str().to_owned() }],
    });
    let tools = if config.tools.is_empty() {
        Vec::new()
    } else {
        vec![GeminiToolDto {
            function_declarations: config
                .tools
                .iter()
                .map(GeminiFunctionDeclarationDto::from_definition)
                .collect(),
        }]
    };
    GeminiGenerateContentRequestDto {
        contents,
        system_instruction,
        cached_content: config.cached_content.as_ref().map(|name| name.as_str().to_owned()),
        tools,
        generation_config: Some(GeminiGenerationConfigDto {
            response_mime_type: Some(GEMINI_JSON_MIME_TYPE.to_owned()),
            response_schema: Some(provider_response_json_schema()),
        }),
    }
}

fn is_gemini_refusal_finish_reason(reason: &str) -> bool {
    matches!(reason, "SAFETY" | "RECITATION" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "SPII")
}

fn check_gemini_envelope(
    response: &GeminiGenerateContentResponseDto,
) -> Result<(), GeminiGatewayError> {
    if let Some(api_error) = &response.error {
        return Err(GeminiGatewayError::ApiError {
            code: api_error.code,
            status: api_error.status.clone(),
            message: api_error.message.clone(),
        });
    }
    if let Some(reason) =
        response.prompt_feedback.as_ref().and_then(|feedback| feedback.block_reason.as_deref())
    {
        return Err(GeminiGatewayError::PromptBlocked(reason.to_owned()));
    }
    Ok(())
}

fn parse_gemini_token_count(raw: u64, field: &str) -> Result<TokenCount, GeminiGatewayError> {
    TokenCount::try_from_u64(raw).ok_or_else(|| {
        GeminiGatewayError::InvalidUsage(format!(
            "{field} `{raw}` exceeds maximum token count {}",
            crate::accounting::MAX_TOKEN_COUNT
        ))
    })
}

/// Validate and map `response.usage_metadata` into a bounded domain [`TokenUsage`].
///
/// Maps `promptTokenCount` to `input_tokens`, `cachedContentTokenCount` to
/// `cached_input_tokens`, `candidatesTokenCount + thoughtsTokenCount` to
/// `output_tokens`, and `thoughtsTokenCount` to `reasoning_tokens`.
///
/// # Errors
///
/// Returns [`GeminiGatewayError::InvalidUsage`] if any counter overflows or
/// violates [`TokenUsage`] bounds/subset invariants.
pub fn extract_gemini_token_usage(
    response: &GeminiGenerateContentResponseDto,
) -> Result<Option<TokenUsage>, GeminiGatewayError> {
    let Some(raw) = response.usage_metadata else {
        return Ok(None);
    };
    let input = parse_gemini_token_count(raw.prompt_token_count, "prompt_token_count")?;
    let cached = parse_gemini_token_count(
        raw.cached_content_token_count.unwrap_or(0),
        "cached_content_token_count",
    )?;
    let candidates_tokens = raw.candidates_token_count.unwrap_or(0);
    let thoughts_tokens = raw.thoughts_token_count.unwrap_or(0);
    let total_output = candidates_tokens.checked_add(thoughts_tokens).ok_or_else(|| {
        GeminiGatewayError::InvalidUsage("output token sum overflowed u64".to_owned())
    })?;
    let output = parse_gemini_token_count(total_output, "output_tokens")?;
    let reasoning = TokenCount::saturating_from_u64(thoughts_tokens);
    TokenUsage::try_new(input, cached, output, reasoning)
        .map(Some)
        .map_err(|err| GeminiGatewayError::InvalidUsage(err.to_string()))
}

fn validate_candidate_parts(
    candidate: &GeminiCandidateDto,
    call_counter: &mut usize,
    combined_text: &mut String,
    tool_calls: &mut Vec<ToolCall>,
) -> Result<(), GeminiGatewayError> {
    if let Some(reason) = candidate.finish_reason.as_deref()
        && reason != "STOP"
    {
        if is_gemini_refusal_finish_reason(reason) {
            return Err(GeminiGatewayError::Refusal(reason.to_owned()));
        }
        return Err(GeminiGatewayError::IncompleteFinishReason(reason.to_owned()));
    }

    let Some(content) = &candidate.content else {
        return Ok(());
    };
    if let Some(role) = content.role.as_deref()
        && role != "model"
    {
        return Err(GeminiGatewayError::UnexpectedRole(role.to_owned()));
    }

    for part in &content.parts {
        match part {
            GeminiPartDto::Text { text } => combined_text.push_str(text),
            GeminiPartDto::FunctionCall { id, name, args } => {
                let call_id =
                    id.clone().unwrap_or_else(|| format!("gemini_call_{}", *call_counter));
                *call_counter += 1;
                let dto = ToolCallDto { call_id, name: name.clone(), arguments: args.to_string() };
                let validated = parse_tool_call_dto(&dto)
                    .map_err(|err| GeminiGatewayError::InvalidToolCall(err.to_string()))?;
                tool_calls.push(validated);
            }
            GeminiPartDto::Other => {}
        }
    }
    Ok(())
}

/// Extract validated text, tool calls, and optional [`TokenUsage`] fail-closed from a Gemini response.
///
/// # Errors
///
/// Returns [`GeminiGatewayError`] on API errors, blocked prompts, refusal or
/// non-`"STOP"` finish reasons, unexpected roles, invalid tool calls, invalid
/// usage metadata, or empty output.
pub fn extract_gemini_output(
    response: &GeminiGenerateContentResponseDto,
) -> Result<GeminiOutput, GeminiGatewayError> {
    check_gemini_envelope(response)?;

    let mut combined_text = String::new();
    let mut tool_calls = Vec::new();
    let mut call_counter = 0usize;

    for candidate in &response.candidates {
        validate_candidate_parts(
            candidate,
            &mut call_counter,
            &mut combined_text,
            &mut tool_calls,
        )?;
    }

    let usage = extract_gemini_token_usage(response)?;
    let output_text = (!combined_text.trim().is_empty()).then_some(combined_text);
    if output_text.is_none() && tool_calls.is_empty() {
        return Err(GeminiGatewayError::MissingOutput);
    }

    Ok(GeminiOutput { output_text, tool_calls, usage })
}

/// Extract concatenated non-empty model text fail-closed from a Gemini response.
///
/// # Errors
///
/// Returns [`GeminiGatewayError`] whenever validation fails or no non-empty
/// text parts are present.
pub fn extract_gemini_output_text(
    response: &GeminiGenerateContentResponseDto,
) -> Result<String, GeminiGatewayError> {
    let extracted = extract_gemini_output(response)?;
    extracted.output_text.ok_or(GeminiGatewayError::MissingOutput)
}

/// Extract validated [`ToolCall`] invocations fail-closed from a Gemini response.
///
/// # Errors
///
/// Returns [`GeminiGatewayError`] whenever response or tool-call validation fails.
pub fn extract_gemini_tool_calls(
    response: &GeminiGenerateContentResponseDto,
) -> Result<Vec<ToolCall>, GeminiGatewayError> {
    check_gemini_envelope(response)?;
    let mut ignored_text = String::new();
    let mut tool_calls = Vec::new();
    let mut call_counter = 0usize;
    for candidate in &response.candidates {
        validate_candidate_parts(candidate, &mut call_counter, &mut ignored_text, &mut tool_calls)?;
    }
    Ok(tool_calls)
}

/// Terminal candidate finish reason indicating a complete model answer.
const STOP_FINISH_REASON: &str = "STOP";

/// Decode a complete Gemini `streamGenerateContent?alt=sse` response body into a
/// merged [`GeminiGenerateContentResponseDto`].
///
/// Decodes every SSE JSON chunk strictly (rejecting duplicate object keys),
/// fails immediately on any chunk carrying `error` or `promptFeedback.blockReason`,
/// concatenates candidate parts in order, retains cumulative `usageMetadata`,
/// and requires the last chunk carrying model output (non-empty text or a
/// function call) to be covered by a `"STOP"` candidate finish reason, so
/// truncated streams fail closed with [`GeminiGatewayError::IncompleteStream`].
///
/// Chunks after `"STOP"` without model output (such as a `usageMetadata`-only
/// chunk) remain valid, and streams that repeat `"STOP"` on every chunk remain
/// valid.
///
/// # Errors
///
/// Returns [`GeminiGatewayError`] when SSE framing is invalid, any chunk is
/// malformed, an API/refusal/block error occurs, or the stream ends without
/// `"STOP"` on or after its last chunk of model output.
pub fn decode_gemini_sse(
    raw_sse: &str,
) -> Result<GeminiGenerateContentResponseDto, GeminiGatewayError> {
    let events = parse_sse_events(raw_sse)
        .map_err(|err| GeminiGatewayError::MalformedStreamEvent(err.to_string()))?;

    let mut output = StreamedOutput::new();
    let mut merged_role: Option<String> = None;
    let mut latest_usage: Option<GeminiUsageMetadataDto> = None;

    for sse in events {
        let chunk =
            serde_json::from_str::<GeminiGenerateContentResponseDto>(&sse.data).map_err(|err| {
                GeminiGatewayError::MalformedStreamEvent(serde_json_error_summary(&err))
            })?;
        check_gemini_envelope(&chunk)?;
        if let Some(usage) = chunk.usage_metadata {
            latest_usage = Some(usage);
        }
        let mut chunk_parts = Vec::new();
        let mut chunk_has_stop = false;
        for candidate in chunk.candidates {
            if let Some(content) = candidate.content {
                if let Some(role) = content.role {
                    if role != "model" {
                        return Err(GeminiGatewayError::UnexpectedRole(role));
                    }
                    merged_role = Some(role);
                }
                chunk_parts.extend(content.parts);
            }
            if let Some(reason) = candidate.finish_reason {
                if reason != STOP_FINISH_REASON {
                    if is_gemini_refusal_finish_reason(&reason) {
                        return Err(GeminiGatewayError::Refusal(reason));
                    }
                    return Err(GeminiGatewayError::IncompleteFinishReason(reason));
                }
                chunk_has_stop = true;
            }
        }
        output.add_chunk(chunk_parts, chunk_has_stop);
    }

    let parts = output.finish().ok_or(GeminiGatewayError::IncompleteStream)?;
    Ok(GeminiGenerateContentResponseDto {
        candidates: vec![GeminiCandidateDto {
            content: Some(GeminiContentDto { role: merged_role, parts }),
            finish_reason: Some(STOP_FINISH_REASON.to_owned()),
        }],
        usage_metadata: latest_usage,
        prompt_feedback: None,
        error: None,
    })
}

#[cfg(test)]
#[path = "../tests/unit/gemini.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/gemini.rs"]
mod proptests;
