//! Local CLI provider adapter for Symbiote.
//!
//! This Tier 3 crate drives local `agy` and `codex` CLIs as `WorkerPort`
//! providers behind an injectable [`ProcessRunner`] seam with fail-closed
//! Anti-Corruption Layer validation.
//!
//! # Crate-Local OS Vocabulary
//!
//! Cross-boundary adapter terms (`ChildEnvPolicy`, `ConfirmedTermination`,
//! `ProcessControlPort`, `ManagedChildPort`, `ContainmentTier`, and
//! `AnswerRule`) live in `spec/GLOSSARY.md`. Crate-local OS and containment
//! implementation types remain documented here alongside their owning modules:
//!
//! - [`EnvVarName`]: Validated POSIX environment variable name (`1..=128` ASCII
//!   bytes matching `[A-Za-z_][A-Za-z0-9_]*`) without `=`, whitespace, or
//!   control bytes.
//! - [`OperationalEnvProfile`]: Closed set (`NetworkProxy`, `CaBundle`,
//!   `CodexConfig`) of non-secret operational child-process environment
//!   profiles.
//! - [`OperationalEnvVarName`]: Validated non-secret [`EnvVarName`] permitted
//!   for operational child-process passthrough after rejecting secret-shaped
//!   names.
//! - [`SecretEnvVarName`]: Validated [`EnvVarName`] explicitly nominated for
//!   scoped per-provider opt-in secret forwarding.
//! - [`StdinDeliveryState`]: Closed classification (`NotProvided`, `Delivered`,
//!   or `ChildExitedEarly`) recording how child process standard input bytes
//!   completed.
//! - [`CgroupAttachmentTiming`]: Closed classification (`PreExecAtomic` or
//!   `PostSpawn`) stating whether a child entered a delegated cgroup v2 leaf
//!   before its first instruction or via post-spawn PID migration, which cannot
//!   claim [`ContainmentTier::FullContainment`].
//! - [`SessionEscapeStatus`]: Closed classification (`Contained`,
//!   `UnverifiedProcessGroupOnly`, or `EscapeDetected`) recording whether a
//!   child's `setsid()` descendants were contained, unverified under
//!   process-group isolation, or observed escaping.
//! - [`ProcStatPgid`]: Closed Linux `/proc/<pid>/stat` process-group read
//!   outcome (`Group(u32)`, `Gone`, or `Malformed`) separating reaped processes
//!   (`pgid == -1`) from corrupt `/proc` files.
//! - [`ProcStatusZombieProbe`]: Closed Linux `/proc/<pid>/status` probe
//!   outcome (`Alive`, `WaitableZombie`, `Gone`, or `Malformed`) separating
//!   reaped processes (`Threads: 0`) from live processes, waitable zombies,
//!   and corrupt `/proc` files.
//! - [`PostExitGroupReapRetries`], [`PostExitGroupReapState`], and
//!   [`PostExitGroupReapStep`]: Bounded `NonZeroU8` retry budget (`1..=16`) and
//!   closed post-exit process-group stop confirmation state machine used when a
//!   leader exits on its own while killed descendants remain slow to exit.

#![forbid(unsafe_code)]

#[cfg(test)]
extern crate self as symbiote_adapter_cli;

mod answer_rule;
mod cgroup;
mod env_policy;
mod orphans;
mod provider;
mod routing;
mod run_limits;
mod run_verdict;
mod runner;
mod unwinding;
mod worker;
pub mod worker_log;

pub use symbiote_provider_contract::{
    ExpansionDto, MAX_PROMPT_BYTES, ModelName, ParseError, ParsedProviderOutput, PromptText,
    PromptTextError, ProviderResponseDto, ResponseSchemaProfile, parse_provider_response,
    provider_response_json_schema, provider_response_openai_strict_schema, render_job_prompt,
    render_job_prompt_for_profile,
};

pub use crate::answer_rule::AnswerRule;
pub use crate::cgroup::{
    CgroupAttachmentTiming, CgroupControlFile, CgroupLeafName, CgroupLeafNameError,
    CgroupLeafState, CgroupProcsState, CgroupV2Error, CgroupV2Fs, CgroupV2Leaf, CgroupV2Root,
    CgroupV2RootError, MAX_CGROUP_LEAF_NAME_BYTES, MAX_CGROUP_V2_ROOT_BYTES,
    is_delegated_cgroup_v2_root_ready, prepare_cgroup_leaf_with_temp_id,
};

pub use crate::env_policy::{
    BASE_ALLOWED_CHILD_ENV_EXACT, BuildCacheConfig, CA_BUNDLE_ENV_VARS, CODEX_CONFIG_ENV_VARS,
    ChildEnvPolicy, ChildEnvPolicyError, EnvVarName, EnvVarNameError, MAX_ENV_VAR_NAME_BYTES,
    MAX_OPERATIONAL_ENV_PROFILES, MAX_OPERATIONAL_ENV_VARS, MAX_SECRET_ENV_VARS,
    NETWORK_PROXY_ENV_VARS, OperationalEnvProfile, OperationalEnvVarName,
    OperationalEnvVarNameError, SecretEnvVarName, SharedBuildCacheMode, SharedBuildCacheModeError,
};
pub use crate::orphans::{
    FailedTries, LastStop, Orphan, OrphanDrainStep, OrphanPool, adopt_orphan, observe_orphans,
};
pub use crate::provider::{
    CliArg, CliCommandSpecError, CliExecutionMode, CliGatewayError, CliProviderConfig,
    CliProviderKind, ExtraCliArgs, ExtraCliArgsError, MAX_EXTRA_CLI_ARGS, OutputSchemaPath,
    build_command_spec, build_command_spec_with_output_schema, extract_cli_assistant_text,
};
pub use crate::routing::{
    CapabilityTaskRouter, CliTaskRoute, MAX_TASK_ROUTES, SyntheticOutcome, TaskRoute,
    TaskRouteError, TaskRouteKey, UnroutedJobPolicy, render_routed_job_prompt,
    render_routed_job_prompt_for_profile,
};
pub use crate::run_verdict::{RunVerdict, StoppedRun};
#[cfg(verus_keep_ghost)]
pub use crate::runner::spec_cli_bytes_nul_free;
pub use crate::runner::{
    BoxedSpawnedProcess, ChildOutputSender, ChildOutputStream, ChildStdinStream, CliTimeoutSecs,
    CommandArg, CommandArgBoundedStrPredicate, CommandArgs, CommandArgsError, CommandChar,
    CommandSpec, CommandStdin, CommandStdinError, ConfirmedTermination, ContainmentTier,
    DEFAULT_CLI_TIMEOUT_SECS, DEFAULT_LIVENESS_TIMEOUT_SECS, ExitCode, FailedProcessExit,
    FakeProcessRunner, GroupKillOutcome, GroupProbeStatus, LINUX_MAX_ARG_STRLEN, LeaderPollStatus,
    LivenessPolicy, LivenessState, LivenessTimeoutSecs, MAX_AGY_PRINT_PROMPT_BYTES,
    MAX_CLI_TIMEOUT_SECS, MAX_COMMAND_ARG_BYTES, MAX_COMMAND_ARGS, MAX_COMMAND_STDIN_BYTES,
    MAX_LIVENESS_TIMEOUT_SECS, MAX_POSIX_PID, MAX_POST_EXIT_GROUP_REAP_RETRIES,
    MAX_PROCESS_OUTPUT_BYTES, MAX_SHORT_COMMAND_ARG_BYTES, MAX_SHORT_COMMAND_ARG_PARTS,
    ManagedChildPort, NonZeroExitCode, NulFreeChar, NulFreeHere, NulFreeLeft, NulFreeRight,
    NulFreeStrPredicate, OsManagedChild, OsProcessControl, POST_EXIT_STREAM_DRAIN_GRACE_MS,
    PosixPid, PosixPidError, PostExitGroupReapRetries, PostExitGroupReapState,
    PostExitGroupReapStep, ProcStatPgid, ProcStatusZombieProbe, ProcessControlPort, ProcessError,
    ProcessExit, ProcessFailure, ProcessOutput, ProcessRunner, ProcessSpawner, ProcessStopStatus,
    ProgramName, ProgramNameError, SessionEscapeStatus, SharedProcessRunner, ShortCommandArg,
    SpawnedProcess, StaticArgStr, StaticCommandArg, StdProcessRunner, StdSpawnedProcess,
    StdinDeliveryState, TerminationProofBasis, ThreadedProcessHandle, ThreadedProcessSpawner,
    WorkingDir, ZeroExitCodeError,
};
#[cfg(unix)]
pub use crate::runner::{ProbeHelperError, probe_helper_exit_code, probe_helper_stdout};
pub use crate::unwinding::without_unwinding;
pub use crate::worker::{
    CliFailureClass, CliFailureDiagnostic, CliFailureDiagnosticError, CliFailureSummary,
    CliFailureSummaryError, CliWorkerPort, ConcurrentCliWorkerPort, MAX_FAILURE_SUMMARY_BYTES,
    MAX_STOPPING_KILL_ATTEMPTS, OrderedCliWorkerPort, OrderedConcurrentCliWorkerPort,
    SingleLineSummary, SingleLineSummaryError, UnconfirmedStop, WorkerProgressTelemetry,
};
