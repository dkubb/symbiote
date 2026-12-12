//! Local CLI provider adapter for Symbiote.
//!
//! This Tier 3 crate drives local `agy` and `codex` CLIs as `WorkerPort`
//! providers behind an injectable [`ProcessRunner`] seam with fail-closed
//! Anti-Corruption Layer validation.

#![forbid(unsafe_code)]

mod envelope;
mod runner;

pub use crate::envelope::{
    ExpansionDto, ParseError, ParsedProviderOutput, ProviderResponseDto, parse_provider_response,
    provider_response_json_schema, render_job_prompt,
};
pub use crate::runner::{
    CommandSpec, FakeProcessRunner, ProcessError, ProcessOutput, ProcessRunner, StdProcessRunner,
};
