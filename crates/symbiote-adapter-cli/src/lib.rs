//! Local CLI provider adapter for Symbiote.
//!
//! This Tier 3 crate drives local `agy` and `codex` CLIs as `WorkerPort`
//! providers behind an injectable [`ProcessRunner`] seam with fail-closed
//! Anti-Corruption Layer validation.

#![forbid(unsafe_code)]

mod envelope;
mod provider;
mod runner;
mod worker;

pub use crate::envelope::{
    ExpansionDto, ParseError, ParsedProviderOutput, ProviderResponseDto, parse_provider_response,
    provider_response_json_schema, render_job_prompt,
};
pub use crate::provider::{
    CliArg, CliGatewayError, CliProviderConfig, CliProviderKind, ExtraCliArgs, ExtraCliArgsError,
    MAX_EXTRA_CLI_ARGS, ModelName, PromptText, build_command_spec, extract_cli_assistant_text,
};
pub use crate::runner::{
    CommandArgs, CommandArgsError, CommandSpec, CommandStdin, CommandStdinError, ExitCode,
    FakeProcessRunner, MAX_COMMAND_ARGS, MAX_COMMAND_STDIN_BYTES, ProcessError, ProcessExit,
    ProcessOutput, ProcessRunner, ProcessSpawner, ProgramName, ProgramNameError, SpawnedProcess,
    StdProcessRunner, StdSpawnedProcess, ThreadedProcessHandle, ThreadedProcessSpawner, WorkingDir,
};
pub use crate::worker::CliWorkerPort;
