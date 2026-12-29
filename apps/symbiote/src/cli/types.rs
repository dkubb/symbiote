//! Shared CLI domain types, Verus constants and proofs, closed sets, and
//! top-level `CliCommand` / `CliParseError` definitions.

use core::num::{NonZeroU16, NonZeroU32};

use symbiote_adapter_cli::{
    ChildEnvPolicy, ChildEnvPolicyError, CliProviderKind, OperationalEnvProfile,
    OperationalEnvVarName, SecretEnvVarName,
};
use symbiote_babl_runner::{BablFCommand, ReviewOptions, WatchOptions};
pub use symbiote_babl_runner::{OutputFormat, PlanPath, PollIntervalMs, SeedCount};
use symbiote_kernel::JobId;
use symbiote_plan::PlanFilter;
use symbiote_scheduler::Capacity;
#[cfg(verus_keep_ghost)]
use vstd::prelude::int;

#[cfg(feature = "sim")]
use super::run::{DemoOptions, DstOptions};
use super::run::{ReconcileOptions, RunOptions, RunPlanOptions, StatusOptions};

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

    /// Default consecutive `TickKind::Blocked` poll budget for `run-plan`.
    /// The first poll is immediate. Allow 72,000 waits of 50 ms to reach PT1H.
    pub const DEFAULT_MAX_BLOCKED_POLLS: u32 = 72_001;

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
        /// [`Self::Explicit`] matches `persisted`.
        ///
        /// # Errors
        ///
        /// Returns `Err(cap)` when an explicit capacity conflicts with
        /// `persisted`.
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
            "  run-plan <plan.yaml> [--provider <agy|codex>] [--worker-mode <read-only|workspace-write>] [--pass-env <NAME>]... [--pass-secret-env <NAME>]... [--model <NAME>] [--capacity <1..=64>] [--filter <runnable|all|pending>] [--catalog <none|starter>] [--state-dir <DIR>] [--resume] [--dry-run] [--max-ticks <1..=10000>] [--poll-ms <1..=60000>] [--max-blocked-polls <1..=172800>] [--task-timeout <ISO-8601-duration, PT1S..PT1H, default PT1H>] [--liveness-timeout-secs <1..=3600>] [--build-cache <disabled|sccache|target-dir:DIR>] [--gate-cmd <CMD>]... [--gate-spec <FILE>] [--max-task-tries <1..=8>] [--json]\n",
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
            "  run-plan <plan.yaml> [--provider <agy|codex>] [--worker-mode <read-only|workspace-write>] [--pass-env <NAME>]... [--pass-secret-env <NAME>]... [--model <NAME>] [--capacity <1..=64>] [--filter <runnable|all|pending>] [--catalog <none|starter>] [--state-dir <DIR>] [--resume] [--dry-run] [--max-ticks <1..=10000>] [--poll-ms <1..=60000>] [--max-blocked-polls <1..=172800>] [--task-timeout <ISO-8601-duration, PT1S..PT1H, default PT1H>] [--liveness-timeout-secs <1..=3600>] [--build-cache <disabled|sccache|target-dir:DIR>] [--gate-cmd <CMD>]... [--gate-spec <FILE>] [--max-task-tries <1..=8>] [--json]\n",
            "  status    <state-dir> [--json]\n",
            "  reconcile --state-dir <DIR> (--job <ID> | --all) --evidence <REASON> [--json]\n",
            "  watch     [--ref <REF>] [--repo <DIR>] [--scratch-dir <DIR>] [--signal-log <FILE>] [--poll-ms <1..=60000>] [--pass-budget-secs <1..=3600>] [--dst-seeds <1..=100000>] [--max-passes <1..=4>] [--continuous] [--cov-probe-every <1..=10000>] [--mutants-probe-every <1..=10000>] [--max-window-budget-ms <1..=86400000>] [--once | --max-cycles <1..=100000>] [--json]\n",
            "  review    --pack <PATH> --rev <BASE..HEAD> --stratum <L1|L2|L3|L4> [--output-log <PATH>] [--preferences <PATH>] [--json]\n",
            "  babl-f    <report|propose|decide|backtest> [--signal-log <FILE>] [--repo <DIR>] [options] [--json]",
        )
    }
}
