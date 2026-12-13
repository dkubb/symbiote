//! Fail-closed command-line argument model and parser for `symbiote`.
//!
//! Uses `verin` closed sets and bounded domains so invalid subcommands,
//! unsupported provider values, out-of-range counts, empty goals, and secret
//! CLI flags fail closed before composition starts.

use core::error::Error as _;
use core::fmt;
use std::ffi::{OsStr, OsString};

use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{ArgAction, Args, Parser, Subcommand};
use symbiote_adapter_cli::{CliExecutionMode, CliProviderKind};
use symbiote_adapter_llm::{EndpointUrl, ModelName};
use symbiote_kernel::JobId;
use symbiote_plan::PlanFilter;
use symbiote_scheduler::Capacity;
use symbiote_sim::SimSeed;

/// Default initial seed for the `demo` and `dst` subcommands (`1`).
pub const DEFAULT_SEED: u64 = 1;

/// Default seed count for the `dst` chaos sweep (`25`).
pub const DEFAULT_DST_SEEDS: u64 = 25;

/// Default maximum `Coordinator::tick` budget for `run` (`128`).
pub const DEFAULT_MAX_TICKS: usize = 128;

/// Maximum permitted `Coordinator::tick` budget for a live `Session` (`10_000`).
pub const MAX_SESSION_TICKS: usize = 10_000;

/// Default concurrent `Job` admission capacity for `run-plan` (`2`).
pub const DEFAULT_PLAN_CAPACITY: usize = 2;

/// Maximum permitted concurrent `Job` admission capacity for `run-plan` (`64`).
pub const MAX_PLAN_CAPACITY: usize = 64;

/// Default maximum kernel-transition tick budget for `run-plan` (`4_096`).
pub const DEFAULT_PLAN_MAX_TICKS: usize = 4_096;

/// Default poll interval in milliseconds between `TickKind::Blocked` ticks (`50`).
pub const DEFAULT_POLL_INTERVAL_MS: u64 = 50;

/// Default consecutive `TickKind::Blocked` poll budget for `run-plan`
/// (`72_000`: 60 minutes at [`DEFAULT_POLL_INTERVAL_MS`] = `50` ms).
pub const DEFAULT_MAX_BLOCKED_POLLS: usize = 72_000;

/// Maximum permitted consecutive `TickKind::Blocked` poll budget (`172_800`).
pub const MAX_BLOCKED_POLLS: usize = 172_800;

/// Closed set of supported `symbiote` CLI subcommands.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AppCommand {
    /// Execute the hierarchical `WorkflowNet` dynamic `Splice` simulation demo.
    #[verin(wire = "demo")]
    Demo,
    /// Execute a multi-seed chaos Deterministic Simulation Testing sweep.
    #[verin(wire = "dst")]
    Dst,
    /// Emit the structured provider response JSON Schema.
    #[verin(wire = "schema")]
    Schema,
    /// Execute a live provider `Session` wired through `Coordinator`.
    #[verin(wire = "run")]
    Run,
    /// Compile and execute a `dag-chart` `plan.yaml` through concurrent CLI workers.
    #[verin(wire = "run-plan")]
    RunPlan,
    /// Inspect a durable `Session` state directory read-only.
    #[verin(wire = "status")]
    Status,
    /// Reconcile stranded `InDoubt` `Job`s with explicit operator retry evidence.
    #[verin(wire = "reconcile")]
    Reconcile,
}

/// Closed set of supported provider backends for the `run` subcommand.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProviderChoice {
    /// Local Antigravity CLI (`agy`) via `CliWorkerPort`.
    #[verin(wire = "agy")]
    Agy,
    /// Local Codex CLI (`codex`) via `CliWorkerPort`.
    #[verin(wire = "codex")]
    Codex,
    /// `OpenResponses` HTTP endpoint via `OpenResponsesWorkerPort`.
    #[verin(wire = "openresponses")]
    OpenResponses,
}

/// Closed set of local CLI provider backends supported by `run-plan`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CliProviderChoice {
    /// Local Antigravity CLI (`agy`) via `ConcurrentCliWorkerPort`.
    #[verin(wire = "agy")]
    Agy,
    /// Local Codex CLI (`codex`) via `ConcurrentCliWorkerPort`.
    #[verin(wire = "codex")]
    Codex,
}

impl CliProviderChoice {
    /// Map this CLI provider selection into [`CliProviderKind`].
    #[inline]
    #[must_use]
    pub const fn to_cli_provider_kind(self) -> CliProviderKind {
        match self {
            Self::Agy => CliProviderKind::Agy,
            Self::Codex => CliProviderKind::Codex,
        }
    }

    /// Map this CLI provider selection into [`ProviderChoice`].
    #[inline]
    #[must_use]
    pub const fn to_provider_choice(self) -> ProviderChoice {
        match self {
            Self::Agy => ProviderChoice::Agy,
            Self::Codex => ProviderChoice::Codex,
        }
    }
}

/// Validated non-empty path to a `dag-chart` `plan.yaml` file (`1..=4096` printable bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=4096), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PlanPath(String);

/// Validated non-empty path to a durable `Session` state directory (`1..=4096` printable bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=4096), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StateDirPath(String);

/// Closed set selecting which `PlanTask` subset `run-plan` compiles.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PlanFilterMode {
    /// Include `Active` and `Pending` tasks whose external prerequisites are `Completed`.
    #[verin(wire = "runnable")]
    Runnable,
    /// Include every `PlanTask` in the `TaskGraph` regardless of status.
    #[verin(wire = "all")]
    All,
    /// Include `Pending` tasks whose external prerequisites are `Completed`.
    #[verin(wire = "pending")]
    Pending,
}

impl PlanFilterMode {
    /// Convert this CLI filter mode 1:1 into [`PlanFilter`].
    #[inline]
    #[must_use]
    pub const fn to_plan_filter(self) -> PlanFilter {
        match self {
            Self::Runnable => PlanFilter::Runnable,
            Self::All => PlanFilter::All,
            Self::Pending => PlanFilter::PendingOnly,
        }
    }
}

/// Closed set choosing between a fresh `Session` start and crash recovery.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResumeMode {
    /// Initialize a fresh `Session` from the compiled `WorkflowNet`.
    #[verin(wire = "fresh")]
    Fresh,
    /// Reopen an existing `--state-dir` and recover via `Coordinator::recover_with_context_sink`.
    #[verin(wire = "resume")]
    Resume,
}

/// Closed set selecting which `PatternCatalog` `run-plan` registers for dynamic `Splice` expansion.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CatalogMode {
    /// Register an empty `PatternCatalog` (default; no built-in `PatternRef` expansions).
    #[default]
    #[verin(wire = "none")]
    None,
    /// Register the built-in starter `PatternCatalog` (`remediation`, `fan-out-implement`).
    #[verin(wire = "starter")]
    Starter,
}

/// Closed set choosing between live worker execution and dry-run plan compilation.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ExecutionMode {
    /// Execute compiled `PlanTask` `Transition`s through `ConcurrentCliWorkerPort`.
    #[verin(wire = "execute")]
    Execute,
    /// Parse, filter, compile, and validate task bindings without spawning workers or writing files.
    #[verin(wire = "dry-run")]
    DryRun,
}

/// Bounded sleep duration in milliseconds between `TickKind::Blocked` polls (`1..=60_000`).
#[verin::domain(1..=60_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PollIntervalMs(u64);

/// Bounded consecutive `TickKind::Blocked` poll budget before timing out (`1..=172_800`).
#[verin::domain(1..=172_800)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MaxBlockedPolls(usize);

/// Bounded rendered CLI help or version banner text (`1..=16_384` UTF-8 bytes).
#[verin::domain(bytes(1..=16_384))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CliInfoText(String);

/// Validated non-empty operator rationale supplied to `reconcile --evidence` (`1..=1024` printable bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=1024), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReconcileEvidence(String);

/// Explicit reconciliation target selection (`--job <ID>` or `--all`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReconcileTarget {
    /// Reconcile one explicitly named `JobId`.
    Job(JobId),
    /// Reconcile every `InDoubt` or orphaned active `Job` in ascending `JobId` order.
    All,
}

/// Bounded count of consecutive seeds executed by `dst` (`1..=100_000`).
#[verin::domain(1..=100_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SeedCount(u64);

/// Bounded maximum `Coordinator::tick` limit for a live `Session` (`1..=10_000`).
#[verin::domain(1..=10_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MaxTicks(usize);

/// Validated non-empty goal text supplied to `run --goal` (`1..=4096` UTF-8 bytes after trim).
#[verin::domain(normalize(trim_ascii), bytes(1..=4096))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GoalText(String);

/// Closed set selecting human-readable text or structured JSON CLI output.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OutputFormat {
    /// Human-readable plain text summary output.
    #[verin(wire = "text")]
    Text,
    /// Pretty-printed structured JSON output.
    #[verin(wire = "json")]
    Json,
}

/// Closed set selecting clean or chaos fault injection for `demo`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DemoMode {
    /// Execute with zero injected faults (`FaultProfile::clean()`).
    #[verin(wire = "clean")]
    Clean,
    /// Execute with deterministic chaos fault injection (`FaultProfile::chaos()`).
    #[verin(wire = "chaos")]
    Chaos,
}

/// Validated options for the `demo` subcommand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DemoOptions {
    /// Explicit seed passed to `symbiote_sim::run_hierarchical_splice_demo`.
    pub seed: SimSeed,
    /// Fault profile mode (`Clean` or `Chaos`).
    pub mode: DemoMode,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

impl Default for DemoOptions {
    #[inline]
    fn default() -> Self {
        Self { seed: SimSeed::new(DEFAULT_SEED), mode: DemoMode::Clean, format: OutputFormat::Text }
    }
}

/// Validated options for the `dst` subcommand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DstOptions {
    /// Starting seed for `symbiote_sim::run_seed_sweep`.
    pub start_seed: SimSeed,
    /// Number of consecutive seeds executed under `FaultProfile::chaos()`.
    pub seeds: SeedCount,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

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
    /// Optional validated model identifier forwarded to the CLI adapter.
    pub model: Option<ModelName>,
    /// Concurrent `Job` admission capacity (`1..=64`).
    pub capacity: Capacity,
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

/// Fully parsed, validated CLI invocation ready for dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    /// Emit rendered CLI help text and exit with status `0`.
    Help(CliInfoText),
    /// Emit rendered CLI version text and exit with status `0`.
    Version(CliInfoText),
    /// Execute the hierarchical `WorkflowNet` dynamic `Splice` demo.
    Demo(DemoOptions),
    /// Execute a multi-seed chaos Deterministic Simulation Testing sweep.
    Dst(DstOptions),
    /// Emit the structured provider response JSON Schema.
    Schema,
    /// Execute a live provider `Session`.
    Run(RunOptions),
    /// Compile and execute a `dag-chart` `plan.yaml` through concurrent CLI workers.
    RunPlan(RunPlanOptions),
    /// Inspect a durable `Session` state directory read-only.
    Status(StatusOptions),
    /// Reconcile stranded `InDoubt` `Job`s with explicit operator retry evidence.
    Reconcile(ReconcileOptions),
}

/// Typed fail-closed error returned when CLI arguments violate grammar or bounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliParseError {
    /// No subcommand argument was supplied.
    MissingSubcommand,
    /// Leading subcommand argument is outside [`AppCommand`].
    UnknownSubcommand(String),
    /// A required positional argument was omitted.
    MissingPositionalArgument(&'static str),
    /// A subcommand received an unexpected argument or extra token.
    UnexpectedArgument(String),
    /// A subcommand received an unrecognized flag.
    UnknownFlag(String),
    /// A single-value or non-repeatable flag was supplied more than once.
    DuplicateFlag(&'static str),
    /// Caller attempted to pass a secret credential through a CLI flag.
    ///
    /// Carries only the canonical static flag name so inline `=<secret>` values
    /// are unrepresentable in `Debug`, `Display`, and `stderr` diagnostics.
    SecretFlagForbidden(&'static str),
    /// A CLI argument contained invalid UTF-8 bytes.
    InvalidUtf8Argument,
    /// A value-taking flag lacked its following value argument.
    MissingFlagValue(&'static str),
    /// A flag value failed parsing or domain validation.
    InvalidFlagValue {
        /// Flag name whose value failed validation.
        flag: &'static str,
        /// Rejected raw value string.
        value: String,
        /// Human-readable validation reason.
        detail: String,
    },
    /// A required flag was omitted from the invocation.
    MissingRequiredFlag(&'static str),
    /// Two mutually incompatible flags were supplied together.
    ConflictingFlags {
        /// First conflicting flag name.
        first: &'static str,
        /// Second conflicting flag name.
        second: &'static str,
    },
    /// A flag is invalid for the selected [`ProviderChoice`].
    UnsupportedFlagForProvider {
        /// Unsupported flag name.
        flag: &'static str,
        /// Selected provider backend.
        provider: ProviderChoice,
    },
}

impl fmt::Display for CliParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSubcommand => {
                write!(f, "missing subcommand\n\n{}", usage_text())
            }
            Self::UnknownSubcommand(raw) => {
                write!(f, "unknown subcommand `{raw}`\n\n{}", usage_text())
            }
            Self::MissingPositionalArgument(arg) => {
                write!(f, "missing required argument `{arg}`")
            }
            Self::UnexpectedArgument(arg) => {
                write!(f, "unexpected argument `{arg}`")
            }
            Self::UnknownFlag(flag) => write!(f, "unknown flag `{flag}`"),
            Self::DuplicateFlag(flag) => {
                write!(f, "flag `{flag}` cannot be specified more than once")
            }
            Self::SecretFlagForbidden(flag) => write!(
                f,
                "secret flag `{flag}` is forbidden; pass credentials via OPENRESPONSES_API_KEY or OPENAI_API_KEY"
            ),
            Self::InvalidUtf8Argument => write!(f, "CLI argument contains invalid UTF-8"),
            Self::MissingFlagValue(flag) => write!(f, "missing value for `{flag}`"),
            Self::InvalidFlagValue { flag, value, detail } => {
                write!(f, "invalid value `{value}` for `{flag}`: {detail}")
            }
            Self::MissingRequiredFlag(flag) => write!(f, "missing required flag `{flag}`"),
            Self::ConflictingFlags { first, second } => {
                write!(f, "flags `{first}` and `{second}` cannot be combined")
            }
            Self::UnsupportedFlagForProvider { flag, provider } => {
                write!(f, "flag `{flag}` is not supported for provider `{}`", provider.as_str())
            }
        }
    }
}

impl core::error::Error for CliParseError {}

/// Return concise CLI usage text listing all [`AppCommand`] subcommands and flags.
#[inline]
#[must_use]
pub const fn usage_text() -> &'static str {
    concat!(
        "Usage: sym <command> [options]\n",
        "Commands:\n",
        "  demo     [--seed <u64>] [--chaos] [--json]\n",
        "  dst      [--start-seed <u64>] [--seeds <1..=100000>] [--json]\n",
        "  schema\n",
        "  run      --provider <agy|codex|openresponses> --goal <TEXT> [--model <NAME>] [--base-url <URL>] [--worker-mode <read-only|workspace-write>] [--max-ticks <1..=10000>] [--json]\n",
        "  run-plan <plan.yaml> [--provider <agy|codex>] [--worker-mode <read-only|workspace-write>] [--model <NAME>] [--capacity <1..=64>] [--filter <runnable|all|pending>] [--catalog <none|starter>] [--state-dir <DIR>] [--resume] [--dry-run] [--max-ticks <1..=10000>] [--poll-ms <1..=60000>] [--max-blocked-polls <1..=172800>] [--json]\n",
        "  status    <state-dir> [--json]\n",
        "  reconcile --state-dir <DIR> (--job <ID> | --all) --evidence <REASON> [--json]",
    )
}

#[derive(Parser, Debug)]
#[command(
    name = "sym",
    version = env!("CARGO_PKG_VERSION"),
    about = "Symbiote Petri-net agentic workflow harness",
    subcommand_required = true,
    arg_required_else_help = false
)]
struct ClapCli {
    #[command(subcommand)]
    command: ClapCommand,
}

#[derive(Subcommand, Debug)]
enum ClapCommand {
    /// Execute the hierarchical `WorkflowNet` dynamic `Splice` simulation demo.
    Demo(ClapDemoArgs),
    /// Execute a multi-seed chaos Deterministic Simulation Testing sweep.
    Dst(ClapDstArgs),
    /// Emit the structured provider response JSON Schema.
    Schema,
    /// Execute a live provider `Session` wired through `Coordinator`.
    Run(ClapRunArgs),
    /// Compile and execute a `dag-chart` `plan.yaml` through concurrent CLI workers.
    #[command(name = "run-plan")]
    RunPlan(ClapRunPlanArgs),
    /// Inspect a durable `Session` state directory read-only.
    Status(ClapStatusArgs),
    /// Reconcile stranded `InDoubt` `Job`s with explicit operator retry evidence.
    Reconcile(ClapReconcileArgs),
}

#[derive(Args, Debug)]
struct ClapDemoArgs {
    /// Explicit seed passed to `symbiote_sim::run_hierarchical_splice_demo`.
    #[arg(long, value_parser = parse_sim_seed_value)]
    seed: Option<SimSeed>,
    /// Enable deterministic chaos fault injection.
    #[arg(long, action = ArgAction::SetTrue)]
    chaos: bool,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

#[derive(Args, Debug)]
struct ClapDstArgs {
    /// Starting seed for `symbiote_sim::run_seed_sweep`.
    #[arg(long = "start-seed", value_parser = parse_sim_seed_value)]
    start_seed: Option<SimSeed>,
    /// Number of consecutive seeds executed under `FaultProfile::chaos` (`1..=100000`).
    #[arg(long, value_parser = parse_seed_count_value)]
    seeds: Option<SeedCount>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

#[derive(Args, Debug)]
struct ClapRunArgs {
    /// Selected `WorkerPort` provider backend (`agy`, `codex`, `openresponses`).
    #[arg(long, required = true, value_parser = parse_provider_choice_value)]
    provider: ProviderChoice,
    /// Initial goal placed in the root `Context`.
    #[arg(long, required = true, value_parser = parse_goal_text_value)]
    goal: GoalText,
    /// Optional model identifier forwarded to the provider adapter.
    #[arg(long, value_parser = parse_model_name_value)]
    model: Option<ModelName>,
    /// Optional `OpenResponses` endpoint base URL (`openresponses` provider only).
    #[arg(long = "base-url", value_parser = parse_endpoint_url_value)]
    base_url: Option<EndpointUrl>,
    /// Sandbox execution mode forwarded to local CLI providers (`read-only`, `workspace-write`).
    #[arg(long = "worker-mode", value_parser = parse_worker_mode_value)]
    worker_mode: Option<CliExecutionMode>,
    /// Maximum `Coordinator::tick` budget before halting (`1..=10000`).
    #[arg(long = "max-ticks", value_parser = parse_max_ticks_clap)]
    max_ticks: Option<MaxTicks>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

#[derive(Args, Debug)]
struct ClapRunPlanArgs {
    /// Path to the `dag-chart` `plan.yaml` file.
    #[arg(value_name = "plan.yaml", value_parser = parse_plan_path_value)]
    plan_path: PlanPath,
    /// Selected local CLI provider backend (`agy`, `codex`).
    #[arg(long, value_parser = parse_cli_provider_choice_value)]
    provider: Option<CliProviderChoice>,
    /// Sandbox execution mode forwarded to local CLI workers (`read-only`, `workspace-write`).
    #[arg(long = "worker-mode", value_parser = parse_worker_mode_value)]
    worker_mode: Option<CliExecutionMode>,
    /// Optional model identifier forwarded to the CLI adapter.
    #[arg(long, value_parser = parse_model_name_value)]
    model: Option<ModelName>,
    /// Concurrent `Job` admission capacity (`1..=64`).
    #[arg(long, value_parser = parse_plan_capacity_clap)]
    capacity: Option<Capacity>,
    /// Subgraph selection filter applied before compilation (`runnable`, `all`, `pending`).
    #[arg(long, value_parser = parse_plan_filter_value)]
    filter: Option<PlanFilterMode>,
    /// Built-in `PatternCatalog` registered for `PatternRef` dynamic `Splice` expansion (`none`, `starter`).
    #[arg(long, value_parser = parse_catalog_mode_value)]
    catalog: Option<CatalogMode>,
    /// Durable `Session` state directory path.
    #[arg(long = "state-dir", value_parser = parse_state_dir_value)]
    state_dir: Option<StateDirPath>,
    /// Reopen an existing `--state-dir` and recover via `Coordinator::recover_with_context_sink`.
    #[arg(long, action = ArgAction::SetTrue)]
    resume: bool,
    /// Parse, filter, compile, and validate task bindings without spawning workers or writing files.
    #[arg(long = "dry-run", action = ArgAction::SetTrue)]
    dry_run: bool,
    /// Maximum kernel-transition tick budget (`1..=10000`).
    #[arg(long = "max-ticks", value_parser = parse_max_ticks_clap)]
    max_ticks: Option<MaxTicks>,
    /// Sleep duration in milliseconds between `TickKind::Blocked` polls (`1..=60000`).
    #[arg(long = "poll-ms", value_parser = parse_poll_ms_clap)]
    poll_ms: Option<PollIntervalMs>,
    /// Maximum consecutive `TickKind::Blocked` polls before timing out (`1..=172800`).
    #[arg(long = "max-blocked-polls", value_parser = parse_max_blocked_polls_clap)]
    max_blocked_polls: Option<MaxBlockedPolls>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

#[derive(Args, Debug)]
struct ClapStatusArgs {
    /// Durable `Session` state directory to inspect read-only.
    #[arg(value_name = "state-dir", value_parser = parse_state_dir_value)]
    state_dir: StateDirPath,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

#[derive(Args, Debug)]
struct ClapReconcileArgs {
    /// Durable `Session` state directory to reconcile.
    #[arg(long = "state-dir", required = true, value_parser = parse_state_dir_value)]
    state_dir: StateDirPath,
    /// Reconcile one specific `JobId` (`1..=u64::MAX`).
    #[arg(long, value_parser = parse_job_id_value)]
    job: Option<JobId>,
    /// Reconcile every `InDoubt` or orphaned active `Job` in ascending `JobId` order.
    #[arg(long, action = ArgAction::SetTrue)]
    all: bool,
    /// Explicit operator rationale confirming external worker non-ownership.
    #[arg(long, required = true, value_parser = parse_reconcile_evidence_value)]
    evidence: ReconcileEvidence,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

fn parse_sim_seed_value(raw: &str) -> Result<SimSeed, String> {
    raw.parse::<u64>().map(SimSeed::new).map_err(|err| err.to_string())
}

fn parse_seed_count_value(raw: &str) -> Result<SeedCount, String> {
    let parsed = raw.parse::<u64>().map_err(|err| err.to_string())?;
    SeedCount::try_new(parsed).map_err(|err| err.to_string())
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

fn parse_goal_text_value(raw: &str) -> Result<GoalText, String> {
    GoalText::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_model_name_value(raw: &str) -> Result<ModelName, String> {
    ModelName::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_endpoint_url_value(raw: &str) -> Result<EndpointUrl, String> {
    EndpointUrl::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_plan_path_value(raw: &str) -> Result<PlanPath, String> {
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
    let parsed = raw.parse::<usize>().map_err(|err| err.to_string())?;
    if parsed == 0 || parsed > MAX_PLAN_CAPACITY {
        return Err(format!("expected integer in 1..={MAX_PLAN_CAPACITY}"));
    }
    Capacity::try_new(parsed).map_err(|err| err.to_string())
}

fn parse_max_ticks_clap(raw: &str) -> Result<MaxTicks, String> {
    let parsed = raw.parse::<usize>().map_err(|err| err.to_string())?;
    MaxTicks::try_new(parsed).map_err(|err| err.to_string())
}

fn parse_poll_ms_clap(raw: &str) -> Result<PollIntervalMs, String> {
    let parsed = raw.parse::<u64>().map_err(|err| err.to_string())?;
    PollIntervalMs::try_new(parsed).map_err(|err| err.to_string())
}

fn parse_max_blocked_polls_clap(raw: &str) -> Result<MaxBlockedPolls, String> {
    let parsed = raw.parse::<usize>().map_err(|err| err.to_string())?;
    MaxBlockedPolls::try_new(parsed).map_err(|err| err.to_string())
}

fn parse_job_id_value(raw: &str) -> Result<JobId, String> {
    let parsed = raw.parse::<u64>().map_err(|err| err.to_string())?;
    JobId::try_new(parsed).map_err(|err| err.to_string())
}

fn parse_reconcile_evidence_value(raw: &str) -> Result<ReconcileEvidence, String> {
    ReconcileEvidence::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn matched_secret_flag_bytes(arg: &[u8]) -> Option<&'static str> {
    const SECRET_FLAGS: [(&[u8], &str); 4] = [
        (b"--api-key", "--api-key"),
        (b"--bearer-token", "--bearer-token"),
        (b"--token", "--token"),
        (b"--secret", "--secret"),
    ];
    SECRET_FLAGS.into_iter().find_map(|(prefix, canonical)| {
        if arg == prefix || arg.strip_prefix(prefix).is_some_and(|tail| tail.first() == Some(&b'='))
        {
            Some(canonical)
        } else {
            None
        }
    })
}

fn canonical_flag_name(raw: &str) -> &'static str {
    let head = raw.split_whitespace().next().unwrap_or(raw);
    match head {
        "--seed" => "--seed",
        "--chaos" => "--chaos",
        "--json" => "--json",
        "--start-seed" => "--start-seed",
        "--seeds" => "--seeds",
        "--provider" => "--provider",
        "--goal" => "--goal",
        "--model" => "--model",
        "--base-url" => "--base-url",
        "--worker-mode" => "--worker-mode",
        "--max-ticks" => "--max-ticks",
        "--capacity" => "--capacity",
        "--filter" => "--filter",
        "--catalog" => "--catalog",
        "--state-dir" => "--state-dir",
        "--resume" => "--resume",
        "--dry-run" => "--dry-run",
        "--poll-ms" => "--poll-ms",
        "--max-blocked-polls" => "--max-blocked-polls",
        "--job" => "--job",
        "--all" => "--all",
        "--evidence" => "--evidence",
        "<plan.yaml>" => "<plan.yaml>",
        "<state-dir>" => "<state-dir>",
        _ => "<argument>",
    }
}

fn bound_cli_info_text(raw: String) -> Result<CliInfoText, CliParseError> {
    let trimmed = if raw.len() > 16_384 {
        let cut = raw.floor_char_boundary(16_384);
        raw[..cut].to_owned()
    } else if raw.is_empty() {
        usage_text().to_owned()
    } else {
        raw
    };
    CliInfoText::try_new(trimmed).map_err(|err| CliParseError::UnexpectedArgument(err.to_string()))
}

fn value_taking_flag_name(token: &str) -> Option<&'static str> {
    match token {
        "--seed" => Some("--seed"),
        "--start-seed" => Some("--start-seed"),
        "--seeds" => Some("--seeds"),
        "--provider" => Some("--provider"),
        "--goal" => Some("--goal"),
        "--model" => Some("--model"),
        "--base-url" => Some("--base-url"),
        "--worker-mode" => Some("--worker-mode"),
        "--max-ticks" => Some("--max-ticks"),
        "--capacity" => Some("--capacity"),
        "--filter" => Some("--filter"),
        "--catalog" => Some("--catalog"),
        "--state-dir" => Some("--state-dir"),
        "--poll-ms" => Some("--poll-ms"),
        "--max-blocked-polls" => Some("--max-blocked-polls"),
        "--job" => Some("--job"),
        "--evidence" => Some("--evidence"),
        _ => None,
    }
}

fn preceding_value_flag(argv: &[String], offending: &str) -> Option<&'static str> {
    for pair in argv.windows(2) {
        if pair[0] == "--" {
            break;
        }
        let matches_token = pair[1] == offending
            || (offending.starts_with('-')
                && !offending.starts_with("--")
                && offending.len() == 2
                && pair[1].starts_with('-')
                && !pair[1].starts_with("--")
                && pair[1][1..].contains(&offending[1..]));
        if matches_token && let Some(flag) = value_taking_flag_name(&pair[0]) {
            return Some(flag);
        }
    }
    None
}

fn value_flag_missing_before_flag_token(argv: &[String]) -> Option<&'static str> {
    for pair in argv.windows(2) {
        if pair[0] == "--" {
            break;
        }
        if pair[1].starts_with('-')
            && let Some(flag) = value_taking_flag_name(&pair[0])
        {
            return Some(flag);
        }
    }
    None
}

fn map_clap_error(err: &clap::Error, argv: &[String]) -> Result<CliCommand, CliParseError> {
    match err.kind() {
        ErrorKind::DisplayHelp => {
            if let Some(prev_flag) = value_flag_missing_before_flag_token(argv) {
                return Err(CliParseError::MissingFlagValue(prev_flag));
            }
            bound_cli_info_text(err.to_string()).map(CliCommand::Help)
        }
        ErrorKind::DisplayVersion => {
            if let Some(prev_flag) = value_flag_missing_before_flag_token(argv) {
                return Err(CliParseError::MissingFlagValue(prev_flag));
            }
            bound_cli_info_text(err.to_string()).map(CliCommand::Version)
        }
        ErrorKind::MissingSubcommand | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
            Err(CliParseError::MissingSubcommand)
        }
        ErrorKind::InvalidSubcommand => {
            let sub = err.get(ContextKind::InvalidSubcommand).map_or_default(ToString::to_string);
            Err(CliParseError::UnknownSubcommand(sub))
        }
        ErrorKind::UnknownArgument => {
            let arg = err.get(ContextKind::InvalidArg).map_or_default(ToString::to_string);
            if arg.starts_with('-')
                && let Some(prev_flag) = preceding_value_flag(argv, &arg)
            {
                return Err(CliParseError::MissingFlagValue(prev_flag));
            }
            if arg.starts_with('-') {
                Err(CliParseError::UnknownFlag(arg))
            } else {
                Err(CliParseError::UnexpectedArgument(arg))
            }
        }
        ErrorKind::TooManyValues => {
            let arg = err
                .get(ContextKind::InvalidValue)
                .or_else(|| err.get(ContextKind::InvalidArg))
                .map_or_default(ToString::to_string);
            Err(CliParseError::UnexpectedArgument(arg))
        }
        ErrorKind::ArgumentConflict => {
            let raw = err.get(ContextKind::InvalidArg).map_or_default(ToString::to_string);
            Err(CliParseError::DuplicateFlag(canonical_flag_name(&raw)))
        }
        ErrorKind::InvalidValue => {
            let raw_arg = err.get(ContextKind::InvalidArg).map_or_default(ToString::to_string);
            let flag = canonical_flag_name(&raw_arg);
            let value = err.get(ContextKind::InvalidValue).map(ToString::to_string);
            match value {
                None => Err(CliParseError::MissingFlagValue(flag)),
                Some(val) if val.is_empty() => Err(CliParseError::MissingFlagValue(flag)),
                Some(val) => Err(CliParseError::InvalidFlagValue {
                    flag,
                    value: val,
                    detail: err.to_string(),
                }),
            }
        }
        ErrorKind::ValueValidation => {
            let raw_arg = err.get(ContextKind::InvalidArg).map_or_default(ToString::to_string);
            let flag = canonical_flag_name(&raw_arg);
            let value = err.get(ContextKind::InvalidValue).map_or_default(ToString::to_string);
            let detail = err.source().map_or_else(|| err.to_string(), ToString::to_string);
            Err(CliParseError::InvalidFlagValue { flag, value, detail })
        }
        ErrorKind::MissingRequiredArgument => {
            let first = match err.get(ContextKind::InvalidArg) {
                Some(ContextValue::Strings(items)) => items.first().map(String::as_str),
                Some(ContextValue::String(item)) => Some(item.as_str()),
                _ => None,
            }
            .unwrap_or("");
            let flag = canonical_flag_name(first);
            if matches!(flag, "<plan.yaml>" | "<state-dir>") {
                Err(CliParseError::MissingPositionalArgument(flag))
            } else {
                Err(CliParseError::MissingRequiredFlag(flag))
            }
        }
        _ => Err(CliParseError::UnexpectedArgument(err.to_string())),
    }
}

/// Parse OS-native command-line arguments (excluding `argv[0]`) into a validated [`CliCommand`].
///
/// Pre-scans raw argument bytes before UTF-8 decoding or `clap` parsing so
/// forbidden secret flags (`--api-key`, `--bearer-token`, `--token`, `--secret`,
/// with or without `=<value>` and even with non-UTF-8 payloads) always fail
/// closed with [`CliParseError::SecretFlagForbidden`] without panicking or
/// echoing secret values.
///
/// # Errors
///
/// Returns [`CliParseError`] if arguments contain invalid UTF-8, a forbidden
/// secret flag, missing/unknown subcommand, duplicate/conflicting flags,
/// invalid domain values, or provider-incompatible options.
pub fn parse_cli_args_os<I, S>(args: I) -> Result<CliCommand, CliParseError>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let raw_args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    for raw in &raw_args {
        if let Some(flag) = matched_secret_flag_bytes(OsStr::as_encoded_bytes(raw.as_os_str())) {
            return Err(CliParseError::SecretFlagForbidden(flag));
        }
    }

    let mut tokens = Vec::with_capacity(raw_args.len() + 1);
    tokens.push("sym".to_owned());
    for raw in raw_args {
        let utf8 = raw.into_string().map_err(|_| CliParseError::InvalidUtf8Argument)?;
        tokens.push(utf8);
    }

    let parsed = match ClapCli::try_parse_from(&tokens) {
        Ok(cli) => cli,
        Err(err) => return map_clap_error(&err, &tokens),
    };

    match parsed.command {
        ClapCommand::Demo(args) => Ok(CliCommand::Demo(DemoOptions {
            seed: args.seed.unwrap_or(SimSeed::new(DEFAULT_SEED)),
            mode: if args.chaos { DemoMode::Chaos } else { DemoMode::Clean },
            format: if args.json { OutputFormat::Json } else { OutputFormat::Text },
        })),
        ClapCommand::Dst(args) => Ok(CliCommand::Dst(DstOptions {
            start_seed: args.start_seed.unwrap_or(SimSeed::new(DEFAULT_SEED)),
            seeds: args.seeds.unwrap_or(SeedCount::const_new::<DEFAULT_DST_SEEDS>()),
            format: if args.json { OutputFormat::Json } else { OutputFormat::Text },
        })),
        ClapCommand::Schema => Ok(CliCommand::Schema),
        ClapCommand::Run(args) => {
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
            Ok(CliCommand::Run(RunOptions {
                provider: args.provider,
                goal: args.goal,
                model: args.model,
                base_url: args.base_url,
                worker_mode: args.worker_mode.unwrap_or(CliExecutionMode::ReadOnly),
                max_ticks: args.max_ticks.unwrap_or(MaxTicks::const_new::<DEFAULT_MAX_TICKS>()),
                format: if args.json { OutputFormat::Json } else { OutputFormat::Text },
            }))
        }
        ClapCommand::RunPlan(args) => build_run_plan_options(args).map(CliCommand::RunPlan),
        ClapCommand::Status(args) => Ok(CliCommand::Status(StatusOptions {
            state_dir: args.state_dir,
            format: if args.json { OutputFormat::Json } else { OutputFormat::Text },
        })),
        ClapCommand::Reconcile(args) => build_reconcile_options(args).map(CliCommand::Reconcile),
    }
}

fn build_run_plan_options(args: ClapRunPlanArgs) -> Result<RunPlanOptions, CliParseError> {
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
    Ok(RunPlanOptions {
        plan_path: args.plan_path,
        provider: args.provider.unwrap_or(CliProviderChoice::Agy),
        worker_mode,
        model: args.model,
        capacity: args.capacity.unwrap_or(Capacity::const_new::<DEFAULT_PLAN_CAPACITY>()),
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
        format: if args.json { OutputFormat::Json } else { OutputFormat::Text },
    })
}

fn build_reconcile_options(args: ClapReconcileArgs) -> Result<ReconcileOptions, CliParseError> {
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

/// Parse UTF-8 command-line arguments (excluding `argv[0]`) into a validated [`CliCommand`].
///
/// # Errors
///
/// Returns [`CliParseError`] if the subcommand is missing or unknown, any flag
/// is unknown, duplicated, forbidden as a secret flag, missing its value, fails
/// domain validation, or violates provider-specific constraints.
pub fn parse_cli_args<I, S>(args: I) -> Result<CliCommand, CliParseError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    parse_cli_args_os(args.into_iter().map(|s| OsString::from(s.as_ref())))
}

#[cfg(test)]
mod tests {
    use core::str::FromStr;

    use symbiote_adapter_cli::{CliExecutionMode, CliProviderKind};
    use symbiote_adapter_llm::{EndpointUrl, ModelName};
    use symbiote_plan::PlanFilter;
    use symbiote_scheduler::Capacity;
    use symbiote_sim::SimSeed;
    use verin::ClosedSet;

    use super::{
        AppCommand, CatalogMode, CliCommand, CliParseError, CliProviderChoice, DEFAULT_DST_SEEDS,
        DEFAULT_MAX_BLOCKED_POLLS, DEFAULT_MAX_TICKS, DEFAULT_PLAN_CAPACITY,
        DEFAULT_PLAN_MAX_TICKS, DEFAULT_POLL_INTERVAL_MS, DEFAULT_SEED, DemoMode, DemoOptions,
        DstOptions, ExecutionMode, GoalText, MAX_BLOCKED_POLLS, MaxBlockedPolls, MaxTicks,
        OutputFormat, PlanFilterMode, PlanPath, PollIntervalMs, ProviderChoice, ReconcileEvidence,
        ReconcileOptions, ReconcileTarget, ResumeMode, RunOptions, RunPlanOptions, SeedCount,
        StateDirPath, StatusOptions, parse_cli_args, parse_cli_args_os, usage_text,
    };

    mod output_format_and_demo_mode {
        use super::*;

        #[test]
        fn round_trips_closed_set_wire_values() {
            assert_eq!(OutputFormat::members(), &[OutputFormat::Text, OutputFormat::Json]);
            for (idx, &fmt) in OutputFormat::members().iter().enumerate() {
                assert_eq!(fmt.index(), idx);
                assert_eq!(OutputFormat::parse(fmt.as_str()), Ok(fmt));
                assert_eq!(OutputFormat::from_str(fmt.as_str()), Ok(fmt));
                assert_eq!(fmt.to_string(), fmt.as_str());
            }
            assert!(OutputFormat::parse("xml").is_err());

            assert_eq!(DemoMode::members(), &[DemoMode::Clean, DemoMode::Chaos]);
            for (idx, &mode) in DemoMode::members().iter().enumerate() {
                assert_eq!(mode.index(), idx);
                assert_eq!(DemoMode::parse(mode.as_str()), Ok(mode));
                assert_eq!(DemoMode::from_str(mode.as_str()), Ok(mode));
                assert_eq!(mode.to_string(), mode.as_str());
            }
            assert!(DemoMode::parse("invalid").is_err());
        }
    }

    mod app_command {
        use super::*;

        #[test]
        fn round_trips_closed_set_wire_values() {
            assert_eq!(
                AppCommand::members(),
                &[
                    AppCommand::Demo,
                    AppCommand::Dst,
                    AppCommand::Schema,
                    AppCommand::Run,
                    AppCommand::RunPlan,
                    AppCommand::Status,
                    AppCommand::Reconcile,
                ]
            );
            for (idx, &cmd) in AppCommand::members().iter().enumerate() {
                assert_eq!(cmd.index(), idx);
                assert_eq!(*cmd.refined_index().as_inner(), idx);
                assert_eq!(AppCommand::verus_from_index(idx), Some(cmd));
                assert_eq!(AppCommand::verus_parse_bytes(cmd.as_str().as_bytes()), Some(cmd));
                assert_eq!(AppCommand::parse(cmd.as_str()), Ok(cmd));
                assert_eq!(AppCommand::from_str(cmd.as_str()), Ok(cmd));
                assert_eq!(cmd.to_string(), cmd.as_str());
            }
            assert_eq!(AppCommand::verus_from_index(7), None);
            assert_eq!(AppCommand::verus_parse_bytes(b"unknown"), None);
            assert!(AppCommand::parse("unknown").is_err());
            assert!(AppCommand::from_str("unknown").is_err());
        }
    }

    mod provider_choice {
        use super::*;

        #[test]
        fn round_trips_closed_set_wire_values() {
            assert_eq!(
                ProviderChoice::members(),
                &[ProviderChoice::Agy, ProviderChoice::Codex, ProviderChoice::OpenResponses]
            );
            for (idx, &choice) in ProviderChoice::members().iter().enumerate() {
                assert_eq!(choice.index(), idx);
                assert_eq!(*choice.refined_index().as_inner(), idx);
                assert_eq!(ProviderChoice::verus_from_index(idx), Some(choice));
                assert_eq!(
                    ProviderChoice::verus_parse_bytes(choice.as_str().as_bytes()),
                    Some(choice)
                );
                assert_eq!(ProviderChoice::parse(choice.as_str()), Ok(choice));
                assert_eq!(ProviderChoice::from_str(choice.as_str()), Ok(choice));
                assert_eq!(choice.to_string(), choice.as_str());
            }
            assert_eq!(ProviderChoice::verus_from_index(3), None);
            assert_eq!(ProviderChoice::verus_parse_bytes(b"other"), None);
            assert!(ProviderChoice::parse("other").is_err());
            assert!(ProviderChoice::from_str("other").is_err());
        }
    }

    mod seed_count {
        use super::*;

        #[test]
        fn enforces_bounds_1_to_100_000() {
            assert_eq!(SeedCount::const_new::<DEFAULT_DST_SEEDS>().into_inner(), 25);
            assert_eq!(SeedCount::from_str("1").map(SeedCount::into_inner), Ok(1));
            assert_eq!(SeedCount::try_from(100_000u64).map(SeedCount::into_inner), Ok(100_000));
            assert_eq!(SeedCount::const_new::<1>().to_string(), "1");
            assert!(SeedCount::try_new(0).is_err());
            assert!(SeedCount::try_new(100_001).is_err());
            assert!(SeedCount::from_str("bad").is_err());
        }
    }

    mod max_ticks {
        use super::*;

        #[test]
        fn enforces_bounds_1_to_10_000() {
            assert_eq!(MaxTicks::const_new::<DEFAULT_MAX_TICKS>().into_inner(), 128);
            assert_eq!(MaxTicks::from_str("1").map(MaxTicks::into_inner), Ok(1));
            assert_eq!(MaxTicks::try_from(10_000usize).map(MaxTicks::into_inner), Ok(10_000));
            assert_eq!(MaxTicks::const_new::<1>().to_string(), "1");
            assert!(MaxTicks::try_new(0).is_err());
            assert!(MaxTicks::try_new(10_001).is_err());
            assert!(MaxTicks::from_str("bad").is_err());
        }
    }

    mod goal_text {
        use super::*;

        #[test]
        fn trims_and_enforces_non_empty_bound() {
            let trimmed = GoalText::try_new("  ship feature  ".to_owned());
            assert_eq!(trimmed.as_ref().map(GoalText::as_str), Ok("ship feature"));
            assert_eq!(trimmed.as_ref().map(ToString::to_string).as_deref(), Ok("ship feature"));
            assert_eq!(GoalText::from_str("plan").as_ref().map(GoalText::as_str), Ok("plan"));
            assert_eq!(GoalText::try_from("verify").as_ref().map(GoalText::as_str), Ok("verify"));
            assert!(GoalText::try_new(String::new()).is_err());
            assert!(GoalText::try_new("   ".to_owned()).is_err());
            assert!(GoalText::try_new("a".repeat(4097)).is_err());
        }
    }

    mod cli_parse_error {
        use super::*;

        #[test]
        fn displays_all_variants() {
            let cases = [
                CliParseError::MissingSubcommand,
                CliParseError::UnknownSubcommand("bogus".to_owned()),
                CliParseError::MissingPositionalArgument("<plan.yaml>"),
                CliParseError::UnexpectedArgument("extra".to_owned()),
                CliParseError::UnknownFlag("--bogus".to_owned()),
                CliParseError::SecretFlagForbidden("--api-key"),
                CliParseError::MissingFlagValue("--seed"),
                CliParseError::InvalidFlagValue {
                    flag: "--seed",
                    value: "abc".to_owned(),
                    detail: "invalid digit".to_owned(),
                },
                CliParseError::MissingRequiredFlag("--goal"),
                CliParseError::ConflictingFlags { first: "--resume", second: "--dry-run" },
                CliParseError::UnsupportedFlagForProvider {
                    flag: "--base-url",
                    provider: ProviderChoice::Agy,
                },
            ];
            for err in cases {
                assert_ne!(err.to_string(), "");
                let dyn_err: &dyn core::error::Error = &err;
                assert_eq!(dyn_err.to_string(), err.to_string());
            }
        }
    }

    mod usage_text {
        use super::*;

        #[test]
        fn mentions_all_subcommands() {
            let text = usage_text();
            assert!(text.starts_with("Usage: sym "));
            assert!(text.contains("demo"));
            assert!(text.contains("dst"));
            assert!(text.contains("schema"));
            assert!(text.contains("run"));
            assert!(text.contains("run-plan"));
            assert!(text.contains("status"));
        }
    }

    mod run_plan_types {
        use super::*;

        #[test]
        fn round_trips_closed_sets_and_enforces_domain_bounds() {
            assert_eq!(
                CliProviderChoice::members(),
                &[CliProviderChoice::Agy, CliProviderChoice::Codex]
            );
            assert_eq!(CliProviderChoice::Agy.to_cli_provider_kind(), CliProviderKind::Agy);
            assert_eq!(CliProviderChoice::Codex.to_cli_provider_kind(), CliProviderKind::Codex);
            assert_eq!(CliProviderChoice::Agy.to_provider_choice(), ProviderChoice::Agy);
            assert_eq!(CliProviderChoice::Codex.to_provider_choice(), ProviderChoice::Codex);
            for (idx, &choice) in CliProviderChoice::members().iter().enumerate() {
                assert_eq!(choice.index(), idx);
                assert_eq!(CliProviderChoice::parse(choice.as_str()), Ok(choice));
            }

            assert_eq!(
                PlanFilterMode::members(),
                &[PlanFilterMode::Runnable, PlanFilterMode::All, PlanFilterMode::Pending]
            );
            assert_eq!(PlanFilterMode::Runnable.to_plan_filter(), PlanFilter::Runnable);
            assert_eq!(PlanFilterMode::All.to_plan_filter(), PlanFilter::All);
            assert_eq!(PlanFilterMode::Pending.to_plan_filter(), PlanFilter::PendingOnly);
            for (idx, &mode) in PlanFilterMode::members().iter().enumerate() {
                assert_eq!(mode.index(), idx);
                assert_eq!(PlanFilterMode::parse(mode.as_str()), Ok(mode));
            }

            assert_eq!(ResumeMode::members(), &[ResumeMode::Fresh, ResumeMode::Resume]);
            for (idx, &mode) in ResumeMode::members().iter().enumerate() {
                assert_eq!(mode.index(), idx);
                assert_eq!(ResumeMode::parse(mode.as_str()), Ok(mode));
            }

            assert_eq!(ExecutionMode::members(), &[ExecutionMode::Execute, ExecutionMode::DryRun]);
            for (idx, &mode) in ExecutionMode::members().iter().enumerate() {
                assert_eq!(mode.index(), idx);
                assert_eq!(ExecutionMode::parse(mode.as_str()), Ok(mode));
            }

            assert_eq!(
                PlanPath::from_str("  plan.yaml  ").as_ref().map(PlanPath::as_str),
                Ok("plan.yaml")
            );
            assert!(PlanPath::try_new("   ".to_owned()).is_err());
            assert!(PlanPath::try_new("a\nb".to_owned()).is_err());

            assert_eq!(
                StateDirPath::from_str("  .symbiote/s1 ").as_ref().map(StateDirPath::as_str),
                Ok(".symbiote/s1")
            );
            assert!(StateDirPath::try_new(String::new()).is_err());

            assert_eq!(PollIntervalMs::const_new::<DEFAULT_POLL_INTERVAL_MS>().into_inner(), 50);
            assert!(PollIntervalMs::try_new(0).is_err());
            assert!(PollIntervalMs::try_new(60_001).is_err());

            assert_eq!(
                MaxBlockedPolls::const_new::<DEFAULT_MAX_BLOCKED_POLLS>().into_inner(),
                72_000
            );
            assert_eq!(
                u64::try_from(DEFAULT_MAX_BLOCKED_POLLS)
                    .ok()
                    .map(|polls| polls * DEFAULT_POLL_INTERVAL_MS),
                Some(3_600_000)
            );
            assert!(MaxBlockedPolls::try_new(0).is_err());
            assert!(MaxBlockedPolls::try_new(MAX_BLOCKED_POLLS).is_ok());
            assert!(MaxBlockedPolls::try_new(MAX_BLOCKED_POLLS + 1).is_err());
        }
    }

    mod parse_cli_args {
        use super::*;

        #[test]
        fn parses_demo_dst_schema_and_run_with_defaults_and_overrides() {
            assert_eq!(
                parse_cli_args(["demo"]),
                Ok(CliCommand::Demo(DemoOptions {
                    seed: SimSeed::new(DEFAULT_SEED),
                    mode: DemoMode::Clean,
                    format: OutputFormat::Text,
                }))
            );
            assert_eq!(
                parse_cli_args(["demo", "--seed", "42", "--chaos", "--json"]),
                Ok(CliCommand::Demo(DemoOptions {
                    seed: SimSeed::new(42),
                    mode: DemoMode::Chaos,
                    format: OutputFormat::Json,
                }))
            );

            assert_eq!(
                parse_cli_args(["dst"]),
                Ok(CliCommand::Dst(DstOptions {
                    start_seed: SimSeed::new(DEFAULT_SEED),
                    seeds: SeedCount::const_new::<DEFAULT_DST_SEEDS>(),
                    format: OutputFormat::Text,
                }))
            );
            assert_eq!(
                parse_cli_args(["dst", "--start-seed", "10", "--seeds", "5", "--json"]),
                Ok(CliCommand::Dst(DstOptions {
                    start_seed: SimSeed::new(10),
                    seeds: SeedCount::const_new::<5>(),
                    format: OutputFormat::Json,
                }))
            );

            assert_eq!(parse_cli_args(["schema"]), Ok(CliCommand::Schema));

            let setup = GoalText::from_str("build feature")
                .ok()
                .zip(ModelName::from_str("gpt-5.4").ok())
                .zip(EndpointUrl::from_str("https://api.example.com/v1").ok());
            assert_eq!(
                setup.map(|((g, m), url)| {
                    assert_eq!(
                        parse_cli_args([
                            "run",
                            "--provider",
                            "openresponses",
                            "--goal",
                            "  build feature  ",
                            "--model",
                            "gpt-5.4",
                            "--base-url",
                            "https://api.example.com/v1",
                            "--max-ticks",
                            "64",
                            "--json",
                        ]),
                        Ok(CliCommand::Run(RunOptions {
                            provider: ProviderChoice::OpenResponses,
                            goal: g,
                            model: Some(m),
                            base_url: Some(url),
                            worker_mode: CliExecutionMode::ReadOnly,
                            max_ticks: MaxTicks::const_new::<64>(),
                            format: OutputFormat::Json,
                        }))
                    );
                }),
                Some(())
            );
        }

        #[test]
        fn parses_and_validates_run_worker_mode() {
            let checked = GoalText::from_str("build feature").ok().map(|g| {
                assert_eq!(
                    parse_cli_args([
                        "run",
                        "--provider",
                        "agy",
                        "--goal",
                        "build feature",
                        "--worker-mode",
                        "workspace-write",
                    ]),
                    Ok(CliCommand::Run(RunOptions {
                        provider: ProviderChoice::Agy,
                        goal: g.clone(),
                        model: None,
                        base_url: None,
                        worker_mode: CliExecutionMode::WorkspaceWrite,
                        max_ticks: MaxTicks::const_new::<DEFAULT_MAX_TICKS>(),
                        format: OutputFormat::Text,
                    }))
                );
                assert_eq!(
                    parse_cli_args([
                        "run",
                        "--provider",
                        "codex",
                        "--goal",
                        "build feature",
                        "--worker-mode",
                        "read-only",
                    ]),
                    Ok(CliCommand::Run(RunOptions {
                        provider: ProviderChoice::Codex,
                        goal: g,
                        model: None,
                        base_url: None,
                        worker_mode: CliExecutionMode::ReadOnly,
                        max_ticks: MaxTicks::const_new::<DEFAULT_MAX_TICKS>(),
                        format: OutputFormat::Text,
                    }))
                );
            });
            assert_eq!(checked, Some(()));
            assert!(matches!(
                parse_cli_args([
                    "run",
                    "--provider",
                    "agy",
                    "--goal",
                    "x",
                    "--worker-mode",
                    "full"
                ]),
                Err(CliParseError::InvalidFlagValue { flag: "--worker-mode", .. })
            ));
            assert_eq!(
                parse_cli_args([
                    "run",
                    "--provider",
                    "openresponses",
                    "--goal",
                    "x",
                    "--worker-mode",
                    "workspace-write",
                ]),
                Err(CliParseError::UnsupportedFlagForProvider {
                    flag: "--worker-mode",
                    provider: ProviderChoice::OpenResponses,
                })
            );
        }

        #[test]
        fn rejects_invalid_demo_dst_and_schema_args() {
            assert_eq!(parse_cli_args(Vec::<String>::new()), Err(CliParseError::MissingSubcommand));
            assert_eq!(
                parse_cli_args(["unknown"]),
                Err(CliParseError::UnknownSubcommand("unknown".to_owned()))
            );
            assert_eq!(
                parse_cli_args(["demo", "--bogus"]),
                Err(CliParseError::UnknownFlag("--bogus".to_owned()))
            );
            assert_eq!(
                parse_cli_args(["demo", "positional"]),
                Err(CliParseError::UnexpectedArgument("positional".to_owned()))
            );
            assert_eq!(
                parse_cli_args(["demo", "--seed"]),
                Err(CliParseError::MissingFlagValue("--seed"))
            );
            assert!(matches!(
                parse_cli_args(["demo", "--seed", "not-a-num"]),
                Err(CliParseError::InvalidFlagValue { flag: "--seed", .. })
            ));
            assert_eq!(
                parse_cli_args(["dst", "--start-seed"]),
                Err(CliParseError::MissingFlagValue("--start-seed"))
            );
            assert!(matches!(
                parse_cli_args(["dst", "--start-seed", "bad"]),
                Err(CliParseError::InvalidFlagValue { flag: "--start-seed", .. })
            ));
            assert_eq!(
                parse_cli_args(["dst", "--seeds"]),
                Err(CliParseError::MissingFlagValue("--seeds"))
            );
            assert!(matches!(
                parse_cli_args(["dst", "--seeds", "bad"]),
                Err(CliParseError::InvalidFlagValue { flag: "--seeds", .. })
            ));
            assert!(matches!(
                parse_cli_args(["dst", "--seeds", "0"]),
                Err(CliParseError::InvalidFlagValue { flag: "--seeds", .. })
            ));
            assert_eq!(
                parse_cli_args(["dst", "--bad"]),
                Err(CliParseError::UnknownFlag("--bad".to_owned()))
            );
            assert_eq!(
                parse_cli_args(["schema", "--json"]),
                Err(CliParseError::UnknownFlag("--json".to_owned()))
            );
        }

        #[test]
        fn rejects_invalid_run_args_and_secret_flags() {
            assert_eq!(
                parse_cli_args(["run", "--goal", "x"]),
                Err(CliParseError::MissingRequiredFlag("--provider"))
            );
            assert_eq!(
                parse_cli_args(["run", "--provider", "agy"]),
                Err(CliParseError::MissingRequiredFlag("--goal"))
            );
            for flag in
                ["--provider", "--goal", "--model", "--base-url", "--worker-mode", "--max-ticks"]
            {
                assert_eq!(
                    parse_cli_args(["run", flag]),
                    Err(CliParseError::MissingFlagValue(flag))
                );
            }
            assert!(matches!(
                parse_cli_args(["run", "--provider", "invalid", "--goal", "x"]),
                Err(CliParseError::InvalidFlagValue { flag: "--provider", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run", "--provider", "agy", "--goal", "   "]),
                Err(CliParseError::InvalidFlagValue { flag: "--goal", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run", "--provider", "agy", "--goal", "x", "--model", "   "]),
                Err(CliParseError::InvalidFlagValue { flag: "--model", .. })
            ));
            assert!(matches!(
                parse_cli_args([
                    "run",
                    "--provider",
                    "openresponses",
                    "--goal",
                    "x",
                    "--base-url",
                    "  ",
                ]),
                Err(CliParseError::InvalidFlagValue { flag: "--base-url", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run", "--provider", "agy", "--goal", "x", "--max-ticks", "abc"]),
                Err(CliParseError::InvalidFlagValue { flag: "--max-ticks", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run", "--provider", "agy", "--goal", "x", "--max-ticks", "0"]),
                Err(CliParseError::InvalidFlagValue { flag: "--max-ticks", .. })
            ));
            assert_eq!(
                parse_cli_args([
                    "run",
                    "--provider",
                    "codex",
                    "--goal",
                    "x",
                    "--base-url",
                    "https://api.example.com/v1",
                ]),
                Err(CliParseError::UnsupportedFlagForProvider {
                    flag: "--base-url",
                    provider: ProviderChoice::Codex,
                })
            );
            for (secret_flag, canonical) in [
                ("--api-key", "--api-key"),
                ("--api-key=sk-123", "--api-key"),
                ("--bearer-token", "--bearer-token"),
                ("--bearer-token=bt-999", "--bearer-token"),
                ("--token=xyz", "--token"),
                ("--secret", "--secret"),
                ("--secret=top-secret", "--secret"),
            ] {
                let err = parse_cli_args([
                    "run",
                    "--provider",
                    "openresponses",
                    "--goal",
                    "x",
                    secret_flag,
                ]);
                assert_eq!(err, Err(CliParseError::SecretFlagForbidden(canonical)));
                if let Err(ref parse_err) = err
                    && let Some((_, val)) = secret_flag.split_once('=')
                {
                    assert!(!parse_err.to_string().contains(val));
                    assert!(!format!("{parse_err:?}").contains(val));
                }

                // Secret flags in position 0 (subcommand slot) and value slot also fail closed without echoing.
                let first_pos = parse_cli_args([secret_flag]);
                assert_eq!(first_pos, Err(CliParseError::SecretFlagForbidden(canonical)));
                let value_pos = parse_cli_args(["run", "--provider", "agy", "--goal", secret_flag]);
                assert_eq!(value_pos, Err(CliParseError::SecretFlagForbidden(canonical)));
            }
            // Prose containing a reserved flag name remains a valid goal.
            assert!(
                parse_cli_args(["run", "--provider", "agy", "--goal", "never pass --api-key here"])
                    .is_ok()
            );
        }

        #[test]
        fn parses_run_plan_with_defaults_and_full_overrides() {
            let checked = PlanPath::from_str("plan.yaml")
                .ok()
                .zip(ModelName::from_str("gemini-3.1-pro").ok())
                .zip(StateDirPath::from_str(".symbiote/run1").ok())
                .map(|((path, model), state_dir)| {
                    assert_eq!(
                        parse_cli_args(["run-plan", "plan.yaml"]),
                        Ok(CliCommand::RunPlan(RunPlanOptions {
                            plan_path: path.clone(),
                            provider: CliProviderChoice::Agy,
                            worker_mode: CliExecutionMode::ReadOnly,
                            model: None,
                            capacity: Capacity::const_new::<DEFAULT_PLAN_CAPACITY>(),
                            filter: PlanFilterMode::Runnable,
                            catalog: CatalogMode::None,
                            state_dir: None,
                            resume: ResumeMode::Fresh,
                            execution_mode: ExecutionMode::Execute,
                            max_ticks: MaxTicks::const_new::<DEFAULT_PLAN_MAX_TICKS>(),
                            poll_ms: PollIntervalMs::const_new::<DEFAULT_POLL_INTERVAL_MS>(),
                            max_blocked_polls: MaxBlockedPolls::const_new::<
                                DEFAULT_MAX_BLOCKED_POLLS,
                            >(),
                            format: OutputFormat::Text,
                        }))
                    );

                    assert_eq!(
                        parse_cli_args([
                            "run-plan",
                            "  plan.yaml  ",
                            "--provider",
                            "codex",
                            "--worker-mode",
                            "workspace-write",
                            "--model",
                            "gemini-3.1-pro",
                            "--capacity",
                            "8",
                            "--filter",
                            "pending",
                            "--state-dir",
                            ".symbiote/run1",
                            "--resume",
                            "--max-ticks",
                            "512",
                            "--poll-ms",
                            "10",
                            "--max-blocked-polls",
                            "500",
                            "--json",
                        ]),
                        Ok(CliCommand::RunPlan(RunPlanOptions {
                            plan_path: path.clone(),
                            provider: CliProviderChoice::Codex,
                            worker_mode: CliExecutionMode::WorkspaceWrite,
                            model: Some(model),
                            capacity: Capacity::const_new::<8>(),
                            filter: PlanFilterMode::Pending,
                            catalog: CatalogMode::None,
                            state_dir: Some(state_dir),
                            resume: ResumeMode::Resume,
                            execution_mode: ExecutionMode::Execute,
                            max_ticks: MaxTicks::const_new::<512>(),
                            poll_ms: PollIntervalMs::const_new::<10>(),
                            max_blocked_polls: MaxBlockedPolls::const_new::<500>(),
                            format: OutputFormat::Json,
                        }))
                    );

                    assert_eq!(
                        parse_cli_args([
                            "run-plan",
                            "--dry-run",
                            "--filter",
                            "all",
                            "--catalog",
                            "starter",
                            "plan.yaml",
                        ]),
                        Ok(CliCommand::RunPlan(RunPlanOptions {
                            plan_path: path,
                            provider: CliProviderChoice::Agy,
                            worker_mode: CliExecutionMode::ReadOnly,
                            model: None,
                            capacity: Capacity::const_new::<DEFAULT_PLAN_CAPACITY>(),
                            filter: PlanFilterMode::All,
                            catalog: CatalogMode::Starter,
                            state_dir: None,
                            resume: ResumeMode::Fresh,
                            execution_mode: ExecutionMode::DryRun,
                            max_ticks: MaxTicks::const_new::<DEFAULT_PLAN_MAX_TICKS>(),
                            poll_ms: PollIntervalMs::const_new::<DEFAULT_POLL_INTERVAL_MS>(),
                            max_blocked_polls: MaxBlockedPolls::const_new::<
                                DEFAULT_MAX_BLOCKED_POLLS,
                            >(),
                            format: OutputFormat::Text,
                        }))
                    );
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_invalid_run_plan_catalog_flags_and_workspace_write_conflict() {
            assert_eq!(CatalogMode::members(), &[CatalogMode::None, CatalogMode::Starter]);
            for &mode in CatalogMode::members() {
                assert_eq!(CatalogMode::parse(mode.as_str()), Ok(mode));
                assert_eq!(mode.to_string(), mode.as_str());
            }
            assert!(matches!(
                parse_cli_args(["run-plan", "plan.yaml", "--catalog", "custom"]),
                Err(CliParseError::InvalidFlagValue { flag: "--catalog", .. })
            ));
            assert_eq!(
                parse_cli_args([
                    "run-plan",
                    "plan.yaml",
                    "--catalog",
                    "starter",
                    "--worker-mode",
                    "workspace-write",
                ]),
                Err(CliParseError::ConflictingFlags {
                    first: "--catalog",
                    second: "--worker-mode",
                })
            );
        }

        #[test]
        fn rejects_invalid_run_plan_arguments_and_conflicting_flags() {
            assert_eq!(
                parse_cli_args(["run-plan"]),
                Err(CliParseError::MissingPositionalArgument("<plan.yaml>"))
            );
            assert_eq!(
                parse_cli_args(["run-plan", "a.yaml", "b.yaml"]),
                Err(CliParseError::UnexpectedArgument("b.yaml".to_owned()))
            );
            assert!(matches!(
                parse_cli_args(["run-plan", "   "]),
                Err(CliParseError::InvalidFlagValue { flag: "<plan.yaml>", .. })
            ));
            for flag in [
                "--provider",
                "--worker-mode",
                "--model",
                "--capacity",
                "--filter",
                "--catalog",
                "--state-dir",
                "--max-ticks",
                "--poll-ms",
                "--max-blocked-polls",
            ] {
                assert_eq!(
                    parse_cli_args(["run-plan", "plan.yaml", flag]),
                    Err(CliParseError::MissingFlagValue(flag))
                );
            }
            assert!(matches!(
                parse_cli_args(["run-plan", "plan.yaml", "--provider", "openresponses"]),
                Err(CliParseError::InvalidFlagValue { flag: "--provider", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run-plan", "plan.yaml", "--worker-mode", "full-access"]),
                Err(CliParseError::InvalidFlagValue { flag: "--worker-mode", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run-plan", "plan.yaml", "--model", "   "]),
                Err(CliParseError::InvalidFlagValue { flag: "--model", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run-plan", "plan.yaml", "--capacity", "0"]),
                Err(CliParseError::InvalidFlagValue { flag: "--capacity", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run-plan", "plan.yaml", "--capacity", "65"]),
                Err(CliParseError::InvalidFlagValue { flag: "--capacity", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run-plan", "plan.yaml", "--capacity", "bad"]),
                Err(CliParseError::InvalidFlagValue { flag: "--capacity", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run-plan", "plan.yaml", "--filter", "unknown"]),
                Err(CliParseError::InvalidFlagValue { flag: "--filter", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run-plan", "plan.yaml", "--state-dir", "   "]),
                Err(CliParseError::InvalidFlagValue { flag: "--state-dir", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run-plan", "plan.yaml", "--max-ticks", "0"]),
                Err(CliParseError::InvalidFlagValue { flag: "--max-ticks", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run-plan", "plan.yaml", "--poll-ms", "0"]),
                Err(CliParseError::InvalidFlagValue { flag: "--poll-ms", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run-plan", "plan.yaml", "--poll-ms", "bad"]),
                Err(CliParseError::InvalidFlagValue { flag: "--poll-ms", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run-plan", "plan.yaml", "--max-blocked-polls", "0"]),
                Err(CliParseError::InvalidFlagValue { flag: "--max-blocked-polls", .. })
            ));
            assert_eq!(
                parse_cli_args(["run-plan", "plan.yaml", "--resume"]),
                Err(CliParseError::MissingRequiredFlag("--state-dir"))
            );
            assert_eq!(
                parse_cli_args([
                    "run-plan",
                    "plan.yaml",
                    "--state-dir",
                    ".symbiote/s",
                    "--resume",
                    "--dry-run",
                ]),
                Err(CliParseError::ConflictingFlags { first: "--resume", second: "--dry-run" })
            );
            assert_eq!(
                parse_cli_args(["run-plan", "plan.yaml", "--api-key", "sk-123"]),
                Err(CliParseError::SecretFlagForbidden("--api-key"))
            );
            assert_eq!(
                parse_cli_args(["run-plan", "plan.yaml", "--unknown"]),
                Err(CliParseError::UnknownFlag("--unknown".to_owned()))
            );
        }

        #[test]
        fn rejects_flag_like_values_instead_of_consuming_next_flag() {
            for flag in [
                "--provider",
                "--worker-mode",
                "--model",
                "--capacity",
                "--filter",
                "--catalog",
                "--state-dir",
                "--max-ticks",
                "--poll-ms",
                "--max-blocked-polls",
            ] {
                assert_eq!(
                    parse_cli_args(["run-plan", "plan.yaml", flag, "--dry-run"]),
                    Err(CliParseError::MissingFlagValue(flag))
                );
                assert_eq!(
                    parse_cli_args(["run-plan", "plan.yaml", flag, "-x"]),
                    Err(CliParseError::MissingFlagValue(flag))
                );
            }
            assert_eq!(
                parse_cli_args(["demo", "--seed", "--json"]),
                Err(CliParseError::MissingFlagValue("--seed"))
            );
            for flag in ["--start-seed", "--seeds"] {
                assert_eq!(
                    parse_cli_args(["dst", flag, "--json"]),
                    Err(CliParseError::MissingFlagValue(flag))
                );
            }
            for flag in
                ["--provider", "--goal", "--model", "--base-url", "--worker-mode", "--max-ticks"]
            {
                assert_eq!(
                    parse_cli_args(["run", flag, "--json"]),
                    Err(CliParseError::MissingFlagValue(flag))
                );
            }
        }

        #[test]
        fn parses_and_validates_status_args() {
            let checked = StateDirPath::from_str(".symbiote/s1").ok().map(|dir| {
                assert_eq!(
                    parse_cli_args(["status", ".symbiote/s1"]),
                    Ok(CliCommand::Status(StatusOptions {
                        state_dir: dir.clone(),
                        format: OutputFormat::Text,
                    }))
                );
                assert_eq!(
                    parse_cli_args(["status", "--json", "  .symbiote/s1  "]),
                    Ok(CliCommand::Status(StatusOptions {
                        state_dir: dir,
                        format: OutputFormat::Json,
                    }))
                );
            });
            assert_eq!(checked, Some(()));
            assert_eq!(
                parse_cli_args(["status"]),
                Err(CliParseError::MissingPositionalArgument("<state-dir>"))
            );
            assert_eq!(
                parse_cli_args(["status", "dir1", "dir2"]),
                Err(CliParseError::UnexpectedArgument("dir2".to_owned()))
            );
            assert!(matches!(
                parse_cli_args(["status", "   "]),
                Err(CliParseError::InvalidFlagValue { flag: "<state-dir>", .. })
            ));
            assert_eq!(
                parse_cli_args(["status", "dir1", "--unknown"]),
                Err(CliParseError::UnknownFlag("--unknown".to_owned()))
            );
            assert_eq!(
                parse_cli_args(["status", "dir1", "--api-key", "sk"]),
                Err(CliParseError::SecretFlagForbidden("--api-key"))
            );
        }

        #[test]
        fn supports_help_version_double_dash_inline_hyphen_and_rejects_repeats_and_dry_run_state_dir()
         {
            // --help / -h / help / subcommand --help and --version / -V return Help / Version cleanly.
            for help_args in [
                vec!["--help"],
                vec!["-h"],
                vec!["help"],
                vec!["demo", "--help"],
                vec!["run-plan", "-h"],
            ] {
                assert!(
                    matches!(parse_cli_args(&help_args), Ok(CliCommand::Help(ref t)) if t.as_str().contains("Usage:"))
                );
            }
            for ver_args in [vec!["--version"], vec!["-V"]] {
                assert!(
                    matches!(parse_cli_args(&ver_args), Ok(CliCommand::Version(ref t)) if t.as_str().starts_with("sym "))
                );
            }

            // Repeated single-value flags fail closed.
            assert_eq!(
                parse_cli_args(["demo", "--seed", "1", "--seed", "2"]),
                Err(CliParseError::DuplicateFlag("--seed"))
            );
            assert_eq!(
                parse_cli_args(["run-plan", "plan.yaml", "--capacity", "1", "--capacity", "2"]),
                Err(CliParseError::DuplicateFlag("--capacity"))
            );

            // --dry-run cannot combine with --state-dir.
            assert_eq!(
                parse_cli_args([
                    "run-plan",
                    "plan.yaml",
                    "--dry-run",
                    "--state-dir",
                    ".symbiote/s"
                ]),
                Err(CliParseError::ConflictingFlags { first: "--dry-run", second: "--state-dir" })
            );

            // `--` separator allows hyphen-prefixed positional paths and `--goal=-x` allows hyphen values.
            assert!(matches!(
                parse_cli_args(["run-plan", "--", "-plan.yaml"]),
                Ok(CliCommand::RunPlan(ref opts)) if opts.plan_path.as_str() == "-plan.yaml"
            ));
            assert!(matches!(
                parse_cli_args(["status", "--", "-dir"]),
                Ok(CliCommand::Status(ref opts)) if opts.state_dir.as_str() == "-dir"
            ));
            assert!(matches!(
                parse_cli_args(["run", "--provider", "agy", "--goal=-x"]),
                Ok(CliCommand::Run(ref opts)) if opts.goal.as_str() == "-x"
            ));

            // Non-UTF-8 secret flags fail closed with SecretFlagForbidden before UTF-8 conversion.
            #[cfg(unix)]
            {
                use std::ffi::OsString;
                use std::os::unix::ffi::OsStringExt as _;

                let bad_secret = OsString::from_vec(b"--api-key=\xff\xfe".to_vec());
                let res = parse_cli_args_os([
                    OsString::from("run"),
                    OsString::from("--provider"),
                    OsString::from("openresponses"),
                    OsString::from("--goal"),
                    OsString::from("ship"),
                    bad_secret,
                ]);
                assert_eq!(res, Err(CliParseError::SecretFlagForbidden("--api-key")));

                let bad_non_secret = OsString::from_vec(b"\xff\xfe".to_vec());
                let res_utf8 = parse_cli_args_os([OsString::from("status"), bad_non_secret]);
                assert_eq!(res_utf8, Err(CliParseError::InvalidUtf8Argument));
            }
        }

        #[test]
        fn parses_and_validates_reconcile_args() {
            let checked = StateDirPath::from_str(".symbiote/s1")
                .ok()
                .zip(ReconcileEvidence::from_str("worker process dead").ok())
                .map(|(dir, ev)| {
                    assert_eq!(
                        parse_cli_args([
                            "reconcile",
                            "--state-dir",
                            ".symbiote/s1",
                            "--all",
                            "--evidence",
                            "worker process dead",
                            "--json",
                        ]),
                        Ok(CliCommand::Reconcile(ReconcileOptions {
                            state_dir: dir.clone(),
                            target: ReconcileTarget::All,
                            evidence: ev.clone(),
                            format: OutputFormat::Json,
                        }))
                    );
                    assert_eq!(
                        parse_cli_args([
                            "reconcile",
                            "--state-dir",
                            ".symbiote/s1",
                            "--job",
                            "7",
                            "--evidence",
                            "worker process dead",
                        ]),
                        Ok(CliCommand::Reconcile(ReconcileOptions {
                            state_dir: dir,
                            target: ReconcileTarget::Job(symbiote_kernel::JobId::const_new::<7>()),
                            evidence: ev,
                            format: OutputFormat::Text,
                        }))
                    );
                });
            assert_eq!(checked, Some(()));
            assert_eq!(
                parse_cli_args([
                    "reconcile",
                    "--state-dir",
                    ".symbiote/s1",
                    "--job",
                    "1",
                    "--all",
                    "--evidence",
                    "dead",
                ]),
                Err(CliParseError::ConflictingFlags { first: "--job", second: "--all" })
            );
            assert_eq!(
                parse_cli_args(["reconcile", "--state-dir", ".symbiote/s1", "--evidence", "dead",]),
                Err(CliParseError::MissingRequiredFlag("--job or --all"))
            );
            assert!(matches!(
                parse_cli_args([
                    "reconcile",
                    "--state-dir",
                    ".symbiote/s1",
                    "--job",
                    "0",
                    "--evidence",
                    "dead",
                ]),
                Err(CliParseError::InvalidFlagValue { flag: "--job", .. })
            ));
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_sim::SimSeed;

    use super::{
        CliCommand, CliParseError, DemoMode, OutputFormat, ProviderChoice, parse_cli_args,
    };

    mod parse_cli_args {
        use super::*;

        proptest! {
            #[test]
            fn parses_any_valid_demo_and_dst_flag_combinations(
                seed in any::<u64>(),
                chaos in any::<bool>(),
                json in any::<bool>(),
                count in 1u64..=100_000,
            ) {
                let expected_mode = if chaos { DemoMode::Chaos } else { DemoMode::Clean };
                let expected_format = if json { OutputFormat::Json } else { OutputFormat::Text };
                let seed_str = seed.to_string();
                let mut demo_args = vec!["demo".to_owned(), "--seed".to_owned(), seed_str.clone()];
                if chaos {
                    demo_args.push("--chaos".to_owned());
                }
                if json {
                    demo_args.push("--json".to_owned());
                }
                let parsed_demo = parse_cli_args(&demo_args);
                prop_assert!(matches!(
                    parsed_demo,
                    Ok(CliCommand::Demo(opts))
                        if opts.seed == SimSeed::new(seed)
                            && opts.mode == expected_mode
                            && opts.format == expected_format
                ));

                let mut dst_args = vec![
                    "dst".to_owned(),
                    "--start-seed".to_owned(),
                    seed_str,
                    "--seeds".to_owned(),
                    count.to_string(),
                ];
                if json {
                    dst_args.push("--json".to_owned());
                }
                let parsed_dst = parse_cli_args(&dst_args);
                prop_assert!(matches!(
                    parsed_dst,
                    Ok(CliCommand::Dst(opts))
                        if opts.start_seed == SimSeed::new(seed)
                            && opts.seeds.into_inner() == count
                            && opts.format == expected_format
                ));
            }

            #[test]
            fn rejects_any_secret_flag_value_combination(
                prefix in prop_oneof![
                    Just("--api-key"),
                    Just("--bearer-token"),
                    Just("--token"),
                    Just("--secret"),
                ],
                val in "[a-zA-Z0-9_-]{4,24}",
                inline_eq in any::<bool>(),
            ) {
                let baseline = CliParseError::SecretFlagForbidden(prefix);
                let res = if inline_eq {
                    let flag = format!("{prefix}={val}");
                    parse_cli_args([
                        "run",
                        "--provider",
                        "openresponses",
                        "--goal",
                        "ship",
                        flag.as_str(),
                    ])
                } else {
                    parse_cli_args([
                        "run",
                        "--provider",
                        "openresponses",
                        "--goal",
                        "ship",
                        prefix,
                        val.as_str(),
                    ])
                };
                prop_assert_eq!(res.as_ref().err(), Some(&baseline));
                if let Err(err) = res {
                    // Compare byte-for-byte against the value-free baseline so secret
                    // payloads can never leak even when `val` shares letters with prose.
                    prop_assert_eq!(err.to_string(), baseline.to_string());
                    prop_assert_eq!(format!("{err:?}"), format!("{baseline:?}"));
                }
            }

            #[test]
            fn parses_valid_run_invocations_across_all_providers(
                provider_idx in 0usize..3,
                goal in "[a-zA-Z0-9 _.-]{1,64}",
                max_ticks in 1usize..=10_000,
                json in any::<bool>(),
            ) {
                prop_assume!(!goal.trim().is_empty() && !goal.starts_with('-'));
                let provider = ProviderChoice::members()[provider_idx];
                let expected_format = if json { OutputFormat::Json } else { OutputFormat::Text };
                let mut args = vec![
                    "run".to_owned(),
                    "--provider".to_owned(),
                    provider.as_str().to_owned(),
                    "--goal".to_owned(),
                    goal.clone(),
                    "--max-ticks".to_owned(),
                    max_ticks.to_string(),
                ];
                if json {
                    args.push("--json".to_owned());
                }
                let parsed = parse_cli_args(&args);
                prop_assert!(matches!(
                    parsed,
                    Ok(CliCommand::Run(opts))
                        if opts.provider == provider
                            && opts.goal.as_str() == goal.trim()
                            && opts.max_ticks.into_inner() == max_ticks
                            && opts.format == expected_format
                ));
            }

            #[test]
            fn rejects_flag_like_values_instead_of_consuming_next_flag(
                flag_idx in 0usize..9,
                next_flag in "-[a-zA-Z0-9-]{1,16}",
            ) {
                const RUN_PLAN_VALUE_FLAGS: [&str; 9] = [
                    "--provider",
                    "--worker-mode",
                    "--model",
                    "--capacity",
                    "--filter",
                    "--state-dir",
                    "--max-ticks",
                    "--poll-ms",
                    "--max-blocked-polls",
                ];
                let flag = RUN_PLAN_VALUE_FLAGS[flag_idx];
                let res = parse_cli_args(["run-plan", "plan.yaml", flag, next_flag.as_str()]);
                prop_assert_eq!(res, Err(CliParseError::MissingFlagValue(flag)));
            }

            #[test]
            fn parses_run_plan_default_and_custom_max_blocked_polls(
                override_polls in prop::option::of(1usize..=crate::cli::MAX_BLOCKED_POLLS),
            ) {
                let mut args = vec!["run-plan".to_owned(), "plan.yaml".to_owned()];
                if let Some(polls) = override_polls {
                    args.push("--max-blocked-polls".to_owned());
                    args.push(polls.to_string());
                }
                let parsed = parse_cli_args(&args);
                let expected = override_polls.unwrap_or(crate::cli::DEFAULT_MAX_BLOCKED_POLLS);
                let matched = matches!(
                    parsed,
                    Ok(CliCommand::RunPlan(opts))
                        if opts.max_blocked_polls.into_inner() == expected
                );
                prop_assert!(matched);
            }
        }
    }
}
