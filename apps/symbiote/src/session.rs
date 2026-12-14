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
    RuntimeError, StoreError, TickOutcome, WorkerPort,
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

/// Maximum number of [`ScopeRollup`] entries retained in a [`ScopeRollupList`]
/// (`10_001`: root scope plus at most one `EnterComposite` per tick up to `MaxTicks`).
pub const MAX_SCOPE_ROLLUPS: usize = MAX_SESSION_TICKS + 1;

const _: () = assert!(
    *MaxTicks::const_new::<MAX_SESSION_TICKS>().as_inner() + 1 == MAX_SCOPE_ROLLUPS,
    "MAX_SCOPE_ROLLUPS must fit root scope plus one child scope per tick up to MaxTicks"
);

/// Error returned when a [`ScopeRollupList`] exceeds [`MAX_SCOPE_ROLLUPS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopeRollupListError {
    len: usize,
}

impl ScopeRollupListError {
    /// Number of [`ScopeRollup`] entries supplied to [`ScopeRollupList::try_new`].
    #[must_use]
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when zero entries were supplied.
    #[must_use]
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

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
    /// Filesystem I/O failed while reading a plan file or inspecting state.
    Io {
        /// Human-readable operation description.
        operation: &'static str,
        /// Underlying failure detail.
        detail: String,
    },
}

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
            Self::TickBudgetExceeded {
                resumability: BudgetStopResumability::Resumable, ..
            }
            | Self::BlockedPollBudgetExceeded {
                resumability: BudgetStopResumability::Resumable,
                ..
            } => EXIT_CODE_RESUMABLE_STOP,
            Self::JobsInDoubt(_) => EXIT_CODE_IN_DOUBT,
            Self::TickBudgetExceeded {
                resumability: BudgetStopResumability::Transient, ..
            }
            | Self::BlockedPollBudgetExceeded {
                resumability: BudgetStopResumability::Transient,
                ..
            }
            | Self::Sim(_)
            | Self::Runtime(_)
            | Self::MissingConfig(_)
            | Self::InvalidConfig { .. }
            | Self::SessionHalted(_)
            | Self::PlanParse(_)
            | Self::PlanCompile(_)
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
mod tests {
    use core::str::FromStr;
    use std::collections::BTreeMap;

    use serde_json::json;
    use symbiote_adapter_cli::{
        CliExecutionMode, CliProviderKind, CliWorkerPort, ExitCode, FakeProcessRunner, ModelName,
        ProcessExit, ProcessOutput,
    };
    use symbiote_adapter_llm::{
        BearerToken, EndpointUrl, FakeHttpTransport, OpenResponsesWorkerPort,
    };
    use symbiote_atlas::{PatternCatalog, PatternId, PatternVersion};
    use symbiote_context::ContextStore;
    use symbiote_kernel::{
        ExecutionState, JobId, KernelError, ROOT_SCOPE_ID, RevisionId, ScopeRollup,
    };
    use symbiote_petri::{
        GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
    };
    use symbiote_runtime::{
        DispatchedJob, ExpansionProposal, RuntimeError, StoreError, WorkerError, WorkerPort,
        WorkerReport,
    };
    use symbiote_sim::SimError;
    use verin::ClosedSet;

    use super::{
        AppError, BudgetStopResumability, CAP_PLAN, CAP_REMEDIATE, EXIT_CODE_FAILURE,
        EXIT_CODE_RESUMABLE_STOP, EventCount, HaltKind, MAX_SCOPE_ROLLUPS,
        PATTERN_FAN_OUT_IMPLEMENT, PATTERN_REMEDIATION, ScopeRollupList, build_cli_provider_config,
        build_starter_catalog, build_starter_workflow, checked_context, checked_event_count,
        checked_tick_count, execute_session_with_worker, resolve_openresponses_config,
        starter_catalog_ids, summarize_completed_session,
    };
    use crate::cli::{CliParseError, GoalText, MaxTicks, OutputFormat, ProviderChoice, RunOptions};

    fn sample_run_options(
        provider: ProviderChoice,
        model: Option<&str>,
        base_url: Option<&str>,
    ) -> Option<RunOptions> {
        let model = match model {
            Some(raw) => Some(ModelName::try_new(raw.to_owned()).ok()?),
            None => None,
        };
        let base_url = match base_url {
            Some(raw) => Some(EndpointUrl::try_new(raw.to_owned()).ok()?),
            None => None,
        };
        GoalText::from_str("deliver milestone").ok().map(|goal| RunOptions {
            provider,
            goal,
            model,
            base_url,
            worker_mode: CliExecutionMode::ReadOnly,
            max_ticks: MaxTicks::const_new::<64>(),
            format: OutputFormat::Text,
        })
    }

    fn agy_receipt(payload: &serde_json::Value) -> String {
        json!({
            "status": "SUCCESS",
            "conversation_id": "conv-app",
            "structured_output": payload
        })
        .to_string()
    }

    fn codex_jsonl(payload: &serde_json::Value) -> String {
        json!({
            "type": "item.completed",
            "item": {
                "id": "m-1",
                "type": "agent_message",
                "text": payload.to_string()
            }
        })
        .to_string()
    }

    fn openresponses_completed(payload: &serde_json::Value) -> String {
        json!({
            "id": "resp-app",
            "status": "completed",
            "output": [{
                "type": "message",
                "content": [{
                    "type": "output_text",
                    "text": payload.to_string()
                }]
            }]
        })
        .to_string()
    }

    mod halt_kind {
        use super::*;

        #[test]
        fn round_trips_closed_set_wire_values() {
            assert_eq!(HaltKind::members(), &[HaltKind::Stuck, HaltKind::Idle]);
            for (idx, &kind) in HaltKind::members().iter().enumerate() {
                assert_eq!(kind.index(), idx);
                assert_eq!(*kind.refined_index().as_inner(), idx);
                assert_eq!(HaltKind::verus_from_index(idx), Some(kind));
                assert_eq!(HaltKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
                assert_eq!(HaltKind::parse(kind.as_str()), Ok(kind));
                assert_eq!(HaltKind::from_str(kind.as_str()), Ok(kind));
                assert_eq!(kind.to_string(), kind.as_str());
            }
            assert_eq!(HaltKind::verus_from_index(2), None);
            assert_eq!(HaltKind::verus_parse_bytes(b"blocked"), None);
            assert!(HaltKind::parse("blocked").is_err());
            assert!(HaltKind::from_str("blocked").is_err());
        }
    }

    mod app_error {
        use super::*;

        #[test]
        fn displays_and_converts_all_variants() {
            let variants = [
                AppError::from(CliParseError::MissingSubcommand),
                AppError::from(SimError::TickBudgetExceeded { limit: 4 }),
                AppError::from(RuntimeError::Kernel(KernelError::SessionNotStarted)),
                AppError::MissingConfig("OPENRESPONSES_MODEL"),
                AppError::InvalidConfig {
                    field: "base_url",
                    detail: "unsupported scheme".to_owned(),
                },
                AppError::SessionHalted(HaltKind::Stuck),
                AppError::SessionHalted(HaltKind::Idle),
                AppError::JobsInDoubt(
                    crate::plan_runner::InDoubtJobList::try_new(vec![
                        crate::plan_runner::InDoubtJobSummary {
                            job_id: JobId::const_new::<1>(),
                            scope_id: ROOT_SCOPE_ID,
                            transition_id: TransitionId::const_new::<1>(),
                            task_id: symbiote_plan::TaskId::try_new("T-1".to_owned()).ok(),
                        },
                        crate::plan_runner::InDoubtJobSummary {
                            job_id: JobId::const_new::<2>(),
                            scope_id: symbiote_kernel::ScopeInstanceId::const_new::<2>(),
                            transition_id: TransitionId::const_new::<2>(),
                            task_id: None,
                        },
                    ])
                    .unwrap_or_default(),
                ),
                AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<10>(),
                    resumability: BudgetStopResumability::Resumable,
                },
                AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<10>(),
                    resumability: BudgetStopResumability::Transient,
                },
                AppError::BlockedPollBudgetExceeded {
                    limit: crate::cli::MaxBlockedPolls::const_new::<10>(),
                    resumability: BudgetStopResumability::Resumable,
                },
                AppError::BlockedPollBudgetExceeded {
                    limit: crate::cli::MaxBlockedPolls::const_new::<10>(),
                    resumability: BudgetStopResumability::Transient,
                },
                AppError::from(symbiote_plan::CompileError::EmptySubgraph {
                    filter: symbiote_plan::PlanFilter::Runnable,
                }),
                AppError::from(symbiote_plan::PlanParseError::MissingTasksSection),
                AppError::Io { operation: "read plan", detail: "not found".to_owned() },
            ];
            for err in variants {
                assert_ne!(err.to_string(), "");
                let dyn_err: &dyn core::error::Error = &err;
                assert_eq!(dyn_err.to_string(), err.to_string());
                if matches!(err, AppError::JobsInDoubt(_)) {
                    let rendered = err.to_string();
                    assert!(rendered.contains("job=1 (T-1)"));
                    assert!(rendered.contains("job=2 (scope=2, transition=2)"));
                }
            }
            let stuck_msg = AppError::SessionHalted(HaltKind::Stuck).to_string();
            assert!(!stuck_msg.contains("without root exit"));
            assert!(stuck_msg.contains("stuck") && stuck_msg.contains("unmatched guarded tokens"));
            let idle_msg = AppError::SessionHalted(HaltKind::Idle).to_string();
            assert!(!idle_msg.contains("without root exit"));
            assert!(idle_msg.contains("idle"));
        }
    }

    mod scope_rollup_list {
        use super::*;

        #[test]
        fn accepts_within_bound_and_rejects_excessive_entries() {
            assert!(ScopeRollupList::empty().is_empty());
            let sample = ScopeRollup {
                scope_id: ROOT_SCOPE_ID,
                parent: None,
                revision: RevisionId::const_new::<1>(),
                open_jobs: 0,
                completed_jobs: 0,
                output_state: symbiote_kernel::ScopeOutputState::Pending,
                drain_state: symbiote_kernel::ScopeDrainState::Active,
            };
            let ok = ScopeRollupList::try_new(vec![sample; MAX_SCOPE_ROLLUPS]);
            assert!(ok.is_ok());
            assert_eq!(ok.map(|list| list.len()), Ok(MAX_SCOPE_ROLLUPS));

            let err = ScopeRollupList::try_new(vec![sample; MAX_SCOPE_ROLLUPS + 1]);
            assert!(err.is_err());
            if let Err(overflow) = err {
                assert_eq!(overflow.len(), MAX_SCOPE_ROLLUPS + 1);
                assert!(!overflow.is_empty());
                assert!(overflow.to_string().contains("exceeds maximum"));
            }
        }

        #[test]
        fn accommodates_maximum_tick_budget_scope_count() {
            let sample = ScopeRollup {
                scope_id: ROOT_SCOPE_ID,
                parent: None,
                revision: RevisionId::const_new::<1>(),
                open_jobs: 0,
                completed_jobs: 0,
                output_state: symbiote_kernel::ScopeOutputState::Returned,
                drain_state: symbiote_kernel::ScopeDrainState::Drained,
            };
            // A 32x32 composite session produces 1,057 scopes within the 10,000-tick budget,
            // and the maximum possible scopes over 10,000 ticks plus root is 10,001.
            assert_eq!(ScopeRollupList::try_new(vec![sample; 1_057]).map(|l| l.len()), Ok(1_057));
            assert_eq!(ScopeRollupList::try_new(vec![sample; 10_001]).map(|l| l.len()), Ok(10_001));
        }
    }

    mod build_starter_workflow {
        use super::*;

        #[test]
        fn creates_valid_two_transition_workflow() {
            let wf = build_starter_workflow();
            assert!(wf.is_some());
            if let Some(net) = wf {
                assert_eq!(net.net().transitions().len(), 2);
                assert_eq!(net.net().places().len(), 3);
            }
        }
    }

    mod build_starter_catalog {
        use super::*;

        #[test]
        fn registers_remediation_and_fan_out_implement_patterns() {
            let catalog = build_starter_catalog();
            let ids = starter_catalog_ids();
            assert_eq!(ids.len(), 2);
            assert_eq!(ids[0].as_str(), PATTERN_REMEDIATION);
            assert_eq!(ids[1].as_str(), PATTERN_FAN_OUT_IMPLEMENT);
            for id in &ids {
                assert!(catalog.get(id, PatternVersion::const_new::<1>()).is_some());
            }
            if let Ok(remediation_id) = PatternId::try_new(PATTERN_REMEDIATION.to_owned()) {
                assert!(catalog.get(&remediation_id, PatternVersion::const_new::<1>()).is_some());
            }
        }
    }

    mod build_cli_provider_config {
        use super::*;

        #[test]
        fn builds_agy_and_codex_configs_with_optional_model() {
            let model = ModelName::try_new("gemini-3.1-pro".to_owned()).ok();
            assert!(model.is_some());
            let agy = build_cli_provider_config(
                CliProviderKind::Agy,
                model,
                CliExecutionMode::WorkspaceWrite,
            );
            assert_eq!(agy.provider, CliProviderKind::Agy);
            assert_eq!(agy.program.as_str(), "agy");
            assert_eq!(agy.execution_mode, CliExecutionMode::WorkspaceWrite);
            assert_eq!(agy.model.as_ref().map(ModelName::as_str), Some("gemini-3.1-pro"));

            let codex =
                build_cli_provider_config(CliProviderKind::Codex, None, CliExecutionMode::ReadOnly);
            assert_eq!(codex.provider, CliProviderKind::Codex);
            assert_eq!(codex.program.as_str(), "codex");
            assert_eq!(codex.execution_mode, CliExecutionMode::ReadOnly);
            assert_eq!(codex.model, None);
        }
    }

    mod resolve_openresponses_config {
        use super::*;

        #[test]
        fn resolves_flag_and_env_fallbacks_and_redacts_api_key() {
            let env_map = BTreeMap::from([
                ("OPENAI_BASE_URL".to_owned(), "https://openai.example.com/v1".to_owned()),
                ("OPENRESPONSES_MODEL".to_owned(), "gpt-5.4".to_owned()),
                ("OPENAI_API_KEY".to_owned(), "sk-env-secret".to_owned()),
            ]);

            let checked =
                sample_run_options(ProviderChoice::OpenResponses, None, None).map(|opts| {
                    let cfg = resolve_openresponses_config(&opts, |k| env_map.get(k).cloned());
                    assert!(cfg.is_ok());
                    if let Ok(resolved) = cfg {
                        assert_eq!(resolved.base_url().as_str(), "https://openai.example.com/v1");
                        assert_eq!(resolved.model.as_str(), "gpt-5.4");
                        assert_eq!(
                            resolved.bearer_token().map(BearerToken::expose_secret),
                            Some("sk-env-secret")
                        );
                        assert!(!format!("{resolved:?}").contains("sk-env-secret"));
                    }

                    let mut preferred_env = env_map.clone();
                    drop(preferred_env.insert(
                        "OPENRESPONSES_BASE_URL".to_owned(),
                        "https://preferred.example.com/v1".to_owned(),
                    ));
                    drop(
                        preferred_env
                            .insert("OPENRESPONSES_API_KEY".to_owned(), "sk-preferred".to_owned()),
                    );
                    let preferred =
                        resolve_openresponses_config(&opts, |k| preferred_env.get(k).cloned());
                    assert!(preferred.is_ok());
                    if let Ok(resolved) = preferred {
                        assert_eq!(
                            resolved.base_url().as_str(),
                            "https://preferred.example.com/v1"
                        );
                        assert_eq!(
                            resolved.bearer_token().map(BearerToken::expose_secret),
                            Some("sk-preferred")
                        );
                    }
                });
            assert_eq!(checked, Some(()));

            let no_key_checked = sample_run_options(
                ProviderChoice::OpenResponses,
                Some("local-model"),
                Some("http://127.0.0.1:8080"),
            )
            .map(|opts| {
                let resolved = resolve_openresponses_config(&opts, |_| None);
                assert!(resolved.is_ok());
                if let Ok(cfg) = resolved {
                    assert_eq!(cfg.base_url().as_str(), "http://127.0.0.1:8080");
                    assert_eq!(cfg.model.as_str(), "local-model");
                    assert_eq!(cfg.bearer_token(), None);
                }
            });
            assert_eq!(no_key_checked, Some(()));
        }

        #[test]
        fn rejects_missing_or_invalid_url_and_model_from_environment() {
            let checked =
                sample_run_options(ProviderChoice::OpenResponses, None, None).map(|opts| {
                    assert!(matches!(
                        resolve_openresponses_config(&opts, |_| None),
                        Err(AppError::MissingConfig(_))
                    ));
                    assert!(matches!(
                        resolve_openresponses_config(&opts, |k| {
                            (k == "OPENRESPONSES_BASE_URL")
                                .then(|| "https://api.example.com/v1".to_owned())
                        }),
                        Err(AppError::MissingConfig(_))
                    ));
                    assert!(matches!(
                        resolve_openresponses_config(&opts, |k| match k {
                            "OPENRESPONSES_BASE_URL" => Some("ftp://invalid".to_owned()),
                            "OPENRESPONSES_MODEL" => Some("gpt-5.4".to_owned()),
                            _ => None,
                        }),
                        Err(AppError::InvalidConfig { field: "base_url", .. })
                    ));
                    assert!(matches!(
                        resolve_openresponses_config(&opts, |k| match k {
                            "OPENRESPONSES_BASE_URL" =>
                                Some("https://api.example.com/v1".to_owned()),
                            "OPENRESPONSES_MODEL" => Some("bad model!".to_owned()),
                            _ => None,
                        }),
                        Err(AppError::InvalidConfig { field: "model", .. })
                    ));
                    assert!(matches!(
                        resolve_openresponses_config(&opts, |k| match k {
                            "OPENRESPONSES_BASE_URL" =>
                                Some("https://api.example.com/v1".to_owned()),
                            "OPENRESPONSES_MODEL" => Some("gpt-5.4".to_owned()),
                            "OPENRESPONSES_API_KEY" => Some("sk-bad\r\nX-Inject: 1".to_owned()),
                            _ => None,
                        }),
                        Err(AppError::InvalidConfig { field: "bearer_token", .. })
                    ));
                    assert!(matches!(
                        resolve_openresponses_config(&opts, |k| match k {
                            "OPENRESPONSES_BASE_URL" =>
                                Some("http://api.example.com/v1".to_owned()),
                            "OPENRESPONSES_MODEL" => Some("gpt-5.4".to_owned()),
                            "OPENRESPONSES_API_KEY" => Some("sk-plain-http-secret".to_owned()),
                            _ => None,
                        }),
                        Err(AppError::InvalidConfig { field: "bearer_token", .. })
                    ));
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_base_url_whose_responses_endpoint_exceeds_bound() {
            let prefix = "https://api.example.com/";
            let near_limit = format!("{prefix}{}", "a".repeat(2_044 - prefix.len()));
            assert_eq!(near_limit.len(), 2_044);

            // Via --base-url CLI option.
            let flag_checked = sample_run_options(
                ProviderChoice::OpenResponses,
                Some("gpt-5.4"),
                Some(&near_limit),
            )
            .map(|opts| {
                assert!(matches!(
                    resolve_openresponses_config(&opts, |_| None),
                    Err(AppError::InvalidConfig { field: "base_url", .. })
                ));
            });
            assert_eq!(flag_checked, Some(()));

            // Via OPENRESPONSES_BASE_URL environment variable.
            let env_checked =
                sample_run_options(ProviderChoice::OpenResponses, Some("gpt-5.4"), None).map(
                    |opts| {
                        assert!(matches!(
                            resolve_openresponses_config(&opts, |k| {
                                (k == "OPENRESPONSES_BASE_URL").then(|| near_limit.clone())
                            }),
                            Err(AppError::InvalidConfig { field: "base_url", .. })
                        ));
                    },
                );
            assert_eq!(env_checked, Some(()));
        }
    }

    mod execute_session_with_worker {
        use std::collections::VecDeque;

        use super::*;

        struct RejectingWorker;

        impl WorkerPort<String> for RejectingWorker {
            fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
                Err(WorkerError::DispatchRejected("offline".to_owned()))
            }

            fn send_cancel(&mut self, _job: JobId) {}

            fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                None
            }
        }

        struct DelayedWorker {
            empty_polls: usize,
            complete_jobs: bool,
            pending: VecDeque<Option<WorkerReport<String>>>,
        }

        impl DelayedWorker {
            const fn new(empty_polls: usize, complete_jobs: bool) -> Self {
                Self { empty_polls, complete_jobs, pending: VecDeque::new() }
            }
        }

        impl WorkerPort<String> for DelayedWorker {
            fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
                let job_id = job.job_id;
                let note = if *job.input.capability() == CAP_PLAN {
                    "async-plan".to_owned()
                } else {
                    "async-verify".to_owned()
                };
                self.pending.push_back(Some(WorkerReport::Started { job: job_id }));
                for _ in 0..self.empty_polls {
                    self.pending.push_back(None);
                }
                if self.complete_jobs {
                    self.pending.push_back(Some(WorkerReport::Succeeded {
                        job: job_id,
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec![note],
                        expansion: None,
                    }));
                }
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId) {}

            fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                self.pending.pop_front().flatten()
            }
        }

        struct StuckWorker {
            pending: VecDeque<WorkerReport<String>>,
        }

        impl StuckWorker {
            const fn new() -> Self {
                Self { pending: VecDeque::new() }
            }

            fn guarded_child_workflow()
            -> Option<WorkflowNet<symbiote_kernel::CapabilityId, GuardTag>> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let tr = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, Some(GuardTag::const_new::<2>()))],
                    vec![p2],
                    CAP_REMEDIATE,
                )
                .ok()?;
                let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
                WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
            }
        }

        impl WorkerPort<String> for StuckWorker {
            fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
                self.pending.push_back(WorkerReport::Started { job: job.job_id });
                self.pending.push_back(WorkerReport::Succeeded {
                    job: job.job_id,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec!["unmatched".to_owned()],
                    expansion: Self::guarded_child_workflow().map(ExpansionProposal::Inline),
                });
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId) {}

            fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                self.pending.pop_front()
            }
        }

        #[test]
        fn runs_agy_and_codex_workers_with_dynamic_splice() {
            let goal = GoalText::from_str("ship verified app").ok();
            let checked = goal.map(|g| {
                let mut agy_runner = FakeProcessRunner::new();
                agy_runner.push_stdout(agy_receipt(&json!({
                    "outcome": 1,
                    "context_delta": ["plan-ok"],
                    "expansion": { "PatternRef": { "id": "remediation", "version": 1 } }
                })));
                agy_runner.push_stdout(agy_receipt(&json!({
                    "outcome": 1,
                    "context_delta": ["remediated"]
                })));
                agy_runner.push_stdout(agy_receipt(&json!({
                    "outcome": 1,
                    "context_delta": ["verified"]
                })));
                let agy_worker = CliWorkerPort::new(
                    build_cli_provider_config(
                        CliProviderKind::Agy,
                        ModelName::try_new("gemini-3.1-pro".to_owned()).ok(),
                        CliExecutionMode::ReadOnly,
                    ),
                    agy_runner,
                    starter_catalog_ids(),
                );
                let agy_summary = execute_session_with_worker(
                    ProviderChoice::Agy,
                    &g,
                    MaxTicks::const_new::<64>(),
                    agy_worker,
                );
                assert!(agy_summary.is_ok());
                if let Ok(rep) = agy_summary {
                    assert_eq!(rep.provider, ProviderChoice::Agy);
                    assert_eq!(rep.splices_admitted, EventCount::const_new::<1>());
                    assert_eq!(
                        rep.final_context.items(),
                        ["ship verified app", "plan-ok", "remediated", "verified"]
                    );
                    assert_eq!(rep.scope_rollup.len(), 1);
                    assert_eq!(rep.scope_rollup[0].scope_id, ROOT_SCOPE_ID);
                    assert_eq!(rep.scope_rollup[0].revision, RevisionId::const_new::<2>());
                    assert!(rep.scope_rollup[0].output_state.is_returned());
                    assert!(rep.scope_rollup[0].drain_state.is_drained());
                }

                let mut codex_runner = FakeProcessRunner::new();
                codex_runner.push_stdout(codex_jsonl(&json!({
                    "outcome": 1,
                    "context_delta": ["codex-plan"]
                })));
                codex_runner.push_stdout(codex_jsonl(&json!({
                    "outcome": 1,
                    "context_delta": ["codex-verify"]
                })));
                let codex_worker = CliWorkerPort::new(
                    build_cli_provider_config(
                        CliProviderKind::Codex,
                        ModelName::try_new("gpt-5.4".to_owned()).ok(),
                        CliExecutionMode::ReadOnly,
                    ),
                    codex_runner,
                    starter_catalog_ids(),
                );
                let codex_summary = execute_session_with_worker(
                    ProviderChoice::Codex,
                    &g,
                    MaxTicks::const_new::<64>(),
                    codex_worker,
                );
                assert!(codex_summary.is_ok());
                if let Ok(rep) = codex_summary {
                    assert_eq!(rep.provider, ProviderChoice::Codex);
                    assert_eq!(rep.splices_admitted, EventCount::const_new::<0>());
                    assert_eq!(
                        rep.final_context.items(),
                        ["ship verified app", "codex-plan", "codex-verify"]
                    );
                }
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn runs_openresponses_worker_over_fake_http_transport() {
            let goal = GoalText::from_str("ship verified app").ok();
            let opts = sample_run_options(
                ProviderChoice::OpenResponses,
                Some("gpt-5.4"),
                Some("https://api.example.com/v1"),
            );
            let checked = goal.zip(opts).map(|(g, o)| {
                let mut transport = FakeHttpTransport::new();
                transport.push_json_ok(openresponses_completed(&json!({
                    "outcome": 1,
                    "context_delta": ["llm-plan"]
                })));
                transport.push_json_ok(openresponses_completed(&json!({
                    "outcome": 1,
                    "context_delta": ["llm-verify"]
                })));
                if let Ok(cfg) = resolve_openresponses_config(&o, |_| None) {
                    let llm_worker =
                        OpenResponsesWorkerPort::new(cfg, transport, starter_catalog_ids());
                    let llm_summary = execute_session_with_worker(
                        ProviderChoice::OpenResponses,
                        &g,
                        MaxTicks::const_new::<64>(),
                        llm_worker,
                    );
                    assert!(llm_summary.is_ok());
                    if let Ok(rep) = llm_summary {
                        assert_eq!(rep.provider, ProviderChoice::OpenResponses);
                        assert_eq!(
                            rep.final_context.items(),
                            ["ship verified app", "llm-plan", "llm-verify"]
                        );
                    }
                }
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reports_tick_budget_exceeded_and_halted_sessions() {
            let goal = GoalText::from_str("check failure modes").ok();
            let checked = goal.map(|g| {
                // Budget of 2 ticks cannot complete a 2-step workflow.
                let mut fast_runner = FakeProcessRunner::new();
                fast_runner.push_stdout(agy_receipt(&json!({
                    "outcome": 1,
                    "context_delta": ["plan"]
                })));
                let worker_budget = CliWorkerPort::new(
                    build_cli_provider_config(
                        CliProviderKind::Agy,
                        None,
                        CliExecutionMode::ReadOnly,
                    ),
                    fast_runner,
                    starter_catalog_ids(),
                );
                let budget_res = execute_session_with_worker(
                    ProviderChoice::Agy,
                    &g,
                    MaxTicks::const_new::<2>(),
                    worker_budget,
                );
                assert_eq!(
                    budget_res,
                    Err(AppError::TickBudgetExceeded {
                        limit: MaxTicks::const_new::<2>(),
                        resumability: BudgetStopResumability::Transient,
                    })
                );
                assert_eq!(budget_res.err().map(|e| e.exit_code()), Some(EXIT_CODE_FAILURE));
                assert_eq!(
                    AppError::TickBudgetExceeded {
                        limit: MaxTicks::const_new::<2>(),
                        resumability: BudgetStopResumability::Resumable,
                    }
                    .exit_code(),
                    EXIT_CODE_RESUMABLE_STOP
                );

                // Non-zero exit fails the Plan job so Session halts in Idle.
                let mut failing_runner = FakeProcessRunner::new();
                failing_runner.push_output(ProcessOutput {
                    exit: ProcessExit::Exited(ExitCode::const_new::<1>()),
                    stdout: String::new(),
                    stderr: "provider failed".to_owned(),
                });
                let worker_fail = CliWorkerPort::new(
                    build_cli_provider_config(
                        CliProviderKind::Agy,
                        None,
                        CliExecutionMode::ReadOnly,
                    ),
                    failing_runner,
                    starter_catalog_ids(),
                );
                assert_eq!(
                    execute_session_with_worker(
                        ProviderChoice::Agy,
                        &g,
                        MaxTicks::const_new::<32>(),
                        worker_fail,
                    ),
                    Err(AppError::SessionHalted(HaltKind::Idle))
                );

                // Unmatched guarded Token halts immediately with HaltKind::Stuck.
                assert_eq!(
                    execute_session_with_worker(
                        ProviderChoice::Agy,
                        &g,
                        MaxTicks::const_new::<32>(),
                        StuckWorker::new(),
                    ),
                    Err(AppError::SessionHalted(HaltKind::Stuck))
                );

                // Worker dispatch rejection surfaces as AppError::Runtime(RuntimeError::Worker(_)).
                assert_eq!(
                    execute_session_with_worker(
                        ProviderChoice::Agy,
                        &g,
                        MaxTicks::const_new::<32>(),
                        RejectingWorker,
                    ),
                    Err(AppError::Runtime(RuntimeError::Worker(WorkerError::DispatchRejected(
                        "offline".to_owned()
                    ))))
                );
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn continues_polling_through_blocked_ticks_until_completion_or_budget() {
            let goal = GoalText::from_str("async work").ok();
            let checked = goal.map(|g| {
                // One or more empty polls between Started and Succeeded complete cleanly.
                for empty_polls in [0usize, 1, 3] {
                    let expected_ticks = 9 + 2 * empty_polls;
                    let exact_budget = MaxTicks::try_new(expected_ticks).ok();
                    let tight_budget = MaxTicks::try_new(expected_ticks - 1).ok();
                    assert!(exact_budget.is_some());
                    assert!(tight_budget.is_some());

                    if let Some(budget) = exact_budget {
                        let result = execute_session_with_worker(
                            ProviderChoice::Codex,
                            &g,
                            budget,
                            DelayedWorker::new(empty_polls, true),
                        );
                        assert!(result.is_ok(), "empty_polls={empty_polls}, result={result:?}");
                        if let Ok(summary) = result {
                            assert_eq!(summary.ticks, budget);
                            assert_eq!(
                                summary.final_context.items(),
                                ["async work", "async-plan", "async-verify"]
                            );
                        }
                    }

                    if let Some(budget) = tight_budget {
                        let exceeded = execute_session_with_worker(
                            ProviderChoice::Codex,
                            &g,
                            budget,
                            DelayedWorker::new(empty_polls, true),
                        );
                        assert_eq!(
                            exceeded,
                            Err(AppError::TickBudgetExceeded {
                                limit: budget,
                                resumability: BudgetStopResumability::Transient,
                            })
                        );
                    }
                }

                // Staying Blocked past max_ticks returns TickBudgetExceeded, not SessionHalted.
                let stalled = execute_session_with_worker(
                    ProviderChoice::Codex,
                    &g,
                    MaxTicks::const_new::<8>(),
                    DelayedWorker::new(0, false),
                );
                assert_eq!(
                    stalled,
                    Err(AppError::TickBudgetExceeded {
                        limit: MaxTicks::const_new::<8>(),
                        resumability: BudgetStopResumability::Transient,
                    })
                );
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn propagates_snapshot_load_error_instead_of_silently_defaulting() {
            let state = ExecutionState::new();
            let contexts = ContextStore::new();
            let err = StoreError::Backend("snapshot I/O failure".to_owned());
            let result = summarize_completed_session(
                ProviderChoice::Agy,
                MaxTicks::const_new::<1>(),
                state.view(),
                &contexts,
                &[],
                Err(err.clone()),
            );
            assert_eq!(result, Err(AppError::Runtime(RuntimeError::Store(err))));
        }

        struct ForkToExitWorker {
            reports: VecDeque<WorkerReport<String>>,
        }

        impl ForkToExitWorker {
            fn inline_fork_to_exit() -> Option<WorkflowNet<symbiote_kernel::CapabilityId, GuardTag>>
            {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p_exit = PlaceId::const_new::<4>();
                let t1 = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p3],
                    symbiote_kernel::CapabilityId::const_new::<10>(),
                )
                .ok()?;
                let t2 = Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p2, None)],
                    vec![p_exit],
                    symbiote_kernel::CapabilityId::const_new::<11>(),
                )
                .ok()?;
                let t3 = Transition::try_atomic(
                    TransitionId::const_new::<3>(),
                    vec![InputPort::dependency(p3, None)],
                    vec![p_exit],
                    symbiote_kernel::CapabilityId::const_new::<12>(),
                )
                .ok()?;
                let net = PetriNet::try_new(vec![p1, p2, p3, p_exit], vec![t1, t2, t3]).ok()?;
                WorkflowNet::try_new(net, p1, p_exit, Vec::new()).ok()
            }
        }

        impl WorkerPort<String> for ForkToExitWorker {
            fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
                let cap = *job.input.capability();
                let (delta, expansion) = if cap == CAP_PLAN {
                    (vec!["plan-done".to_owned()], None)
                } else if cap == super::super::CAP_VERIFY {
                    (
                        vec!["verify-done".to_owned()],
                        Self::inline_fork_to_exit().map(ExpansionProposal::Inline),
                    )
                } else if cap == symbiote_kernel::CapabilityId::const_new::<10>() {
                    (vec!["fork-done".to_owned()], None)
                } else if cap == symbiote_kernel::CapabilityId::const_new::<11>() {
                    (vec!["branch-left".to_owned()], None)
                } else {
                    (vec!["branch-right".to_owned()], None)
                };
                self.reports.push_back(WorkerReport::Started { job: job.job_id });
                self.reports.push_back(WorkerReport::Succeeded {
                    job: job.job_id,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: delta,
                    expansion,
                });
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId) {}

            fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                self.reports.pop_front()
            }
        }

        #[test]
        fn joins_all_root_exit_tokens_in_canonical_order() {
            let goal = GoalText::from_str("multi-exit").ok();
            let checked = goal.map(|g| {
                let summary = execute_session_with_worker(
                    ProviderChoice::Agy,
                    &g,
                    MaxTicks::const_new::<64>(),
                    ForkToExitWorker { reports: VecDeque::new() },
                );
                assert!(summary.is_ok(), "unexpected error: {summary:?}");
                if let Ok(sum) = summary {
                    assert_eq!(
                        sum.final_context.items(),
                        &[
                            "multi-exit".to_owned(),
                            "plan-done".to_owned(),
                            "verify-done".to_owned(),
                            "fork-done".to_owned(),
                            "branch-left".to_owned(),
                            "branch-right".to_owned(),
                        ]
                    );
                }
            });
            assert_eq!(checked, Some(()));

            let state = ExecutionState::new();
            let empty_store = ContextStore::new();
            let empty_summary = summarize_completed_session(
                ProviderChoice::Agy,
                MaxTicks::const_new::<1>(),
                state.view(),
                &empty_store,
                &[],
                Ok(symbiote_runtime::EventLogSnapshot::default()),
            );
            assert!(empty_summary.is_ok_and(|s| s.final_context.is_empty()));
        }

        #[test]
        fn summarize_fails_closed_on_missing_or_overflowing_exit_context() {
            let state = ExecutionState::new();
            let empty_store = ContextStore::new();
            let mut env = symbiote_runtime::DeterministicEnv::new();
            let e1 = symbiote_runtime::RuntimeEnv::next_event_id(
                &mut env,
                symbiote_runtime::COORDINATOR_PRODUCER,
            )
            .ok();
            let e2 = symbiote_runtime::RuntimeEnv::next_event_id(
                &mut env,
                symbiote_runtime::COORDINATOR_PRODUCER,
            )
            .ok();
            let checked_errors = e1.zip(e2).map(|(e1, e2)| {
                let missing_id = symbiote_context::ContextId::const_new::<9>();
                let missing_tok =
                    symbiote_kernel::KernelToken::new(e1, missing_id, GuardTag::const_new::<1>());
                let missing_res = summarize_completed_session(
                    ProviderChoice::Agy,
                    MaxTicks::const_new::<1>(),
                    state.view(),
                    &empty_store,
                    &[missing_tok],
                    Ok(symbiote_runtime::EventLogSnapshot::default()),
                );
                assert_eq!(
                    missing_res,
                    Err(AppError::Runtime(RuntimeError::Kernel(KernelError::MissingContext(
                        missing_id
                    ))))
                );

                let mut store = ContextStore::new();
                let left_ctx = symbiote_context::Context::try_new(
                    (0..150).map(|i| format!("l-{i}")).collect(),
                )
                .ok()
                .and_then(|c| store.intern(c).ok());
                let right_ctx = symbiote_context::Context::try_new(
                    (0..150).map(|i| format!("r-{i}")).collect(),
                )
                .ok()
                .and_then(|c| store.intern(c).ok());
                let overflow_checked = left_ctx.zip(right_ctx).map(|(c1, c2)| {
                    let t1 = symbiote_kernel::KernelToken::new(e1, c1, GuardTag::const_new::<1>());
                    let t2 = symbiote_kernel::KernelToken::new(e2, c2, GuardTag::const_new::<1>());
                    let res = summarize_completed_session(
                        ProviderChoice::Agy,
                        MaxTicks::const_new::<1>(),
                        state.view(),
                        &store,
                        &[t1, t2],
                        Ok(symbiote_runtime::EventLogSnapshot::default()),
                    );
                    assert_eq!(
                        res,
                        Err(AppError::Runtime(RuntimeError::Context(
                            symbiote_context::ContextError::LimitExceeded
                        )))
                    );
                });
                assert_eq!(overflow_checked, Some(()));
            });
            assert_eq!(checked_errors, Some(()));
        }

        #[test]
        fn domain_validation_helpers_propagate_errors_without_fallback() {
            assert!(checked_context(vec!["goal".to_owned()]).is_ok());
            assert_eq!(
                checked_context(vec!["item".to_owned(); symbiote_context::MAX_CONTEXT_ITEMS + 1]),
                Err(AppError::Runtime(RuntimeError::Context(
                    symbiote_context::ContextError::LimitExceeded
                )))
            );

            assert_eq!(checked_tick_count(1), Ok(MaxTicks::const_new::<1>()));
            assert!(matches!(
                checked_tick_count(0),
                Err(AppError::InvalidConfig { field: "ticks", .. })
            ));
            assert!(matches!(
                checked_tick_count(crate::cli::MAX_SESSION_TICKS + 1),
                Err(AppError::InvalidConfig { field: "ticks", .. })
            ));

            assert_eq!(checked_event_count("accepted_events", 0), Ok(EventCount::const_new::<0>()));
            assert_eq!(
                checked_event_count("splices_admitted", 1_000_000),
                Ok(EventCount::const_new::<1_000_000>())
            );
            assert!(matches!(
                checked_event_count("rejected_events", 1_000_001),
                Err(AppError::InvalidConfig { field: "rejected_events", .. })
            ));
        }
    }
}

#[cfg(test)]
mod proptests {
    use core::str::FromStr;
    use std::collections::VecDeque;

    use proptest::prelude::*;
    use serde_json::json;
    use symbiote_adapter_cli::{
        CliExecutionMode, CliProviderKind, CliWorkerPort, FakeProcessRunner, ModelName,
    };
    use symbiote_adapter_llm::EndpointUrl;
    use symbiote_kernel::JobId;
    use symbiote_petri::GuardTag;
    use symbiote_runtime::{DispatchedJob, WorkerError, WorkerPort, WorkerReport};
    use verin::ClosedSet;

    use super::{
        AppError, CAP_PLAN, EventCount, HaltKind, build_cli_provider_config,
        execute_session_with_worker, resolve_openresponses_config, starter_catalog_ids,
    };
    use crate::cli::{GoalText, MaxTicks, OutputFormat, ProviderChoice, RunOptions};

    mod halt_kind {
        use super::*;

        proptest! {
            #[test]
            fn index_and_wire_representation_round_trip(idx in 0usize..2) {
                let kind = HaltKind::members()[idx];
                prop_assert_eq!(kind.index(), idx);
                prop_assert_eq!(HaltKind::verus_from_index(idx), Some(kind));
                prop_assert_eq!(HaltKind::parse(kind.as_str()), Ok(kind));
                prop_assert_eq!(HaltKind::from_str(kind.as_str()), Ok(kind));
                prop_assert_eq!(HaltKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
                prop_assert_eq!(kind.to_string(), kind.as_str());
            }
        }
    }

    mod resolve_openresponses_config {
        use super::*;

        proptest! {
            #[test]
            fn prefers_explicit_flags_over_environment_and_redacts_secret_tokens(
                host in "[a-z0-9]{1,12}",
                model in "[a-zA-Z0-9._-]{1,24}",
                secret in "sk-[a-zA-Z0-9]{8,20}",
            ) {
                let flag_url = format!("https://{host}.example.com/v1");
                if let (Ok(goal), Ok(parsed_model), Ok(parsed_url)) = (
                    GoalText::from_str("goal"),
                    ModelName::try_new(model.clone()),
                    EndpointUrl::try_new(flag_url.clone()),
                ) {
                    let opts = RunOptions {
                        provider: ProviderChoice::OpenResponses,
                        goal,
                        model: Some(parsed_model),
                        base_url: Some(parsed_url),
                        worker_mode: CliExecutionMode::ReadOnly,
                        max_ticks: MaxTicks::const_new::<32>(),
                        format: OutputFormat::Text,
                    };
                    let resolved = resolve_openresponses_config(&opts, |key| match key {
                        "OPENRESPONSES_BASE_URL" => Some("https://fallback.example.com/v1".to_owned()),
                        "OPENRESPONSES_MODEL" => Some("fallback-model".to_owned()),
                        "OPENRESPONSES_API_KEY" => Some(secret.clone()),
                        _ => None,
                    });
                    prop_assert!(resolved.is_ok());
                    if let Ok(cfg) = resolved {
                        prop_assert_eq!(cfg.base_url().as_str(), flag_url.as_str());
                        prop_assert_eq!(cfg.model.as_str(), model.as_str());
                        prop_assert_eq!(
                            cfg.bearer_token()
                                .map(symbiote_adapter_llm::BearerToken::expose_secret),
                            Some(secret.as_str())
                        );
                        let rendered = format!("{cfg:?}");
                        prop_assert!(!rendered.contains(&secret));
                    }
                }
            }
        }
    }

    mod execute_session_with_worker {
        use super::*;

        struct PropDelayedWorker {
            empty_polls: usize,
            complete_jobs: bool,
            plan_note: String,
            verify_note: String,
            pending: VecDeque<Option<WorkerReport<String>>>,
        }

        impl PropDelayedWorker {
            const fn new(
                empty_polls: usize,
                complete_jobs: bool,
                plan_note: String,
                verify_note: String,
            ) -> Self {
                Self {
                    empty_polls,
                    complete_jobs,
                    plan_note,
                    verify_note,
                    pending: VecDeque::new(),
                }
            }
        }

        impl WorkerPort<String> for PropDelayedWorker {
            fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
                let note = if *job.input.capability() == CAP_PLAN {
                    self.plan_note.clone()
                } else {
                    self.verify_note.clone()
                };
                self.pending.push_back(Some(WorkerReport::Started { job: job.job_id }));
                for _ in 0..self.empty_polls {
                    self.pending.push_back(None);
                }
                if self.complete_jobs {
                    self.pending.push_back(Some(WorkerReport::Succeeded {
                        job: job.job_id,
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec![note],
                        expansion: None,
                    }));
                }
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId) {}

            fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                self.pending.pop_front().flatten()
            }
        }

        proptest! {
            #[test]
            fn accumulates_goal_and_provider_deltas_in_order(
                goal_raw in "[a-zA-Z0-9_-]{1,24}",
                plan_note in "[a-zA-Z0-9_-]{1,16}",
                verify_note in "[a-zA-Z0-9_-]{1,16}",
            ) {
                if let Ok(goal) = GoalText::try_new(goal_raw.clone()) {
                    let mut runner = FakeProcessRunner::new();
                    runner.push_stdout(
                        json!({
                            "status": "SUCCESS",
                            "structured_output": {
                                "outcome": 1,
                                "context_delta": [plan_note.clone()]
                            }
                        })
                        .to_string(),
                    );
                    runner.push_stdout(
                        json!({
                            "status": "SUCCESS",
                            "structured_output": {
                                "outcome": 1,
                                "context_delta": [verify_note.clone()]
                            }
                        })
                        .to_string(),
                    );
                    let worker = CliWorkerPort::new(
                        build_cli_provider_config(
                        CliProviderKind::Agy,
                        None,
                        CliExecutionMode::ReadOnly,
                    ),
                        runner,
                        starter_catalog_ids(),
                    );
                    let res = execute_session_with_worker(
                        ProviderChoice::Agy,
                        &goal,
                        MaxTicks::const_new::<64>(),
                        worker,
                    );
                    prop_assert!(res.is_ok());
                    if let Ok(summary) = res {
                        prop_assert_eq!(
                            summary.final_context.items(),
                            &[goal_raw, plan_note, verify_note]
                        );
                        prop_assert_eq!(summary.splices_admitted, EventCount::const_new::<0>());
                    }
                }
            }

            #[test]
            fn polls_through_any_bounded_empty_polls_and_enforces_tick_budget(
                empty_polls in 0usize..=12,
                goal_raw in "[a-zA-Z0-9_-]{1,16}",
                plan_note in "[a-zA-Z0-9_-]{1,12}",
                verify_note in "[a-zA-Z0-9_-]{1,12}",
            ) {
                if let Ok(goal) = GoalText::try_new(goal_raw.clone()) {
                    let expected_ticks = 9 + 2 * empty_polls;
                    if let Ok(exact_budget) = MaxTicks::try_new(expected_ticks) {
                        let res = execute_session_with_worker(
                            ProviderChoice::Codex,
                            &goal,
                            exact_budget,
                            PropDelayedWorker::new(
                                empty_polls,
                                true,
                                plan_note.clone(),
                                verify_note.clone(),
                            ),
                        );
                        prop_assert!(res.is_ok());
                        if let Ok(summary) = res {
                            prop_assert_eq!(summary.ticks, exact_budget);
                            prop_assert_eq!(
                                summary.final_context.items(),
                                &[goal_raw, plan_note.clone(), verify_note.clone()]
                            );
                        }
                    }

                    if let Ok(short_budget) = MaxTicks::try_new(expected_ticks - 1) {
                        let exceeded = execute_session_with_worker(
                            ProviderChoice::Codex,
                            &goal,
                            short_budget,
                            PropDelayedWorker::new(empty_polls, true, plan_note, verify_note),
                        );
                        prop_assert_eq!(
                            exceeded,
                            Err(AppError::TickBudgetExceeded {
                                limit: short_budget,
                                resumability: crate::session::BudgetStopResumability::Transient,
                            })
                        );
                    }

                    let stalled_budget = MaxTicks::const_new::<6>();
                    let stalled = execute_session_with_worker(
                        ProviderChoice::Codex,
                        &goal,
                        stalled_budget,
                        PropDelayedWorker::new(empty_polls, false, String::new(), String::new()),
                    );
                    prop_assert_eq!(
                        stalled,
                        Err(AppError::TickBudgetExceeded {
                            limit: stalled_budget,
                            resumability: crate::session::BudgetStopResumability::Transient,
                        })
                    );
                }
            }
        }
    }
}
