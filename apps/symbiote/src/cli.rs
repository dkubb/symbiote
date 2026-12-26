//! Fail-closed command-line argument model and parser for `symbiote`.
//!
//! Uses `verin` closed sets and bounded domains so invalid subcommands,
//! unsupported provider values, out-of-range counts, empty goals, and secret
//! CLI flags fail closed before composition starts.

use core::error::Error as _;
use core::num::{NonZeroU16, NonZeroU32};
use core::str::FromStr as _;
use std::ffi::{OsStr, OsString};

use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{ArgAction, Args, Parser, Subcommand};
use symbiote_adapter_cli::{
    ChildEnvPolicy, ChildEnvPolicyError, CliExecutionMode, CliProviderKind, CliTimeoutSecs,
    LivenessTimeoutSecs, OperationalEnvProfile, OperationalEnvVarName, SecretEnvVarName,
    SharedBuildCacheMode,
};
use symbiote_adapter_llm::{EndpointUrl, ModelName};
use symbiote_babl::{
    AffectedCrates, AutofixToolKind, BurndownMode, CandidateDetectorKind, CandidateSpec, CrateName,
    GitOid, HumanVerdict, LinkedTags, MutationExitCheck, PreventionLayer, RationaleText,
    RequirementTag, RuleId, WorkStratum,
};
use symbiote_event_log::EventId;
use symbiote_kernel::JobId;
use symbiote_plan::{MaxTaskTries, PlanFilter};
use symbiote_scheduler::Capacity;
#[cfg(feature = "sim")]
use symbiote_sim::SimSeed;
#[cfg(verus_keep_ghost)]
use vstd::prelude::int;

use crate::babl_f::{
    BablFCommand, BablFDecideOptions, BablFProposeOptions, BablFRecordMode, BablFReportOptions,
    BablFTradeOffInput, parse_event_id_arg, parse_human_verdict_arg,
};
use crate::backtest::{
    BablFBacktestOptions, DEFAULT_BACKTEST_REPO, DEFAULT_BACKTEST_TIMEOUT_SECS, DraftBranchName,
    parse_autofix_tool_kind_arg, parse_burndown_mode_arg, parse_candidate_detector_kind_arg,
};
use crate::plan_runner::{
    GateCliConfig, GateCommandLine, GateSpecPath, GateSpecSource, MAX_GATE_COMMANDS,
};
use crate::review::{
    PackManifestPath, PreferencesPath, ReviewOptions, RevisionRange,
    SignalLogPath as ReviewSignalLogPath,
};
use crate::watch::{
    DEFAULT_WATCH_DST_SEEDS, DEFAULT_WATCH_MAX_PASSES, DEFAULT_WATCH_PASS_BUDGET_SECS,
    DEFAULT_WATCH_POLL_MS, DEFAULT_WATCH_REF, DEFAULT_WATCH_REPO, GitRefName,
    SignalLogPath as WatchSignalLogPath, WatchCycleLimit, WatchExplorationMode, WatchMaxCycles,
    WatchMaxPasses, WatchOptions, WatchPassBudgetSecs, WatchProbeCadence, WatchRepoPath,
    WatchScratchDir, WatchWindowBudgetMs,
};

verin::verus! {
    /// Default initial seed for the `demo` and `dst` subcommands (`1`).
    pub const DEFAULT_SEED: u64 = 1;

    /// Default seed count for the `dst` chaos sweep (`25`).
    pub const DEFAULT_DST_SEEDS: u32 = 25;

    /// Default maximum `Coordinator::tick` budget for `run` (`128`).
    pub const DEFAULT_MAX_TICKS: u16 = 128;

    /// Maximum permitted `Coordinator::tick` budget for a live `Session` (`10_000`).
    pub const MAX_SESSION_TICKS: u16 = 10_000;

    /// Default concurrent `Job` admission capacity for `run-plan` (`2`).
    pub const DEFAULT_PLAN_CAPACITY: u16 = 2;

    /// Maximum permitted concurrent `Job` admission capacity for `run-plan` (`64`).
    pub const MAX_PLAN_CAPACITY: u16 = 64;

    /// Local mirror of `symbiote_plan::PETRI_MAX_TRANSITIONS` / `MAX_PLAN_TASKS`
    /// (`1_024`), verified at compile time against `symbiote_plan`.
    pub const PLAN_MAX_TRANSITIONS_CAP: u16 = 1_024;

    /// Local mirror of `symbiote_plan::PLAN_TRANSITION_LIFECYCLE_TICKS` (`4`),
    /// verified at compile time against `symbiote_plan`.
    pub const PLAN_TICKS_PER_TRANSITION: u16 = 4;

    /// Local mirror of `symbiote_plan::PLAN_COMPLETION_TICKS` (`1`), verified at
    /// compile time against `symbiote_plan`.
    pub const PLAN_COMPLETION_TICKS_CAP: u16 = 1;

    /// Default maximum kernel-transition tick budget for `run-plan` (`4_097`),
    /// derived directly from `symbiote_plan` compile caps
    /// (`4 * PETRI_MAX_TRANSITIONS + 1`) so any compiled `TaskGraph` up to
    /// `symbiote_plan::MAX_PLAN_TASKS` (`1_024`) completes cleanly without
    /// silently outgrowing the default tick budget.
    pub const DEFAULT_PLAN_MAX_TICKS: u16 =
        PLAN_MAX_TRANSITIONS_CAP * PLAN_TICKS_PER_TRANSITION + PLAN_COMPLETION_TICKS_CAP;

    /// Default poll interval in milliseconds between `TickKind::Blocked` ticks (`50`).
    pub const DEFAULT_POLL_INTERVAL_MS: u16 = 50;

    /// Default consecutive `TickKind::Blocked` poll budget for `run-plan`
    /// (`72_000`: 60 minutes at [`DEFAULT_POLL_INTERVAL_MS`] = `50` ms).
    pub const DEFAULT_MAX_BLOCKED_POLLS: u32 = 72_000;

    /// Maximum permitted consecutive `TickKind::Blocked` poll budget (`172_800`).
    pub const MAX_BLOCKED_POLLS: u32 = 172_800;

    /// Formal proof that every CLI default constant lies strictly within its
    /// corresponding `verin` domain bound, that [`DEFAULT_PLAN_MAX_TICKS`]
    /// equals the derived worst-case compiled-plan clean tick bound, and that
    /// worst-case total blocked polls across `MAX_SESSION_TICKS` fit within
    /// `BlockedPollCount` (`10_000_000_000`).
    pub(crate) proof fn lemma_cli_defaults_in_bounds()
        ensures
            1 <= DEFAULT_DST_SEEDS && DEFAULT_DST_SEEDS <= 100_000,
            1 <= DEFAULT_MAX_TICKS && DEFAULT_MAX_TICKS <= MAX_SESSION_TICKS,
            DEFAULT_PLAN_MAX_TICKS
                == PLAN_MAX_TRANSITIONS_CAP * PLAN_TICKS_PER_TRANSITION
                    + PLAN_COMPLETION_TICKS_CAP,
            1 <= DEFAULT_PLAN_MAX_TICKS && DEFAULT_PLAN_MAX_TICKS <= MAX_SESSION_TICKS,
            1 <= DEFAULT_PLAN_CAPACITY && DEFAULT_PLAN_CAPACITY <= MAX_PLAN_CAPACITY,
            1 <= DEFAULT_POLL_INTERVAL_MS && DEFAULT_POLL_INTERVAL_MS <= 60_000,
            1 <= DEFAULT_MAX_BLOCKED_POLLS && DEFAULT_MAX_BLOCKED_POLLS <= MAX_BLOCKED_POLLS,
            (MAX_SESSION_TICKS as u64) * (MAX_BLOCKED_POLLS as u64) <= 10_000_000_000,
    {
        assert((MAX_SESSION_TICKS as u64) * (MAX_BLOCKED_POLLS as u64) == 1_728_000_000u64)
            by (compute);
    }

    /// Formal proof that [`DEFAULT_PLAN_MAX_TICKS`] covers clean execution of
    /// every compiled plan up to `symbiote_plan::PETRI_MAX_TRANSITIONS` (`1_024`).
    pub(crate) proof fn lemma_default_plan_ticks_covers_compiled_plan(transitions: u16)
        requires
            1 <= transitions && transitions <= PLAN_MAX_TRANSITIONS_CAP,
        ensures
            (transitions as int) * (PLAN_TICKS_PER_TRANSITION as int)
                + (PLAN_COMPLETION_TICKS_CAP as int)
                <= DEFAULT_PLAN_MAX_TICKS as int,
            DEFAULT_PLAN_MAX_TICKS <= MAX_SESSION_TICKS,
    {
    }
}

const _: () = assert!(PLAN_MAX_TRANSITIONS_CAP as usize == symbiote_plan::MAX_PLAN_TASKS);
const _: () = assert!(PLAN_MAX_TRANSITIONS_CAP as usize == symbiote_plan::PETRI_MAX_TRANSITIONS);
const _: () = assert!(PLAN_TICKS_PER_TRANSITION == symbiote_plan::PLAN_TRANSITION_LIFECYCLE_TICKS);
const _: () = assert!(PLAN_COMPLETION_TICKS_CAP == symbiote_plan::PLAN_COMPLETION_TICKS);
const _: () = assert!(DEFAULT_PLAN_MAX_TICKS == symbiote_plan::MAX_COMPILED_PLAN_TICKS);
const _: () = assert!(DEFAULT_PLAN_MAX_TICKS <= MAX_SESSION_TICKS);

/// Closed set of supported `symbiote` CLI subcommands.
#[cfg(feature = "sim")]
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
    /// Watch a local Git ref and run budgeted verification passes over detached worktrees.
    #[verin(wire = "watch")]
    Watch,
    /// Run a read-only foreign `babl-f` cross-review against a pinned Git revision range.
    #[verin(wire = "review")]
    Review,
    /// Run `babl-f` promotion, alignment, compaction, and human-ruling workflows.
    #[verin(wire = "babl-f")]
    BablF,
}

/// Closed set of supported `symbiote` CLI subcommands (simulator feature disabled).
#[cfg(not(feature = "sim"))]
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AppCommand {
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
    /// Watch a local Git ref and run budgeted verification passes over detached worktrees.
    #[verin(wire = "watch")]
    Watch,
    /// Run a read-only foreign `babl-f` cross-review against a pinned Git revision range.
    #[verin(wire = "review")]
    Review,
    /// Run `babl-f` promotion, alignment, compaction, and human-ruling workflows.
    #[verin(wire = "babl-f")]
    BablF,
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

verin::verus! {
    impl CliProviderChoice {
        /// Map this CLI provider selection into [`CliProviderKind`].
        #[inline]
        #[must_use]
        pub const fn to_cli_provider_kind(self) -> (out: CliProviderKind)
            ensures
                self == Self::Agy <==> out == CliProviderKind::Agy,
                self == Self::Codex <==> out == CliProviderKind::Codex,
        {
            match self {
                Self::Agy => CliProviderKind::Agy,
                Self::Codex => CliProviderKind::Codex,
            }
        }

        /// Map this CLI provider selection into [`ProviderChoice`].
        #[inline]
        #[must_use]
        pub const fn to_provider_choice(self) -> (out: ProviderChoice)
            ensures
                self == Self::Agy <==> out == ProviderChoice::Agy,
                self == Self::Codex <==> out == ProviderChoice::Codex,
                out != ProviderChoice::OpenResponses,
        {
            match self {
                Self::Agy => ProviderChoice::Agy,
                Self::Codex => ProviderChoice::Codex,
            }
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

verin::verus! {
    impl PlanFilterMode {
        /// Convert this CLI filter mode 1:1 into [`PlanFilter`].
        #[inline]
        #[must_use]
        pub const fn to_plan_filter(self) -> (out: PlanFilter)
            ensures
                self == Self::Runnable <==> out == PlanFilter::Runnable,
                self == Self::All <==> out == PlanFilter::All,
                self == Self::Pending <==> out == PlanFilter::PendingOnly,
        {
            match self {
                Self::Runnable => PlanFilter::Runnable,
                Self::All => PlanFilter::All,
                Self::Pending => PlanFilter::PendingOnly,
            }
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
///
/// Backed by [`NonZeroU16`] so `0` is unrepresentable in layout and
/// `Option<PollIntervalMs>` carries zero size overhead.
#[verin::domain(1..=60_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PollIntervalMs(NonZeroU16);

const _: () = assert!(
    core::mem::size_of::<Option<PollIntervalMs>>() == core::mem::size_of::<PollIntervalMs>()
);
const _: () = assert!(core::mem::size_of::<PollIntervalMs>() == core::mem::size_of::<u16>());

/// Bounded consecutive `TickKind::Blocked` poll budget before timing out (`1..=172_800`).
///
/// Backed by [`NonZeroU32`] so `0` is unrepresentable in layout and
/// `Option<MaxBlockedPolls>` carries zero size overhead.
#[verin::domain(1..=172_800)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MaxBlockedPolls(NonZeroU32);

const _: () = assert!(
    core::mem::size_of::<Option<MaxBlockedPolls>>() == core::mem::size_of::<MaxBlockedPolls>()
);
const _: () = assert!(core::mem::size_of::<MaxBlockedPolls>() == core::mem::size_of::<u32>());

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
///
/// Backed by [`NonZeroU32`] so `0` is unrepresentable in layout and
/// `Option<SeedCount>` carries zero size overhead.
#[verin::domain(1..=100_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SeedCount(NonZeroU32);

const _: () =
    assert!(core::mem::size_of::<Option<SeedCount>>() == core::mem::size_of::<SeedCount>());
const _: () = assert!(core::mem::size_of::<SeedCount>() == core::mem::size_of::<u32>());

/// Bounded maximum `Coordinator::tick` limit for a live `Session` (`1..=10_000`).
///
/// Backed by [`NonZeroU16`] so `0` is unrepresentable in layout and
/// `Option<MaxTicks>` carries zero size overhead.
#[verin::domain(1..=10_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MaxTicks(NonZeroU16);

const _: () = assert!(core::mem::size_of::<Option<MaxTicks>>() == core::mem::size_of::<MaxTicks>());
const _: () = assert!(core::mem::size_of::<MaxTicks>() == core::mem::size_of::<u16>());

verin::verus! {
    impl PollIntervalMs {
        /// Return the underlying poll interval in milliseconds as `u16` (`1..=60_000`).
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                1 <= out && out <= 60_000,
        {
            self.as_inner().get()
        }

        /// Return the underlying poll interval in milliseconds widened to `u64` (`1..=60_000`).
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 60_000,
        {
            self.as_u16() as u64
        }
    }

    impl MaxBlockedPolls {
        /// Return the underlying consecutive blocked-poll limit as `u32` (`1..=172_800`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= MAX_BLOCKED_POLLS,
        {
            self.as_inner().get()
        }

        /// Return the underlying consecutive blocked-poll limit widened to `usize` (`1..=172_800`).
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                1 <= out && out <= MAX_BLOCKED_POLLS,
        {
            self.as_u32() as usize
        }
    }

    impl SeedCount {
        /// Return the underlying DST seed count as `u32` (`1..=100_000`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= 100_000,
        {
            self.as_inner().get()
        }

        /// Return the underlying DST seed count widened to `u64` (`1..=100_000`).
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 100_000,
        {
            self.as_u32() as u64
        }
    }

    impl MaxTicks {
        /// Return the underlying positive tick limit as `u16` (`1..=10_000`).
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                1 <= out && out <= MAX_SESSION_TICKS,
        {
            self.as_inner().get()
        }

        /// Return the underlying positive tick limit widened to `usize` (`1..=10_000`).
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                1 <= out && out <= MAX_SESSION_TICKS,
        {
            self.as_u16() as usize
        }

        /// Validate `raw` (`1..=10_000`) and construct a [`MaxTicks`].
        #[inline]
        #[must_use]
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Verus proves raw <= u16::MAX before narrowing to u16"
        )]
        pub fn try_from_usize(raw: usize) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= MAX_SESSION_TICKS) <==> out is Some,
                out matches Some(ticks) ==> ticks@ == raw,
        {
            if raw > u16::MAX as usize {
                return None;
            }
            let nz = NonZeroU16::new(raw as u16)?;
            Self::try_new(nz).ok()
        }
    }
}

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

/// Validated, canonicalized provider-scoped child environment passthrough opt-in.
///
/// Stores only validated POSIX environment variable **names** (never values):
/// - non-secret operational variable names (`--pass-env`, up to
///   [`symbiote_adapter_cli::MAX_OPERATIONAL_ENV_VARS`])
/// - explicit opt-in secret variable names (`--pass-secret-env`, up to
///   [`symbiote_adapter_cli::MAX_SECRET_ENV_VARS`])
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliEnvPassthrough {
    policy: ChildEnvPolicy,
}

impl CliEnvPassthrough {
    /// Construct an empty [`CliEnvPassthrough`] forwarding zero extra variables
    /// and zero secrets.
    #[inline]
    #[must_use]
    pub fn empty() -> Self {
        Self { policy: ChildEnvPolicy::minimal() }
    }

    /// Validate, deduplicate, and canonicalize explicit non-secret operational
    /// and opt-in secret environment variable **names**.
    ///
    /// # Errors
    ///
    /// Returns [`ChildEnvPolicyError`] when raw `operational_vars.len()` exceeds
    /// [`symbiote_adapter_cli::MAX_OPERATIONAL_ENV_VARS`] (`32`) or raw
    /// `secret_vars.len()` exceeds [`symbiote_adapter_cli::MAX_SECRET_ENV_VARS`] (`16`).
    pub fn try_new(
        operational_vars: Vec<OperationalEnvVarName>,
        secret_vars: Vec<SecretEnvVarName>,
    ) -> Result<Self, ChildEnvPolicyError> {
        ChildEnvPolicy::try_new(Vec::new(), operational_vars, secret_vars)
            .map(|policy| Self { policy })
    }

    /// Return `true` when neither extra operational variables nor secret
    /// variables are opted in.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.policy.operational_vars().is_empty() && self.policy.secret_vars().is_empty()
    }

    /// Borrow the canonical sorted slice of extra non-secret
    /// [`OperationalEnvVarName`] entries.
    #[inline]
    #[must_use]
    pub fn operational_vars(&self) -> &[OperationalEnvVarName] {
        self.policy.operational_vars()
    }

    /// Borrow the canonical sorted slice of explicit opt-in
    /// [`SecretEnvVarName`] entries.
    #[inline]
    #[must_use]
    pub fn secret_vars(&self) -> &[SecretEnvVarName] {
        self.policy.secret_vars()
    }

    /// Materialize the scoped [`ChildEnvPolicy`] for `provider`, combining
    /// `provider`'s default non-secret operational profiles with this opt-in's
    /// extra operational and secret variable names.
    #[must_use]
    pub fn for_provider(&self, provider: CliProviderKind) -> ChildEnvPolicy {
        let mut policy = self.policy.clone();
        match provider {
            CliProviderKind::Agy => {
                policy = policy
                    .with_profile(OperationalEnvProfile::NetworkProxy)
                    .with_profile(OperationalEnvProfile::CaBundle);
            }
            CliProviderKind::Codex => {
                policy = policy
                    .with_profile(OperationalEnvProfile::NetworkProxy)
                    .with_profile(OperationalEnvProfile::CaBundle)
                    .with_profile(OperationalEnvProfile::CodexConfig);
            }
        }
        policy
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

verin::verus! {
    /// Closed scheduler capacity selection for `run-plan`.
    ///
    /// Distinguishes an omitted `--capacity` flag ([`Self::Default`], which
    /// inherits persisted `plan_bindings.json` capacity on `--resume` or uses
    /// [`DEFAULT_PLAN_CAPACITY`] on fresh runs) from an explicit `--capacity <N>`
    /// selection ([`Self::Explicit`], which validates exact parity on `--resume`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum PlanCapacity {
        /// Inherit persisted `plan_bindings.json` capacity on `--resume`, or use
        /// [`DEFAULT_PLAN_CAPACITY`] (`2`) on fresh runs and `--dry-run`.
        Default,
        /// Explicitly requested scheduler [`Capacity`] (`1..=MAX_PLAN_CAPACITY`).
        Explicit(Capacity),
    }

    impl PlanCapacity {
        /// Resolve the effective [`Capacity`] for a fresh or dry-run invocation.
        #[inline]
        #[must_use]
        pub const fn resolve_fresh(self) -> (out: Capacity)
            ensures
                match self {
                    Self::Default => out@ == DEFAULT_PLAN_CAPACITY,
                    Self::Explicit(cap) => out == cap,
                },
        {
            match self {
                Self::Default => Capacity::const_new::<DEFAULT_PLAN_CAPACITY>(),
                Self::Explicit(cap) => cap,
            }
        }

        /// Resolve or validate the effective [`Capacity`] against a persisted session capacity.
        ///
        /// Returns `Ok(persisted)` when [`Self::Default`] is selected or when
        /// [`Self::Explicit`] matches `persisted`; returns `Err(cap)` when an
        /// explicit capacity conflicts with `persisted`.
        #[inline]
        pub const fn resolve_resumed(self, persisted: Capacity) -> (out: Result<Capacity, Capacity>)
            ensures
                match self {
                    Self::Default => out == Ok(persisted),
                    Self::Explicit(cap) => {
                        (cap@ == persisted@ ==> out == Ok(persisted))
                            && (cap@ != persisted@ ==> out == Err(cap))
                    }
                },
        {
            match self {
                Self::Default => Ok(persisted),
                Self::Explicit(cap) => {
                    if cap.as_u16() == persisted.as_u16() {
                        Ok(persisted)
                    } else {
                        Err(cap)
                    }
                }
            }
        }
    }
}

impl Default for PlanCapacity {
    #[inline]
    fn default() -> Self {
        Self::Default
    }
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

/// Fully parsed, validated CLI invocation ready for dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    /// Emit rendered CLI help text and exit with status `0`.
    Help(CliInfoText),
    /// Emit rendered CLI version text and exit with status `0`.
    Version(CliInfoText),
    /// Execute the hierarchical `WorkflowNet` dynamic `Splice` demo.
    #[cfg(feature = "sim")]
    Demo(DemoOptions),
    /// Execute a multi-seed chaos Deterministic Simulation Testing sweep.
    #[cfg(feature = "sim")]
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
    /// Watch a local Git ref and run budgeted verification passes over detached worktrees.
    Watch(WatchOptions),
    /// Run a read-only foreign `babl-f` cross-review against a pinned Git revision range.
    Review(ReviewOptions),
    /// Run `babl-f` promotion, alignment, compaction, and human-ruling workflows.
    BablF(BablFCommand),
}

/// Typed fail-closed error returned when CLI arguments violate grammar or bounds.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CliParseError {
    /// No subcommand argument was supplied.
    #[error("missing subcommand\n\n{}", usage_text())]
    MissingSubcommand,
    /// Leading subcommand argument is outside [`AppCommand`].
    #[error("unknown subcommand `{0}`\n\n{usage}", usage = usage_text())]
    UnknownSubcommand(String),
    /// A required positional argument was omitted.
    #[error("missing required argument `{0}`")]
    MissingPositionalArgument(&'static str),
    /// A subcommand received an unexpected argument or extra token.
    #[error("unexpected argument `{0}`")]
    UnexpectedArgument(String),
    /// A subcommand received an unrecognized flag.
    #[error("unknown flag `{0}`")]
    UnknownFlag(String),
    /// A single-value or non-repeatable flag was supplied more than once.
    #[error("flag `{0}` cannot be specified more than once")]
    DuplicateFlag(&'static str),
    /// Caller attempted to pass a secret credential through a CLI flag.
    ///
    /// Carries only the canonical static flag name so inline `=<secret>` values
    /// are unrepresentable in `Debug`, `Display`, and `stderr` diagnostics.
    #[error(
        "secret flag `{0}` is forbidden; pass credentials via OPENRESPONSES_API_KEY or OPENAI_API_KEY"
    )]
    SecretFlagForbidden(&'static str),
    /// A CLI argument contained invalid UTF-8 bytes.
    #[error("CLI argument contains invalid UTF-8")]
    InvalidUtf8Argument,
    /// A value-taking flag lacked its following value argument.
    #[error("missing value for `{0}`")]
    MissingFlagValue(&'static str),
    /// A flag value failed parsing or domain validation.
    #[error("invalid value `{value}` for `{flag}`: {detail}")]
    InvalidFlagValue {
        /// Flag name whose value failed validation.
        flag: &'static str,
        /// Rejected raw value string.
        value: String,
        /// Human-readable validation reason.
        detail: String,
    },
    /// A required flag was omitted from the invocation.
    #[error("missing required flag `{0}`")]
    MissingRequiredFlag(&'static str),
    /// Two mutually incompatible flags were supplied together.
    #[error("flags `{first}` and `{second}` cannot be combined")]
    ConflictingFlags {
        /// First conflicting flag name.
        first: &'static str,
        /// Second conflicting flag name.
        second: &'static str,
    },
    /// A flag is invalid for the selected [`ProviderChoice`].
    #[error("flag `{flag}` is not supported for provider `{}`", .provider.as_str())]
    UnsupportedFlagForProvider {
        /// Unsupported flag name.
        flag: &'static str,
        /// Selected provider backend.
        provider: ProviderChoice,
    },
}

/// Return concise CLI usage text listing all [`AppCommand`] subcommands and flags.
#[inline]
#[must_use]
pub const fn usage_text() -> &'static str {
    #[cfg(feature = "sim")]
    {
        concat!(
            "Usage: sym <command> [options]\n",
            "Commands:\n",
            "  demo     [--seed <u64>] [--chaos] [--json]\n",
            "  dst      [--start-seed <u64>] [--seeds <1..=100000>] [--json]\n",
            "  schema\n",
            "  run      --provider <agy|codex|openresponses> --goal <TEXT> [--model <NAME>] [--base-url <URL>] [--worker-mode <read-only|workspace-write>] [--pass-env <NAME>]... [--pass-secret-env <NAME>]... [--max-ticks <1..=10000>] [--json]\n",
            "  run-plan <plan.yaml> [--provider <agy|codex>] [--worker-mode <read-only|workspace-write>] [--pass-env <NAME>]... [--pass-secret-env <NAME>]... [--model <NAME>] [--capacity <1..=64>] [--filter <runnable|all|pending>] [--catalog <none|starter>] [--state-dir <DIR>] [--resume] [--dry-run] [--max-ticks <1..=10000>] [--poll-ms <1..=60000>] [--max-blocked-polls <1..=172800>] [--liveness-timeout-secs <1..=3600>] [--build-cache <disabled|sccache|target-dir:DIR>] [--gate-cmd <CMD>]... [--gate-spec <FILE>] [--max-task-tries <1..=8>] [--json]\n",
            "  status    <state-dir> [--json]\n",
            "  reconcile --state-dir <DIR> (--job <ID> | --all) --evidence <REASON> [--json]\n",
            "  watch     [--ref <REF>] [--repo <DIR>] [--scratch-dir <DIR>] [--signal-log <FILE>] [--poll-ms <1..=60000>] [--pass-budget-secs <1..=3600>] [--dst-seeds <1..=100000>] [--max-passes <1..=4>] [--continuous] [--cov-probe-every <1..=10000>] [--mutants-probe-every <1..=10000>] [--max-window-budget-ms <1..=86400000>] [--once | --max-cycles <1..=100000>] [--json]\n",
            "  review    --pack <PATH> --rev <BASE..HEAD> --stratum <L1|L2|L3|L4> [--output-log <PATH>] [--preferences <PATH>] [--json]\n",
            "  babl-f    <report|propose|decide|backtest> [--signal-log <FILE>] [--repo <DIR>] [options] [--json]",
        )
    }
    #[cfg(not(feature = "sim"))]
    {
        concat!(
            "Usage: sym <command> [options]\n",
            "Commands:\n",
            "  schema\n",
            "  run      --provider <agy|codex|openresponses> --goal <TEXT> [--model <NAME>] [--base-url <URL>] [--worker-mode <read-only|workspace-write>] [--pass-env <NAME>]... [--pass-secret-env <NAME>]... [--max-ticks <1..=10000>] [--json]\n",
            "  run-plan <plan.yaml> [--provider <agy|codex>] [--worker-mode <read-only|workspace-write>] [--pass-env <NAME>]... [--pass-secret-env <NAME>]... [--model <NAME>] [--capacity <1..=64>] [--filter <runnable|all|pending>] [--catalog <none|starter>] [--state-dir <DIR>] [--resume] [--dry-run] [--max-ticks <1..=10000>] [--poll-ms <1..=60000>] [--max-blocked-polls <1..=172800>] [--liveness-timeout-secs <1..=3600>] [--build-cache <disabled|sccache|target-dir:DIR>] [--gate-cmd <CMD>]... [--gate-spec <FILE>] [--max-task-tries <1..=8>] [--json]\n",
            "  status    <state-dir> [--json]\n",
            "  reconcile --state-dir <DIR> (--job <ID> | --all) --evidence <REASON> [--json]\n",
            "  watch     [--ref <REF>] [--repo <DIR>] [--scratch-dir <DIR>] [--signal-log <FILE>] [--poll-ms <1..=60000>] [--pass-budget-secs <1..=3600>] [--dst-seeds <1..=100000>] [--max-passes <1..=4>] [--continuous] [--cov-probe-every <1..=10000>] [--mutants-probe-every <1..=10000>] [--max-window-budget-ms <1..=86400000>] [--once | --max-cycles <1..=100000>] [--json]\n",
            "  review    --pack <PATH> --rev <BASE..HEAD> --stratum <L1|L2|L3|L4> [--output-log <PATH>] [--preferences <PATH>] [--json]\n",
            "  babl-f    <report|propose|decide|backtest> [--signal-log <FILE>] [--repo <DIR>] [options] [--json]",
        )
    }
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
    /// Run the hierarchical dynamic-splice workflow simulation demo.
    #[cfg(feature = "sim")]
    Demo(ClapDemoArgs),
    /// Run a multi-seed chaos deterministic simulation sweep.
    #[cfg(feature = "sim")]
    Dst(ClapDstArgs),
    /// Emit the structured provider response JSON Schema.
    Schema,
    /// Run a live provider workflow session.
    Run(ClapRunArgs),
    /// Compile and run a plan.yaml workflow through concurrent CLI workers.
    #[command(name = "run-plan")]
    RunPlan(ClapRunPlanArgs),
    /// Inspect a durable session state directory read-only.
    Status(ClapStatusArgs),
    /// Reconcile stranded in-doubt jobs with explicit operator retry evidence.
    Reconcile(ClapReconcileArgs),
    /// Watch a local Git ref and run budgeted verification passes over detached worktrees.
    Watch(ClapWatchArgs),
    /// Run a read-only foreign babl-f cross-review against a pinned Git revision range.
    Review(ClapReviewArgs),
    /// Run babl-f promotion, alignment, compaction, and human-ruling workflows.
    #[command(name = "babl-f")]
    BablF(ClapBablFArgs),
}

#[cfg(feature = "sim")]
#[derive(Args, Debug)]
struct ClapDemoArgs {
    /// Explicit seed for the hierarchical workflow simulation demo.
    #[arg(long, value_parser = parse_sim_seed_value)]
    seed: Option<SimSeed>,
    /// Enable deterministic chaos fault injection.
    #[arg(long, action = ArgAction::SetTrue)]
    chaos: bool,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

#[cfg(feature = "sim")]
#[derive(Args, Debug)]
struct ClapDstArgs {
    /// Starting seed for the multi-seed deterministic simulation sweep.
    #[arg(long = "start-seed", value_parser = parse_sim_seed_value)]
    start_seed: Option<SimSeed>,
    /// Number of consecutive seeds to run under chaos faults (1..=100000).
    #[arg(long, value_parser = parse_seed_count_value)]
    seeds: Option<SeedCount>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

#[derive(Args, Debug)]
struct ClapRunArgs {
    /// Provider backend to execute (agy, codex, openresponses).
    #[arg(long, required = true, value_parser = parse_provider_choice_value)]
    provider: ProviderChoice,
    /// Initial goal text for the workflow session.
    #[arg(long, required = true, value_parser = parse_goal_text_value)]
    goal: GoalText,
    /// Optional model identifier forwarded to the provider.
    #[arg(long, value_parser = parse_model_name_value)]
    model: Option<ModelName>,
    #[arg(
        long = "base-url",
        help = "Optional OpenResponses endpoint base URL (openresponses provider only).",
        value_parser = parse_endpoint_url_value
    )]
    base_url: Option<EndpointUrl>,
    /// Sandbox execution mode for local CLI providers (read-only, workspace-write).
    #[arg(long = "worker-mode", value_parser = parse_worker_mode_value)]
    worker_mode: Option<CliExecutionMode>,
    /// Forward an extra non-secret environment variable name to the provider process (repeatable; name only).
    #[arg(
        long = "pass-env",
        value_name = "NAME",
        action = ArgAction::Append,
        value_parser = parse_operational_env_var_name_value
    )]
    pass_env: Vec<OperationalEnvVarName>,
    /// Forward a declared secret environment variable name strictly to the active provider process (repeatable; name only).
    #[arg(
        long = "pass-secret-env",
        value_name = "NAME",
        action = ArgAction::Append,
        value_parser = parse_secret_env_var_name_value
    )]
    pass_secret_env: Vec<SecretEnvVarName>,
    /// Maximum execution tick budget before halting (1..=10000).
    #[arg(long = "max-ticks", value_parser = parse_max_ticks_clap)]
    max_ticks: Option<MaxTicks>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

#[derive(Args, Debug)]
struct ClapRunPlanArgs {
    /// Path to the plan.yaml file.
    #[arg(value_name = "plan.yaml", value_parser = parse_plan_path_value)]
    plan_path: PlanPath,
    /// Local CLI provider backend (agy, codex).
    #[arg(long, value_parser = parse_cli_provider_choice_value)]
    provider: Option<CliProviderChoice>,
    /// Sandbox execution mode for local CLI workers (read-only, workspace-write).
    #[arg(long = "worker-mode", value_parser = parse_worker_mode_value)]
    worker_mode: Option<CliExecutionMode>,
    /// Forward an extra non-secret environment variable name to the provider process (repeatable; name only).
    #[arg(
        long = "pass-env",
        value_name = "NAME",
        action = ArgAction::Append,
        value_parser = parse_operational_env_var_name_value
    )]
    pass_env: Vec<OperationalEnvVarName>,
    /// Forward a declared secret environment variable name strictly to the active provider process (repeatable; name only).
    #[arg(
        long = "pass-secret-env",
        value_name = "NAME",
        action = ArgAction::Append,
        value_parser = parse_secret_env_var_name_value
    )]
    pass_secret_env: Vec<SecretEnvVarName>,
    /// Optional model identifier forwarded to the CLI provider.
    #[arg(long, value_parser = parse_model_name_value)]
    model: Option<ModelName>,
    /// Concurrent job admission capacity (1..=64).
    #[arg(long, value_parser = parse_plan_capacity_clap)]
    capacity: Option<Capacity>,
    /// Task subset filter applied before compilation (runnable, all, pending).
    #[arg(long, value_parser = parse_plan_filter_value)]
    filter: Option<PlanFilterMode>,
    /// Built-in workflow pattern catalog for dynamic expansion (none, starter).
    #[arg(long, value_parser = parse_catalog_mode_value)]
    catalog: Option<CatalogMode>,
    /// Durable session state directory path.
    #[arg(long = "state-dir", value_parser = parse_state_dir_value)]
    state_dir: Option<StateDirPath>,
    /// Reopen an existing --state-dir and recover saved session state.
    #[arg(long, action = ArgAction::SetTrue)]
    resume: bool,
    /// Parse, filter, compile, and validate task bindings without spawning workers or writing files.
    #[arg(long = "dry-run", action = ArgAction::SetTrue)]
    dry_run: bool,
    /// Maximum workflow tick budget (1..=10000).
    #[arg(long = "max-ticks", value_parser = parse_max_ticks_clap)]
    max_ticks: Option<MaxTicks>,
    /// Sleep duration in milliseconds between waiting polls while jobs are running (1..=60000).
    #[arg(long = "poll-ms", value_parser = parse_poll_ms_clap)]
    poll_ms: Option<PollIntervalMs>,
    /// Maximum consecutive waiting polls without progress before timing out (1..=172800).
    #[arg(long = "max-blocked-polls", value_parser = parse_max_blocked_polls_clap)]
    max_blocked_polls: Option<MaxBlockedPolls>,
    /// Worker liveness timeout in seconds before terminating silent workers (1..=3600).
    #[arg(long = "liveness-timeout-secs", value_parser = parse_liveness_timeout_secs_clap)]
    liveness_timeout_secs: Option<LivenessTimeoutSecs>,
    /// Shared Rust build cache mode for worker environments (disabled, sccache, target-dir:DIR).
    #[arg(long = "build-cache", value_parser = parse_build_cache_clap)]
    build_cache: Option<SharedBuildCacheMode>,
    /// External verification gate command executed by Symbiote after a task done claim (repeatable; outside worker directories).
    #[arg(
        long = "gate-cmd",
        value_name = "CMD",
        action = ArgAction::Append,
        value_parser = parse_gate_cmd_clap
    )]
    gate_cmd: Vec<GateCommandLine>,
    /// Path to an external verification gate JSON manifest file located outside worker directories.
    #[arg(long = "gate-spec", value_name = "FILE", value_parser = parse_gate_spec_clap)]
    gate_spec: Option<GateSpecPath>,
    /// Maximum bounded work-gate attempts per task when external gates are configured (1..=8, default 3).
    #[arg(long = "max-task-tries", value_parser = parse_max_task_tries_clap)]
    max_task_tries: Option<MaxTaskTries>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

#[derive(Args, Debug)]
struct ClapStatusArgs {
    /// Durable session state directory to inspect read-only.
    #[arg(value_name = "state-dir", value_parser = parse_state_dir_value)]
    state_dir: StateDirPath,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

#[derive(Args, Debug)]
struct ClapReconcileArgs {
    /// Durable session state directory to reconcile.
    #[arg(long = "state-dir", required = true, value_parser = parse_state_dir_value)]
    state_dir: StateDirPath,
    /// Reconcile one specific job ID (positive integer).
    #[arg(long, value_parser = parse_job_id_value)]
    job: Option<JobId>,
    /// Reconcile every in-doubt or orphaned active job in ascending job ID order.
    #[arg(long, action = ArgAction::SetTrue)]
    all: bool,
    /// Explicit operator rationale confirming external worker non-ownership.
    #[arg(long, required = true, value_parser = parse_reconcile_evidence_value)]
    evidence: ReconcileEvidence,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

#[derive(Args, Debug)]
struct ClapWatchArgs {
    /// Local Git ref watched for new commits (default: main).
    #[arg(long = "ref", default_value = DEFAULT_WATCH_REF, value_parser = parse_git_ref_name_value)]
    git_ref: GitRefName,
    /// Path to the watched local Git repository (default: .).
    #[arg(long = "repo", default_value = DEFAULT_WATCH_REPO, value_parser = parse_watch_repo_path_value)]
    repo: WatchRepoPath,
    /// Optional scratch directory holding detached worktrees and isolated Cargo target dirs.
    #[arg(long = "scratch-dir", value_parser = parse_watch_scratch_dir_value)]
    scratch_dir: Option<WatchScratchDir>,
    /// Optional path to the append-only babl-f JSONL signal log.
    #[arg(long = "signal-log", value_parser = parse_watch_signal_log_path_value)]
    signal_log: Option<WatchSignalLogPath>,
    /// Sleep duration in milliseconds between idle ref polls (1..=60000).
    #[arg(long = "poll-ms", value_parser = parse_poll_ms_clap)]
    poll_ms: Option<PollIntervalMs>,
    /// Wall-clock budget in seconds per verification pass (1..=3600).
    #[arg(long = "pass-budget-secs", value_parser = parse_watch_pass_budget_secs_clap)]
    pass_budget_secs: Option<WatchPassBudgetSecs>,
    /// Bounded DST seed count passed to cargo xtask dst --profile bounded (1..=100000).
    #[arg(long = "dst-seeds", value_parser = parse_seed_count_value)]
    dst_seeds: Option<SeedCount>,
    /// Maximum verification passes per commit (1..=4: verify, dst, dst-cov, dst-mutants).
    #[arg(long = "max-passes", value_parser = parse_watch_max_passes_clap)]
    max_passes: Option<WatchMaxPasses>,
    /// Enable continuous idle state-space exploration across non-overlapping seed windows.
    #[arg(long, action = ArgAction::SetTrue)]
    continuous: bool,
    /// Periodic dst-cov plateau probe cadence in exploration windows (1..=10000).
    #[arg(long = "cov-probe-every", value_parser = parse_watch_probe_cadence_clap)]
    cov_probe_every: Option<WatchProbeCadence>,
    /// Periodic diff-scoped dst-mutants probe cadence in exploration windows (1..=10000).
    #[arg(long = "mutants-probe-every", value_parser = parse_watch_probe_cadence_clap)]
    mutants_probe_every: Option<WatchProbeCadence>,
    /// Maximum total wall-clock budget in milliseconds per exploration cycle (1..=86400000).
    #[arg(long = "max-window-budget-ms", value_parser = parse_watch_window_budget_ms_clap)]
    max_window_budget_ms: Option<WatchWindowBudgetMs>,
    /// Evaluate the current ref tip once and exit cleanly.
    #[arg(long, action = ArgAction::SetTrue)]
    once: bool,
    /// Maximum poll cycles to execute before exiting cleanly (1..=100000).
    #[arg(long = "max-cycles", value_parser = parse_watch_max_cycles_clap)]
    max_cycles: Option<WatchMaxCycles>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

#[derive(Args, Debug)]
struct ClapReviewArgs {
    /// Path to a babl-f.pack.yaml manifest or pack directory.
    #[arg(long, required = true, value_parser = parse_pack_manifest_path_value)]
    pack: PackManifestPath,
    /// Pinned two-dot Git revision range (BASE..HEAD).
    #[arg(long, required = true, value_parser = parse_revision_range_value)]
    rev: RevisionRange,
    /// Active `WorkStratum` to load and review (L1, L2, L3, L4).
    #[arg(long, required = true, value_parser = parse_work_stratum_value)]
    stratum: WorkStratum,
    /// Optional append-only babl-f JSONL signal log output path.
    #[arg(long = "output-log", value_parser = parse_review_signal_log_path_value)]
    output_log: Option<ReviewSignalLogPath>,
    /// Optional local engineering preferences Markdown file path.
    #[arg(long, value_parser = parse_preferences_path_value)]
    preferences: Option<PreferencesPath>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

#[derive(Args, Debug)]
struct ClapBablFArgs {
    #[command(subcommand)]
    subcommand: ClapBablFSubcommand,
}

#[derive(Subcommand, Debug)]
enum ClapBablFSubcommand {
    /// Inspect causal signal clusters, preference alignment, and orthogonal challenges read-only.
    Report(ClapBablFReportArgs),
    /// Rank promotion and compaction proposals alongside orthogonal challenges.
    Propose(ClapBablFProposeArgs),
    /// Record an explicit human ruling and preference transition into the causal signal log.
    Decide(ClapBablFDecideArgs),
    /// Backtest a candidate detector against `<fix-commit>~1` and `<fix-commit>` in detached worktrees.
    Backtest(ClapBablFBacktestArgs),
}

#[derive(Args, Debug)]
struct ClapBablFReportArgs {
    /// Local Git repository path used when --signal-log is omitted (default: .).
    #[arg(long = "repo", default_value = DEFAULT_WATCH_REPO, value_parser = parse_watch_repo_path_value)]
    repo: WatchRepoPath,
    /// Optional explicit path to the append-only babl-f JSONL causal signal log.
    #[arg(long = "signal-log", value_parser = parse_review_signal_log_path_value)]
    signal_log: Option<ReviewSignalLogPath>,
    /// Optional local engineering preferences Markdown file path.
    #[arg(long, value_parser = parse_preferences_path_value)]
    preferences: Option<PreferencesPath>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

#[derive(Args, Debug)]
struct ClapBablFProposeArgs {
    /// Local Git repository path used when --signal-log is omitted (default: .).
    #[arg(long = "repo", default_value = DEFAULT_WATCH_REPO, value_parser = parse_watch_repo_path_value)]
    repo: WatchRepoPath,
    /// Optional explicit path to the append-only babl-f JSONL causal signal log.
    #[arg(long = "signal-log", value_parser = parse_review_signal_log_path_value)]
    signal_log: Option<ReviewSignalLogPath>,
    /// Optional local engineering preferences Markdown file path.
    #[arg(long, value_parser = parse_preferences_path_value)]
    preferences: Option<PreferencesPath>,
    /// Optional explicit 40-hex Git commit OID stamped on synthesized proposals.
    #[arg(long, value_parser = parse_git_oid_value)]
    commit: Option<GitOid>,
    /// Append newly synthesized proposal signals durably to --signal-log.
    #[arg(long, action = ArgAction::SetTrue)]
    record: bool,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

#[derive(Args, Debug)]
struct ClapBablFDecideArgs {
    /// Local Git repository path used when --signal-log is omitted (default: .).
    #[arg(long = "repo", default_value = DEFAULT_WATCH_REPO, value_parser = parse_watch_repo_path_value)]
    repo: WatchRepoPath,
    /// Optional explicit path to the append-only babl-f JSONL causal signal log.
    #[arg(long = "signal-log", value_parser = parse_review_signal_log_path_value)]
    signal_log: Option<ReviewSignalLogPath>,
    /// Causal parent event identifier to rule on (producer:seq).
    #[arg(long, required = true, value_parser = parse_event_id_arg)]
    target: EventId,
    /// Explicit human verdict (accept, modify, supersede, reject, contest, defer).
    #[arg(long, required = true, value_parser = parse_human_verdict_arg)]
    verdict: HumanVerdict,
    /// Bounded human rationale explaining the ruling.
    #[arg(long, required = true, value_parser = parse_rationale_text_value)]
    rationale: RationaleText,
    /// Optional local engineering preferences Markdown file path.
    #[arg(long, value_parser = parse_preferences_path_value)]
    preferences: Option<PreferencesPath>,
    /// Optional explicit 40-hex Git commit OID stamped on the human ruling signal.
    #[arg(long, value_parser = parse_git_oid_value)]
    commit: Option<GitOid>,
    /// Optional older preference rule identifier superseded or retired by this ruling.
    #[arg(long, value_parser = parse_rule_id_value)]
    supersedes: Option<RuleId>,
    /// Prevailing rule identifier for a trade-off case study.
    #[arg(long = "winning-rule", value_parser = parse_rule_id_value)]
    winning_rule: Option<RuleId>,
    /// Yielding rule identifier for a trade-off case study.
    #[arg(long = "yielding-rule", value_parser = parse_rule_id_value)]
    yielding_rule: Option<RuleId>,
    /// Rationale explaining why the winning rule prevailed in the trade-off case study.
    #[arg(long = "trade-off-why", value_parser = parse_rationale_text_value)]
    trade_off_why: Option<RationaleText>,
    /// Situational context for the trade-off case study.
    #[arg(long = "trade-off-context", value_parser = parse_rationale_text_value)]
    trade_off_context: Option<RationaleText>,
    /// Stronger replacement prevention layer for a retirement mutation exit check.
    #[arg(long = "replacement-layer", value_parser = parse_prevention_layer_value)]
    replacement_layer: Option<PreventionLayer>,
    /// Weaker retired prevention layer for a retirement mutation exit check.
    #[arg(long = "retired-layer", value_parser = parse_prevention_layer_value)]
    retired_layer: Option<PreventionLayer>,
    /// Number of mutants evaluated by the retirement mutation exit check.
    #[arg(long = "mutants-tested", value_parser = parse_u32_value)]
    mutants_tested: Option<u32>,
    /// Number of mutants killed by the retirement mutation exit check.
    #[arg(long = "mutants-killed", value_parser = parse_u32_value)]
    mutants_killed: Option<u32>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

#[derive(Args, Debug)]
struct ClapBablFBacktestArgs {
    /// Exact Git fix commit OID whose `<fix-commit>~1` parent and `<fix-commit>` tip are evaluated.
    #[arg(long, required = true, value_parser = parse_git_oid_value)]
    fix: GitOid,
    /// Candidate detector specification (Clippy lint, ast-grep rule/pattern, verify check, or test filter).
    #[arg(long, required = true, value_parser = parse_candidate_spec_value)]
    candidate: CandidateSpec,
    /// Closed detector mechanism evaluated by this backtest.
    #[arg(long, value_parser = parse_candidate_detector_kind_arg)]
    kind: Option<CandidateDetectorKind>,
    /// Optional explicit candidate rule identifier (derived deterministically when omitted).
    #[arg(long = "rule-id", value_parser = parse_rule_id_value)]
    rule_id: Option<RuleId>,
    /// Local Git repository path (default ".").
    #[arg(long, default_value = DEFAULT_BACKTEST_REPO, value_parser = parse_watch_repo_path_value)]
    repo: WatchRepoPath,
    /// Optional scratch root for detached worktrees and isolated target directories.
    #[arg(long = "scratch-dir", value_parser = parse_watch_scratch_dir_value)]
    scratch_dir: Option<WatchScratchDir>,
    /// Optional explicit path to the append-only babl-f JSONL causal signal log.
    #[arg(long = "signal-log", value_parser = parse_review_signal_log_path_value)]
    signal_log: Option<ReviewSignalLogPath>,
    /// Per-command wall-clock timeout in seconds (1..=3600, default 300).
    #[arg(long = "timeout-secs", value_parser = parse_backtest_timeout_secs_value)]
    timeout_secs: Option<CliTimeoutSecs>,
    /// Governing Work Stratum for the backtest observation (default L2).
    #[arg(long, value_parser = parse_work_stratum_value)]
    stratum: Option<WorkStratum>,
    /// Repeatable affected workspace crate names bound to this observation.
    #[arg(long = "crate", action = ArgAction::Append, value_parser = parse_crate_name_value)]
    crates: Vec<CrateName>,
    /// Repeatable linked Gherkin requirement tags bound to this observation.
    #[arg(long = "tag", action = ArgAction::Append, value_parser = parse_requirement_tag_value)]
    tags: Vec<RequirementTag>,
    /// Opt-in sandboxed burn-down mode (disabled, queue-plan-task, draft-branch).
    #[arg(long, value_parser = parse_burndown_mode_arg)]
    burndown: Option<BurndownMode>,
    /// Optional plan.yaml path used when --burndown queue-plan-task is enabled.
    #[arg(long = "plan-file", value_parser = parse_plan_path_value)]
    plan_file: Option<PlanPath>,
    /// Isolated draft branch name required when --burndown draft-branch is enabled.
    #[arg(long = "draft-branch", value_parser = parse_draft_branch_name_value)]
    draft_branch: Option<DraftBranchName>,
    /// Autofix rewrite tool used when --burndown draft-branch is enabled.
    #[arg(long = "autofix-tool", value_parser = parse_autofix_tool_kind_arg)]
    autofix_tool: Option<AutofixToolKind>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

#[cfg(feature = "sim")]
fn parse_sim_seed_value(raw: &str) -> Result<SimSeed, String> {
    raw.parse::<u64>().map(SimSeed::new).map_err(|err| err.to_string())
}

fn parse_seed_count_value(raw: &str) -> Result<SeedCount, String> {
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

fn parse_poll_ms_clap(raw: &str) -> Result<PollIntervalMs, String> {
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

fn parse_git_ref_name_value(raw: &str) -> Result<GitRefName, String> {
    GitRefName::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_watch_repo_path_value(raw: &str) -> Result<WatchRepoPath, String> {
    WatchRepoPath::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_watch_scratch_dir_value(raw: &str) -> Result<WatchScratchDir, String> {
    WatchScratchDir::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_watch_signal_log_path_value(raw: &str) -> Result<WatchSignalLogPath, String> {
    WatchSignalLogPath::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_watch_pass_budget_secs_clap(raw: &str) -> Result<WatchPassBudgetSecs, String> {
    WatchPassBudgetSecs::from_str(raw).map_err(|err| err.to_string())
}

fn parse_watch_max_passes_clap(raw: &str) -> Result<WatchMaxPasses, String> {
    WatchMaxPasses::from_str(raw).map_err(|err| err.to_string())
}

fn parse_watch_max_cycles_clap(raw: &str) -> Result<WatchMaxCycles, String> {
    WatchMaxCycles::from_str(raw).map_err(|err| err.to_string())
}

fn parse_watch_probe_cadence_clap(raw: &str) -> Result<WatchProbeCadence, String> {
    WatchProbeCadence::from_str(raw).map_err(|err| err.to_string())
}

fn parse_watch_window_budget_ms_clap(raw: &str) -> Result<WatchWindowBudgetMs, String> {
    WatchWindowBudgetMs::from_str(raw).map_err(|err| err.to_string())
}

fn parse_pack_manifest_path_value(raw: &str) -> Result<PackManifestPath, String> {
    PackManifestPath::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_revision_range_value(raw: &str) -> Result<RevisionRange, String> {
    RevisionRange::parse(raw).map_err(|err| err.to_string())
}

fn parse_work_stratum_value(raw: &str) -> Result<WorkStratum, String> {
    WorkStratum::parse(raw).map_err(|_| "expected one of: L1, L2, L3, L4".to_owned())
}

fn parse_review_signal_log_path_value(raw: &str) -> Result<ReviewSignalLogPath, String> {
    ReviewSignalLogPath::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_preferences_path_value(raw: &str) -> Result<PreferencesPath, String> {
    PreferencesPath::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_git_oid_value(raw: &str) -> Result<GitOid, String> {
    GitOid::try_new(raw).map_err(|err| err.to_string())
}

fn parse_rule_id_value(raw: &str) -> Result<RuleId, String> {
    RuleId::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_rationale_text_value(raw: &str) -> Result<RationaleText, String> {
    RationaleText::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_prevention_layer_value(raw: &str) -> Result<PreventionLayer, String> {
    PreventionLayer::parse(raw).map_err(|_| {
        "expected one of: type_shape, boundary_proof, deterministic_tool, evaluation, guidance"
            .to_owned()
    })
}

fn parse_u32_value(raw: &str) -> Result<u32, String> {
    raw.parse::<u32>().map_err(|err| err.to_string())
}

fn parse_candidate_spec_value(raw: &str) -> Result<CandidateSpec, String> {
    CandidateSpec::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_backtest_timeout_secs_value(raw: &str) -> Result<CliTimeoutSecs, String> {
    CliTimeoutSecs::from_str(raw).map_err(|err| err.to_string())
}

fn parse_crate_name_value(raw: &str) -> Result<CrateName, String> {
    CrateName::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_requirement_tag_value(raw: &str) -> Result<RequirementTag, String> {
    RequirementTag::parse(raw).map_err(|err| err.to_string())
}

fn parse_draft_branch_name_value(raw: &str) -> Result<DraftBranchName, String> {
    DraftBranchName::try_new(raw.to_owned()).map_err(|err| err.to_string())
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
        #[cfg(feature = "sim")]
        "--seed" => "--seed",
        #[cfg(feature = "sim")]
        "--chaos" => "--chaos",
        "--json" => "--json",
        #[cfg(feature = "sim")]
        "--start-seed" => "--start-seed",
        #[cfg(feature = "sim")]
        "--seeds" => "--seeds",
        "--provider" => "--provider",
        "--goal" => "--goal",
        "--model" => "--model",
        "--base-url" => "--base-url",
        "--worker-mode" => "--worker-mode",
        "--pass-env" => "--pass-env",
        "--pass-secret-env" => "--pass-secret-env",
        "--max-ticks" => "--max-ticks",
        "--capacity" => "--capacity",
        "--filter" => "--filter",
        "--catalog" => "--catalog",
        "--state-dir" => "--state-dir",
        "--resume" => "--resume",
        "--dry-run" => "--dry-run",
        "--poll-ms" => "--poll-ms",
        "--max-blocked-polls" => "--max-blocked-polls",
        "--liveness-timeout-secs" => "--liveness-timeout-secs",
        "--build-cache" => "--build-cache",
        "--gate-cmd" => "--gate-cmd",
        "--gate-spec" => "--gate-spec",
        "--max-task-tries" => "--max-task-tries",
        "--job" => "--job",
        "--all" => "--all",
        "--evidence" => "--evidence",
        "--ref" => "--ref",
        "--repo" => "--repo",
        "--scratch-dir" => "--scratch-dir",
        "--signal-log" => "--signal-log",
        "--pass-budget-secs" => "--pass-budget-secs",
        "--dst-seeds" => "--dst-seeds",
        "--max-passes" => "--max-passes",
        "--continuous" => "--continuous",
        "--cov-probe-every" => "--cov-probe-every",
        "--mutants-probe-every" => "--mutants-probe-every",
        "--max-window-budget-ms" => "--max-window-budget-ms",
        "--once" => "--once",
        "--max-cycles" => "--max-cycles",
        "--pack" => "--pack",
        "--rev" => "--rev",
        "--stratum" => "--stratum",
        "--output-log" => "--output-log",
        "--preferences" => "--preferences",
        "--commit" => "--commit",
        "--record" => "--record",
        "--target" => "--target",
        "--verdict" => "--verdict",
        "--rationale" => "--rationale",
        "--supersedes" => "--supersedes",
        "--winning-rule" => "--winning-rule",
        "--yielding-rule" => "--yielding-rule",
        "--trade-off-why" => "--trade-off-why",
        "--trade-off-context" => "--trade-off-context",
        "--replacement-layer" => "--replacement-layer",
        "--retired-layer" => "--retired-layer",
        "--mutants-tested" => "--mutants-tested",
        "--mutants-killed" => "--mutants-killed",
        "--fix" => "--fix",
        "--candidate" => "--candidate",
        "--kind" => "--kind",
        "--rule-id" => "--rule-id",
        "--timeout-secs" => "--timeout-secs",
        "--crate" => "--crate",
        "--tag" => "--tag",
        "--burndown" => "--burndown",
        "--plan-file" => "--plan-file",
        "--draft-branch" => "--draft-branch",
        "--autofix-tool" => "--autofix-tool",
        "<plan.yaml>" => "<plan.yaml>",
        "<state-dir>" => "<state-dir>",
        _ => "<argument>",
    }
}

fn try_cli_info_text(raw: String) -> Result<CliInfoText, CliParseError> {
    CliInfoText::try_new(raw).map_err(|err| CliParseError::UnexpectedArgument(err.to_string()))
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
    try_cli_info_text(trimmed)
}

fn value_taking_flag_name(token: &str) -> Option<&'static str> {
    match token {
        #[cfg(feature = "sim")]
        "--seed" => Some("--seed"),
        #[cfg(feature = "sim")]
        "--start-seed" => Some("--start-seed"),
        #[cfg(feature = "sim")]
        "--seeds" => Some("--seeds"),
        "--provider" => Some("--provider"),
        "--goal" => Some("--goal"),
        "--model" => Some("--model"),
        "--base-url" => Some("--base-url"),
        "--worker-mode" => Some("--worker-mode"),
        "--pass-env" => Some("--pass-env"),
        "--pass-secret-env" => Some("--pass-secret-env"),
        "--max-ticks" => Some("--max-ticks"),
        "--capacity" => Some("--capacity"),
        "--filter" => Some("--filter"),
        "--catalog" => Some("--catalog"),
        "--state-dir" => Some("--state-dir"),
        "--poll-ms" => Some("--poll-ms"),
        "--max-blocked-polls" => Some("--max-blocked-polls"),
        "--liveness-timeout-secs" => Some("--liveness-timeout-secs"),
        "--build-cache" => Some("--build-cache"),
        "--gate-cmd" => Some("--gate-cmd"),
        "--gate-spec" => Some("--gate-spec"),
        "--max-task-tries" => Some("--max-task-tries"),
        "--job" => Some("--job"),
        "--evidence" => Some("--evidence"),
        "--ref" => Some("--ref"),
        "--repo" => Some("--repo"),
        "--scratch-dir" => Some("--scratch-dir"),
        "--signal-log" => Some("--signal-log"),
        "--pass-budget-secs" => Some("--pass-budget-secs"),
        "--dst-seeds" => Some("--dst-seeds"),
        "--max-passes" => Some("--max-passes"),
        "--cov-probe-every" => Some("--cov-probe-every"),
        "--mutants-probe-every" => Some("--mutants-probe-every"),
        "--max-window-budget-ms" => Some("--max-window-budget-ms"),
        "--max-cycles" => Some("--max-cycles"),
        "--pack" => Some("--pack"),
        "--rev" => Some("--rev"),
        "--stratum" => Some("--stratum"),
        "--output-log" => Some("--output-log"),
        "--preferences" => Some("--preferences"),
        "--commit" => Some("--commit"),
        "--target" => Some("--target"),
        "--verdict" => Some("--verdict"),
        "--rationale" => Some("--rationale"),
        "--supersedes" => Some("--supersedes"),
        "--winning-rule" => Some("--winning-rule"),
        "--yielding-rule" => Some("--yielding-rule"),
        "--trade-off-why" => Some("--trade-off-why"),
        "--trade-off-context" => Some("--trade-off-context"),
        "--replacement-layer" => Some("--replacement-layer"),
        "--retired-layer" => Some("--retired-layer"),
        "--mutants-tested" => Some("--mutants-tested"),
        "--mutants-killed" => Some("--mutants-killed"),
        "--fix" => Some("--fix"),
        "--candidate" => Some("--candidate"),
        "--kind" => Some("--kind"),
        "--rule-id" => Some("--rule-id"),
        "--timeout-secs" => Some("--timeout-secs"),
        "--crate" => Some("--crate"),
        "--tag" => Some("--tag"),
        "--burndown" => Some("--burndown"),
        "--plan-file" => Some("--plan-file"),
        "--draft-branch" => Some("--draft-branch"),
        "--autofix-tool" => Some("--autofix-tool"),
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

fn is_redacted_value_flag(flag: &str) -> bool {
    matches!(flag, "--pass-env" | "--pass-secret-env")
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
                Some(val) => {
                    let (safe_value, detail) = if is_redacted_value_flag(flag) {
                        ("<redacted>".to_owned(), "invalid environment variable name".to_owned())
                    } else {
                        (val, err.to_string())
                    };
                    Err(CliParseError::InvalidFlagValue { flag, value: safe_value, detail })
                }
            }
        }
        ErrorKind::ValueValidation => {
            let raw_arg = err.get(ContextKind::InvalidArg).map_or_default(ToString::to_string);
            let flag = canonical_flag_name(&raw_arg);
            let value = if is_redacted_value_flag(flag) {
                "<redacted>".to_owned()
            } else {
                err.get(ContextKind::InvalidValue).map_or_default(ToString::to_string)
            };
            let detail = err.source().map_or_else(
                || {
                    if is_redacted_value_flag(flag) {
                        "invalid environment variable name".to_owned()
                    } else {
                        err.to_string()
                    }
                },
                ToString::to_string,
            );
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
    parse_cli_args_os_vec(raw_args)
}

fn parse_cli_args_os_vec(raw_args: Vec<OsString>) -> Result<CliCommand, CliParseError> {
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
        #[cfg(feature = "sim")]
        ClapCommand::Demo(args) => Ok(CliCommand::Demo(DemoOptions {
            seed: args.seed.unwrap_or(SimSeed::new(DEFAULT_SEED)),
            mode: if args.chaos { DemoMode::Chaos } else { DemoMode::Clean },
            format: if args.json { OutputFormat::Json } else { OutputFormat::Text },
        })),
        #[cfg(feature = "sim")]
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
            Ok(CliCommand::Run(RunOptions {
                provider: args.provider,
                goal: args.goal,
                model: args.model,
                base_url: args.base_url,
                worker_mode: args.worker_mode.unwrap_or(CliExecutionMode::ReadOnly),
                env_passthrough,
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
        ClapCommand::Watch(args) => build_watch_options(args).map(CliCommand::Watch),
        ClapCommand::Review(args) => Ok(CliCommand::Review(ReviewOptions {
            pack: args.pack,
            rev: args.rev,
            stratum: args.stratum,
            output_log: args.output_log,
            preferences: args.preferences,
            format: if args.json { OutputFormat::Json } else { OutputFormat::Text },
        })),
        ClapCommand::BablF(args) => build_babl_f_command(args).map(CliCommand::BablF),
    }
}

fn build_babl_f_trade_off(
    winning: Option<RuleId>,
    yielding: Option<RuleId>,
    why: Option<RationaleText>,
    context: Option<RationaleText>,
) -> Result<Option<BablFTradeOffInput>, CliParseError> {
    match (winning, yielding, why, context) {
        (None, None, None, None) => Ok(None),
        (Some(winning_rule), Some(yielding_rule), Some(why), Some(context)) => {
            Ok(Some(BablFTradeOffInput { winning_rule, yielding_rule, why, context }))
        }
        (None, _, _, _) => Err(CliParseError::MissingRequiredFlag("--winning-rule")),
        (_, None, _, _) => Err(CliParseError::MissingRequiredFlag("--yielding-rule")),
        (_, _, None, _) => Err(CliParseError::MissingRequiredFlag("--trade-off-why")),
        (_, _, _, None) => Err(CliParseError::MissingRequiredFlag("--trade-off-context")),
    }
}

fn build_babl_f_retirement_gate(
    replacement: Option<PreventionLayer>,
    retired: Option<PreventionLayer>,
    tested: Option<u32>,
    killed: Option<u32>,
) -> Result<Option<MutationExitCheck>, CliParseError> {
    match (replacement, retired, tested, killed) {
        (None, None, None, None) => Ok(None),
        (
            Some(replacement_layer),
            Some(retired_layer),
            Some(mutants_tested),
            Some(mutants_killed),
        ) => Ok(Some(MutationExitCheck {
            replacement_layer,
            retired_layer,
            mutants_tested,
            mutants_killed,
            witness: None,
        })),
        (None, _, _, _) => Err(CliParseError::MissingRequiredFlag("--replacement-layer")),
        (_, None, _, _) => Err(CliParseError::MissingRequiredFlag("--retired-layer")),
        (_, _, None, _) => Err(CliParseError::MissingRequiredFlag("--mutants-tested")),
        (_, _, _, None) => Err(CliParseError::MissingRequiredFlag("--mutants-killed")),
    }
}

fn build_babl_f_command(args: ClapBablFArgs) -> Result<BablFCommand, CliParseError> {
    match args.subcommand {
        ClapBablFSubcommand::Report(sub) => Ok(BablFCommand::Report(BablFReportOptions {
            repo_path: sub.repo,
            signal_log: sub.signal_log,
            preferences: sub.preferences,
            format: if sub.json { OutputFormat::Json } else { OutputFormat::Text },
        })),
        ClapBablFSubcommand::Propose(sub) => Ok(BablFCommand::Propose(BablFProposeOptions {
            repo_path: sub.repo,
            signal_log: sub.signal_log,
            preferences: sub.preferences,
            commit_oid: sub.commit,
            record_mode: if sub.record {
                BablFRecordMode::AppendToLog
            } else {
                BablFRecordMode::DryRun
            },
            format: if sub.json { OutputFormat::Json } else { OutputFormat::Text },
        })),
        ClapBablFSubcommand::Decide(sub) => {
            let trade_off = build_babl_f_trade_off(
                sub.winning_rule,
                sub.yielding_rule,
                sub.trade_off_why,
                sub.trade_off_context,
            )?;
            let retirement_gate = build_babl_f_retirement_gate(
                sub.replacement_layer,
                sub.retired_layer,
                sub.mutants_tested,
                sub.mutants_killed,
            )?;
            Ok(BablFCommand::Decide(Box::new(BablFDecideOptions {
                repo_path: sub.repo,
                signal_log: sub.signal_log,
                target_event: sub.target,
                verdict: sub.verdict,
                rationale: sub.rationale,
                preferences: sub.preferences,
                commit_oid: sub.commit,
                supersedes_rule: sub.supersedes,
                trade_off,
                retirement_gate,
                format: if sub.json { OutputFormat::Json } else { OutputFormat::Text },
            })))
        }
        ClapBablFSubcommand::Backtest(sub) => build_babl_f_backtest_options(sub),
    }
}

fn build_babl_f_backtest_options(
    sub: ClapBablFBacktestArgs,
) -> Result<BablFCommand, CliParseError> {
    let burndown_mode = sub.burndown.unwrap_or(BurndownMode::Disabled);
    if burndown_mode != BurndownMode::QueuePlanTask && sub.plan_file.is_some() {
        return Err(CliParseError::ConflictingFlags { first: "--plan-file", second: "--burndown" });
    }
    if burndown_mode != BurndownMode::DraftBranch && sub.draft_branch.is_some() {
        return Err(CliParseError::ConflictingFlags {
            first: "--draft-branch",
            second: "--burndown",
        });
    }
    if burndown_mode != BurndownMode::DraftBranch && sub.autofix_tool.is_some() {
        return Err(CliParseError::ConflictingFlags {
            first: "--autofix-tool",
            second: "--burndown",
        });
    }
    if burndown_mode == BurndownMode::DraftBranch && sub.draft_branch.is_none() {
        return Err(CliParseError::MissingRequiredFlag("--draft-branch"));
    }

    let affected_crates =
        AffectedCrates::try_new(sub.crates).map_err(|err| CliParseError::InvalidFlagValue {
            flag: "--crate",
            value: String::new(),
            detail: err.to_string(),
        })?;
    let linked_tags =
        LinkedTags::try_new(sub.tags).map_err(|err| CliParseError::InvalidFlagValue {
            flag: "--tag",
            value: String::new(),
            detail: err.to_string(),
        })?;

    Ok(BablFCommand::Backtest(Box::new(BablFBacktestOptions {
        fix_commit: sub.fix,
        candidate: sub.candidate,
        detector_kind: sub.kind.unwrap_or(CandidateDetectorKind::ClippyConfig),
        rule_id: sub.rule_id,
        repo_path: sub.repo,
        scratch_dir: sub.scratch_dir,
        signal_log: sub.signal_log,
        timeout_secs: sub
            .timeout_secs
            .unwrap_or_else(CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>),
        stratum: sub.stratum.unwrap_or(WorkStratum::L2),
        affected_crates,
        linked_tags,
        burndown_mode,
        plan_file: sub.plan_file,
        draft_branch: sub.draft_branch,
        autofix_tool: sub.autofix_tool,
        format: if sub.json { OutputFormat::Json } else { OutputFormat::Text },
    })))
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
        liveness_timeout_secs: args.liveness_timeout_secs,
        build_cache: args.build_cache.unwrap_or(SharedBuildCacheMode::Disabled),
        gate_config,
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

fn build_watch_options(args: ClapWatchArgs) -> Result<WatchOptions, CliParseError> {
    if args.once && args.continuous {
        return Err(CliParseError::ConflictingFlags { first: "--once", second: "--continuous" });
    }
    let cycle_limit = match (args.once, args.max_cycles) {
        (true, Some(_)) => {
            return Err(CliParseError::ConflictingFlags {
                first: "--once",
                second: "--max-cycles",
            });
        }
        (true, None) => WatchCycleLimit::Once,
        (false, Some(limit)) => WatchCycleLimit::Bounded(limit),
        (false, None) => WatchCycleLimit::UntilInterrupted,
    };
    let exploration_mode = if args.continuous {
        WatchExplorationMode::Continuous
    } else {
        WatchExplorationMode::SinglePass
    };
    Ok(WatchOptions {
        git_ref: args.git_ref,
        repo_path: args.repo,
        scratch_dir: args.scratch_dir,
        signal_log_path: args.signal_log,
        poll_ms: args.poll_ms.unwrap_or(PollIntervalMs::const_new::<DEFAULT_WATCH_POLL_MS>()),
        pass_budget_secs: args
            .pass_budget_secs
            .unwrap_or(WatchPassBudgetSecs::const_new::<DEFAULT_WATCH_PASS_BUDGET_SECS>()),
        dst_seeds: args.dst_seeds.unwrap_or(SeedCount::const_new::<DEFAULT_WATCH_DST_SEEDS>()),
        max_passes: args
            .max_passes
            .unwrap_or(WatchMaxPasses::const_new::<DEFAULT_WATCH_MAX_PASSES>()),
        cycle_limit,
        exploration_mode,
        cov_probe_every: args.cov_probe_every,
        mutants_probe_every: args.mutants_probe_every,
        max_window_budget_ms: args.max_window_budget_ms,
        format: if args.json { OutputFormat::Json } else { OutputFormat::Text },
    })
}

fn requested_output_format_os_iter(args: &mut dyn Iterator<Item = OsString>) -> OutputFormat {
    let mut expect_value = false;
    for os in args {
        let bytes = OsStr::as_encoded_bytes(os.as_os_str());
        if bytes == b"--" {
            break;
        }
        if expect_value {
            expect_value = false;
            if !bytes.starts_with(b"-") {
                continue;
            }
        }
        if bytes == b"--json" {
            return OutputFormat::Json;
        }
        if let Some(token) = os.to_str()
            && value_taking_flag_name(token).is_some()
        {
            expect_value = true;
        }
    }
    OutputFormat::Text
}

/// Detect whether an OS-native CLI argument vector requests structured `--json`
/// output, even when full argument parsing later fails closed.
///
/// Stops scanning at `--` and skips non-flag values following value-taking flags
/// while operating safely on non-UTF-8 arguments without echoing values.
#[must_use]
pub fn requested_output_format_os<I, S>(args: I) -> OutputFormat
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    requested_output_format_os_iter(&mut args.into_iter().map(Into::into))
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
#[path = "../tests/unit/cli.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/cli.rs"]
mod proptests;
