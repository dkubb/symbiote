//! Command-line argument structs, value parsers, and validators for `demo`,
//! `dst`, `run`, `run-plan`, `status`, and `reconcile`.

use core::str::FromStr as _;

use clap::{ArgAction, Args};
use symbiote_adapter_cli::{
    ChildEnvPolicyError, CliExecutionMode, LivenessTimeoutSecs, OperationalEnvVarName,
    SecretEnvVarName, SharedBuildCacheMode,
};
use symbiote_adapter_llm::{EndpointUrl, ModelName};
use symbiote_kernel::JobId;
use symbiote_plan::MaxTaskTries;
use symbiote_scheduler::Capacity;
#[cfg(feature = "sim")]
use symbiote_sim::SimSeed;

use crate::plan_runner::{
    GateCliConfig, GateCommandLine, GateSpecPath, GateSpecSource, MAX_GATE_COMMANDS,
};

use super::TaskTimeout;
use super::types::{
    CatalogMode, CliEnvPassthrough, CliParseError, CliProviderChoice, DEFAULT_MAX_BLOCKED_POLLS,
    DEFAULT_MAX_TICKS, DEFAULT_PLAN_MAX_TICKS, DEFAULT_POLL_INTERVAL_MS, ExecutionMode, GoalText,
    MAX_PLAN_CAPACITY, MaxBlockedPolls, MaxTicks, OutputFormat, PlanCapacity, PlanFilterMode,
    PlanPath, PollIntervalMs, ProviderChoice, ReconcileEvidence, ReconcileTarget, ResumeMode,
    SeedCount, StateDirPath,
};
#[cfg(feature = "sim")]
use super::types::{DEFAULT_DST_SEEDS, DEFAULT_SEED, DemoMode};

/// Validated options for the `demo` subcommand.
#[cfg(feature = "sim")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DemoOptions {
    /// Explicit seed passed to `symbiote_sim::run_hierarchical_splice_demo`.
    pub seed: SimSeed,
    /// Fault profile mode (`Clean` or `Chaos`).
    pub mode: DemoMode,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

#[cfg(feature = "sim")]
impl Default for DemoOptions {
    #[inline]
    fn default() -> Self {
        Self { seed: SimSeed::new(DEFAULT_SEED), mode: DemoMode::Clean, format: OutputFormat::Text }
    }
}

/// Validated options for the `dst` subcommand.
#[cfg(feature = "sim")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DstOptions {
    /// Starting seed for `symbiote_sim::run_seed_sweep`.
    pub start_seed: SimSeed,
    /// Number of consecutive seeds executed under `FaultProfile::chaos()`.
    pub seeds: SeedCount,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

#[cfg(feature = "sim")]
impl Default for DstOptions {
    #[inline]
    fn default() -> Self {
        Self {
            start_seed: SimSeed::new(DEFAULT_SEED),
            seeds: SeedCount::const_new::<DEFAULT_DST_SEEDS>(),
            format: OutputFormat::Text,
        }
    }
}

/// Validated options for the `run` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOptions {
    /// Selected `WorkerPort` provider backend.
    pub provider: ProviderChoice,
    /// Initial goal placed in the root `Context`.
    pub goal: GoalText,
    /// Optional validated model identifier forwarded to the provider adapter.
    pub model: Option<ModelName>,
    /// Optional validated `OpenResponses` endpoint base URL (`openresponses` provider only).
    pub base_url: Option<EndpointUrl>,
    /// Sandbox execution mode forwarded to local CLI providers (`agy` or `codex`).
    pub worker_mode: CliExecutionMode,
    /// Explicit provider-scoped operational and secret environment variable name opt-ins.
    pub env_passthrough: CliEnvPassthrough,
    /// Maximum `Coordinator::tick` budget before halting with a budget error.
    pub max_ticks: MaxTicks,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

/// Validated options for the `run-plan` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunPlanOptions {
    /// Path to the `dag-chart` `plan.yaml` file.
    pub plan_path: PlanPath,
    /// Selected local CLI provider backend (`agy` or `codex`).
    pub provider: CliProviderChoice,
    /// Sandbox execution mode forwarded to local CLI workers (`read-only` by default).
    pub worker_mode: CliExecutionMode,
    /// Explicit provider-scoped operational and secret environment variable name opt-ins.
    pub env_passthrough: CliEnvPassthrough,
    /// Optional validated model identifier forwarded to the CLI adapter.
    pub model: Option<ModelName>,
    /// Concurrent `Job` admission capacity selection (`Default` or explicit `1..=64`).
    pub capacity: PlanCapacity,
    /// Subgraph selection filter applied before compilation.
    pub filter: PlanFilterMode,
    /// Built-in `PatternCatalog` registered for `PatternRef` dynamic `Splice` expansion.
    pub catalog: CatalogMode,
    /// Optional durable `Session` state directory path.
    pub state_dir: Option<StateDirPath>,
    /// Fresh `Session` start or durable crash recovery.
    pub resume: ResumeMode,
    /// Live worker execution or compilation-only dry run.
    pub execution_mode: ExecutionMode,
    /// Maximum kernel-transition tick budget (`Progressed` and `ReportRefused`).
    pub max_ticks: MaxTicks,
    /// Sleep duration in milliseconds between `TickKind::Blocked` polls.
    pub poll_ms: PollIntervalMs,
    /// Maximum consecutive `TickKind::Blocked` polls before timing out.
    pub max_blocked_polls: MaxBlockedPolls,
    /// Explicit hard limit per task try. Omission inherits the saved limit on resume.
    pub task_timeout: Option<TaskTimeout>,
    /// Optional worker liveness timeout in seconds (`1..=3600`).
    pub liveness_timeout_secs: Option<LivenessTimeoutSecs>,
    /// Shared Rust build cache configuration injected into isolated worker environments.
    pub build_cache: SharedBuildCacheMode,
    /// Optional external verification gate-loop configuration (`--gate-cmd` or `--gate-spec`).
    pub gate_config: Option<GateCliConfig>,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

/// Validated options for the `status` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusOptions {
    /// Durable `Session` state directory to inspect read-only.
    pub state_dir: StateDirPath,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

/// Validated options for the `reconcile` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileOptions {
    /// Durable `Session` state directory to reconcile.
    pub state_dir: StateDirPath,
    /// Targeted `Job` or `--all` reconcilable `Job`s.
    pub target: ReconcileTarget,
    /// Explicit operator rationale authorizing retry safety evidence.
    pub evidence: ReconcileEvidence,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

#[cfg(feature = "sim")]
#[derive(Args, Debug)]
pub(super) struct ClapDemoArgs {
    /// Explicit seed for the hierarchical workflow simulation demo.
    #[arg(long, value_parser = parse_sim_seed_value)]
    pub(super) seed: Option<SimSeed>,
    /// Enable deterministic chaos fault injection.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) chaos: bool,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) json: bool,
}

#[cfg(feature = "sim")]
#[derive(Args, Debug)]
pub(super) struct ClapDstArgs {
    /// Starting seed for the multi-seed deterministic simulation sweep.
    #[arg(long = "start-seed", value_parser = parse_sim_seed_value)]
    pub(super) start_seed: Option<SimSeed>,
    /// Number of consecutive seeds to run under chaos faults (1..=100000).
    #[arg(long, value_parser = parse_seed_count_value)]
    pub(super) seeds: Option<SeedCount>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) json: bool,
}

#[derive(Args, Debug)]
pub(super) struct ClapRunArgs {
    /// Provider backend to execute (agy, codex, openresponses).
    #[arg(long, required = true, value_parser = parse_provider_choice_value)]
    pub(super) provider: ProviderChoice,
    /// Initial goal text for the workflow session.
    #[arg(long, required = true, value_parser = parse_goal_text_value)]
    pub(super) goal: GoalText,
    /// Optional model identifier forwarded to the provider.
    #[arg(long, value_parser = parse_model_name_value)]
    pub(super) model: Option<ModelName>,
    #[arg(
        long = "base-url",
        help = "Optional OpenResponses endpoint base URL (openresponses provider only).",
        value_parser = parse_endpoint_url_value
    )]
    pub(super) base_url: Option<EndpointUrl>,
    /// Sandbox execution mode for local CLI providers (read-only, workspace-write).
    #[arg(long = "worker-mode", value_parser = parse_worker_mode_value)]
    pub(super) worker_mode: Option<CliExecutionMode>,
    /// Forward an extra non-secret environment variable name to the provider process (repeatable; name only).
    #[arg(
        long = "pass-env",
        value_name = "NAME",
        action = ArgAction::Append,
        value_parser = parse_operational_env_var_name_value
    )]
    pub(super) pass_env: Vec<OperationalEnvVarName>,
    /// Forward a declared secret environment variable name strictly to the active provider process (repeatable; name only).
    #[arg(
        long = "pass-secret-env",
        value_name = "NAME",
        action = ArgAction::Append,
        value_parser = parse_secret_env_var_name_value
    )]
    pub(super) pass_secret_env: Vec<SecretEnvVarName>,
    /// Maximum execution tick budget before halting (1..=10000).
    #[arg(long = "max-ticks", value_parser = parse_max_ticks_clap)]
    pub(super) max_ticks: Option<MaxTicks>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) json: bool,
}

#[derive(Args, Debug)]
pub(super) struct ClapRunPlanArgs {
    /// Path to the plan.yaml file.
    #[arg(value_name = "plan.yaml", value_parser = parse_plan_path_value)]
    pub(super) plan_path: PlanPath,
    /// Local CLI provider backend (agy, codex).
    #[arg(long, value_parser = parse_cli_provider_choice_value)]
    pub(super) provider: Option<CliProviderChoice>,
    /// Sandbox execution mode for local CLI workers (read-only, workspace-write).
    #[arg(long = "worker-mode", value_parser = parse_worker_mode_value)]
    pub(super) worker_mode: Option<CliExecutionMode>,
    /// Forward an extra non-secret environment variable name to the provider process (repeatable; name only).
    #[arg(
        long = "pass-env",
        value_name = "NAME",
        action = ArgAction::Append,
        value_parser = parse_operational_env_var_name_value
    )]
    pub(super) pass_env: Vec<OperationalEnvVarName>,
    /// Forward a declared secret environment variable name strictly to the active provider process (repeatable; name only).
    #[arg(
        long = "pass-secret-env",
        value_name = "NAME",
        action = ArgAction::Append,
        value_parser = parse_secret_env_var_name_value
    )]
    pub(super) pass_secret_env: Vec<SecretEnvVarName>,
    /// Optional model identifier forwarded to the CLI provider.
    #[arg(long, value_parser = parse_model_name_value)]
    pub(super) model: Option<ModelName>,
    /// Concurrent job admission capacity (1..=64).
    #[arg(long, value_parser = parse_plan_capacity_clap)]
    pub(super) capacity: Option<Capacity>,
    /// Task subset filter applied before compilation (runnable, all, pending).
    #[arg(long, value_parser = parse_plan_filter_value)]
    pub(super) filter: Option<PlanFilterMode>,
    /// Built-in workflow pattern catalog for dynamic expansion (none, starter).
    #[arg(long, value_parser = parse_catalog_mode_value)]
    pub(super) catalog: Option<CatalogMode>,
    /// Durable session state directory path.
    #[arg(long = "state-dir", value_parser = parse_state_dir_value)]
    pub(super) state_dir: Option<StateDirPath>,
    /// Reopen an existing --state-dir and recover saved session state.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) resume: bool,
    /// Parse, filter, compile, and validate task bindings without spawning workers or writing files.
    #[arg(long = "dry-run", action = ArgAction::SetTrue)]
    pub(super) dry_run: bool,
    /// Maximum workflow tick budget (1..=10000).
    #[arg(long = "max-ticks", value_parser = parse_max_ticks_clap)]
    pub(super) max_ticks: Option<MaxTicks>,
    /// Sleep duration in milliseconds between waiting polls while jobs are running (1..=60000).
    #[arg(long = "poll-ms", value_parser = parse_poll_ms_clap)]
    pub(super) poll_ms: Option<PollIntervalMs>,
    /// Maximum consecutive waiting polls without progress before timing out (1..=172800).
    #[arg(long = "max-blocked-polls", value_parser = parse_max_blocked_polls_clap)]
    pub(super) max_blocked_polls: Option<MaxBlockedPolls>,
    /// Hard limit for each try and each --gate-cmd (ISO 8601, PT1S to PT1H, default PT1H).
    /// Warn once per worker try at half the limit. Gates have no soft warning.
    /// Omit on resume to use the saved limit.
    #[arg(long, value_name = "DURATION")]
    pub(super) task_timeout: Option<TaskTimeout>,
    /// Worker liveness timeout in seconds before terminating silent workers (1..=3600).
    #[arg(long = "liveness-timeout-secs", value_parser = parse_liveness_timeout_secs_clap)]
    pub(super) liveness_timeout_secs: Option<LivenessTimeoutSecs>,
    /// Shared Rust build cache mode for worker environments (disabled, sccache, target-dir:DIR).
    #[arg(long = "build-cache", value_parser = parse_build_cache_clap)]
    pub(super) build_cache: Option<SharedBuildCacheMode>,
    /// External verification gate command executed by Symbiote after a task done claim (repeatable; outside worker directories).
    #[arg(
        long = "gate-cmd",
        value_name = "CMD",
        action = ArgAction::Append,
        value_parser = parse_gate_cmd_clap
    )]
    pub(super) gate_cmd: Vec<GateCommandLine>,
    /// Path to an external verification gate JSON manifest file located outside worker directories.
    #[arg(long = "gate-spec", value_name = "FILE", value_parser = parse_gate_spec_clap)]
    pub(super) gate_spec: Option<GateSpecPath>,
    /// Maximum bounded work-gate attempts per task when external gates are configured (1..=8, default 3).
    #[arg(long = "max-task-tries", value_parser = parse_max_task_tries_clap)]
    pub(super) max_task_tries: Option<MaxTaskTries>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) json: bool,
}

#[derive(Args, Debug)]
pub(super) struct ClapStatusArgs {
    /// Durable session state directory to inspect read-only.
    #[arg(value_name = "state-dir", value_parser = parse_state_dir_value)]
    pub(super) state_dir: StateDirPath,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) json: bool,
}

#[derive(Args, Debug)]
pub(super) struct ClapReconcileArgs {
    /// Durable session state directory to reconcile.
    #[arg(long = "state-dir", required = true, value_parser = parse_state_dir_value)]
    pub(super) state_dir: StateDirPath,
    /// Reconcile one specific job ID (positive integer).
    #[arg(long, value_parser = parse_job_id_value)]
    pub(super) job: Option<JobId>,
    /// Reconcile every in-doubt or orphaned active job in ascending job ID order.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) all: bool,
    /// Explicit operator rationale confirming external worker non-ownership.
    #[arg(long, required = true, value_parser = parse_reconcile_evidence_value)]
    pub(super) evidence: ReconcileEvidence,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) json: bool,
}

#[cfg(feature = "sim")]
fn parse_sim_seed_value(raw: &str) -> Result<SimSeed, String> {
    raw.parse::<u64>().map(SimSeed::new).map_err(|err| err.to_string())
}

pub(super) fn parse_seed_count_value(raw: &str) -> Result<SeedCount, String> {
    SeedCount::from_str(raw).map_err(|err| err.to_string())
}

fn parse_provider_choice_value(raw: &str) -> Result<ProviderChoice, String> {
    ProviderChoice::parse(raw).map_err(|_| "expected one of: agy, codex, openresponses".to_owned())
}

fn parse_cli_provider_choice_value(raw: &str) -> Result<CliProviderChoice, String> {
    CliProviderChoice::parse(raw).map_err(|_| "expected one of: agy, codex".to_owned())
}

fn parse_worker_mode_value(raw: &str) -> Result<CliExecutionMode, String> {
    CliExecutionMode::parse(raw)
        .map_err(|_| "expected one of: read-only, workspace-write".to_owned())
}

fn parse_operational_env_var_name_value(raw: &str) -> Result<OperationalEnvVarName, String> {
    if raw.contains('=') {
        return Err("environment variable name only; do not pass inline NAME=VALUE".to_owned());
    }
    OperationalEnvVarName::try_new(raw).map_err(|err| err.to_string())
}

fn parse_secret_env_var_name_value(raw: &str) -> Result<SecretEnvVarName, String> {
    if raw.contains('=') {
        return Err("environment variable name only; do not pass inline NAME=VALUE".to_owned());
    }
    SecretEnvVarName::try_new(raw).map_err(|err| err.to_string())
}

fn parse_goal_text_value(raw: &str) -> Result<GoalText, String> {
    GoalText::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_model_name_value(raw: &str) -> Result<ModelName, String> {
    ModelName::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_endpoint_url_value(raw: &str) -> Result<EndpointUrl, String> {
    EndpointUrl::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

pub(super) fn parse_plan_path_value(raw: &str) -> Result<PlanPath, String> {
    PlanPath::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_state_dir_value(raw: &str) -> Result<StateDirPath, String> {
    StateDirPath::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_plan_filter_value(raw: &str) -> Result<PlanFilterMode, String> {
    PlanFilterMode::parse(raw).map_err(|_| "expected one of: runnable, all, pending".to_owned())
}

fn parse_catalog_mode_value(raw: &str) -> Result<CatalogMode, String> {
    CatalogMode::parse(raw).map_err(|_| "expected one of: none, starter".to_owned())
}

fn parse_plan_capacity_clap(raw: &str) -> Result<Capacity, String> {
    let parsed = raw.parse::<u16>().map_err(|err| err.to_string())?;
    let cap = Capacity::try_from_u16(parsed)
        .ok_or_else(|| format!("expected integer in 1..={MAX_PLAN_CAPACITY}"))?;
    if cap.as_u16() > MAX_PLAN_CAPACITY {
        return Err(format!("expected integer in 1..={MAX_PLAN_CAPACITY}"));
    }
    Ok(cap)
}

fn parse_max_ticks_clap(raw: &str) -> Result<MaxTicks, String> {
    MaxTicks::from_str(raw).map_err(|err| err.to_string())
}

pub(super) fn parse_poll_ms_clap(raw: &str) -> Result<PollIntervalMs, String> {
    PollIntervalMs::from_str(raw).map_err(|err| err.to_string())
}

fn parse_max_blocked_polls_clap(raw: &str) -> Result<MaxBlockedPolls, String> {
    MaxBlockedPolls::from_str(raw).map_err(|err| err.to_string())
}

fn parse_liveness_timeout_secs_clap(raw: &str) -> Result<LivenessTimeoutSecs, String> {
    LivenessTimeoutSecs::from_str(raw).map_err(|err| err.to_string())
}

fn parse_build_cache_clap(raw: &str) -> Result<SharedBuildCacheMode, String> {
    SharedBuildCacheMode::from_str(raw).map_err(|err| err.to_string())
}

fn parse_gate_cmd_clap(raw: &str) -> Result<GateCommandLine, String> {
    GateCommandLine::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_gate_spec_clap(raw: &str) -> Result<GateSpecPath, String> {
    GateSpecPath::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_max_task_tries_clap(raw: &str) -> Result<MaxTaskTries, String> {
    MaxTaskTries::from_str(raw).map_err(|err| err.to_string())
}

fn parse_job_id_value(raw: &str) -> Result<JobId, String> {
    JobId::from_str(raw).map_err(|err| err.to_string())
}

fn parse_reconcile_evidence_value(raw: &str) -> Result<ReconcileEvidence, String> {
    ReconcileEvidence::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn build_env_passthrough(
    pass_env: Vec<OperationalEnvVarName>,
    pass_secret_env: Vec<SecretEnvVarName>,
) -> Result<CliEnvPassthrough, CliParseError> {
    CliEnvPassthrough::try_new(pass_env, pass_secret_env).map_err(|err| {
        let flag = if matches!(err, ChildEnvPolicyError::TooManySecretVars { .. }) {
            "--pass-secret-env"
        } else {
            "--pass-env"
        };
        CliParseError::InvalidFlagValue {
            flag,
            value: "<redacted>".to_owned(),
            detail: err.to_string(),
        }
    })
}

pub(super) fn build_run_options(args: ClapRunArgs) -> Result<RunOptions, CliParseError> {
    if args.base_url.is_some() && args.provider != ProviderChoice::OpenResponses {
        return Err(CliParseError::UnsupportedFlagForProvider {
            flag: "--base-url",
            provider: args.provider,
        });
    }
    if args.worker_mode.is_some() && args.provider == ProviderChoice::OpenResponses {
        return Err(CliParseError::UnsupportedFlagForProvider {
            flag: "--worker-mode",
            provider: args.provider,
        });
    }
    if !args.pass_env.is_empty() && args.provider == ProviderChoice::OpenResponses {
        return Err(CliParseError::UnsupportedFlagForProvider {
            flag: "--pass-env",
            provider: args.provider,
        });
    }
    if !args.pass_secret_env.is_empty() && args.provider == ProviderChoice::OpenResponses {
        return Err(CliParseError::UnsupportedFlagForProvider {
            flag: "--pass-secret-env",
            provider: args.provider,
        });
    }
    let env_passthrough = build_env_passthrough(args.pass_env, args.pass_secret_env)?;
    Ok(RunOptions {
        provider: args.provider,
        goal: args.goal,
        model: args.model,
        base_url: args.base_url,
        worker_mode: args.worker_mode.unwrap_or(CliExecutionMode::ReadOnly),
        env_passthrough,
        max_ticks: args.max_ticks.unwrap_or(MaxTicks::const_new::<DEFAULT_MAX_TICKS>()),
        format: if args.json { OutputFormat::Json } else { OutputFormat::Text },
    })
}

pub(super) fn build_run_plan_options(
    args: ClapRunPlanArgs,
) -> Result<RunPlanOptions, CliParseError> {
    let resume = if args.resume { ResumeMode::Resume } else { ResumeMode::Fresh };
    let execution_mode = if args.dry_run { ExecutionMode::DryRun } else { ExecutionMode::Execute };
    let worker_mode = args.worker_mode.unwrap_or(CliExecutionMode::ReadOnly);
    let catalog = args.catalog.unwrap_or(CatalogMode::None);
    if resume == ResumeMode::Resume && execution_mode == ExecutionMode::DryRun {
        return Err(CliParseError::ConflictingFlags { first: "--resume", second: "--dry-run" });
    }
    if execution_mode == ExecutionMode::DryRun && args.state_dir.is_some() {
        return Err(CliParseError::ConflictingFlags { first: "--dry-run", second: "--state-dir" });
    }
    if catalog == CatalogMode::Starter && worker_mode == CliExecutionMode::WorkspaceWrite {
        return Err(CliParseError::ConflictingFlags {
            first: "--catalog",
            second: "--worker-mode",
        });
    }
    if resume == ResumeMode::Resume && args.state_dir.is_none() {
        return Err(CliParseError::MissingRequiredFlag("--state-dir"));
    }
    let gate_config = match (args.gate_cmd.is_empty(), args.gate_spec) {
        (false, Some(_)) => {
            return Err(CliParseError::ConflictingFlags {
                first: "--gate-cmd",
                second: "--gate-spec",
            });
        }
        (true, None) => {
            if args.max_task_tries.is_some() {
                return Err(CliParseError::MissingRequiredFlag("--gate-cmd or --gate-spec"));
            }
            None
        }
        (false, None) => {
            if args.gate_cmd.len() > MAX_GATE_COMMANDS {
                return Err(CliParseError::InvalidFlagValue {
                    flag: "--gate-cmd",
                    value: args.gate_cmd.len().to_string(),
                    detail: format!("gate command count exceeds maximum {MAX_GATE_COMMANDS}"),
                });
            }
            Some(GateCliConfig {
                source: GateSpecSource::Commands(args.gate_cmd),
                max_tries: args.max_task_tries.unwrap_or(MaxTaskTries::DEFAULT),
            })
        }
        (true, Some(spec_path)) => Some(GateCliConfig {
            source: GateSpecSource::ManifestFile(spec_path),
            max_tries: args.max_task_tries.unwrap_or(MaxTaskTries::DEFAULT),
        }),
    };
    let env_passthrough = build_env_passthrough(args.pass_env, args.pass_secret_env)?;
    Ok(RunPlanOptions {
        plan_path: args.plan_path,
        provider: args.provider.unwrap_or(CliProviderChoice::Agy),
        worker_mode,
        env_passthrough,
        model: args.model,
        capacity: args.capacity.map_or(PlanCapacity::Default, PlanCapacity::Explicit),
        filter: args.filter.unwrap_or(PlanFilterMode::Runnable),
        catalog,
        state_dir: args.state_dir,
        resume,
        execution_mode,
        max_ticks: args.max_ticks.unwrap_or(MaxTicks::const_new::<DEFAULT_PLAN_MAX_TICKS>()),
        poll_ms: args.poll_ms.unwrap_or(PollIntervalMs::const_new::<DEFAULT_POLL_INTERVAL_MS>()),
        max_blocked_polls: args
            .max_blocked_polls
            .unwrap_or(MaxBlockedPolls::const_new::<DEFAULT_MAX_BLOCKED_POLLS>()),
        task_timeout: args.task_timeout,
        liveness_timeout_secs: args.liveness_timeout_secs,
        build_cache: args.build_cache.unwrap_or(SharedBuildCacheMode::Disabled),
        gate_config,
        format: if args.json { OutputFormat::Json } else { OutputFormat::Text },
    })
}

pub(super) fn build_reconcile_options(
    args: ClapReconcileArgs,
) -> Result<ReconcileOptions, CliParseError> {
    let target = match (args.job, args.all) {
        (Some(job_id), false) => ReconcileTarget::Job(job_id),
        (None, true) => ReconcileTarget::All,
        (None, false) => return Err(CliParseError::MissingRequiredFlag("--job or --all")),
        (Some(_), true) => {
            return Err(CliParseError::ConflictingFlags { first: "--job", second: "--all" });
        }
    };
    Ok(ReconcileOptions {
        state_dir: args.state_dir,
        target,
        evidence: args.evidence,
        format: if args.json { OutputFormat::Json } else { OutputFormat::Text },
    })
}
