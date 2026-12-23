//! Composition root wiring starter `WorkflowNet`, `PatternCatalog`, provider
//! configuration, and injectable `WorkerPort` execution into `Coordinator`.

use core::fmt;

use symbiote_adapter_cli::{CliExecutionMode, CliProviderConfig, CliProviderKind};
use symbiote_adapter_llm::{BearerToken, EndpointUrl, ModelName, OpenResponsesConfig};
use symbiote_atlas::{
    InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, fan_out_join,
    sequence,
};
use symbiote_context::{Context, ContextStore};
use symbiote_kernel::{
    CapabilityId, ExecutionView, Fact, KernelError, KernelToken, ScopeRollup, SessionId,
};
use symbiote_petri::{GuardTag, WorkflowNet};
use symbiote_plan::{CompileError, PlanParseError};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, EventLogSnapshot, EventLogStore, InMemoryEventLogStore,
    RuntimeError, StoreError, TickOutcome, UnsupportedFormatVersion, WorkerPort,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};
#[cfg(feature = "sim")]
use symbiote_sim::SimError;

use crate::cli::{
    CliEnvPassthrough, CliParseError, GoalText, MAX_SESSION_TICKS, MaxBlockedPolls, MaxTicks,
    ProviderChoice, RunOptions,
};
use crate::plan_runner::{BoundedList, InDoubtJobList};

/// Capability identifier for the starter `Plan` `Transition`.
pub const CAP_PLAN: CapabilityId = CapabilityId::const_new::<1>();

/// Capability identifier for the starter `Verify` `Transition`.
pub const CAP_VERIFY: CapabilityId = CapabilityId::const_new::<2>();

/// Capability identifier inside the pre-registered `remediation` `Pattern`.
pub const CAP_REMEDIATE: CapabilityId = CapabilityId::const_new::<3>();

/// Capability identifier for the `draft` starter inside `fan-out-implement`.
pub const CAP_DRAFT: CapabilityId = CapabilityId::const_new::<4>();

/// Capability identifier for the parallel `code` branch inside `fan-out-implement`.
pub const CAP_CODE: CapabilityId = CapabilityId::const_new::<5>();

/// Capability identifier for the parallel `tests` branch inside `fan-out-implement`.
pub const CAP_TESTS: CapabilityId = CapabilityId::const_new::<6>();

/// Capability identifier for the `integrate` join inside `fan-out-implement`.
pub const CAP_INTEGRATE: CapabilityId = CapabilityId::const_new::<7>();

/// Registered `PatternId` name for the single-step remediation `Pattern`.
pub const PATTERN_REMEDIATION: &str = "remediation";

/// Registered `PatternId` name for the parallel fan-out implementation `Pattern`.
pub const PATTERN_FAN_OUT_IMPLEMENT: &str = "fan-out-implement";

/// Default scheduler concurrency capacity for composed `Session`s (`4`).
pub const DEFAULT_SESSION_CAPACITY: Capacity = Capacity::const_new::<4>();

/// Bounded count of observable session `Event`s or `Splice`s (`0..=1_000_000`).
#[verin::domain(0..=1_000_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventCount(u32);

const _: () = assert!(core::mem::size_of::<EventCount>() == core::mem::size_of::<u32>());

verin::verus! {
    impl EventCount {
        /// Return the underlying bounded event count as `u32` (`0..=1_000_000`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                out <= 1_000_000,
        {
            *self.as_inner()
        }

        /// Return the underlying bounded event count widened to `usize` (`0..=1_000_000`).
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                out <= 1_000_000,
        {
            self.as_u32() as usize
        }

        /// Validate `raw` (`0..=1_000_000`) and construct an [`EventCount`].
        #[inline]
        #[must_use]
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Verus proves raw <= u32::MAX before narrowing to u32"
        )]
        pub fn try_from_usize(raw: usize) -> (out: Option<Self>)
            ensures
                (raw <= 1_000_000) <==> out is Some,
                out matches Some(count) ==> count@ == raw,
        {
            if raw > u32::MAX as usize {
                return None;
            }
            Self::try_new(raw as u32).ok()
        }
    }

    /// Maximum number of [`ScopeRollup`] entries retained in a [`ScopeRollupList`]
    /// (`65_537`: root scope plus at most one `Fact::CompositeEntered` per
    /// admitted event up to `EventCapacity::MAX`).
    pub const MAX_SCOPE_ROLLUPS: usize = 65_537;

    /// Formal proof that every session's scope count (`1` root + at most
    /// `EventCapacity::MAX` child scopes) and single-invocation tick budget
    /// (`1 + MAX_SESSION_TICKS`) fit inside [`MAX_SCOPE_ROLLUPS`].
    proof fn lemma_scope_rollups_bounded_by_event_capacity(child_scopes: usize)
        requires
            child_scopes <= 65_536,
        ensures
            1 + child_scopes <= MAX_SCOPE_ROLLUPS,
            (MAX_SESSION_TICKS as usize) + 1 <= MAX_SCOPE_ROLLUPS,
    {
    }

    /// Error returned when a [`ScopeRollupList`] exceeds [`MAX_SCOPE_ROLLUPS`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ScopeRollupListError {
        len: usize,
    }

    impl ScopeRollupListError {
        /// Ghost view of the rejected [`ScopeRollup`] entry count.
        pub closed spec fn spec_len(&self) -> usize {
            self.len
        }

        /// Number of [`ScopeRollup`] entries supplied to [`ScopeRollupList::try_new`].
        #[must_use]
        #[inline]
        pub const fn len(&self) -> (out: usize)
            ensures
                out == self.spec_len(),
        {
            self.len
        }

        /// Returns `true` when zero entries were supplied.
        #[must_use]
        #[inline]
        pub const fn is_empty(&self) -> (out: bool)
            ensures
                out <==> self.spec_len() == 0,
        {
            self.len == 0
        }
    }
}

const _: () = assert!(
    MAX_SCOPE_ROLLUPS == symbiote_event_log::EventCapacity::MAX.as_usize() + 1,
    "MAX_SCOPE_ROLLUPS must derive from EventCapacity::MAX + 1"
);

const _: () = assert!(
    MaxTicks::const_new::<MAX_SESSION_TICKS>().as_usize() < MAX_SCOPE_ROLLUPS,
    "MAX_SCOPE_ROLLUPS must fit root scope plus one child scope per tick up to MaxTicks"
);

impl fmt::Display for ScopeRollupListError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "scope rollup count {} exceeds maximum {MAX_SCOPE_ROLLUPS}", self.len)
    }
}

impl core::error::Error for ScopeRollupListError {}

/// Bounded hierarchical [`ScopeRollup`] collection (`0..=65_537` entries).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScopeRollupList {
    inner: BoundedList<ScopeRollup, MAX_SCOPE_ROLLUPS>,
}

impl ScopeRollupList {
    /// Construct an empty [`ScopeRollupList`].
    #[must_use]
    #[inline]
    pub fn empty() -> Self {
        Self { inner: BoundedList::empty() }
    }

    /// Validate and wrap a list of [`ScopeRollup`] entries.
    ///
    /// # Errors
    ///
    /// Returns [`ScopeRollupListError`] if `items.len() > MAX_SCOPE_ROLLUPS`.
    pub fn try_new(items: Vec<ScopeRollup>) -> Result<Self, ScopeRollupListError> {
        BoundedList::try_new(items)
            .map(|inner| Self { inner })
            .map_err(|err| ScopeRollupListError { len: err.actual() })
    }

    /// Construct a [`ScopeRollupList`] directly from an `ExecutionView` rollup whose
    /// length is proven to stay within `1 + EventCapacity::MAX == MAX_SCOPE_ROLLUPS`.
    #[inline]
    #[must_use]
    pub(crate) fn from_proven_bounded(items: Vec<ScopeRollup>) -> Self {
        Self { inner: BoundedList::from_proven_bounded(items) }
    }

    /// Borrow the validated [`ScopeRollup`] entries as a slice.
    #[must_use]
    #[inline]
    pub fn as_slice(&self) -> &[ScopeRollup] {
        self.inner.as_slice()
    }
}

impl core::ops::Deref for ScopeRollupList {
    type Target = [ScopeRollup];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

/// Observable summary returned when a provider-backed `Session` completes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    /// Selected provider backend executed for this `Session`.
    pub provider: ProviderChoice,
    /// Total `Coordinator::tick` invocations executed.
    pub ticks: MaxTicks,
    /// Total `Accepted` `Fact`s persisted in `EventLogStore`.
    pub accepted_events: EventCount,
    /// Total permanently consumed rejected `EventId`s persisted in `EventLogStore`.
    pub rejected_events: EventCount,
    /// Total dynamic `SpliceAdmitted` `Fact`s recorded during this `Session`.
    pub splices_admitted: EventCount,
    /// Final accumulated `Context` carried by the root `exit` `Token`.
    pub final_context: Context<String>,
    /// Final bounded hierarchical [`ScopeRollupList`] across every `ScopeInstance`.
    pub scope_rollup: ScopeRollupList,
}

/// Closed two-state classification of a terminal non-completing `Session` halt.
///
/// Excludes `TickOutcome::Blocked`, `TickOutcome::Progressed`,
/// `TickOutcome::ReportRefused`, `TickOutcome::ReportDropped`, and `TickOutcome::Completed`
/// by construction so in-flight waiting ticks cannot be represented as a fatal halt.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HaltKind {
    /// Unmatched guarded `Token`s exist with zero ready `Transition`s or open `Job`s.
    #[verin(wire = "stuck")]
    Stuck,
    /// Quiescent `Session` has zero ready `Transition`s or open `Job`s without completing.
    #[verin(wire = "idle")]
    Idle,
}

/// Closed two-state classification of whether a budget-stopped `Session` has
/// durable `--state-dir` persistence that can be resumed after process exit.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BudgetStopResumability {
    /// Transient in-memory `Session` with no durable `--state-dir` (`exit 1`).
    #[verin(wire = "transient")]
    Transient,
    /// Persisted `--state-dir` `Session` that can be resumed via `--resume` (`exit 3`).
    #[verin(wire = "resumable")]
    Resumable,
}

/// Typed application error returned across CLI parsing, configuration, simulation, and execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppError {
    /// Command-line argument parsing or validation failed.
    Parse(CliParseError),
    /// Deterministic simulation execution or oracle verification failed.
    #[cfg(feature = "sim")]
    Sim(SimError),
    /// `Runtime` `Coordinator` failed to start or step a `Session`.
    Runtime(RuntimeError),
    /// Required provider configuration flag or environment variable was absent.
    MissingConfig(&'static str),
    /// Provider configuration value failed domain validation.
    InvalidConfig {
        /// Configuration field name.
        field: &'static str,
        /// Validation failure detail.
        detail: String,
    },
    /// `Session` halted in a non-completing [`HaltKind`] without completing.
    SessionHalted(HaltKind),
    /// `Session` halted because only unowned external `InDoubt` `Job`s remain admitted.
    JobsInDoubt(InDoubtJobList),
    /// `Session` exhausted its [`MaxTicks`] budget without completing.
    TickBudgetExceeded {
        /// Configured tick limit.
        limit: MaxTicks,
        /// Whether durable `--state-dir` persistence allows resuming this stop.
        resumability: BudgetStopResumability,
    },
    /// `Session` exceeded its consecutive [`MaxBlockedPolls`] wait budget without progress.
    BlockedPollBudgetExceeded {
        /// Configured blocked-poll limit.
        limit: MaxBlockedPolls,
        /// Whether durable `--state-dir` persistence allows resuming this stop.
        resumability: BudgetStopResumability,
    },
    /// `Session` was interrupted cleanly by an operator signal (`SIGINT` or `SIGTERM`).
    Interrupted {
        /// Whether durable `--state-dir` persistence allows resuming after clean drain.
        resumability: BudgetStopResumability,
    },
    /// Parsing a `dag-chart` `plan.yaml` file into a `TaskGraph` failed.
    PlanParse(PlanParseError),
    /// Compiling a filtered `TaskGraph` into a `WorkflowNet` failed.
    PlanCompile(CompileError),
    /// Persisted durable artifact declared an unsupported future [`symbiote_runtime::FormatVersion`].
    UnsupportedFormatVersion(UnsupportedFormatVersion),
    /// Filesystem I/O failed while reading a plan file or inspecting state.
    Io {
        /// Human-readable operation description.
        operation: &'static str,
        /// Underlying failure detail.
        detail: String,
    },
}

/// Closed machine-readable error kind classification emitted in `--json` error objects.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CliErrorKind {
    /// CLI argument parsing or usage error (`exit 2`).
    #[verin(wire = "parse")]
    Parse,
    /// Deterministic simulation failure (`exit 1`).
    #[verin(wire = "sim")]
    Sim,
    /// Runtime coordinator or persistence store failure (`exit 1`).
    #[verin(wire = "runtime")]
    Runtime,
    /// Missing required configuration flag or environment variable (`exit 1`).
    #[verin(wire = "missing_config")]
    MissingConfig,
    /// Invalid configuration or persisted-state parity failure (`exit 1`).
    #[verin(wire = "invalid_config")]
    InvalidConfig,
    /// Non-completing terminal session halt (`stuck` or `idle`, `exit 1`).
    #[verin(wire = "session_halted")]
    SessionHalted,
    /// Stranded unowned in-doubt jobs requiring operator reconciliation (`exit 4`).
    #[verin(wire = "jobs_in_doubt")]
    JobsInDoubt,
    /// Tick budget exhausted (`exit 1` transient, `exit 3` resumable).
    #[verin(wire = "tick_budget_exceeded")]
    TickBudgetExceeded,
    /// Consecutive blocked-poll budget exhausted (`exit 1` transient, `exit 3` resumable).
    #[verin(wire = "blocked_poll_budget_exceeded")]
    BlockedPollBudgetExceeded,
    /// Operator signal (`SIGINT` or `SIGTERM`) triggered clean drain (`exit 130`).
    #[verin(wire = "interrupted")]
    Interrupted,
    /// Plan YAML parse failure (`exit 1`).
    #[verin(wire = "plan_parse")]
    PlanParse,
    /// Plan graph compilation failure (`exit 1`).
    #[verin(wire = "plan_compile")]
    PlanCompile,
    /// Persisted artifact declared an unsupported future format version (`exit 1`).
    #[verin(wire = "unsupported_format_version")]
    UnsupportedFormatVersion,
    /// Filesystem or stdio I/O failure (`exit 1`).
    #[verin(wire = "io")]
    Io,
}

/// Closed six-state POSIX process exit code classification for `sym` / `symbiote`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CliExitCode {
    /// Clean execution completed (`0`).
    #[verin(wire = "success")]
    Success,
    /// Permanent failure, including transient in-memory budget stops (`1`).
    #[verin(wire = "failure")]
    Failure,
    /// CLI usage or argument parse failure (`2`).
    #[verin(wire = "usage")]
    Usage,
    /// Resumable persisted `--state-dir` budget stop (`3`).
    #[verin(wire = "resumable_stop")]
    ResumableStop,
    /// Stranded `InDoubt` session requiring `sym reconcile` (`4`).
    #[verin(wire = "in_doubt")]
    InDoubt,
    /// Clean operator interrupt via `SIGINT` or `SIGTERM` (`130`).
    #[verin(wire = "interrupted")]
    Interrupted,
}

verin::verus! {
    /// Process exit code returned on clean execution (`0`).
    pub const EXIT_CODE_SUCCESS: u8 = 0;

    /// Process exit code returned on permanent failure (`1`).
    pub const EXIT_CODE_FAILURE: u8 = 1;

    /// Process exit code returned on CLI usage or parse errors (`2`).
    pub const EXIT_CODE_USAGE: u8 = 2;

    /// Process exit code returned on resumable budget exhaustion (`3`).
    pub const EXIT_CODE_RESUMABLE_STOP: u8 = 3;

    /// Process exit code returned when stranded `InDoubt` jobs require `sym reconcile` (`4`).
    pub const EXIT_CODE_IN_DOUBT: u8 = 4;

    /// Process exit code returned on clean operator interrupt (`130`, `128 + SIGINT`).
    pub const EXIT_CODE_INTERRUPTED: u8 = 130;

    /// Formal proof that every CLI process exit code is pairwise distinct and
    /// every error exit code is non-zero (`1..=4`, `130`).
    proof fn lemma_exit_codes_distinct()
        ensures
            EXIT_CODE_SUCCESS == 0,
            EXIT_CODE_FAILURE != EXIT_CODE_SUCCESS,
            EXIT_CODE_USAGE != EXIT_CODE_SUCCESS,
            EXIT_CODE_RESUMABLE_STOP != EXIT_CODE_SUCCESS,
            EXIT_CODE_IN_DOUBT != EXIT_CODE_SUCCESS,
            EXIT_CODE_INTERRUPTED != EXIT_CODE_SUCCESS,
            EXIT_CODE_FAILURE != EXIT_CODE_USAGE,
            EXIT_CODE_FAILURE != EXIT_CODE_RESUMABLE_STOP,
            EXIT_CODE_FAILURE != EXIT_CODE_IN_DOUBT,
            EXIT_CODE_FAILURE != EXIT_CODE_INTERRUPTED,
            EXIT_CODE_USAGE != EXIT_CODE_RESUMABLE_STOP,
            EXIT_CODE_USAGE != EXIT_CODE_IN_DOUBT,
            EXIT_CODE_USAGE != EXIT_CODE_INTERRUPTED,
            EXIT_CODE_RESUMABLE_STOP != EXIT_CODE_IN_DOUBT,
            EXIT_CODE_RESUMABLE_STOP != EXIT_CODE_INTERRUPTED,
            EXIT_CODE_IN_DOUBT != EXIT_CODE_INTERRUPTED,
    {
    }

    impl CliExitCode {
        /// Spec mapping of each [`CliExitCode`] variant to its canonical POSIX status byte (`0..=4`, `130`).
        pub open spec fn spec_code(self) -> u8 {
            match self {
                Self::Success => EXIT_CODE_SUCCESS,
                Self::Failure => EXIT_CODE_FAILURE,
                Self::Usage => EXIT_CODE_USAGE,
                Self::ResumableStop => EXIT_CODE_RESUMABLE_STOP,
                Self::InDoubt => EXIT_CODE_IN_DOUBT,
                Self::Interrupted => EXIT_CODE_INTERRUPTED,
            }
        }

        /// Return the canonical POSIX exit status byte (`0..=4`, `130`) for this [`CliExitCode`].
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self.spec_code(),
                out <= EXIT_CODE_INTERRUPTED,
                (out == EXIT_CODE_SUCCESS) <==> (self == Self::Success),
                (out == EXIT_CODE_FAILURE) <==> (self == Self::Failure),
                (out == EXIT_CODE_USAGE) <==> (self == Self::Usage),
                (out == EXIT_CODE_RESUMABLE_STOP) <==> (self == Self::ResumableStop),
                (out == EXIT_CODE_IN_DOUBT) <==> (self == Self::InDoubt),
                (out == EXIT_CODE_INTERRUPTED) <==> (self == Self::Interrupted),
        {
            match self {
                Self::Success => EXIT_CODE_SUCCESS,
                Self::Failure => EXIT_CODE_FAILURE,
                Self::Usage => EXIT_CODE_USAGE,
                Self::ResumableStop => EXIT_CODE_RESUMABLE_STOP,
                Self::InDoubt => EXIT_CODE_IN_DOUBT,
                Self::Interrupted => EXIT_CODE_INTERRUPTED,
            }
        }

        /// Return `true` if and only if this exit code represents clean success (`0`).
        #[inline]
        #[must_use]
        pub const fn is_success(self) -> (out: bool)
            ensures
                out <==> self == Self::Success,
                out <==> self.spec_code() == EXIT_CODE_SUCCESS,
        {
            matches!(self, Self::Success)
        }
    }

    const fn budget_stop_exit_code(resumability: BudgetStopResumability) -> (out: CliExitCode)
        ensures
            resumability == BudgetStopResumability::Resumable <==> out == CliExitCode::ResumableStop,
            resumability == BudgetStopResumability::Transient <==> out == CliExitCode::Failure,
            out != CliExitCode::Success,
    {
        match resumability {
            BudgetStopResumability::Resumable => CliExitCode::ResumableStop,
            BudgetStopResumability::Transient => CliExitCode::Failure,
        }
    }
}

impl From<CliExitCode> for std::process::ExitCode {
    #[inline]
    fn from(code: CliExitCode) -> Self {
        Self::from(code.as_u8())
    }
}

impl AppError {
    /// Return the closed [`CliExitCode`] classification for this [`AppError`].
    ///
    /// - [`CliExitCode::Usage`] (`2`): CLI usage / parse error (`AppError::Parse`)
    /// - [`CliExitCode::ResumableStop`] (`3`): resumable persisted `--state-dir` budget stop
    /// - [`CliExitCode::InDoubt`] (`4`): stranded in-doubt session requiring `sym reconcile`
    /// - [`CliExitCode::Interrupted`] (`130`): clean operator interrupt via `SIGINT` or `SIGTERM`
    /// - [`CliExitCode::Failure`] (`1`): permanent failure (including transient in-memory budget stops)
    #[inline]
    #[must_use]
    pub const fn cli_exit_code(&self) -> CliExitCode {
        match self {
            Self::Parse(_) => CliExitCode::Usage,
            Self::TickBudgetExceeded { resumability, .. }
            | Self::BlockedPollBudgetExceeded { resumability, .. } => {
                budget_stop_exit_code(*resumability)
            }
            Self::JobsInDoubt(_) => CliExitCode::InDoubt,
            Self::Interrupted { .. } => CliExitCode::Interrupted,
            #[cfg(feature = "sim")]
            Self::Sim(_) => CliExitCode::Failure,
            Self::Runtime(_)
            | Self::MissingConfig(_)
            | Self::InvalidConfig { .. }
            | Self::SessionHalted(_)
            | Self::PlanParse(_)
            | Self::PlanCompile(_)
            | Self::UnsupportedFormatVersion(_)
            | Self::Io { .. } => CliExitCode::Failure,
        }
    }

    /// Return the stable POSIX process exit code byte (`1..=4`, `130`) for this [`AppError`].
    ///
    /// Delegates directly to [`AppError::cli_exit_code`] and [`CliExitCode::as_u8`].
    #[inline]
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        self.cli_exit_code().as_u8()
    }

    /// Return the closed [`CliErrorKind`] discriminator emitted under `--json`.
    #[inline]
    #[must_use]
    pub const fn cli_error_kind(&self) -> CliErrorKind {
        match self {
            Self::Parse(_) => CliErrorKind::Parse,
            #[cfg(feature = "sim")]
            Self::Sim(_) => CliErrorKind::Sim,
            Self::Runtime(_) => CliErrorKind::Runtime,
            Self::MissingConfig(_) => CliErrorKind::MissingConfig,
            Self::InvalidConfig { .. } => CliErrorKind::InvalidConfig,
            Self::SessionHalted(_) => CliErrorKind::SessionHalted,
            Self::JobsInDoubt(_) => CliErrorKind::JobsInDoubt,
            Self::TickBudgetExceeded { .. } => CliErrorKind::TickBudgetExceeded,
            Self::BlockedPollBudgetExceeded { .. } => CliErrorKind::BlockedPollBudgetExceeded,
            Self::Interrupted { .. } => CliErrorKind::Interrupted,
            Self::PlanParse(_) => CliErrorKind::PlanParse,
            Self::PlanCompile(_) => CliErrorKind::PlanCompile,
            Self::UnsupportedFormatVersion(_) => CliErrorKind::UnsupportedFormatVersion,
            Self::Io { .. } => CliErrorKind::Io,
        }
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(err) => write!(f, "{err}"),
            #[cfg(feature = "sim")]
            Self::Sim(err) => write!(f, "{err}"),
            Self::Runtime(err) => write!(f, "runtime error: {err}"),
            Self::MissingConfig(name) => write!(f, "missing required configuration: {name}"),
            Self::InvalidConfig { field, detail } => {
                write!(f, "invalid configuration for `{field}`: {detail}")
            }
            Self::SessionHalted(HaltKind::Stuck) => {
                write!(
                    f,
                    "session halted without completing (`stuck`: unmatched guarded tokens remain)"
                )
            }
            Self::SessionHalted(HaltKind::Idle) => {
                write!(
                    f,
                    "session halted without completing (`idle`: no ready transitions or open jobs remain)"
                )
            }
            Self::JobsInDoubt(jobs) => {
                write!(
                    f,
                    "session halted with {} unowned in-doubt job(s) requiring operator reconciliation:",
                    jobs.len()
                )?;
                for (idx, job) in jobs.iter().enumerate() {
                    let sep = if idx == 0 { " " } else { ", " };
                    match &job.task_id {
                        Some(task_id) => {
                            write!(f, "{sep}job={} ({})", job.job_id.as_u64(), task_id.as_str())?;
                        }
                        None => {
                            write!(
                                f,
                                "{sep}job={} (scope={}, transition={})",
                                job.job_id.as_u64(),
                                job.scope_id.as_u64(),
                                *job.transition_id.as_inner()
                            )?;
                        }
                    }
                }
                Ok(())
            }
            Self::TickBudgetExceeded { limit, .. } => {
                write!(f, "session exceeded tick budget of {} ticks", limit.into_inner())
            }
            Self::BlockedPollBudgetExceeded { limit, .. } => {
                write!(
                    f,
                    "session exceeded blocked poll budget of {} consecutive polls without progress",
                    limit.into_inner()
                )
            }
            Self::Interrupted { resumability: BudgetStopResumability::Resumable } => {
                write!(f, "session interrupted cleanly; pass --resume with --state-dir to continue")
            }
            Self::Interrupted { resumability: BudgetStopResumability::Transient } => {
                write!(f, "session interrupted cleanly by operator signal")
            }
            Self::PlanParse(err) => write!(f, "plan parse error: {err}"),
            Self::PlanCompile(err) => write!(f, "plan compile error: {err}"),
            Self::UnsupportedFormatVersion(err) => write!(f, "{err}"),
            Self::Io { operation, detail } => write!(f, "failed to {operation}: {detail}"),
        }
    }
}

impl core::error::Error for AppError {}

impl From<CliParseError> for AppError {
    #[inline]
    fn from(err: CliParseError) -> Self {
        Self::Parse(err)
    }
}

#[cfg(feature = "sim")]
impl From<SimError> for AppError {
    #[inline]
    fn from(err: SimError) -> Self {
        Self::Sim(err)
    }
}

impl From<RuntimeError> for AppError {
    #[inline]
    fn from(err: RuntimeError) -> Self {
        Self::Runtime(err)
    }
}

impl From<PlanParseError> for AppError {
    #[inline]
    fn from(err: PlanParseError) -> Self {
        Self::PlanParse(err)
    }
}

impl From<CompileError> for AppError {
    #[inline]
    fn from(err: CompileError) -> Self {
        Self::PlanCompile(err)
    }
}

/// Build the starter two-transition root `WorkflowNet` (`Plan -> Verify`).
#[must_use]
pub fn build_starter_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    sequence(vec![CAP_PLAN, CAP_VERIFY]).ok()
}

/// Build the starter `InMemoryPatternCatalog` pre-populated with `remediation`
/// and `fan-out-implement` `Pattern`s.
#[must_use]
pub fn build_starter_catalog() -> InMemoryPatternCatalog<CapabilityId, GuardTag> {
    let mut catalog = InMemoryPatternCatalog::new();

    drop(
        PatternId::try_new(PATTERN_REMEDIATION.to_owned())
            .ok()
            .zip(sequence(vec![CAP_REMEDIATE]).ok())
            .map(|(id, wf)| {
                catalog.register(Pattern::new(id, PatternVersion::const_new::<1>(), wf))
            }),
    );

    drop(
        PatternId::try_new(PATTERN_FAN_OUT_IMPLEMENT.to_owned())
            .ok()
            .zip(fan_out_join(CAP_DRAFT, vec![CAP_CODE, CAP_TESTS], CAP_INTEGRATE).ok())
            .map(|(id, wf)| {
                catalog.register(Pattern::new(id, PatternVersion::const_new::<1>(), wf))
            }),
    );

    catalog
}

/// Return the ordered list of pre-registered starter `PatternId`s advertised to providers.
#[must_use]
pub fn starter_catalog_ids() -> Vec<PatternId> {
    [PATTERN_REMEDIATION, PATTERN_FAN_OUT_IMPLEMENT]
        .into_iter()
        .filter_map(|name| PatternId::try_new(name.to_owned()).ok())
        .collect()
}

/// Build a [`CliProviderConfig`] for `agy` or `codex` with an optional validated
/// [`ModelName`], sandbox [`CliExecutionMode`], and provider-scoped
/// [`CliEnvPassthrough`] policy.
#[must_use]
pub fn build_cli_provider_config(
    provider: CliProviderKind,
    model: Option<ModelName>,
    execution_mode: CliExecutionMode,
    env_passthrough: &CliEnvPassthrough,
) -> CliProviderConfig {
    let mut config = CliProviderConfig::new(provider)
        .with_execution_mode(execution_mode)
        .with_env_policy(env_passthrough.for_provider(provider));
    config.model = model;
    config
}

fn non_empty_env(env_get: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    env_get(key).map(|raw| raw.trim().to_owned()).filter(|val| !val.is_empty())
}

fn resolve_openresponses_config_dyn(
    options: &RunOptions,
    env_get: &dyn Fn(&str) -> Option<String>,
) -> Result<OpenResponsesConfig, AppError> {
    let base_url = if let Some(url) = options.base_url.clone() {
        url
    } else {
        let raw_url = non_empty_env(env_get, "OPENRESPONSES_BASE_URL")
            .or_else(|| non_empty_env(env_get, "OPENAI_BASE_URL"))
            .ok_or(AppError::MissingConfig(
                "--base-url, OPENRESPONSES_BASE_URL, or OPENAI_BASE_URL",
            ))?;
        EndpointUrl::try_new(raw_url)
            .map_err(|err| AppError::InvalidConfig { field: "base_url", detail: err.to_string() })?
    };

    let model = if let Some(model) = options.model.clone() {
        model
    } else {
        let raw_model = non_empty_env(env_get, "OPENRESPONSES_MODEL")
            .ok_or(AppError::MissingConfig("--model or OPENRESPONSES_MODEL"))?;
        ModelName::try_new(raw_model)
            .map_err(|err| AppError::InvalidConfig { field: "model", detail: err.to_string() })?
    };

    let token = non_empty_env(env_get, "OPENRESPONSES_API_KEY")
        .or_else(|| non_empty_env(env_get, "OPENAI_API_KEY"));

    let config = OpenResponsesConfig::new(base_url, model);
    drop(
        config.validate_responses_endpoint().map_err(|err| AppError::InvalidConfig {
            field: "base_url",
            detail: err.to_string(),
        })?,
    );
    match token {
        Some(secret) => {
            let sealed = BearerToken::try_new(secret).map_err(|err| AppError::InvalidConfig {
                field: "bearer_token",
                detail: err.to_string(),
            })?;
            config.with_bearer_token(sealed).map_err(|err| AppError::InvalidConfig {
                field: "bearer_token",
                detail: err.to_string(),
            })
        }
        None => Ok(config),
    }
}

/// Resolve and validate an [`OpenResponsesConfig`] from [`RunOptions`] and an injectable
/// environment lookup closure.
///
/// Lookup priority:
/// - Base URL: `--base-url`, then `OPENRESPONSES_BASE_URL`, then `OPENAI_BASE_URL`.
/// - Model: `--model`, then `OPENRESPONSES_MODEL`.
/// - Optional bearer token: `OPENRESPONSES_API_KEY`, then `OPENAI_API_KEY` (never CLI flags).
///
/// # Errors
///
/// Returns [`AppError::MissingConfig`] if base URL or model cannot be resolved,
/// or [`AppError::InvalidConfig`] if an environment variable fails domain validation.
pub fn resolve_openresponses_config<F>(
    options: &RunOptions,
    env_get: F,
) -> Result<OpenResponsesConfig, AppError>
where
    F: Fn(&str) -> Option<String>,
{
    resolve_openresponses_config_dyn(options, &env_get)
}

/// Compose the starter `WorkflowNet`, `PatternCatalog`, `InMemoryEventLogStore`,
/// `DeterministicEnv`, and `SchedulerPolicy` into a `Coordinator` and execute a
/// `Session` against any injectable [`WorkerPort`].
///
/// Continues polling across non-terminal `TickOutcome::Blocked` ticks while
/// admitted `Job`s remain in flight until root `exit`, a terminal [`HaltKind`],
/// or `max_ticks` exhaustion.
///
/// # Errors
///
/// Returns [`AppError`] if `Coordinator` fails, the `Session` halts in a
/// non-completing [`HaltKind`], or `max_ticks` is exceeded.
pub fn execute_session_with_worker<W: WorkerPort<String>>(
    provider: ProviderChoice,
    goal: &GoalText,
    max_ticks: MaxTicks,
    worker: W,
) -> Result<SessionSummary, AppError> {
    execute_session_with_diagnostics(provider, goal, max_ticks, worker, &mut std::io::stderr())
}

fn execute_session_with_diagnostics<W: WorkerPort<String>>(
    provider: ProviderChoice,
    goal: &GoalText,
    max_ticks: MaxTicks,
    worker: W,
    diagnostics: &mut dyn std::io::Write,
) -> Result<SessionSummary, AppError> {
    let workflow = build_starter_workflow().ok_or(AppError::SessionHalted(HaltKind::Idle))?;
    let initial_context = checked_context(vec![goal.as_str().to_owned()])?;

    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        build_starter_catalog(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(DEFAULT_SESSION_CAPACITY, CausalFifoRanker),
        ContextStore::new(),
    );
    drop(coord.start_session(
        SessionId::const_new::<1>(),
        workflow,
        initial_context,
        GuardTag::const_new::<1>(),
    )?);

    let limit = max_ticks.as_usize();
    for tick in 1..=limit {
        let outcome = coord.tick()?;
        match outcome {
            TickOutcome::Completed(exit_tokens) => {
                let ticks = checked_tick_count(tick)?;
                log_refusal_soft_limit(coord.max_stored_refusals_of_job(), &mut std::io::stderr());
                return summarize_completed_session(
                    provider,
                    ticks,
                    coord.view(),
                    coord.contexts(),
                    &exit_tokens,
                    coord.store().load_snapshot(),
                );
            }
            TickOutcome::ReportDropped { job, cause } => {
                drop(writeln!(
                    diagnostics,
                    "symbiote: warning: dropped a report about job {}: {cause}",
                    job.as_u64()
                ));
            }
            TickOutcome::Progressed(_)
            | TickOutcome::ReportRefused { .. }
            | TickOutcome::Blocked(_) => {}
            TickOutcome::Stuck(_) => return Err(AppError::SessionHalted(HaltKind::Stuck)),
            TickOutcome::Idle => return Err(AppError::SessionHalted(HaltKind::Idle)),
        }
    }

    Err(AppError::TickBudgetExceeded {
        limit: max_ticks,
        resumability: BudgetStopResumability::Transient,
    })
}

pub(crate) fn checked_context(items: Vec<String>) -> Result<Context<String>, AppError> {
    Context::try_new(items).map_err(|err| AppError::Runtime(RuntimeError::Context(err)))
}

fn checked_tick_count(tick: usize) -> Result<MaxTicks, AppError> {
    MaxTicks::try_from_usize(tick).ok_or_else(|| AppError::InvalidConfig {
        field: "ticks",
        detail: format!("tick count `{tick}` must be in 1..={MAX_SESSION_TICKS}"),
    })
}

pub(crate) fn checked_event_count(
    field: &'static str,
    count: usize,
) -> Result<EventCount, AppError> {
    EventCount::try_from_usize(count).ok_or_else(|| AppError::InvalidConfig {
        field,
        detail: format!("event count `{count}` exceeds maximum 1_000_000"),
    })
}

fn summarize_completed_session(
    provider: ProviderChoice,
    ticks: MaxTicks,
    view: ExecutionView<'_>,
    contexts: &ContextStore<String>,
    exit_tokens: &[KernelToken],
    snapshot: Result<EventLogSnapshot, StoreError>,
) -> Result<SessionSummary, AppError> {
    log_execution_soft_limits(view, contexts, &mut std::io::stderr());
    let snapshot = snapshot.map_err(RuntimeError::Store)?;
    let splices_admitted = snapshot
        .accepted
        .iter()
        .filter(|accepted| matches!(accepted.payload(), Fact::SpliceAdmitted { .. }))
        .count();
    let final_context = derive_final_context(contexts, exit_tokens)?;
    let accepted_events = checked_event_count("accepted_events", snapshot.accepted.len())?;
    let rejected_events = checked_event_count("rejected_events", snapshot.rejected.len())?;
    let splices_admitted = checked_event_count("splices_admitted", splices_admitted)?;
    let scope_rollup = ScopeRollupList::from_proven_bounded(view.scope_rollup());

    Ok(SessionSummary {
        provider,
        ticks,
        accepted_events,
        rejected_events,
        splices_admitted,
        final_context,
        scope_rollup,
    })
}

pub(crate) fn write_soft_limit_warnings(
    crossings: &[symbiote_runtime::SoftLimitCrossing],
    sink: &mut dyn std::io::Write,
) {
    for crossing in crossings {
        drop(writeln!(sink, "symbiote: warning: {crossing}"));
    }
}

pub(crate) fn log_execution_soft_limits(
    view: ExecutionView<'_>,
    contexts: &ContextStore<String>,
    sink: &mut dyn std::io::Write,
) {
    let mut observer = symbiote_runtime::RecordingSoftLimitObserver::new();
    symbiote_runtime::observe_execution_soft_limits(
        &mut observer,
        view,
        contexts.len(),
        contexts.max_payload_bytes(),
    );
    symbiote_adapter_cli::observe_orphans(&mut observer);
    write_soft_limit_warnings(&observer.crossings(), sink);
}

/// Warn if any single `Job` exceeded the `1x` stored-refusal soft limit.
pub(crate) fn log_refusal_soft_limit(
    max_stored_refusals_of_job: usize,
    sink: &mut dyn std::io::Write,
) {
    let mut observer = symbiote_runtime::RecordingSoftLimitObserver::new();
    symbiote_runtime::observe_resource_soft_limit(
        &mut observer,
        symbiote_runtime::BoundedResourceKind::StoredRefusalsOfJob,
        max_stored_refusals_of_job,
    );
    write_soft_limit_warnings(&observer.crossings(), sink);
}

pub(crate) fn derive_final_context(
    contexts: &ContextStore<String>,
    exit_tokens: &[KernelToken],
) -> Result<Context<String>, AppError> {
    if exit_tokens.is_empty() {
        return Ok(Context::empty());
    }
    let mut exit_contexts = Vec::with_capacity(exit_tokens.len());
    for token in exit_tokens {
        let ctx_id = *token.data();
        let ctx = contexts
            .get(ctx_id)
            .ok_or(AppError::Runtime(RuntimeError::Kernel(KernelError::MissingContext(ctx_id))))?;
        exit_contexts.push(ctx);
    }
    Context::join(&exit_contexts).map_err(|err| AppError::Runtime(RuntimeError::Context(err)))
}

#[cfg(test)]
#[path = "../tests/unit/session.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/session.rs"]
mod proptests;
