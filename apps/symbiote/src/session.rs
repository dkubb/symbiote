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
use symbiote_sim::SimError;

use crate::cli::{
    CliParseError, GoalText, MAX_SESSION_TICKS, MaxBlockedPolls, MaxTicks, ProviderChoice,
    RunOptions,
};
use crate::plan_runner::InDoubtJobList;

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
pub struct EventCount(usize);

verin::verus! {
    /// Maximum number of [`ScopeRollup`] entries retained in a [`ScopeRollupList`]
    /// (`10_001`: root scope plus at most one `EnterComposite` per tick up to `MaxTicks`).
    pub const MAX_SCOPE_ROLLUPS: usize = MAX_SESSION_TICKS + 1;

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
    *MaxTicks::const_new::<MAX_SESSION_TICKS>().as_inner() + 1 == MAX_SCOPE_ROLLUPS,
    "MAX_SCOPE_ROLLUPS must fit root scope plus one child scope per tick up to MaxTicks"
);

impl fmt::Display for ScopeRollupListError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "scope rollup count {} exceeds maximum {MAX_SCOPE_ROLLUPS}", self.len)
    }
}

impl core::error::Error for ScopeRollupListError {}

/// Bounded hierarchical [`ScopeRollup`] collection (`0..=10_001` entries).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScopeRollupList {
    items: Vec<ScopeRollup>,
}

impl ScopeRollupList {
    /// Construct an empty [`ScopeRollupList`].
    #[must_use]
    #[inline]
    pub const fn empty() -> Self {
        Self { items: Vec::new() }
    }

    /// Validate and wrap a list of [`ScopeRollup`] entries.
    ///
    /// # Errors
    ///
    /// Returns [`ScopeRollupListError`] if `items.len() > MAX_SCOPE_ROLLUPS`.
    pub fn try_new(items: Vec<ScopeRollup>) -> Result<Self, ScopeRollupListError> {
        if items.len() > MAX_SCOPE_ROLLUPS {
            return Err(ScopeRollupListError { len: items.len() });
        }
        Ok(Self { items })
    }

    /// Borrow the validated [`ScopeRollup`] entries as a slice.
    #[must_use]
    #[inline]
    pub fn as_slice(&self) -> &[ScopeRollup] {
        &self.items
    }
}

impl core::ops::Deref for ScopeRollupList {
    type Target = [ScopeRollup];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.items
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
/// `TickOutcome::ReportRefused`, and `TickOutcome::Completed` by construction
/// so in-flight waiting ticks cannot be represented as a fatal halt.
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

    /// Formal proof that every CLI process exit code is pairwise distinct and
    /// every error exit code is non-zero (`1..=4`).
    proof fn lemma_exit_codes_distinct()
        ensures
            EXIT_CODE_SUCCESS == 0,
            EXIT_CODE_FAILURE != EXIT_CODE_SUCCESS,
            EXIT_CODE_USAGE != EXIT_CODE_SUCCESS,
            EXIT_CODE_RESUMABLE_STOP != EXIT_CODE_SUCCESS,
            EXIT_CODE_IN_DOUBT != EXIT_CODE_SUCCESS,
            EXIT_CODE_FAILURE != EXIT_CODE_USAGE,
            EXIT_CODE_FAILURE != EXIT_CODE_RESUMABLE_STOP,
            EXIT_CODE_FAILURE != EXIT_CODE_IN_DOUBT,
            EXIT_CODE_USAGE != EXIT_CODE_RESUMABLE_STOP,
            EXIT_CODE_USAGE != EXIT_CODE_IN_DOUBT,
            EXIT_CODE_RESUMABLE_STOP != EXIT_CODE_IN_DOUBT,
    {
    }

    const fn budget_stop_exit_code(resumability: BudgetStopResumability) -> (out: u8)
        ensures
            resumability == BudgetStopResumability::Resumable <==> out == EXIT_CODE_RESUMABLE_STOP,
            resumability == BudgetStopResumability::Transient <==> out == EXIT_CODE_FAILURE,
            out != EXIT_CODE_SUCCESS,
    {
        match resumability {
            BudgetStopResumability::Resumable => EXIT_CODE_RESUMABLE_STOP,
            BudgetStopResumability::Transient => EXIT_CODE_FAILURE,
        }
    }
}

impl AppError {
    /// Return the stable POSIX process exit code for this [`AppError`].
    ///
    /// - `2`: CLI usage / parse error (`AppError::Parse`)
    /// - `3`: resumable persisted `--state-dir` budget stop
    /// - `4`: stranded in-doubt session requiring `sym reconcile` (`JobsInDoubt`)
    /// - `1`: permanent failure (including transient in-memory budget stops)
    #[inline]
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        match self {
            Self::Parse(_) => EXIT_CODE_USAGE,
            Self::TickBudgetExceeded { resumability, .. }
            | Self::BlockedPollBudgetExceeded { resumability, .. } => {
                budget_stop_exit_code(*resumability)
            }
            Self::JobsInDoubt(_) => EXIT_CODE_IN_DOUBT,
            Self::Sim(_)
            | Self::Runtime(_)
            | Self::MissingConfig(_)
            | Self::InvalidConfig { .. }
            | Self::SessionHalted(_)
            | Self::PlanParse(_)
            | Self::PlanCompile(_)
            | Self::UnsupportedFormatVersion(_)
            | Self::Io { .. } => EXIT_CODE_FAILURE,
        }
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(err) => write!(f, "{err}"),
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
/// [`ModelName`] and sandbox [`CliExecutionMode`].
#[must_use]
pub fn build_cli_provider_config(
    provider: CliProviderKind,
    model: Option<ModelName>,
    execution_mode: CliExecutionMode,
) -> CliProviderConfig {
    let mut config = CliProviderConfig::new(provider).with_execution_mode(execution_mode);
    config.model = model;
    config
}

fn non_empty_env<F>(env_get: &F, key: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    env_get(key).map(|raw| raw.trim().to_owned()).filter(|val| !val.is_empty())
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
    let base_url = if let Some(url) = options.base_url.clone() {
        url
    } else {
        let raw_url = non_empty_env(&env_get, "OPENRESPONSES_BASE_URL")
            .or_else(|| non_empty_env(&env_get, "OPENAI_BASE_URL"))
            .ok_or(AppError::MissingConfig(
                "--base-url, OPENRESPONSES_BASE_URL, or OPENAI_BASE_URL",
            ))?;
        EndpointUrl::try_new(raw_url)
            .map_err(|err| AppError::InvalidConfig { field: "base_url", detail: err.to_string() })?
    };

    let model = if let Some(model) = options.model.clone() {
        model
    } else {
        let raw_model = non_empty_env(&env_get, "OPENRESPONSES_MODEL")
            .ok_or(AppError::MissingConfig("--model or OPENRESPONSES_MODEL"))?;
        ModelName::try_new(raw_model)
            .map_err(|err| AppError::InvalidConfig { field: "model", detail: err.to_string() })?
    };

    let token = non_empty_env(&env_get, "OPENRESPONSES_API_KEY")
        .or_else(|| non_empty_env(&env_get, "OPENAI_API_KEY"));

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

    let limit = max_ticks.into_inner();
    for tick in 1..=limit {
        let outcome = coord.tick()?;
        match outcome {
            TickOutcome::Completed(exit_tokens) => {
                let ticks = checked_tick_count(tick)?;
                return summarize_completed_session(
                    provider,
                    ticks,
                    coord.view(),
                    coord.contexts(),
                    &exit_tokens,
                    coord.store().load_snapshot(),
                );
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
    MaxTicks::try_new(tick)
        .map_err(|err| AppError::InvalidConfig { field: "ticks", detail: err.to_string() })
}

pub(crate) fn checked_event_count(
    field: &'static str,
    count: usize,
) -> Result<EventCount, AppError> {
    EventCount::try_new(count)
        .map_err(|err| AppError::InvalidConfig { field, detail: err.to_string() })
}

fn summarize_completed_session(
    provider: ProviderChoice,
    ticks: MaxTicks,
    view: ExecutionView<'_>,
    contexts: &ContextStore<String>,
    exit_tokens: &[KernelToken],
    snapshot: Result<EventLogSnapshot, StoreError>,
) -> Result<SessionSummary, AppError> {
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
    let scope_rollup = ScopeRollupList::try_new(view.scope_rollup()).map_err(|err| {
        AppError::InvalidConfig { field: "scope_rollup", detail: err.to_string() }
    })?;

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
