//! Shared provider wire contract for Symbiote adapters.
//!
//! This Tier 2 leaf crate owns the shared provider wire DTOs, strict JSON
//! Schema profiles, fail-closed Anti-Corruption Layer validation, and bounded
//! instruction payload types consumed by sibling provider adapters
//! (`symbiote-adapter-cli` and `symbiote-adapter-llm`), and re-exports the
//! canonical [`ModelName`] identifier from `symbiote-atlas`.

#![forbid(unsafe_code)]

mod envelope;
mod prompt;

pub use symbiote_atlas::ModelName;

pub use crate::envelope::{
    ExpansionDto, ParseError, ParsedProviderOutput, ProviderResponseDto, ResponseSchemaProfile,
    parse_provider_response, parse_strict_json_value, provider_response_json_schema,
    provider_response_openai_strict_schema, render_job_prompt, render_job_prompt_for_profile,
    serde_json_error_summary,
};
pub use crate::prompt::{MAX_PROMPT_BYTES, PromptText, PromptTextError};
