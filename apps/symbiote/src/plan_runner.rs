//! Plan compilation, capability routing, durable persistence, and concurrent
//! CLI execution for `symbiote run-plan`.

use core::fmt;
use core::fmt::Write as _;
use core::ops::Deref;
use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use symbiote_adapter_cli::{
    CapabilityTaskRouter, CliExecutionMode, CliFailureDiagnostic, CliTaskRoute, CliTimeoutSecs,
    CommandSpec, ConcurrentCliWorkerPort, ExitCode, ProcessError, ProcessExit, ProcessSpawner,
    PromptText, SyntheticOutcome, TaskRoute, TaskRouteKey, UnroutedJobPolicy, WorkingDir,
};
use symbiote_context::{Context, ContextStore};
use symbiote_event_log::{Accepted, DEFAULT_MAX_EVENTS, EventId};
use symbiote_kernel::{
    CapabilityId, ExecutionState, Fact, FailureKind, JobId, JobPhase, ROOT_SCOPE_ID,
    RetrySafetyEvidence, RetryWitnessId, ScopeInstanceId, SessionId,
};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_plan::{
    BoundTask, CAP_PLAN_FORK, CAP_PLAN_JOIN, CompiledPlan, JoinedLeaves, MAX_PLAN_TASKS,
    MAX_PLAN_YAML_BYTES, PlanStepKind, PlanYaml, TaskBinding, TaskBindingBody, TaskBranch, TaskId,
    TaskStatus, TaskTitle, parse_plan_yaml,
};
use symbiote_runtime::{
    ContextStoreSink, Coordinator, DeterministicEnv, EventLogStore, FileContextLog,
    FileEventLogStore, InMemoryEventLogStore, NoopContextSink, RuntimeError, SessionPersistence,
    TickMode, TickOutcome,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::cli::{
    CatalogMode, CliProviderChoice, ExecutionMode, MaxBlockedPolls, MaxTicks, PlanFilterMode,
    PlanPath, PollIntervalMs, ResumeMode, RunPlanOptions, StateDirPath,
};
use crate::session::{
    AppError, BudgetStopResumability, EventCount, HaltKind, ScopeRollupList,
    build_cli_provider_config, build_starter_catalog, checked_context, checked_event_count,
    derive_final_context, starter_catalog_ids,
};

/// Maximum number of compiled transitions permitted in a [`CompiledStepList`]
/// (`MAX_PLAN_TASKS` real tasks plus optional synthetic `PlanFork` and `PlanJoin`).
pub const MAX_COMPILED_STEPS: usize = MAX_PLAN_TASKS + 2;

/// Maximum total `TickKind::Blocked` polls tracked across all waits (`10_000_000_000`).
pub const MAX_TOTAL_BLOCKED_POLLS: u64 = 10_000_000_000;

const PLAN_BINDINGS_FILE_NAME: &str = "plan_bindings.json";
const MAX_PLAN_BINDINGS_BYTES: usize = 4 * 1024 * 1024;
static PLAN_BINDINGS_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedPlanBinding {
    capability_id: CapabilityId,
    transition_id: TransitionId,
    kind: PlanStepKind,
    task_id: Option<String>,
    title: Option<String>,
    description: Option<String>,
    git_branch: Option<String>,
    working_dir: Option<String>,
}

const fn default_legacy_plan_capacity() -> Capacity {
    Capacity::const_new::<1>()
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedPlanBindings {
    filter: String,
    #[serde(default)]
    worker_mode: CliExecutionMode,
    #[serde(default)]
    catalog: CatalogMode,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    base_dir: Option<String>,
    #[serde(default = "default_legacy_plan_capacity")]
    capacity: Capacity,
    bindings: Vec<PersistedPlanBinding>,
}

/// Bounded total count of `TickKind::Blocked` wait polls across a `run-plan` invocation
/// (`0..=10_000_000_000`), accommodating up to `MaxTicks` (`10_000`) consecutive
/// `MaxBlockedPolls` (`172_800`) waits without overflowing [`EventCount`].
#[verin::domain(0..=10_000_000_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockedPollCount(u64);

impl BlockedPollCount {
    /// Construct a [`BlockedPollCount`], saturating at [`MAX_TOTAL_BLOCKED_POLLS`].
    #[inline]
    #[must_use]
    pub const fn saturating_new(raw: u64) -> Self {
        match Self::try_new(raw) {
            Ok(val) => val,
            Err(_) => Self::const_new::<MAX_TOTAL_BLOCKED_POLLS>(),
        }
    }
}

/// Closed presence classification for synthetic `PlanFork` or `PlanJoin` transitions.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SyntheticStepPresence {
    /// No synthetic transition was inserted during compilation.
    #[verin(wire = "absent")]
    Absent,
    /// One synthetic transition was inserted during compilation.
    #[verin(wire = "present")]
    Present,
}

impl SyntheticStepPresence {
    /// Convert a boolean presence indicator into [`SyntheticStepPresence`].
    #[inline]
    #[must_use]
    pub(crate) const fn from_present(present: bool) -> Self {
        if present { Self::Present } else { Self::Absent }
    }

    /// Return `true` when this synthetic transition is present.
    #[inline]
    #[must_use]
    pub const fn is_present(self) -> bool {
        matches!(self, Self::Present)
    }
}

/// Error returned when a bounded plan summary collection exceeds its capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundedListError {
    actual: usize,
    max: usize,
}

impl BoundedListError {
    /// Construct a bounded list error with observed and maximum item counts.
    #[inline]
    #[must_use]
    pub(crate) const fn new(actual: usize, max: usize) -> Self {
        Self { actual, max }
    }

    /// Return the rejected item count.
    #[inline]
    #[must_use]
    pub const fn actual(&self) -> usize {
        self.actual
    }

    /// Return the maximum permitted item count.
    #[inline]
    #[must_use]
    pub const fn max(&self) -> usize {
        self.max
    }
}

impl fmt::Display for BoundedListError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "list length {} exceeds maximum {}", self.actual, self.max)
    }
}

impl core::error::Error for BoundedListError {}

/// Observable summary of one compiled `Transition` binding inside a `CompiledPlan`.
///
/// Role determines field presence by construction: `PlanFork` carries zero
/// task metadata or prerequisites, `PlanJoin` carries its validated
/// [`JoinedLeaves`] (`2..=MAX_INPUT_PORTS` distinct leaves), and `Task`
/// carries a validated [`BoundTask`] (`capability_id` in `1001..=2024`,
/// unique non-self prerequisites) paired with its resolved [`WorkingDir`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompiledStepSummary {
    /// Synthetic multi-root `PlanFork` step (`CAP_PLAN_FORK`).
    PlanFork {
        /// `TransitionId` inside the compiled `WorkflowNet`.
        transition_id: TransitionId,
    },
    /// Real compiled `PlanTask` step with validated [`BoundTask`] and resolved [`WorkingDir`].
    Task {
        /// `TransitionId` inside the compiled `WorkflowNet`.
        transition_id: TransitionId,
        /// Validated task binding payload (`1001..=2024`, unique non-self prerequisites).
        task: BoundTask,
        /// Resolved [`WorkingDir`] for executing this `PlanTask`.
        working_dir: WorkingDir,
    },
    /// Synthetic multi-leaf `PlanJoin` step (`CAP_PLAN_JOIN`).
    PlanJoin {
        /// `TransitionId` inside the compiled `WorkflowNet`.
        transition_id: TransitionId,
        /// Validated `2..=MAX_INPUT_PORTS` distinct joined leaf [`TaskId`]s in canonical port order.
        leaves: JoinedLeaves,
    },
}

impl CompiledStepSummary {
    /// Return the deterministic [`CapabilityId`] bound to this step.
    #[inline]
    #[must_use]
    pub const fn capability_id(&self) -> CapabilityId {
        match self {
            Self::PlanFork { .. } => CAP_PLAN_FORK,
            Self::Task { task, .. } => task.capability_id(),
            Self::PlanJoin { .. } => CAP_PLAN_JOIN,
        }
    }

    /// Return the [`TransitionId`] inside the compiled `WorkflowNet`.
    #[inline]
    #[must_use]
    pub const fn transition_id(&self) -> TransitionId {
        match self {
            Self::PlanFork { transition_id }
            | Self::Task { transition_id, .. }
            | Self::PlanJoin { transition_id, .. } => *transition_id,
        }
    }

    /// Return the closed [`PlanStepKind`] classification of this step.
    #[inline]
    #[must_use]
    pub const fn kind(&self) -> PlanStepKind {
        match self {
            Self::PlanFork { .. } => PlanStepKind::PlanFork,
            Self::Task { .. } => PlanStepKind::Task,
            Self::PlanJoin { .. } => PlanStepKind::PlanJoin,
        }
    }

    /// Borrow the validated [`BoundTask`] payload for `Task`, or `None` for synthetic steps.
    #[inline]
    #[must_use]
    pub const fn task(&self) -> Option<&BoundTask> {
        match self {
            Self::Task { task, .. } => Some(task),
            Self::PlanFork { .. } | Self::PlanJoin { .. } => None,
        }
    }

    /// Borrow the validated [`JoinedLeaves`] payload for `PlanJoin`, or `None` for other steps.
    #[inline]
    #[must_use]
    pub const fn joined_leaves(&self) -> Option<&JoinedLeaves> {
        match self {
            Self::PlanJoin { leaves, .. } => Some(leaves),
            Self::PlanFork { .. } | Self::Task { .. } => None,
        }
    }

    /// Return the bound [`TaskId`] for `Task`, or `None` for synthetic steps.
    #[inline]
    #[must_use]
    pub const fn task_id(&self) -> Option<&TaskId> {
        match self {
            Self::Task { task, .. } => Some(task.task_id()),
            Self::PlanFork { .. } | Self::PlanJoin { .. } => None,
        }
    }

    /// Return the bound [`TaskTitle`] for `Task`, or `None` for synthetic steps.
    #[inline]
    #[must_use]
    pub const fn title(&self) -> Option<&TaskTitle> {
        match self {
            Self::Task { task, .. } => Some(task.title()),
            Self::PlanFork { .. } | Self::PlanJoin { .. } => None,
        }
    }

    /// Return the bound [`TaskStatus`] for `Task`, or `None` for synthetic steps.
    #[inline]
    #[must_use]
    pub const fn status(&self) -> Option<TaskStatus> {
        match self {
            Self::Task { task, .. } => Some(task.status()),
            Self::PlanFork { .. } | Self::PlanJoin { .. } => None,
        }
    }

    /// Return the prerequisite [`TaskId`] slice (`depends_on` for `Task`, joined leaves for `PlanJoin`).
    #[inline]
    #[must_use]
    pub fn depends_on(&self) -> &[TaskId] {
        match self {
            Self::PlanFork { .. } => &[],
            Self::Task { task, .. } => task.depends_on(),
            Self::PlanJoin { leaves, .. } => leaves.as_slice(),
        }
    }

    /// Return the optional Git [`TaskBranch`] for `Task`, or `None` for synthetic steps.
    #[inline]
    #[must_use]
    pub const fn git_branch(&self) -> Option<&TaskBranch> {
        match self {
            Self::Task { task, .. } => task.git_branch(),
            Self::PlanFork { .. } | Self::PlanJoin { .. } => None,
        }
    }

    /// Return the resolved [`WorkingDir`] for `Task`, or `None` for synthetic steps.
    #[inline]
    #[must_use]
    pub const fn working_dir(&self) -> Option<&WorkingDir> {
        match self {
            Self::Task { working_dir, .. } => Some(working_dir),
            Self::PlanFork { .. } | Self::PlanJoin { .. } => None,
        }
    }
}

/// Bounded collection of [`CompiledStepSummary`] entries (`0..=MAX_COMPILED_STEPS`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompiledStepList {
    items: Vec<CompiledStepSummary>,
}

impl CompiledStepList {
    /// Validate and wrap compiled binding summaries.
    ///
    /// # Errors
    ///
    /// Returns [`BoundedListError`] if `items.len() > MAX_COMPILED_STEPS`.
    pub fn try_new(items: Vec<CompiledStepSummary>) -> Result<Self, BoundedListError> {
        if items.len() > MAX_COMPILED_STEPS {
            return Err(BoundedListError { actual: items.len(), max: MAX_COMPILED_STEPS });
        }
        Ok(Self { items })
    }

    /// Borrow the validated [`CompiledStepSummary`] slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[CompiledStepSummary] {
        &self.items
    }
}

impl Deref for CompiledStepList {
    type Target = [CompiledStepSummary];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

/// Observable summary of an unowned external `InDoubt` `Job` blocking `Session` completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InDoubtJobSummary {
    /// Admitted `JobId` currently in `JobPhase::InDoubt`.
    pub job_id: JobId,
    /// Owning `ScopeInstanceId` for this `Job`.
    pub scope_id: ScopeInstanceId,
    /// `TransitionId` bound to this `Job`.
    pub transition_id: TransitionId,
    /// Optional `PlanTask` identifier bound to this `Transition`.
    pub task_id: Option<TaskId>,
}

/// Bounded ascending collection of [`InDoubtJobSummary`] entries (`0..=DEFAULT_MAX_EVENTS`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InDoubtJobList {
    items: Vec<InDoubtJobSummary>,
}

impl InDoubtJobList {
    /// Validate and wrap unowned `InDoubt` job summaries.
    ///
    /// # Errors
    ///
    /// Returns [`BoundedListError`] if `items.len() > DEFAULT_MAX_EVENTS`.
    pub fn try_new(items: Vec<InDoubtJobSummary>) -> Result<Self, BoundedListError> {
        if items.len() > DEFAULT_MAX_EVENTS {
            return Err(BoundedListError::new(items.len(), DEFAULT_MAX_EVENTS));
        }
        Ok(Self { items })
    }

    /// Borrow the validated [`InDoubtJobSummary`] slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[InDoubtJobSummary] {
        &self.items
    }
}

impl Deref for InDoubtJobList {
    type Target = [InDoubtJobSummary];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

/// Observable summary emitted by `symbiote run-plan --dry-run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanDryRunSummary {
    /// Validated `plan.yaml` file path.
    pub plan_path: PlanPath,
    /// Applied [`PlanFilterMode`].
    pub filter: PlanFilterMode,
    /// Selected [`CliProviderChoice`].
    pub provider: CliProviderChoice,
    /// Configured local CLI sandbox [`CliExecutionMode`].
    pub worker_mode: CliExecutionMode,
    /// Configured scheduler [`Capacity`].
    pub capacity: Capacity,
    /// Number of real `PlanTask` transitions compiled.
    pub task_count: EventCount,
    /// Total `WorkflowNet` `Transition` count including synthetic transitions.
    pub transition_count: EventCount,
    /// Total `WorkflowNet` `Place` count.
    pub place_count: EventCount,
    /// Whether a synthetic `PlanFork` transition was inserted.
    pub has_plan_fork: SyntheticStepPresence,
    /// Whether a synthetic `PlanJoin` transition was inserted.
    pub has_plan_join: SyntheticStepPresence,
    /// Ordered compiled transitions and resolved bindings.
    pub steps: CompiledStepList,
}

/// Observable summary emitted when `symbiote run-plan` completes execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRunSummary {
    /// Validated `plan.yaml` file path.
    pub plan_path: PlanPath,
    /// Selected [`CliProviderChoice`].
    pub provider: CliProviderChoice,
    /// Configured local CLI sandbox [`CliExecutionMode`].
    pub worker_mode: CliExecutionMode,
    /// Applied [`PlanFilterMode`].
    pub filter: PlanFilterMode,
    /// Configured scheduler [`Capacity`].
    pub capacity: Capacity,
    /// Whether this invocation started fresh or resumed from durable state.
    pub resume: ResumeMode,
    /// Optional durable `Session` directory path.
    pub state_dir: Option<StateDirPath>,
    /// Active `SessionId` executed to root `exit`.
    pub session_id: SessionId,
    /// Number of kernel-transition ticks executed in this invocation.
    pub ticks: EventCount,
    /// Total `TickKind::Blocked` wait polls executed in this invocation.
    pub blocked_polls: BlockedPollCount,
    /// Total `Accepted` `Fact`s persisted in `EventLogStore`.
    pub accepted_events: EventCount,
    /// Total permanently consumed rejected `EventId`s persisted in `EventLogStore`.
    pub rejected_events: EventCount,
    /// Total `SpliceAdmitted` `Fact`s recorded in `EventLogStore`.
    pub splices_admitted: EventCount,
    /// Number of real `PlanTask` transitions in the compiled plan.
    pub task_count: EventCount,
    /// Final accumulated `Context` carried by root `exit` `Token`s.
    pub final_context: Context<String>,
    /// Final bounded hierarchical [`ScopeRollupList`] across every `ScopeInstance`.
    pub scope_rollup: ScopeRollupList,
}

/// Closed outcome returned by [`execute_plan_with_spawner_and_clock`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanExecutionOutput {
    /// Compilation-only dry-run plan inspection output.
    DryRun(PlanDryRunSummary),
    /// Completed `Session` summary after driving the compiled `WorkflowNet` to root `exit`.
    Executed(PlanRunSummary),
}

/// Read, bound-check, parse, and compile a `dag-chart` `plan.yaml` file.
///
/// # Errors
///
/// Returns [`AppError`] if the file cannot be read, exceeds
/// `MAX_PLAN_YAML_BYTES`, fails UTF-8 or YAML validation, or yields a
/// compilation error under `filter`.
pub fn load_and_compile_plan(
    plan_path: &PlanPath,
    filter: PlanFilterMode,
) -> Result<CompiledPlan, AppError> {
    let path = Path::new(plan_path.as_str());
    let file = File::open(path).map_err(|err| AppError::Io {
        operation: "open plan file",
        detail: format!("`{}`: {err}", path.display()),
    })?;
    let limit = u64::try_from(MAX_PLAN_YAML_BYTES).unwrap_or(u64::MAX).saturating_add(1);
    let mut bytes = Vec::new();
    let _ = file.take(limit).read_to_end(&mut bytes).map_err(|err| AppError::Io {
        operation: "read plan file",
        detail: format!("`{}`: {err}", path.display()),
    })?;
    if bytes.len() > MAX_PLAN_YAML_BYTES {
        return Err(AppError::InvalidConfig {
            field: "plan_path",
            detail: format!("plan file exceeds maximum {MAX_PLAN_YAML_BYTES} bytes"),
        });
    }
    let raw = String::from_utf8(bytes).map_err(|err| AppError::InvalidConfig {
        field: "plan_path",
        detail: format!("plan file is not valid UTF-8: {err}"),
    })?;
    let yaml = PlanYaml::try_new(raw)
        .map_err(|err| AppError::InvalidConfig { field: "plan_path", detail: err.to_string() })?;
    let graph = parse_plan_yaml(&yaml)?;
    Ok(graph.compile(filter.to_plan_filter())?)
}

fn validated_working_dir(field: &'static str, raw: &str) -> Result<WorkingDir, AppError> {
    let dir = WorkingDir::try_new(raw.to_owned())
        .map_err(|err| AppError::InvalidConfig { field, detail: err.to_string() })?;
    if dir.as_str() != raw {
        return Err(AppError::InvalidConfig {
            field,
            detail: format!(
                "canonical directory path `{raw}` cannot start or end with ASCII whitespace"
            ),
        });
    }
    Ok(dir)
}

fn shortest_pinned_limit(
    timeout: Option<CliTimeoutSecs>,
    ceiling: Option<CliTimeoutSecs>,
    budget_ms: Option<u64>,
) -> Option<(CliTimeoutSecs, u64)> {
    let effective_timeout = match (timeout, ceiling) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let effective_budget_ms = match (effective_timeout.map(CliTimeoutSecs::as_millis), budget_ms) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    effective_budget_ms.map(|ms| (effective_timeout.unwrap_or(CliTimeoutSecs::DEFAULT), ms))
}

struct PinnedWorktreeSpawner<S, Clk> {
    inner: S,
    clock: Clk,
}

impl<S, Clk> PinnedWorktreeSpawner<S, Clk> {
    const fn new(inner: S, clock: Clk) -> Self {
        Self { inner, clock }
    }
}

fn verify_pinned_working_dir(spec: &CommandSpec) -> Result<(), ProcessError> {
    if let Some(dir) = spec.working_dir.as_ref() {
        let expected = Path::new(dir.as_str());
        if !expected.is_dir() {
            return Err(ProcessError::SpawnFailed {
                program: spec.program.as_str().to_owned(),
                detail: format!(
                    "pinned working directory `{}` no longer exists or is not a directory",
                    expected.display()
                ),
            });
        }
        let actual = fs::canonicalize(expected).map_err(|err| ProcessError::SpawnFailed {
            program: spec.program.as_str().to_owned(),
            detail: format!(
                "failed to re-canonicalize pinned working directory `{}` at dispatch: {err}",
                expected.display()
            ),
        })?;
        if actual != expected {
            return Err(ProcessError::SpawnFailed {
                program: spec.program.as_str().to_owned(),
                detail: format!(
                    "pinned working directory `{}` drifted to `{}` before dispatch",
                    expected.display(),
                    actual.display()
                ),
            });
        }
    }
    Ok(())
}

impl<S: ProcessSpawner, Clk: symbiote_runtime::ClockPort> PinnedWorktreeSpawner<S, Clk> {
    fn verify_and_deduct_budget(
        &self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Option<(CliTimeoutSecs, u64)>, ProcessError> {
        let limit = shortest_pinned_limit(timeout, self.inner.max_timeout(), budget_ms);
        if let Some((limit_secs, 0)) = limit {
            return Err(ProcessError::TimedOut { timeout: limit_secs });
        }
        let started_at = self.clock.now();
        verify_pinned_working_dir(spec)?;
        match limit {
            Some((limit_secs, limit_ms)) => {
                let elapsed_ms = self.clock.now().saturating_duration_since(started_at);
                let remaining_ms = limit_ms.saturating_sub(elapsed_ms);
                if remaining_ms == 0 {
                    return Err(ProcessError::TimedOut { timeout: limit_secs });
                }
                Ok(Some((limit_secs, remaining_ms)))
            }
            None => Ok(None),
        }
    }
}

impl<S: ProcessSpawner, Clk: symbiote_runtime::ClockPort> ProcessSpawner
    for PinnedWorktreeSpawner<S, Clk>
{
    type Handle = S::Handle;

    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        self.inner.max_timeout()
    }

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        match self.verify_and_deduct_budget(spec, None, None)? {
            Some((limit, remaining_ms)) => self.inner.spawn_with_budget(spec, limit, remaining_ms),
            None => self.inner.spawn(spec),
        }
    }

    fn spawn_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<Self::Handle, ProcessError> {
        match self.verify_and_deduct_budget(spec, Some(timeout), None)? {
            Some((limit, remaining_ms)) => self.inner.spawn_with_budget(spec, limit, remaining_ms),
            None => self.inner.spawn_with_timeout(spec, timeout),
        }
    }

    fn spawn_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<Self::Handle, ProcessError> {
        match self.verify_and_deduct_budget(spec, Some(timeout), Some(budget_ms))? {
            Some((limit, remaining_ms)) => self.inner.spawn_with_budget(spec, limit, remaining_ms),
            None => self.inner.spawn_with_budget(spec, timeout, budget_ms),
        }
    }

    fn spawn_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, symbiote_adapter_cli::ProcessFailure> {
        let deducted = self
            .verify_and_deduct_budget(spec, timeout, budget_ms)
            .map_err(symbiote_adapter_cli::ProcessFailure::from_error)?;
        match deducted {
            Some((limit, remaining_ms)) => {
                self.inner.spawn_with_stop_handle(spec, Some(limit), Some(remaining_ms))
            }
            None => self.inner.spawn_with_stop_handle(spec, None, None),
        }
    }

    fn spawn_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &symbiote_adapter_cli::ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, symbiote_adapter_cli::ProcessFailure> {
        let deducted = self
            .verify_and_deduct_budget(spec, timeout, budget_ms)
            .map_err(symbiote_adapter_cli::ProcessFailure::from_error)?;
        match deducted {
            Some((limit, remaining_ms)) => {
                self.inner.spawn_with_env_policy(spec, env_policy, Some(limit), Some(remaining_ms))
            }
            None => self.inner.spawn_with_env_policy(spec, env_policy, None, None),
        }
    }
}

fn fallback_plan_working_dir(
    plan_path: &PlanPath,
    mode: ExecutionMode,
) -> Result<WorkingDir, AppError> {
    let parent = Path::new(plan_path.as_str())
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let resolved = match fs::canonicalize(parent) {
        Ok(canonical) => canonical,
        Err(err) if mode == ExecutionMode::DryRun => {
            std::path::absolute(parent).map_err(|abs_err| AppError::InvalidConfig {
                field: "plan_path",
                detail: format!(
                    "failed to resolve plan parent directory `{}`: {abs_err} ({err})",
                    parent.display()
                ),
            })?
        }
        Err(err) => {
            return Err(AppError::InvalidConfig {
                field: "plan_path",
                detail: format!(
                    "failed to canonicalize plan parent directory `{}`: {err}",
                    parent.display()
                ),
            });
        }
    };
    let raw = resolved.to_str().ok_or_else(|| AppError::InvalidConfig {
        field: "plan_path",
        detail: "plan parent directory is not valid UTF-8".to_owned(),
    })?;
    validated_working_dir("plan_path", raw)
}

fn resolve_task_working_dir(
    task: &BoundTask,
    fallback_dir: &WorkingDir,
    mode: ExecutionMode,
) -> Result<WorkingDir, AppError> {
    let Some(worktree) = task.git_worktree_path() else {
        return Ok(fallback_dir.clone());
    };
    let raw_path = Path::new(worktree.as_str());
    let joined = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        Path::new(fallback_dir.as_str()).join(raw_path)
    };
    let resolved_path = if mode == ExecutionMode::Execute {
        if !joined.is_dir() {
            let task_label = task.task_id().as_str();
            return Err(AppError::InvalidConfig {
                field: "git_worktree_path",
                detail: format!(
                    "task `{task_label}` worktree directory `{}` does not exist",
                    joined.display()
                ),
            });
        }
        fs::canonicalize(&joined).map_err(|err| AppError::InvalidConfig {
            field: "git_worktree_path",
            detail: format!(
                "failed to canonicalize worktree directory `{}`: {err}",
                joined.display()
            ),
        })?
    } else if let Ok(canonical) = fs::canonicalize(&joined) {
        canonical
    } else {
        std::path::absolute(&joined).unwrap_or(joined)
    };
    let raw = resolved_path.to_str().ok_or_else(|| AppError::InvalidConfig {
        field: "git_worktree_path",
        detail: "task worktree directory is not valid UTF-8".to_owned(),
    })?;
    validated_working_dir("git_worktree_path", raw)
}

fn render_task_instructions(task: &BoundTask) -> Result<PromptText, AppError> {
    let task_id = task.task_id().as_str();
    let title = task.title().as_str();
    let mut text = String::new();
    let _ = writeln!(text, "Execute Symbiote plan task `{task_id}`.");
    let _ = writeln!(text, "Title: {title}");
    if let Some(description) = task.description() {
        let _ = writeln!(text, "Description: {}", description.as_str());
    }
    if task.depends_on().is_empty() {
        let _ = writeln!(text, "Depends on: none");
    } else {
        let deps: Vec<&str> = task.depends_on().iter().map(TaskId::as_str).collect();
        let _ = writeln!(text, "Depends on: {}", deps.join(", "));
    }
    if let Some(branch) = task.git_branch() {
        let _ = writeln!(text, "Git branch: {}", branch.as_str());
    }
    let _ = write!(
        text,
        "Complete this bounded task in the configured working directory and return ONLY the structured JSON response (`outcome`, `context_delta`, and optional `expansion`) conforming to the schema."
    );
    PromptText::try_new(text)
        .map_err(|err| AppError::InvalidConfig { field: "instructions", detail: err.to_string() })
}

fn build_plan_router_with_base(
    plan_path: &PlanPath,
    compiled: &CompiledPlan,
    mode: ExecutionMode,
) -> Result<(CapabilityTaskRouter, CompiledStepList, WorkingDir), AppError> {
    let fallback_dir = fallback_plan_working_dir(plan_path, mode)?;
    let mut router = CapabilityTaskRouter::new();
    let mut steps = Vec::with_capacity(compiled.bindings().len());

    for binding in compiled.bindings().values() {
        let route_key = TaskRouteKey::root(binding.transition_id(), binding.capability_id());
        let step =
            match binding.body() {
                TaskBindingBody::PlanFork => {
                    let route =
                        TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>()));
                    drop(router.insert(route_key, route).map_err(|err| {
                        AppError::InvalidConfig { field: "task_router", detail: err.to_string() }
                    })?);
                    CompiledStepSummary::PlanFork { transition_id: binding.transition_id() }
                }
                TaskBindingBody::PlanJoin(leaves) => {
                    let route =
                        TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>()));
                    drop(router.insert(route_key, route).map_err(|err| {
                        AppError::InvalidConfig { field: "task_router", detail: err.to_string() }
                    })?);
                    CompiledStepSummary::PlanJoin {
                        transition_id: binding.transition_id(),
                        leaves: leaves.clone(),
                    }
                }
                TaskBindingBody::Task(task) => {
                    let instructions = render_task_instructions(task)?;
                    let working_dir = resolve_task_working_dir(task, &fallback_dir, mode)?;
                    let route = TaskRoute::Cli(CliTaskRoute::new(
                        Some(instructions),
                        Some(working_dir.clone()),
                    ));
                    drop(router.insert(route_key, route).map_err(|err| {
                        AppError::InvalidConfig { field: "task_router", detail: err.to_string() }
                    })?);
                    CompiledStepSummary::Task {
                        transition_id: binding.transition_id(),
                        task: task.clone(),
                        working_dir,
                    }
                }
            };
        steps.push(step);
    }

    steps.sort_by_key(CompiledStepSummary::transition_id);
    let step_list = CompiledStepList::try_new(steps)
        .map_err(|err| AppError::InvalidConfig { field: "steps", detail: err.to_string() })?;
    Ok((router, step_list, fallback_dir))
}

/// Build a [`CapabilityTaskRouter`] and bounded [`CompiledStepList`] from `compiled`.
///
/// Synthetic `PlanFork` and `PlanJoin` transitions bind directly to an empty
/// [`SyntheticOutcome`] with `GuardTag(1)` so structural synchronization runs
/// instantaneously without spawning subprocesses. Real `PlanTask` transitions
/// bind to [`CliTaskRoute`] carrying task instructions and a canonicalized
/// [`WorkingDir`].
///
/// # Errors
///
/// Returns [`AppError`] if any task instructions, working directory, or route
/// capacity check fails validation.
pub fn build_plan_router(
    plan_path: &PlanPath,
    compiled: &CompiledPlan,
    mode: ExecutionMode,
) -> Result<(CapabilityTaskRouter, CompiledStepList), AppError> {
    let (router, steps, _base_dir) = build_plan_router_with_base(plan_path, compiled, mode)?;
    Ok((router, steps))
}

/// Look up the root-scope [`TaskBinding`] in `compiled` for a `Job` at
/// `(scope, transition)` with an optional `CapabilityId` guard.
///
/// Returns `None` for any child `ScopeInstance` (`scope != ROOT_SCOPE_ID`),
/// any spliced `TransitionId` absent from the compiled root `WorkflowNet`,
/// or any `CapabilityId` mismatch.
#[must_use]
pub fn compiled_binding_for_job(
    compiled: &CompiledPlan,
    scope: ScopeInstanceId,
    transition: TransitionId,
    capability: Option<CapabilityId>,
) -> Option<&TaskBinding> {
    if scope != ROOT_SCOPE_ID {
        return None;
    }
    compiled
        .binding_for_transition(transition)
        .filter(|binding| capability.is_none_or(|cap| binding.capability_id() == cap))
}

const fn default_failure_summary(reason: FailureKind) -> &'static str {
    match reason {
        FailureKind::CapabilityError => "target capability returned a runtime error",
        FailureKind::ValidationRejected => "job rejected by validation rules",
        FailureKind::TimedOut => "execution exceeded timeout bound",
        FailureKind::Cancelled => "execution terminated due to cancellation",
    }
}

fn job_fact_progress_json(
    fact: &Fact,
    compiled: &CompiledPlan,
    event_id: &str,
    depth: u32,
    failure_diagnostic: Option<&CliFailureDiagnostic>,
) -> Option<Value> {
    let val = match fact {
        Fact::JobCreated { scope, revision, job, transition, .. } => {
            let binding = compiled_binding_for_job(compiled, *scope, *transition, None);
            json!({
                "event": "job_created", "event_id": event_id, "depth": depth,
                "scope_id": scope.as_u64(), "revision": revision.as_u64(),
                "job_id": job.as_u64(), "transition_id": transition.as_inner(),
                "step_kind": binding.map(|b| b.kind().as_str()),
                "task_id": binding.and_then(TaskBinding::task_id).map(TaskId::as_str),
            })
        }
        Fact::JobSubmitted { job, .. } => json!({
            "event": "job_submitted", "event_id": event_id, "depth": depth, "job_id": job.as_u64(),
        }),
        Fact::JobRunning { job, .. } => json!({
            "event": "job_running", "event_id": event_id, "depth": depth, "job_id": job.as_u64(),
        }),
        Fact::JobInDoubt { job, .. } => json!({
            "event": "job_in_doubt", "event_id": event_id, "depth": depth, "job_id": job.as_u64(),
        }),
        Fact::JobSucceeded { job, outcome, output_context_id, proposed_expansion, .. } => json!({
            "event": "job_succeeded", "event_id": event_id, "depth": depth,
            "job_id": job.as_u64(), "outcome": outcome.as_inner(),
            "output_context_id": output_context_id.into_inner(),
            "has_expansion": proposed_expansion.is_some(),
        }),
        Fact::JobFailed { job, reason, .. } => {
            let failure_class = failure_diagnostic.map_or(reason.as_str(), |d| d.class().as_str());
            let diagnostic = failure_diagnostic
                .map_or(default_failure_summary(*reason), CliFailureDiagnostic::summary);
            let exit_code = failure_diagnostic
                .and_then(CliFailureDiagnostic::exit)
                .and_then(ProcessExit::exit_code)
                .map(ExitCode::as_u8);
            json!({
                "event": "job_failed", "event_id": event_id, "depth": depth,
                "job_id": job.as_u64(), "reason": reason.as_str(),
                "failure_class": failure_class, "diagnostic": diagnostic,
                "exit_code": exit_code,
            })
        }
        Fact::JobCancelled { job, .. } => json!({
            "event": "job_cancelled", "event_id": event_id, "depth": depth, "job_id": job.as_u64(),
        }),
        Fact::JobRetried { superseded, replacement, .. } => json!({
            "event": "job_retried", "event_id": event_id, "depth": depth,
            "superseded_job_id": superseded.as_u64(), "replacement_job_id": replacement.as_u64(),
        }),
        Fact::CancelRequested { job, .. } => json!({
            "event": "cancel_requested", "event_id": event_id, "depth": depth,
            "job_id": job.as_u64(),
        }),
        Fact::CancelAcknowledged { job, .. } => json!({
            "event": "cancel_acknowledged", "event_id": event_id, "depth": depth,
            "job_id": job.as_u64(),
        }),
        Fact::RetryEvidenceRecorded { job, .. } => json!({
            "event": "retry_evidence_recorded", "event_id": event_id, "depth": depth,
            "job_id": job.as_u64(),
        }),
        Fact::LateNotificationRecorded { job, .. } => json!({
            "event": "late_notification_recorded", "event_id": event_id, "depth": depth,
            "job_id": job.as_u64(),
        }),
        _ => return None,
    };
    Some(val)
}

/// Format one `Accepted` [`Fact`] as a single-line NDJSON progress notification,
/// attaching optional [`CliFailureDiagnostic`] detail for `Fact::JobFailed`.
#[must_use]
pub fn format_fact_progress_ndjson_with_diagnostic(
    accepted: &Accepted<Fact>,
    compiled: &CompiledPlan,
    failure_diagnostic: Option<&CliFailureDiagnostic>,
) -> String {
    let event_id = accepted.id().to_string();
    let depth = accepted.depth().as_u32();
    if let Some(job_json) =
        job_fact_progress_json(accepted.payload(), compiled, &event_id, depth, failure_diagnostic)
    {
        return job_json.to_string();
    }
    let payload: Value = match accepted.payload() {
        Fact::SessionStarted { session, .. } => json!({
            "event": "session_started", "event_id": event_id, "depth": depth,
            "session_id": session.as_u64(),
        }),
        Fact::SpliceAdmitted { scope, new_revision, .. } => json!({
            "event": "splice_admitted", "event_id": event_id, "depth": depth,
            "scope_id": scope.as_u64(), "new_revision": new_revision.as_u64(),
        }),
        Fact::SpliceRejected { scope, reason, .. } => json!({
            "event": "splice_rejected", "event_id": event_id, "depth": depth,
            "scope_id": scope.as_u64(), "reason": reason.as_str(),
        }),
        Fact::CompositeEntered { parent_scope, child_scope, transition, .. } => json!({
            "event": "composite_entered", "event_id": event_id, "depth": depth,
            "parent_scope_id": parent_scope.as_u64(), "child_scope_id": child_scope.as_u64(),
            "transition_id": transition.as_inner(),
        }),
        Fact::CompositeEntryRejected { parent_scope, transition, reason, .. } => json!({
            "event": "composite_entry_rejected", "event_id": event_id, "depth": depth,
            "parent_scope_id": parent_scope.as_u64(), "transition_id": transition.as_inner(),
            "reason": reason.as_str(),
        }),
        Fact::CompositeExited { parent_scope, child_scope, .. } => json!({
            "event": "composite_exited", "event_id": event_id, "depth": depth,
            "parent_scope_id": parent_scope.as_u64(), "child_scope_id": child_scope.as_u64(),
        }),
        _ => json!({ "event": "fact_accepted", "event_id": event_id, "depth": depth }),
    };
    payload.to_string()
}

/// Format one `Accepted` [`Fact`] as a single-line NDJSON progress notification.
#[must_use]
pub fn format_fact_progress_ndjson(accepted: &Accepted<Fact>, compiled: &CompiledPlan) -> String {
    format_fact_progress_ndjson_with_diagnostic(accepted, compiled, None)
}

fn format_report_refused_ndjson(id: EventId, reason: &str) -> String {
    json!({
        "event": "report_refused",
        "event_id": id.to_string(),
        "reason": reason,
    })
    .to_string()
}

fn format_session_recovered_ndjson(session_id: SessionId, accepted_events: usize) -> String {
    json!({
        "event": "session_recovered",
        "session_id": session_id.as_u64(),
        "accepted_events": accepted_events,
    })
    .to_string()
}

fn format_completed_ndjson(
    session_id: SessionId,
    ticks: usize,
    blocked_polls: u64,
    accepted_events: usize,
) -> String {
    json!({
        "event": "completed",
        "session_id": session_id.as_u64(),
        "ticks": ticks,
        "blocked_polls": blocked_polls,
        "accepted_events": accepted_events,
    })
    .to_string()
}

fn format_halted_ndjson(kind: HaltKind) -> String {
    json!({
        "event": "halted",
        "halt_kind": kind.as_str(),
    })
    .to_string()
}

fn format_in_doubt_halted_ndjson(jobs: &InDoubtJobList) -> String {
    let entries: Vec<Value> = jobs
        .iter()
        .map(|j| {
            json!({
                "job_id": j.job_id.as_u64(),
                "scope_id": j.scope_id.as_u64(),
                "transition_id": *j.transition_id.as_inner(),
                "task_id": j.task_id.as_ref().map(TaskId::as_str),
            })
        })
        .collect();
    json!({
        "event": "halted",
        "halt_kind": "in_doubt",
        "in_doubt_jobs": entries,
    })
    .to_string()
}

struct PlanLoopParams<'a> {
    options: &'a RunPlanOptions,
    compiled: &'a CompiledPlan,
    max_ticks: MaxTicks,
    poll_ms: PollIntervalMs,
    max_blocked_polls: MaxBlockedPolls,
}

enum TerminalViewOutcome {
    Completed,
    Halted(HaltKind),
}

fn classify_terminal_view(view: symbiote_kernel::ExecutionView<'_>) -> Option<TerminalViewOutcome> {
    let has_active_or_pending = view.admission_count() > 0
        || !view.created_jobs().is_empty()
        || !view.ready_atomic_transitions().is_empty()
        || !view.ready_composite_entries().is_empty()
        || !view.ready_composite_exits().is_empty()
        || !view.pending_expansions().is_empty();
    if has_active_or_pending {
        return None;
    }
    if !view.unmatched_guarded_tokens().is_empty() {
        Some(TerminalViewOutcome::Halted(HaltKind::Stuck))
    } else if view.is_root_exited() && view.is_all_scopes_drained() {
        Some(TerminalViewOutcome::Completed)
    } else {
        Some(TerminalViewOutcome::Halted(HaltKind::Idle))
    }
}

struct AdmittedJobClassification {
    synthetic_in_doubt: Option<(JobId, Option<EventId>)>,
    external_in_doubt: Vec<InDoubtJobSummary>,
    in_flight_jobs: Vec<InDoubtJobSummary>,
}

fn classify_admitted_jobs(
    view: symbiote_kernel::ExecutionView<'_>,
    compiled: &CompiledPlan,
) -> AdmittedJobClassification {
    let mut job_ids = BTreeSet::new();
    let mut evidence_by_job: BTreeMap<JobId, EventId> = BTreeMap::new();
    for event in view.event_log().accepted() {
        match event.payload() {
            Fact::JobCreated { job, .. } => {
                let _ = job_ids.insert(*job);
            }
            Fact::JobRetried { replacement, .. } => {
                let _ = job_ids.insert(*replacement);
            }
            Fact::RetryEvidenceRecorded { job, .. } => {
                let _ = evidence_by_job.insert(*job, event.id());
            }
            _ => {}
        }
    }

    let mut synthetic_in_doubt = None;
    let mut external_in_doubt = Vec::new();
    let mut in_flight_jobs = Vec::new();

    for job_id in job_ids {
        let Some(record) = view.job(job_id) else {
            continue;
        };
        if !record.phase.is_admitted() {
            continue;
        }
        let binding = compiled_binding_for_job(
            compiled,
            record.scope,
            record.transition,
            Some(record.capability),
        );
        if record.phase == JobPhase::InDoubt {
            let is_synthetic = binding.is_some_and(|b| {
                matches!(b.kind(), PlanStepKind::PlanFork | PlanStepKind::PlanJoin)
            });
            if is_synthetic && !record.cancel_requested {
                if synthetic_in_doubt.is_none() {
                    synthetic_in_doubt = Some((job_id, evidence_by_job.get(&job_id).copied()));
                }
            } else {
                external_in_doubt.push(InDoubtJobSummary {
                    job_id,
                    scope_id: record.scope,
                    transition_id: record.transition,
                    task_id: binding.and_then(TaskBinding::task_id).cloned(),
                });
            }
        } else {
            in_flight_jobs.push(InDoubtJobSummary {
                job_id,
                scope_id: record.scope,
                transition_id: record.transition,
                task_id: binding.and_then(TaskBinding::task_id).cloned(),
            });
        }
    }

    AdmittedJobClassification { synthetic_in_doubt, external_in_doubt, in_flight_jobs }
}

fn bounded_in_doubt_list(jobs: Vec<InDoubtJobSummary>) -> Result<InDoubtJobList, AppError> {
    InDoubtJobList::try_new(jobs)
        .map_err(|err| AppError::InvalidConfig { field: "in_doubt_jobs", detail: err.to_string() })
}

fn unrecoverable_in_doubt_at_budget(
    view: symbiote_kernel::ExecutionView<'_>,
    compiled: &CompiledPlan,
    policy: SchedulerPolicy<CausalFifoRanker>,
) -> Result<Option<InDoubtJobList>, AppError> {
    if crate::status::classify_capacity_progress(view, policy.capacity())
        != crate::status::CapacityProgressState::BlockedByAdmitted
    {
        return Ok(None);
    }
    let admitted = classify_admitted_jobs(view, compiled);
    if admitted.synthetic_in_doubt.is_some()
        || !admitted.in_flight_jobs.is_empty()
        || admitted.external_in_doubt.is_empty()
    {
        return Ok(None);
    }
    bounded_in_doubt_list(admitted.external_in_doubt).map(Some)
}

fn step_synthetic_in_doubt_recovery<S, C, W>(
    coord: &mut Coordinator<
        String,
        S,
        symbiote_atlas::InMemoryPatternCatalog<CapabilityId, GuardTag>,
        W,
        DeterministicEnv,
        CausalFifoRanker,
        C,
    >,
    compiled: &CompiledPlan,
) -> Result<Option<Accepted<Fact>>, AppError>
where
    S: EventLogStore,
    C: ContextStoreSink<String>,
    W: symbiote_runtime::WorkerPort<String>,
{
    let admitted = classify_admitted_jobs(coord.view(), compiled);
    let Some((job_id, existing_evidence)) = admitted.synthetic_in_doubt else {
        return Ok(None);
    };
    let accepted = if let Some(evidence_event) = existing_evidence {
        coord.retry_job(job_id, evidence_event)?
    } else {
        let witness_id =
            RetryWitnessId::try_new(job_id.as_u64()).unwrap_or(RetryWitnessId::const_new::<1>());
        coord.record_retry_evidence(job_id, RetrySafetyEvidence::typed_semantics(witness_id))?
    };
    Ok(Some(accepted))
}

#[derive(Clone, Copy)]
enum BudgetTrigger {
    Tick(MaxTicks),
    BlockedPoll(MaxBlockedPolls),
}

impl BudgetTrigger {
    const fn into_error(self, resumability: BudgetStopResumability) -> AppError {
        match self {
            Self::Tick(limit) => AppError::TickBudgetExceeded { limit, resumability },
            Self::BlockedPoll(limit) => AppError::BlockedPollBudgetExceeded { limit, resumability },
        }
    }
}

#[derive(Clone, Copy)]
enum LoopMode {
    Normal,
    Draining(BudgetTrigger),
}

/// Proof-carrying closed disposition at a tick or blocked-poll budget boundary.
///
/// [`BudgetStopResumability::Resumable`] is only produced when durable
/// `--state-dir` persistence is configured, zero `Submitted`, `Running`, or
/// `CancelObserved` `Job`s remain in flight, and no unrecoverable `InDoubt`
/// `Job`s block plain `--resume`.
enum BudgetStopDisposition {
    Completed,
    Halted(HaltKind),
    Stranded(InDoubtJobList),
    Stopped(BudgetStopResumability),
}

fn classify_budget_stop(
    view: symbiote_kernel::ExecutionView<'_>,
    compiled: &CompiledPlan,
    policy: SchedulerPolicy<CausalFifoRanker>,
    has_state_dir: bool,
) -> Result<BudgetStopDisposition, AppError> {
    match classify_terminal_view(view) {
        Some(TerminalViewOutcome::Completed) => return Ok(BudgetStopDisposition::Completed),
        Some(TerminalViewOutcome::Halted(kind)) => return Ok(BudgetStopDisposition::Halted(kind)),
        None => {}
    }
    if let Some(in_doubt) = unrecoverable_in_doubt_at_budget(view, compiled, policy)? {
        return Ok(BudgetStopDisposition::Stranded(in_doubt));
    }
    if !has_state_dir {
        return Ok(BudgetStopDisposition::Stopped(BudgetStopResumability::Transient));
    }
    let admitted = classify_admitted_jobs(view, compiled);
    if !admitted.in_flight_jobs.is_empty() {
        let mut stranded = admitted.in_flight_jobs;
        stranded.extend(admitted.external_in_doubt);
        stranded.sort_by_key(|job| job.job_id);
        return bounded_in_doubt_list(stranded).map(BudgetStopDisposition::Stranded);
    }
    Ok(BudgetStopDisposition::Stopped(BudgetStopResumability::Resumable))
}

fn has_drain_work(view: symbiote_kernel::ExecutionView<'_>, compiled: &CompiledPlan) -> bool {
    !classify_admitted_jobs(view, compiled).in_flight_jobs.is_empty()
        || !view.ready_composite_exits().is_empty()
}

#[derive(Clone, Copy, Default)]
struct LoopProgress {
    ticks: usize,
    blocked_polls: u64,
}

type PlanCoordinator<S, C, SP, Clk> = Coordinator<
    String,
    S,
    symbiote_atlas::InMemoryPatternCatalog<CapabilityId, GuardTag>,
    ConcurrentCliWorkerPort<SP, Clk>,
    DeterministicEnv,
    CausalFifoRanker,
    C,
>;

fn finish_budget_stop<S, C, SP, Clk, O>(
    coord: &mut PlanCoordinator<S, C, SP, Clk>,
    params: &PlanLoopParams<'_>,
    trigger: BudgetTrigger,
    counts: LoopProgress,
    progress: &mut O,
) -> Result<PlanRunSummary, AppError>
where
    S: EventLogStore,
    SP: ProcessSpawner,
    Clk: symbiote_runtime::ClockPort,
    O: FnMut(&str),
{
    use symbiote_runtime::WorkerPort as _;

    let view = coord.view();
    match classify_budget_stop(
        view,
        params.compiled,
        *coord.policy(),
        params.options.state_dir.is_some(),
    )? {
        BudgetStopDisposition::Completed => {
            let exit_tokens = view.root_exit_tokens();
            finalize_plan_summary(
                params,
                coord,
                counts.ticks,
                counts.blocked_polls,
                &exit_tokens,
                progress,
            )
        }
        BudgetStopDisposition::Halted(kind) => {
            progress(&format_halted_ndjson(kind));
            Err(AppError::SessionHalted(kind))
        }
        BudgetStopDisposition::Stranded(stranded) => {
            for job in stranded.iter() {
                coord.worker_mut().send_cancel(job.job_id);
            }
            progress(&format_in_doubt_halted_ndjson(&stranded));
            Err(AppError::JobsInDoubt(stranded))
        }
        BudgetStopDisposition::Stopped(resumability) => Err(trigger.into_error(resumability)),
    }
}

fn emit_progressed_fact<SP, Clk, O>(
    accepted: &Accepted<Fact>,
    compiled: &CompiledPlan,
    worker: &ConcurrentCliWorkerPort<SP, Clk>,
    progress: &mut O,
) where
    SP: ProcessSpawner,
    Clk: symbiote_runtime::ClockPort,
    O: FnMut(&str),
{
    let failure_diagnostic = match accepted.payload() {
        Fact::JobFailed { job, .. } => worker.failure_diagnostic(*job),
        _ => None,
    };
    progress(&format_fact_progress_ndjson_with_diagnostic(accepted, compiled, failure_diagnostic));
}

fn check_normal_in_doubt_halt<O>(
    view: symbiote_kernel::ExecutionView<'_>,
    compiled: &CompiledPlan,
    progress: &mut O,
) -> Result<(), AppError>
where
    O: FnMut(&str),
{
    let admitted = classify_admitted_jobs(view, compiled);
    if admitted.synthetic_in_doubt.is_none()
        && admitted.in_flight_jobs.is_empty()
        && !admitted.external_in_doubt.is_empty()
    {
        let in_doubt = bounded_in_doubt_list(admitted.external_in_doubt)?;
        progress(&format_in_doubt_halted_ndjson(&in_doubt));
        return Err(AppError::JobsInDoubt(in_doubt));
    }
    Ok(())
}

fn drive_plan_coordinator<S, C, SP, Clk, P, O>(
    coord: &mut PlanCoordinator<S, C, SP, Clk>,
    params: &PlanLoopParams<'_>,
    sleep: &mut P,
    progress: &mut O,
) -> Result<PlanRunSummary, AppError>
where
    S: EventLogStore,
    C: ContextStoreSink<String>,
    SP: ProcessSpawner,
    Clk: symbiote_runtime::ClockPort,
    P: FnMut(Duration),
    O: FnMut(&str),
{
    let tick_limit = params.max_ticks.into_inner();
    let blocked_limit = params.max_blocked_polls.into_inner();
    let poll_duration = Duration::from_millis(params.poll_ms.into_inner());
    let has_state_dir = params.options.state_dir.is_some();
    let mut mode = LoopMode::Normal;
    let mut counts = LoopProgress::default();
    let mut consecutive_blocked: usize = 0;

    loop {
        match mode {
            LoopMode::Normal if counts.ticks >= tick_limit => {
                let trigger = BudgetTrigger::Tick(params.max_ticks);
                if has_state_dir && has_drain_work(coord.view(), params.compiled) {
                    mode = LoopMode::Draining(trigger);
                    consecutive_blocked = 0;
                    continue;
                }
                return finish_budget_stop(coord, params, trigger, counts, progress);
            }
            LoopMode::Normal => {
                if let Some(accepted) = step_synthetic_in_doubt_recovery(coord, params.compiled)? {
                    counts.ticks += 1;
                    consecutive_blocked = 0;
                    progress(&format_fact_progress_ndjson(&accepted, params.compiled));
                    continue;
                }
            }
            LoopMode::Draining(trigger) if !has_drain_work(coord.view(), params.compiled) => {
                return finish_budget_stop(coord, params, trigger, counts, progress);
            }
            LoopMode::Draining(_) => {}
        }

        let tick_mode =
            if matches!(mode, LoopMode::Normal) { TickMode::Normal } else { TickMode::DrainOnly };
        match coord.tick_with_mode(tick_mode)? {
            TickOutcome::Progressed(accepted) => {
                counts.ticks += 1;
                consecutive_blocked = 0;
                emit_progressed_fact(&accepted, params.compiled, coord.worker(), progress);
            }
            TickOutcome::ReportRefused { id, reason } => {
                counts.ticks += 1;
                consecutive_blocked = 0;
                progress(&format_report_refused_ndjson(id, &reason));
            }
            TickOutcome::Blocked(_) => {
                if matches!(mode, LoopMode::Normal) {
                    check_normal_in_doubt_halt(coord.view(), params.compiled, progress)?;
                }
                consecutive_blocked += 1;
                counts.blocked_polls = counts.blocked_polls.saturating_add(1);
                if consecutive_blocked >= blocked_limit {
                    let trigger = match mode {
                        LoopMode::Normal => BudgetTrigger::BlockedPoll(params.max_blocked_polls),
                        LoopMode::Draining(trigger) => trigger,
                    };
                    return finish_budget_stop(coord, params, trigger, counts, progress);
                }
                sleep(poll_duration);
            }
            TickOutcome::Completed(exit_tokens) => {
                return finalize_plan_summary(
                    params,
                    coord,
                    counts.ticks,
                    counts.blocked_polls,
                    &exit_tokens,
                    progress,
                );
            }
            TickOutcome::Stuck(_) => {
                progress(&format_halted_ndjson(HaltKind::Stuck));
                return Err(AppError::SessionHalted(HaltKind::Stuck));
            }
            TickOutcome::Idle => {
                progress(&format_halted_ndjson(HaltKind::Idle));
                return Err(AppError::SessionHalted(HaltKind::Idle));
            }
        }
    }
}

fn finalize_plan_summary<S, C, W, O>(
    params: &PlanLoopParams<'_>,
    coord: &Coordinator<
        String,
        S,
        symbiote_atlas::InMemoryPatternCatalog<CapabilityId, GuardTag>,
        W,
        DeterministicEnv,
        CausalFifoRanker,
        C,
    >,
    progress_ticks: usize,
    total_blocked_polls: u64,
    exit_tokens: &[symbiote_kernel::KernelToken],
    progress: &mut O,
) -> Result<PlanRunSummary, AppError>
where
    S: EventLogStore,
    O: FnMut(&str),
{
    let view = coord.view();
    let session_id = view.session_id().unwrap_or(SessionId::const_new::<1>());
    let snapshot = coord.store().load_snapshot().map_err(RuntimeError::Store)?;
    let splices_admitted = snapshot
        .accepted
        .iter()
        .filter(|accepted| matches!(accepted.payload(), Fact::SpliceAdmitted { .. }))
        .count();

    let final_context = derive_final_context(coord.contexts(), exit_tokens)?;
    let scope_rollup = ScopeRollupList::try_new(view.scope_rollup()).map_err(|err| {
        AppError::InvalidConfig { field: "scope_rollup", detail: err.to_string() }
    })?;
    let ticks = checked_event_count("ticks", progress_ticks)?;
    let blocked_polls = BlockedPollCount::saturating_new(total_blocked_polls);
    let accepted_events = checked_event_count("accepted_events", snapshot.accepted.len())?;
    let rejected_events = checked_event_count("rejected_events", snapshot.rejected.len())?;
    let splices_admitted = checked_event_count("splices_admitted", splices_admitted)?;
    let task_count = checked_event_count("task_count", params.compiled.task_order().len())?;

    progress(&format_completed_ndjson(
        session_id,
        progress_ticks,
        blocked_polls.into_inner(),
        snapshot.accepted.len(),
    ));

    Ok(PlanRunSummary {
        plan_path: params.options.plan_path.clone(),
        provider: params.options.provider,
        worker_mode: params.options.worker_mode,
        filter: params.options.filter,
        capacity: params.options.capacity,
        resume: params.options.resume,
        state_dir: params.options.state_dir.clone(),
        session_id,
        ticks,
        blocked_polls,
        accepted_events,
        rejected_events,
        splices_admitted,
        task_count,
        final_context,
        scope_rollup,
    })
}

fn initial_plan_context(options: &RunPlanOptions) -> Result<Context<String>, AppError> {
    checked_context(vec![format!(
        "plan:{} filter:{}",
        options.plan_path.as_str(),
        options.filter.as_str()
    )])
}

fn catalog_for_mode(
    mode: CatalogMode,
) -> symbiote_atlas::InMemoryPatternCatalog<CapabilityId, GuardTag> {
    match mode {
        CatalogMode::None => symbiote_atlas::InMemoryPatternCatalog::new(),
        CatalogMode::Starter => build_starter_catalog(),
    }
}

fn catalog_ids_for_mode(mode: CatalogMode) -> Vec<symbiote_atlas::PatternId> {
    match mode {
        CatalogMode::None => Vec::new(),
        CatalogMode::Starter => starter_catalog_ids(),
    }
}

fn execute_fresh_in_memory<
    S: ProcessSpawner,
    Clk: symbiote_runtime::ClockPort,
    P: FnMut(Duration),
    O: FnMut(&str),
>(
    params: &PlanLoopParams<'_>,
    worker: ConcurrentCliWorkerPort<S, Clk>,
    sleep: &mut P,
    progress: &mut O,
) -> Result<PlanRunSummary, AppError> {
    let initial_context = initial_plan_context(params.options)?;
    let mut coord = Coordinator::with_context_sink(
        InMemoryEventLogStore::new(),
        catalog_for_mode(params.options.catalog),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(params.options.capacity, CausalFifoRanker),
        ContextStore::new(),
        NoopContextSink,
    );
    let started = coord.start_session(
        SessionId::const_new::<1>(),
        params.compiled.workflow().clone(),
        initial_context,
        GuardTag::const_new::<1>(),
    )?;
    progress(&format_fact_progress_ndjson(&started, params.compiled));
    drive_plan_coordinator(&mut coord, params, sleep, progress)
}

fn build_persisted_plan_bindings(
    compiled: &CompiledPlan,
    steps: &CompiledStepList,
    options: &RunPlanOptions,
    base_dir: &WorkingDir,
) -> PersistedPlanBindings {
    let bindings = steps
        .iter()
        .map(|step| {
            let cap = step.capability_id();
            let description = compiled
                .bindings()
                .get(&cap)
                .and_then(TaskBinding::description)
                .map(|desc| desc.as_str().to_owned());
            PersistedPlanBinding {
                capability_id: cap,
                transition_id: step.transition_id(),
                kind: step.kind(),
                task_id: step.task_id().map(|id| id.as_str().to_owned()),
                title: step.title().map(|t| t.as_str().to_owned()),
                description,
                git_branch: step.git_branch().map(|b| b.as_str().to_owned()),
                working_dir: step.working_dir().map(|d| d.as_str().to_owned()),
            }
        })
        .collect();
    PersistedPlanBindings {
        filter: options.filter.as_str().to_owned(),
        worker_mode: options.worker_mode,
        catalog: options.catalog,
        provider: Some(options.provider.as_str().to_owned()),
        model: options.model.as_ref().map(|m| m.as_str().to_owned()),
        base_dir: Some(base_dir.as_str().to_owned()),
        capacity: options.capacity,
        bindings,
    }
}

struct SerializedPlanBindings {
    bytes: Vec<u8>,
}

impl SerializedPlanBindings {
    fn try_encode(bindings: &PersistedPlanBindings) -> Result<Self, AppError> {
        let bytes = serde_json::to_vec(bindings).map_err(|err| AppError::InvalidConfig {
            field: "plan_bindings",
            detail: format!("failed to serialize plan bindings: {err}"),
        })?;
        if bytes.len() > MAX_PLAN_BINDINGS_BYTES {
            return Err(AppError::InvalidConfig {
                field: "plan_bindings",
                detail: format!("plan bindings exceed maximum {MAX_PLAN_BINDINGS_BYTES} bytes"),
            });
        }
        Ok(Self { bytes })
    }

    fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

fn remove_plan_path(path: &Path) -> io::Result<()> {
    fs::remove_file(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlanPathIdentityCheck {
    Matches,
    #[cfg(unix)]
    Missing,
    #[cfg(unix)]
    Mismatch,
}

#[cfg(unix)]
fn plan_path_identity_check(
    expected: (u64, u64),
    path_meta: io::Result<fs::Metadata>,
    path: &Path,
    operation: &'static str,
) -> Result<PlanPathIdentityCheck, AppError> {
    use std::os::unix::fs::MetadataExt as _;

    match path_meta {
        Ok(meta) if (meta.dev(), meta.ino()) == expected => Ok(PlanPathIdentityCheck::Matches),
        Ok(_) => Ok(PlanPathIdentityCheck::Mismatch),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(PlanPathIdentityCheck::Missing),
        Err(err) => Err(AppError::Io { operation, detail: format!("`{}`: {err}", path.display()) }),
    }
}

#[cfg(unix)]
#[derive(Debug)]
struct PlanDirAnchor {
    handle: File,
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
impl PlanDirAnchor {
    fn open_with<'a, O, M>(dir: &'a Path, open_fn: O, meta_fn: M) -> Result<Self, AppError>
    where
        O: FnOnce(&'a Path) -> io::Result<File>,
        M: FnOnce(&File) -> io::Result<fs::Metadata>,
    {
        use std::os::unix::fs::MetadataExt as _;

        let handle = open_fn(dir).map_err(|err| AppError::Io {
            operation: "open plan state directory",
            detail: format!("`{}`: {err}", dir.display()),
        })?;
        let meta = meta_fn(&handle).map_err(|err| AppError::Io {
            operation: "inspect plan state directory",
            detail: format!("`{}`: {err}", dir.display()),
        })?;
        Ok(Self { handle, dev: meta.dev(), ino: meta.ino() })
    }

    fn open(dir: &Path) -> Result<Self, AppError> {
        Self::open_with(dir, File::open, File::metadata)
    }

    fn check_path(&self, dir: &Path) -> Result<PlanPathIdentityCheck, AppError> {
        plan_path_identity_check(
            (self.dev, self.ino),
            fs::symlink_metadata(dir),
            dir,
            "verify plan state directory",
        )
    }

    fn ensure_matches(&self, dir: &Path) -> Result<(), AppError> {
        ensure_plan_dir_identity_matches(self.check_path(dir), dir)
    }

    fn sync_all_with<F>(&self, dir: &Path, sync_fn: F) -> Result<(), AppError>
    where
        F: FnOnce(&File) -> io::Result<()>,
    {
        sync_fn(&self.handle).map_err(|err| AppError::Io {
            operation: "sync plan bindings directory",
            detail: format!("`{}`: {err}", dir.display()),
        })
    }

    fn sync_all(&self, dir: &Path) -> Result<(), AppError> {
        self.sync_all_with(dir, File::sync_all)
    }
}

#[cfg(not(unix))]
#[derive(Debug)]
struct PlanDirAnchor;

#[cfg(not(unix))]
impl PlanDirAnchor {
    const fn open(_dir: &Path) -> Result<Self, AppError> {
        Ok(Self)
    }

    const fn check_path(&self, _dir: &Path) -> Result<PlanPathIdentityCheck, AppError> {
        Ok(PlanPathIdentityCheck::Matches)
    }

    const fn ensure_matches(&self, _dir: &Path) -> Result<(), AppError> {
        Ok(())
    }

    const fn sync_all(&self, _dir: &Path) -> Result<(), AppError> {
        Ok(())
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PlanFileIdentity {
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
impl PlanFileIdentity {
    fn from_file_with<M>(file: &File, path: &Path, meta_fn: M) -> Result<Self, AppError>
    where
        M: FnOnce(&File) -> io::Result<fs::Metadata>,
    {
        use std::os::unix::fs::MetadataExt as _;

        let meta = meta_fn(file).map_err(|err| AppError::Io {
            operation: "inspect temporary plan bindings file",
            detail: format!("`{}`: {err}", path.display()),
        })?;
        Ok(Self { dev: meta.dev(), ino: meta.ino() })
    }

    fn check_path(self, path: &Path) -> Result<PlanPathIdentityCheck, AppError> {
        plan_path_identity_check(
            (self.dev, self.ino),
            fs::symlink_metadata(path),
            path,
            "verify plan bindings file",
        )
    }
}

#[cfg(not(unix))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PlanFileIdentity;

#[cfg(not(unix))]
impl PlanFileIdentity {
    const fn check_path(self, _path: &Path) -> Result<PlanPathIdentityCheck, AppError> {
        Ok(PlanPathIdentityCheck::Matches)
    }
}

#[cfg(unix)]
fn ensure_plan_dir_identity_matches(
    check: Result<PlanPathIdentityCheck, AppError>,
    dir: &Path,
) -> Result<(), AppError> {
    match check {
        Ok(PlanPathIdentityCheck::Matches) => Ok(()),
        Ok(PlanPathIdentityCheck::Missing | PlanPathIdentityCheck::Mismatch) => Err(AppError::Io {
            operation: "verify plan state directory",
            detail: format!("state directory `{}` was removed or replaced", dir.display()),
        }),
        Err(err) => Err(err),
    }
}

enum PlanIdentityOutcome {
    Matches,
    #[cfg(unix)]
    Unowned(AppError),
    MetadataError(AppError),
}

#[cfg(unix)]
fn classify_plan_dir_and_file_identity(
    dir_check: Result<PlanPathIdentityCheck, AppError>,
    file_check: Result<PlanPathIdentityCheck, AppError>,
    path: &Path,
    operation: &'static str,
) -> PlanIdentityOutcome {
    match dir_check {
        Ok(PlanPathIdentityCheck::Matches) => {}
        Ok(PlanPathIdentityCheck::Missing | PlanPathIdentityCheck::Mismatch) => {
            return PlanIdentityOutcome::Unowned(AppError::Io {
                operation,
                detail: format!("state directory for `{}` was removed or replaced", path.display()),
            });
        }
        Err(err) => return PlanIdentityOutcome::MetadataError(err),
    }
    match file_check {
        Ok(PlanPathIdentityCheck::Matches) => PlanIdentityOutcome::Matches,
        Ok(PlanPathIdentityCheck::Missing | PlanPathIdentityCheck::Mismatch) => {
            PlanIdentityOutcome::Unowned(AppError::Io {
                operation,
                detail: format!("plan bindings file `{}` was unlinked or replaced", path.display()),
            })
        }
        Err(err) => PlanIdentityOutcome::MetadataError(err),
    }
}

#[cfg(not(unix))]
fn classify_plan_dir_and_file_identity(
    dir_check: Result<PlanPathIdentityCheck, AppError>,
    file_check: Result<PlanPathIdentityCheck, AppError>,
    _path: &Path,
    _operation: &'static str,
) -> PlanIdentityOutcome {
    match dir_check {
        Ok(PlanPathIdentityCheck::Matches) => {}
        Err(err) => return PlanIdentityOutcome::MetadataError(err),
    }
    match file_check {
        Ok(PlanPathIdentityCheck::Matches) => PlanIdentityOutcome::Matches,
        Err(err) => PlanIdentityOutcome::MetadataError(err),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper coordinates anchor, paths, checks, and cleanup callback"
)]
fn verify_temp_plan_file_with_recovery<R>(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    file_identity: PlanFileIdentity,
    dir_check: Result<PlanPathIdentityCheck, AppError>,
    file_check: Result<PlanPathIdentityCheck, AppError>,
    tmp_path: &Path,
    operation: &'static str,
    remove_fn: &mut R,
) -> Result<(), AppError>
where
    R: FnMut(&Path) -> io::Result<()>,
{
    match classify_plan_dir_and_file_identity(dir_check, file_check, tmp_path, operation) {
        PlanIdentityOutcome::Matches => Ok(()),
        #[cfg(unix)]
        PlanIdentityOutcome::Unowned(err) => Err(err),
        PlanIdentityOutcome::MetadataError(primary) => {
            match remove_owned_plan_file_with(
                dir_anchor,
                state_dir,
                file_identity,
                tmp_path,
                remove_fn,
            ) {
                Ok(_) => Err(primary),
                Err(cleanup_err) => Err(AppError::Io {
                    operation,
                    detail: format!(
                        "{primary}; failed to remove temporary file `{}`: {cleanup_err}",
                        tmp_path.display()
                    ),
                }),
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper coordinates anchor, paths, checks, and rollback callbacks"
)]
fn verify_published_plan_target_with_recovery<R, S>(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    file_identity: PlanFileIdentity,
    dir_check: Result<PlanPathIdentityCheck, AppError>,
    file_check: Result<PlanPathIdentityCheck, AppError>,
    target_path: &Path,
    operation: &'static str,
    remove_fn: &mut R,
    sync_dir_fn: &mut S,
) -> Result<(), AppError>
where
    R: FnMut(&Path) -> io::Result<()>,
    S: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
{
    match classify_plan_dir_and_file_identity(dir_check, file_check, target_path, operation) {
        PlanIdentityOutcome::Matches => Ok(()),
        #[cfg(unix)]
        PlanIdentityOutcome::Unowned(err) => Err(err),
        PlanIdentityOutcome::MetadataError(primary) => {
            match rollback_owned_plan_file_with_sync(
                dir_anchor,
                state_dir,
                file_identity,
                target_path,
                remove_fn,
                sync_dir_fn,
            ) {
                Ok(()) => Err(primary),
                Err(rollback_err) => Err(AppError::Io {
                    operation,
                    detail: format!(
                        "{primary}; failed to roll back `{}`: {rollback_err}",
                        target_path.display()
                    ),
                }),
            }
        }
    }
}

fn remove_owned_plan_file_for_check<R>(
    dir_check: Result<PlanPathIdentityCheck, AppError>,
    file_check: Result<PlanPathIdentityCheck, AppError>,
    path: &Path,
    remove_fn: &mut R,
) -> Result<bool, String>
where
    R: FnMut(&Path) -> io::Result<()>,
{
    match dir_check {
        Ok(PlanPathIdentityCheck::Matches) => {}
        #[cfg(unix)]
        Ok(PlanPathIdentityCheck::Missing | PlanPathIdentityCheck::Mismatch) => {
            return Err(format!(
                "state directory was removed or replaced; refused to unlink `{}`",
                path.display()
            ));
        }
        Err(err) => return Err(err.to_string()),
    }
    match file_check {
        Ok(PlanPathIdentityCheck::Matches) => {
            remove_plan_file_ignoring_not_found_with(path, remove_fn)
                .map_err(|err| err.to_string())?;
            Ok(true)
        }
        #[cfg(unix)]
        Ok(PlanPathIdentityCheck::Missing) => Ok(false),
        #[cfg(unix)]
        Ok(PlanPathIdentityCheck::Mismatch) => {
            Err(format!("refused to unlink replaced `{}`", path.display()))
        }
        Err(err) => Err(err.to_string()),
    }
}

fn remove_owned_plan_file_with<R>(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    file_identity: PlanFileIdentity,
    path: &Path,
    remove_fn: &mut R,
) -> Result<bool, String>
where
    R: FnMut(&Path) -> io::Result<()>,
{
    remove_owned_plan_file_for_check(
        dir_anchor.check_path(state_dir),
        file_identity.check_path(path),
        path,
        remove_fn,
    )
}

fn rollback_owned_plan_file_with_sync<R, S>(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    file_identity: PlanFileIdentity,
    path: &Path,
    remove_fn: &mut R,
    sync_dir_fn: &mut S,
) -> Result<(), String>
where
    R: FnMut(&Path) -> io::Result<()>,
    S: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
{
    let removed =
        remove_owned_plan_file_with(dir_anchor, state_dir, file_identity, path, remove_fn)?;
    if removed {
        sync_dir_fn(dir_anchor, state_dir)
            .map_err(|err| format!("sync directory after rollback: {err}"))?;
    }
    Ok(())
}

#[cfg(unix)]
fn cleanup_uninspected_temp_plan_file_for_meta<R>(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    tmp_path: &Path,
    path_meta: io::Result<fs::Metadata>,
    primary: AppError,
    remove_fn: &mut R,
) -> AppError
where
    R: FnMut(&Path) -> io::Result<()>,
{
    if let Err(dir_err) = dir_anchor.ensure_matches(state_dir) {
        return AppError::Io {
            operation: "inspect temporary plan bindings file",
            detail: format!(
                "{primary}; refused to remove temporary file `{}`: {dir_err}",
                tmp_path.display()
            ),
        };
    }
    match path_meta {
        Ok(meta) if meta.file_type().is_symlink() => AppError::Io {
            operation: "inspect temporary plan bindings file",
            detail: format!(
                "{primary}; refused to remove replaced symlink `{}`",
                tmp_path.display()
            ),
        },
        Ok(_) => match remove_plan_file_ignoring_not_found_with(tmp_path, remove_fn) {
            Ok(()) => primary,
            Err(cleanup_err) => AppError::Io {
                operation: "inspect temporary plan bindings file",
                detail: format!(
                    "{primary}; failed to remove temporary file `{}`: {cleanup_err}",
                    tmp_path.display()
                ),
            },
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => primary,
        Err(meta_err) => AppError::Io {
            operation: "inspect temporary plan bindings file",
            detail: format!(
                "{primary}; failed to inspect temporary file `{}` for cleanup: {meta_err}",
                tmp_path.display()
            ),
        },
    }
}

#[cfg(unix)]
fn create_temp_plan_bindings_file_with<'a, O, M, R>(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    tmp_path: &'a Path,
    open_fn: O,
    meta_fn: M,
    remove_fn: &mut R,
) -> Result<(File, PlanFileIdentity), AppError>
where
    O: FnOnce(&'a Path) -> io::Result<File>,
    M: FnOnce(&File) -> io::Result<fs::Metadata>,
    R: FnMut(&Path) -> io::Result<()>,
{
    let tmp_file = open_fn(tmp_path).map_err(|err| AppError::Io {
        operation: "create temporary plan bindings file",
        detail: format!("`{}`: {err}", tmp_path.display()),
    })?;
    match PlanFileIdentity::from_file_with(&tmp_file, tmp_path, meta_fn) {
        Ok(identity) => Ok((tmp_file, identity)),
        Err(primary) => {
            let err = cleanup_uninspected_temp_plan_file_for_meta(
                dir_anchor,
                state_dir,
                tmp_path,
                fs::symlink_metadata(tmp_path),
                primary,
                remove_fn,
            );
            drop(tmp_file);
            Err(err)
        }
    }
}

#[cfg(unix)]
fn create_temp_plan_bindings_file<R>(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    tmp_path: &Path,
    remove_fn: &mut R,
) -> Result<(File, PlanFileIdentity), AppError>
where
    R: FnMut(&Path) -> io::Result<()>,
{
    create_temp_plan_bindings_file_with(
        dir_anchor,
        state_dir,
        tmp_path,
        |p| OpenOptions::new().create_new(true).write(true).open(p),
        File::metadata,
        remove_fn,
    )
}

#[cfg(not(unix))]
fn create_temp_plan_bindings_file<R>(
    _dir_anchor: &PlanDirAnchor,
    _state_dir: &Path,
    tmp_path: &Path,
    _remove_fn: &mut R,
) -> Result<(File, PlanFileIdentity), AppError>
where
    R: FnMut(&Path) -> io::Result<()>,
{
    let tmp_file =
        OpenOptions::new().create_new(true).write(true).open(tmp_path).map_err(|err| {
            AppError::Io {
                operation: "create temporary plan bindings file",
                detail: format!("`{}`: {err}", tmp_path.display()),
            }
        })?;
    Ok((tmp_file, PlanFileIdentity))
}

fn open_session_persistence_and_anchor_with<A>(
    state_dir: &StateDirPath,
    anchor_fn: A,
) -> Result<(SessionPersistence, PlanDirAnchor), AppError>
where
    A: FnOnce(&Path) -> Result<PlanDirAnchor, AppError>,
{
    let persistence = SessionPersistence::open(state_dir.as_str()).map_err(RuntimeError::Store)?;
    let dir_anchor = anchor_fn(Path::new(state_dir.as_str()))?;
    Ok((persistence, dir_anchor))
}

fn open_session_persistence_and_anchor(
    state_dir: &StateDirPath,
) -> Result<(SessionPersistence, PlanDirAnchor), AppError> {
    open_session_persistence_and_anchor_with(state_dir, PlanDirAnchor::open)
}

fn remove_plan_file_ignoring_not_found_with<R>(path: &Path, mut remove: R) -> io::Result<()>
where
    R: FnMut(&Path) -> io::Result<()>,
{
    match remove(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn write_and_sync_plan_file(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    file.write_all(bytes).and_then(|()| file.sync_all())
}

struct PlanBindingsSaveOps<W, S, R> {
    write_and_sync: W,
    sync_dir: S,
    remove: R,
}

fn finish_plan_bindings_write_error<R>(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    tmp_identity: PlanFileIdentity,
    tmp_path: &Path,
    err: &io::Error,
    remove_fn: &mut R,
) -> AppError
where
    R: FnMut(&Path) -> io::Result<()>,
{
    let detail =
        match remove_owned_plan_file_with(dir_anchor, state_dir, tmp_identity, tmp_path, remove_fn)
        {
            Ok(_) => format!("`{}`: {err}", tmp_path.display()),
            Err(cleanup_err) => format!(
                "`{}`: {err}; failed to remove temporary file: {cleanup_err}",
                tmp_path.display()
            ),
        };
    AppError::Io { operation: "write temporary plan bindings file", detail }
}

struct PublishedPlanBindings {
    #[cfg(unix)]
    file: File,
    state_dir: PathBuf,
    target_path: PathBuf,
    identity: PlanFileIdentity,
}

impl PublishedPlanBindings {
    fn rollback_with<R, S>(
        self,
        dir_anchor: &PlanDirAnchor,
        mut remove_fn: R,
        mut sync_dir_fn: S,
    ) -> Result<(), AppError>
    where
        R: FnMut(&Path) -> io::Result<()>,
        S: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
    {
        let res = rollback_owned_plan_file_with_sync(
            dir_anchor,
            &self.state_dir,
            self.identity,
            &self.target_path,
            &mut remove_fn,
            &mut sync_dir_fn,
        )
        .map_err(|detail| AppError::Io {
            operation: "roll back published plan bindings file",
            detail,
        });
        #[cfg(unix)]
        drop(self.file);
        res
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper coordinates anchor, paths, link results, and rollback ops"
)]
fn finalize_plan_bindings_link_with_ops<S, R>(
    state_dir: &Path,
    dir_anchor: &PlanDirAnchor,
    tmp_identity: PlanFileIdentity,
    tmp_path: &Path,
    target_path: &Path,
    link_res: io::Result<()>,
    unlink_res: Result<bool, String>,
    sync_dir: &mut S,
    remove: &mut R,
) -> Result<(), AppError>
where
    S: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
    R: FnMut(&Path) -> io::Result<()>,
{
    match (link_res, unlink_res) {
        (Ok(()), Ok(_)) => {
            verify_published_plan_target_with_recovery(
                dir_anchor,
                state_dir,
                tmp_identity,
                dir_anchor.check_path(state_dir),
                tmp_identity.check_path(target_path),
                target_path,
                "verify published plan bindings file",
                remove,
                sync_dir,
            )?;
            match sync_dir(dir_anchor, state_dir) {
                Ok(()) => verify_published_plan_target_with_recovery(
                    dir_anchor,
                    state_dir,
                    tmp_identity,
                    dir_anchor.check_path(state_dir),
                    tmp_identity.check_path(target_path),
                    target_path,
                    "verify published plan bindings file",
                    remove,
                    sync_dir,
                ),
                Err(sync_err) => match rollback_owned_plan_file_with_sync(
                    dir_anchor,
                    state_dir,
                    tmp_identity,
                    target_path,
                    remove,
                    sync_dir,
                ) {
                    Ok(()) => Err(sync_err),
                    Err(rollback_err) => Err(AppError::Io {
                        operation: "sync plan bindings directory",
                        detail: format!(
                            "{sync_err}; failed to roll back `{}`: {rollback_err}",
                            target_path.display()
                        ),
                    }),
                },
            }
        }
        (Ok(()), Err(unlink_err)) => {
            let detail = match rollback_owned_plan_file_with_sync(
                dir_anchor,
                state_dir,
                tmp_identity,
                target_path,
                remove,
                sync_dir,
            ) {
                Ok(()) => format!("`{}`: {unlink_err}", tmp_path.display()),
                Err(rollback_err) => format!(
                    "`{}`: {unlink_err}; failed to roll back `{}`: {rollback_err}",
                    tmp_path.display(),
                    target_path.display()
                ),
            };
            Err(AppError::Io { operation: "remove temporary plan bindings file", detail })
        }
        (Err(err), Ok(_)) => Err(AppError::Io {
            operation: "atomically publish plan bindings file",
            detail: format!("`{}`: {err}", target_path.display()),
        }),
        (Err(err), Err(unlink_err)) => Err(AppError::Io {
            operation: "atomically publish plan bindings file",
            detail: format!(
                "`{}`: {err}; failed to remove temporary file `{}`: {unlink_err}",
                target_path.display(),
                tmp_path.display()
            ),
        }),
    }
}

fn save_plan_bindings_bytes_with_anchor_and_ops<W, S, R, B>(
    state_dir: &Path,
    dir_anchor: &PlanDirAnchor,
    encoded: &SerializedPlanBindings,
    before_publish: B,
    mut ops: PlanBindingsSaveOps<W, S, R>,
) -> Result<PublishedPlanBindings, AppError>
where
    W: FnOnce(&mut File, &[u8]) -> io::Result<()>,
    S: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
    R: FnMut(&Path) -> io::Result<()>,
    B: FnOnce(&Path),
{
    dir_anchor.ensure_matches(state_dir)?;
    let seq = PLAN_BINDINGS_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path =
        state_dir.join(format!(".{PLAN_BINDINGS_FILE_NAME}.tmp.{}.{seq}", std::process::id()));
    let target_path = state_dir.join(PLAN_BINDINGS_FILE_NAME);
    let (mut tmp_file, tmp_identity) =
        create_temp_plan_bindings_file(dir_anchor, state_dir, &tmp_path, &mut ops.remove)?;
    let write_res = (ops.write_and_sync)(&mut tmp_file, encoded.as_bytes());
    #[cfg(not(unix))]
    drop(tmp_file);
    if let Err(err) = write_res {
        let write_err = finish_plan_bindings_write_error(
            dir_anchor,
            state_dir,
            tmp_identity,
            &tmp_path,
            &err,
            &mut ops.remove,
        );
        #[cfg(unix)]
        drop(tmp_file);
        return Err(write_err);
    }
    before_publish(&tmp_path);
    if let Err(err) = verify_temp_plan_file_with_recovery(
        dir_anchor,
        state_dir,
        tmp_identity,
        dir_anchor.check_path(state_dir),
        tmp_identity.check_path(&tmp_path),
        &tmp_path,
        "atomically publish plan bindings file",
        &mut ops.remove,
    ) {
        #[cfg(unix)]
        drop(tmp_file);
        return Err(err);
    }
    let link_res = fs::hard_link(&tmp_path, &target_path);
    let unlink_res = remove_owned_plan_file_with(
        dir_anchor,
        state_dir,
        tmp_identity,
        &tmp_path,
        &mut ops.remove,
    );
    let res = finalize_plan_bindings_link_with_ops(
        state_dir,
        dir_anchor,
        tmp_identity,
        &tmp_path,
        &target_path,
        link_res,
        unlink_res,
        &mut ops.sync_dir,
        &mut ops.remove,
    );
    match res {
        Ok(()) => Ok(PublishedPlanBindings {
            #[cfg(unix)]
            file: tmp_file,
            state_dir: state_dir.to_path_buf(),
            target_path,
            identity: tmp_identity,
        }),
        Err(err) => {
            #[cfg(unix)]
            drop(tmp_file);
            Err(err)
        }
    }
}

#[cfg(test)]
fn save_plan_bindings_bytes_with_ops<W, S, R>(
    state_dir: &Path,
    encoded: &SerializedPlanBindings,
    ops: PlanBindingsSaveOps<W, S, R>,
) -> Result<(), AppError>
where
    W: FnOnce(&mut File, &[u8]) -> io::Result<()>,
    S: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
    R: FnMut(&Path) -> io::Result<()>,
{
    let dir_anchor = PlanDirAnchor::open(state_dir)?;
    save_plan_bindings_bytes_with_anchor_and_ops(state_dir, &dir_anchor, encoded, |_| {}, ops)
        .map(|_| ())
}

fn save_plan_bindings_bytes_with_anchor_and_dir_sync<F>(
    state_dir: &Path,
    dir_anchor: &PlanDirAnchor,
    encoded: &SerializedPlanBindings,
    sync_dir_fn: F,
) -> Result<PublishedPlanBindings, AppError>
where
    F: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
{
    save_plan_bindings_bytes_with_anchor_and_ops(
        state_dir,
        dir_anchor,
        encoded,
        |_| {},
        PlanBindingsSaveOps {
            write_and_sync: write_and_sync_plan_file,
            sync_dir: sync_dir_fn,
            remove: remove_plan_path,
        },
    )
}

#[cfg(test)]
fn save_plan_bindings_bytes_with_dir_sync<F>(
    state_dir: &Path,
    encoded: &SerializedPlanBindings,
    sync_dir_fn: F,
) -> Result<(), AppError>
where
    F: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
{
    let dir_anchor = PlanDirAnchor::open(state_dir)?;
    save_plan_bindings_bytes_with_anchor_and_dir_sync(state_dir, &dir_anchor, encoded, sync_dir_fn)
        .map(|_| ())
}

#[cfg(test)]
fn save_plan_bindings_with_dir_sync<F>(
    state_dir: &Path,
    bindings: &PersistedPlanBindings,
    sync_dir_fn: F,
) -> Result<(), AppError>
where
    F: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
{
    let encoded = SerializedPlanBindings::try_encode(bindings)?;
    save_plan_bindings_bytes_with_dir_sync(state_dir, &encoded, sync_dir_fn)
}

#[cfg(test)]
fn save_plan_bindings(state_dir: &Path, bindings: &PersistedPlanBindings) -> Result<(), AppError> {
    save_plan_bindings_with_dir_sync(state_dir, bindings, PlanDirAnchor::sync_all)
}

fn load_plan_bindings(state_dir: &Path) -> Result<PersistedPlanBindings, AppError> {
    let path = state_dir.join(PLAN_BINDINGS_FILE_NAME);
    let file = File::open(&path).map_err(|err| AppError::InvalidConfig {
        field: "state_dir",
        detail: format!(
            "cannot resume without persisted `{PLAN_BINDINGS_FILE_NAME}` at `{}`: {err}",
            path.display()
        ),
    })?;
    let limit = u64::try_from(MAX_PLAN_BINDINGS_BYTES).unwrap_or(u64::MAX).saturating_add(1);
    let mut bytes = Vec::new();
    let _ = file.take(limit).read_to_end(&mut bytes).map_err(|err| AppError::Io {
        operation: "read plan bindings file",
        detail: format!("`{}`: {err}", path.display()),
    })?;
    if bytes.len() > MAX_PLAN_BINDINGS_BYTES {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!(
                "`{PLAN_BINDINGS_FILE_NAME}` exceeds maximum {MAX_PLAN_BINDINGS_BYTES} bytes"
            ),
        });
    }
    serde_json::from_slice(&bytes).map_err(|err| AppError::InvalidConfig {
        field: "state_dir",
        detail: format!("corrupt `{PLAN_BINDINGS_FILE_NAME}` at `{}`: {err}", path.display()),
    })
}

pub(crate) fn load_persisted_plan_capacity(state_dir: &Path) -> Capacity {
    load_plan_bindings(state_dir)
        .map_or_else(|_| default_legacy_plan_capacity(), |bindings| bindings.capacity)
}

fn verify_resumed_plan(
    state_dir: &Path,
    view: symbiote_kernel::ExecutionView<'_>,
    compiled: &CompiledPlan,
    expected_bindings: &PersistedPlanBindings,
) -> Result<(), AppError> {
    let Some(started_workflow) = view.event_log().accepted().iter().find_map(|ev| {
        if let Fact::SessionStarted { workflow, .. } = ev.payload() { Some(workflow) } else { None }
    }) else {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: "resumed event log contains no SessionStarted fact".to_owned(),
        });
    };
    if started_workflow != compiled.workflow() {
        return Err(AppError::InvalidConfig {
            field: "plan_path",
            detail: "compiled workflow does not match persisted SessionStarted workflow; cannot resume drifted plan".to_owned(),
        });
    }
    let persisted_bindings = load_plan_bindings(state_dir)?;
    if persisted_bindings.worker_mode != expected_bindings.worker_mode {
        return Err(AppError::InvalidConfig {
            field: "worker_mode",
            detail: format!(
                "resumed worker_mode `{}` does not match persisted worker_mode `{}` in plan_bindings.json",
                expected_bindings.worker_mode.as_str(),
                persisted_bindings.worker_mode.as_str(),
            ),
        });
    }
    if persisted_bindings.catalog != expected_bindings.catalog {
        return Err(AppError::InvalidConfig {
            field: "catalog",
            detail: format!(
                "resumed catalog `{}` does not match persisted catalog `{}` in plan_bindings.json",
                expected_bindings.catalog.as_str(),
                persisted_bindings.catalog.as_str(),
            ),
        });
    }
    if let Some(persisted_provider) = persisted_bindings.provider.as_deref()
        && expected_bindings.provider.as_deref() != Some(persisted_provider)
    {
        return Err(AppError::InvalidConfig {
            field: "provider",
            detail: format!(
                "resumed provider `{}` does not match persisted provider `{persisted_provider}` in plan_bindings.json",
                expected_bindings.provider.as_deref().unwrap_or("<none>"),
            ),
        });
    }
    if (persisted_bindings.provider.is_some() || persisted_bindings.model.is_some())
        && persisted_bindings.model != expected_bindings.model
    {
        return Err(AppError::InvalidConfig {
            field: "model",
            detail: format!(
                "resumed model `{}` does not match persisted model `{}` in plan_bindings.json",
                expected_bindings.model.as_deref().unwrap_or("<default>"),
                persisted_bindings.model.as_deref().unwrap_or("<default>"),
            ),
        });
    }
    let base_dir_matches = match persisted_bindings.base_dir.as_deref() {
        Some(persisted_base) => expected_bindings.base_dir.as_deref() == Some(persisted_base),
        None => {
            // Backward-compatible legacy `plan_bindings.json` without `base_dir`:
            // permit resume only when every bound task carries an explicit absolute path.
            persisted_bindings.bindings.iter().all(|binding| {
                if binding.kind == PlanStepKind::Task {
                    binding.working_dir.as_deref().is_some_and(|dir| Path::new(dir).is_absolute())
                } else {
                    binding.working_dir.as_deref().is_none_or(|dir| Path::new(dir).is_absolute())
                }
            })
        }
    };
    if !base_dir_matches
        || persisted_bindings.filter != expected_bindings.filter
        || persisted_bindings.bindings != expected_bindings.bindings
    {
        return Err(AppError::InvalidConfig {
            field: "plan_path",
            detail: "compiled plan bindings do not match persisted plan_bindings.json; cannot resume drifted plan".to_owned(),
        });
    }
    Ok(())
}

/// Proof witness produced only by read-only pre-validation of a durable state
/// directory before any writable log, context log, or lock file is opened.
struct ValidatedResumeState {
    _private: (),
}

fn verify_snapshot_contexts_present(
    accepted: &[Accepted<Fact>],
    contexts: &ContextStore<String>,
) -> Result<(), AppError> {
    let mut referenced = Vec::new();
    for event in accepted {
        match event.payload() {
            Fact::SessionStarted { initial_context_id, .. } => {
                referenced.push(*initial_context_id);
            }
            Fact::JobCreated { input_tokens, .. } => {
                referenced.extend(input_tokens.iter().map(|(_, token)| *token.data()));
            }
            Fact::CompositeEntered { consumed_tokens, entry_context_id, .. } => {
                referenced.extend(consumed_tokens.iter().map(|token| *token.data()));
                referenced.push(*entry_context_id);
            }
            Fact::CompositeEntryRejected { consumed_tokens, .. } => {
                referenced.extend(consumed_tokens.iter().map(|token| *token.data()));
            }
            Fact::CompositeExited { exit_token, .. } => referenced.push(*exit_token.data()),
            Fact::JobSucceeded { output_context_id, .. } => referenced.push(*output_context_id),
            Fact::JobSubmitted { .. }
            | Fact::JobRunning { .. }
            | Fact::JobInDoubt { .. }
            | Fact::RetryEvidenceRecorded { .. }
            | Fact::JobRetried { .. }
            | Fact::CancelRequested { .. }
            | Fact::CancelAcknowledged { .. }
            | Fact::JobFailed { .. }
            | Fact::JobCancelled { .. }
            | Fact::LateNotificationRecorded { .. }
            | Fact::SpliceAdmitted { .. }
            | Fact::SpliceRejected { .. } => {}
        }
    }
    for ctx_id in referenced {
        if contexts.get(ctx_id).is_none() {
            return Err(AppError::Runtime(RuntimeError::IncompleteContextRecovery(ctx_id)));
        }
    }
    Ok(())
}

fn reject_parent_traversal_through_missing_dir(
    state_dir: &StateDirPath,
    dir: &Path,
) -> Result<(), AppError> {
    let mut prefix = PathBuf::new();
    for component in dir.components() {
        if matches!(component, std::path::Component::ParentDir) {
            let parent_check =
                if prefix.as_os_str().is_empty() { Path::new(".") } else { prefix.as_path() };
            if !parent_check.is_dir() {
                return Err(AppError::InvalidConfig {
                    field: "state_dir",
                    detail: format!(
                        "state directory `{}` traverses parent `..` through non-directory path `{}`",
                        state_dir.as_str(),
                        parent_check.display()
                    ),
                });
            }
        }
        prefix.push(component.as_os_str());
    }
    Ok(())
}

fn validate_fresh_dir_empty(state_dir: &StateDirPath, dir: &Path) -> Result<(), AppError> {
    if !dir.is_dir() {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!("state directory `{}` is not a directory", state_dir.as_str()),
        });
    }
    let mut entries = fs::read_dir(dir).map_err(|err| AppError::Io {
        operation: "read state directory",
        detail: format!("`{}`: {err}", dir.display()),
    })?;
    let Some(first_entry) = entries.next() else {
        return Ok(());
    };
    drop(first_entry.map_err(|err| AppError::Io {
        operation: "read state directory",
        detail: format!("`{}`: {err}", dir.display()),
    })?);
    let readonly = SessionPersistence::open_readonly(dir).map_err(RuntimeError::Store)?;
    if readonly.event_log_path().exists() {
        let snapshot = readonly.load_readonly_event_log_snapshot().map_err(RuntimeError::Store)?;
        if !snapshot.is_empty() {
            return Err(AppError::InvalidConfig {
                field: "state_dir",
                detail: format!(
                    "state directory `{}` already contains an event log; pass --resume to recover",
                    state_dir.as_str()
                ),
            });
        }
    }
    Err(AppError::InvalidConfig {
        field: "state_dir",
        detail: format!(
            "state directory `{}` is not empty; use a new or empty directory or pass --resume to recover",
            state_dir.as_str()
        ),
    })
}

fn validate_fresh_state_readonly(state_dir: &StateDirPath) -> Result<(), AppError> {
    let dir = Path::new(state_dir.as_str());
    reject_parent_traversal_through_missing_dir(state_dir, dir)?;
    if !dir.exists() {
        return Ok(());
    }
    validate_fresh_dir_empty(state_dir, dir)
}

fn validate_fresh_state_under_guard(
    state_dir: &StateDirPath,
    canonical_dir: &Path,
    snapshot: &symbiote_runtime::EventLogSnapshot,
    contexts: &ContextStore<String>,
    initial_context: &Context<String>,
) -> Result<(), AppError> {
    if !snapshot.is_empty() {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!(
                "state directory `{}` already contains an event log; pass --resume to recover",
                state_dir.as_str()
            ),
        });
    }
    validate_fresh_dir_empty(state_dir, canonical_dir)?;
    validate_initial_context_for_store(contexts, initial_context)?;
    Ok(())
}

fn validate_resume_state_readonly(
    state_dir: &StateDirPath,
    compiled: &CompiledPlan,
    expected_bindings: &PersistedPlanBindings,
) -> Result<ValidatedResumeState, AppError> {
    let dir = Path::new(state_dir.as_str());
    if !dir.is_dir() {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!("cannot resume missing state directory `{}`", state_dir.as_str()),
        });
    }
    let readonly = SessionPersistence::open_readonly(dir).map_err(RuntimeError::Store)?;
    if !readonly.event_log_path().is_file() {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!(
                "cannot resume empty state directory `{}` with zero persisted events",
                state_dir.as_str()
            ),
        });
    }
    let snapshot = readonly.load_readonly_event_log_snapshot().map_err(RuntimeError::Store)?;
    if snapshot.is_empty() {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!(
                "cannot resume empty state directory `{}` with zero persisted events",
                state_dir.as_str()
            ),
        });
    }
    let mut state = ExecutionState::replay(&snapshot.accepted).map_err(RuntimeError::Kernel)?;
    for &rejected_id in &snapshot.rejected {
        if state.restore_rejected(rejected_id).is_err() {
            return Err(AppError::Runtime(RuntimeError::SnapshotConflict(rejected_id)));
        }
    }
    verify_resumed_plan(dir, state.view(), compiled, expected_bindings)?;
    let contexts = FileContextLog::<String>::load_readonly(dir).map_err(RuntimeError::Store)?;
    verify_snapshot_contexts_present(&snapshot.accepted, &contexts)?;
    drop(
        ExecutionState::replay_with_contexts(&snapshot.accepted, &contexts)
            .map_err(RuntimeError::Kernel)?,
    );
    Ok(ValidatedResumeState { _private: () })
}

fn validate_initial_context_for_store(
    contexts: &ContextStore<String>,
    initial_context: &Context<String>,
) -> Result<(), AppError> {
    initial_context
        .check_byte_limit()
        .map_err(|err| AppError::Runtime(RuntimeError::Context(err)))?;
    let mut probe = contexts.clone();
    let _ = probe
        .intern(initial_context.clone())
        .map_err(|err| AppError::Runtime(RuntimeError::Context(err)))?;
    Ok(())
}

struct LockedOpenError(AppError);

impl fmt::Display for LockedOpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<symbiote_runtime::StoreError> for LockedOpenError {
    fn from(err: symbiote_runtime::StoreError) -> Self {
        Self(AppError::Runtime(RuntimeError::Store(err)))
    }
}

impl From<AppError> for LockedOpenError {
    fn from(err: AppError) -> Self {
        Self(err)
    }
}

fn validate_resume_snapshot_and_plan(
    state_dir: &StateDirPath,
    canonical_dir: &Path,
    snapshot: &symbiote_runtime::EventLogSnapshot,
    contexts: &ContextStore<String>,
    compiled: &CompiledPlan,
    expected_bindings: &PersistedPlanBindings,
) -> Result<(), AppError> {
    if snapshot.is_empty() {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!(
                "cannot resume empty state directory `{}` with zero persisted events",
                state_dir.as_str()
            ),
        });
    }
    let mut state = ExecutionState::replay(&snapshot.accepted).map_err(RuntimeError::Kernel)?;
    for &rejected_id in &snapshot.rejected {
        if state.restore_rejected(rejected_id).is_err() {
            return Err(AppError::Runtime(RuntimeError::SnapshotConflict(rejected_id)));
        }
    }
    verify_resumed_plan(canonical_dir, state.view(), compiled, expected_bindings)?;
    verify_snapshot_contexts_present(&snapshot.accepted, contexts)?;
    drop(
        ExecutionState::replay_with_contexts(&snapshot.accepted, contexts)
            .map_err(RuntimeError::Kernel)?,
    );
    Ok(())
}

fn open_fresh_persistent_logs_and_bindings_with_sync_hook<O, G, C, S>(
    state_dir: &StateDirPath,
    encoded_bindings: &SerializedPlanBindings,
    initial_context: &Context<String>,
    before_open: O,
    after_guard: G,
    before_commit: C,
    mut sync_bindings_dir: S,
) -> Result<(FileEventLogStore, FileContextLog<String>, ContextStore<String>), AppError>
where
    O: FnOnce(),
    G: FnOnce(&Path) -> Result<(), AppError>,
    C: FnOnce(&Path) -> Result<(), AppError>,
    S: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
{
    initial_context
        .check_byte_limit()
        .map_err(|err| AppError::Runtime(RuntimeError::Context(err)))?;
    validate_fresh_state_readonly(state_dir)?;
    before_open();
    let (persistence, dir_anchor) = open_session_persistence_and_anchor(state_dir)?;
    persistence
        .open_session_logs_with_commit::<String, LockedOpenError, _, _, _, (PublishedPlanBindings, S)>(
            |canonical_dir, snapshot, contexts| {
                validate_fresh_state_under_guard(
                    state_dir,
                    canonical_dir,
                    snapshot,
                    contexts,
                    initial_context,
                )?;
                after_guard(canonical_dir)?;
                Ok(())
            },
            |canonical_dir, verify_logs| {
                before_commit(canonical_dir)?;
                verify_logs().map_err(LockedOpenError::from)?;
                let published = save_plan_bindings_bytes_with_anchor_and_dir_sync(
                    canonical_dir,
                    &dir_anchor,
                    encoded_bindings,
                    &mut sync_bindings_dir,
                )?;
                Ok((published, sync_bindings_dir))
            },
            |(published, mut sync_bindings_dir)| {
                published
                    .rollback_with(&dir_anchor, remove_plan_path, &mut sync_bindings_dir)
                    .map_err(LockedOpenError::from)
            },
        )
        .map_err(|err| err.0)
}

fn open_fresh_persistent_logs_and_bindings_with_race_hooks<O, G, C>(
    state_dir: &StateDirPath,
    encoded_bindings: &SerializedPlanBindings,
    initial_context: &Context<String>,
    before_open: O,
    after_guard: G,
    before_commit: C,
) -> Result<(FileEventLogStore, FileContextLog<String>, ContextStore<String>), AppError>
where
    O: FnOnce(),
    G: FnOnce(&Path) -> Result<(), AppError>,
    C: FnOnce(&Path) -> Result<(), AppError>,
{
    open_fresh_persistent_logs_and_bindings_with_sync_hook(
        state_dir,
        encoded_bindings,
        initial_context,
        before_open,
        after_guard,
        before_commit,
        PlanDirAnchor::sync_all,
    )
}

fn open_fresh_persistent_logs_and_bindings_with_hooks<G, C>(
    state_dir: &StateDirPath,
    encoded_bindings: &SerializedPlanBindings,
    initial_context: &Context<String>,
    after_guard: G,
    before_commit: C,
) -> Result<(FileEventLogStore, FileContextLog<String>, ContextStore<String>), AppError>
where
    G: FnOnce(&Path) -> Result<(), AppError>,
    C: FnOnce(&Path) -> Result<(), AppError>,
{
    open_fresh_persistent_logs_and_bindings_with_race_hooks(
        state_dir,
        encoded_bindings,
        initial_context,
        || {},
        after_guard,
        before_commit,
    )
}

fn execute_fresh_persistent<
    S: ProcessSpawner,
    Clk: symbiote_runtime::ClockPort,
    P: FnMut(Duration),
    O: FnMut(&str),
>(
    state_dir: &StateDirPath,
    bindings: &PersistedPlanBindings,
    params: &PlanLoopParams<'_>,
    worker: ConcurrentCliWorkerPort<S, Clk>,
    sleep: &mut P,
    progress: &mut O,
) -> Result<PlanRunSummary, AppError> {
    let encoded_bindings = SerializedPlanBindings::try_encode(bindings)?;
    let initial_context = initial_plan_context(params.options)?;
    let (store, context_log, contexts) = open_fresh_persistent_logs_and_bindings_with_hooks(
        state_dir,
        &encoded_bindings,
        &initial_context,
        |_| Ok(()),
        |_| Ok(()),
    )?;
    let mut coord = Coordinator::with_context_sink(
        store,
        catalog_for_mode(params.options.catalog),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(params.options.capacity, CausalFifoRanker),
        contexts,
        context_log,
    );
    let started = coord.start_session(
        SessionId::const_new::<1>(),
        params.compiled.workflow().clone(),
        initial_context,
        GuardTag::const_new::<1>(),
    )?;
    progress(&format_fact_progress_ndjson(&started, params.compiled));
    drive_plan_coordinator(&mut coord, params, sleep, progress)
}

fn execute_resumed_persistent<
    S: ProcessSpawner,
    Clk: symbiote_runtime::ClockPort,
    P: FnMut(Duration),
    O: FnMut(&str),
>(
    state_dir: &StateDirPath,
    expected_bindings: &PersistedPlanBindings,
    params: &PlanLoopParams<'_>,
    worker: ConcurrentCliWorkerPort<S, Clk>,
    sleep: &mut P,
    progress: &mut O,
) -> Result<PlanRunSummary, AppError> {
    let _validated = validate_resume_state_readonly(state_dir, params.compiled, expected_bindings)?;
    let persistence = SessionPersistence::open(state_dir.as_str()).map_err(RuntimeError::Store)?;
    let (store, context_log, contexts) = persistence
        .open_session_logs_with_commit::<String, LockedOpenError, _, _, _, ()>(
            |canonical_dir, snapshot, contexts| {
                validate_resume_snapshot_and_plan(
                    state_dir,
                    canonical_dir,
                    snapshot,
                    contexts,
                    params.compiled,
                    expected_bindings,
                )?;
                Ok(())
            },
            |_, _| Ok(()),
            |()| Ok(()),
        )
        .map_err(|err| err.0)?;
    let canonical_dir = store.dir().to_path_buf();
    let mut coord = Coordinator::recover_with_context_sink(
        store,
        catalog_for_mode(params.options.catalog),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(params.options.capacity, CausalFifoRanker),
        contexts,
        context_log,
    )?;
    verify_resumed_plan(&canonical_dir, coord.view(), params.compiled, expected_bindings)?;
    let recovered_session = coord.view().session_id().unwrap_or(SessionId::const_new::<1>());
    let recovered_count = coord.view().event_log().accepted().len();
    progress(&format_session_recovered_ndjson(recovered_session, recovered_count));
    drive_plan_coordinator(&mut coord, params, sleep, progress)
}

/// Compile and execute (or dry-run) a `dag-chart` `plan.yaml` through
/// [`ConcurrentCliWorkerPort`] using an injectable [`ProcessSpawner`],
/// [`symbiote_runtime::ClockPort`], sleep strategy, and live NDJSON progress
/// callback.
///
/// # Errors
///
/// Returns [`AppError`] when loading, parsing, compiling, routing, persistence,
/// recovery, or `Coordinator` execution fails.
pub fn execute_plan_with_spawner_and_clock<S, Clk, P, O>(
    options: &RunPlanOptions,
    spawner: S,
    clock: Clk,
    mut sleep: P,
    mut progress: O,
) -> Result<PlanExecutionOutput, AppError>
where
    S: ProcessSpawner,
    Clk: symbiote_runtime::ClockPort + Clone,
    P: FnMut(Duration),
    O: FnMut(&str),
{
    if options.catalog == CatalogMode::Starter
        && options.worker_mode == CliExecutionMode::WorkspaceWrite
    {
        return Err(AppError::InvalidConfig {
            field: "catalog",
            detail: "starter pattern catalog cannot be combined with workspace-write worker mode"
                .to_owned(),
        });
    }
    let compiled = load_and_compile_plan(&options.plan_path, options.filter)?;
    let (mut router, steps, base_dir) =
        build_plan_router_with_base(&options.plan_path, &compiled, options.execution_mode)?;

    if options.execution_mode == ExecutionMode::DryRun {
        let dry_run = PlanDryRunSummary {
            plan_path: options.plan_path.clone(),
            filter: options.filter,
            provider: options.provider,
            worker_mode: options.worker_mode,
            capacity: options.capacity,
            task_count: checked_event_count("task_count", compiled.task_order().len())?,
            transition_count: checked_event_count(
                "transition_count",
                compiled.workflow().net().transitions().len(),
            )?,
            place_count: checked_event_count(
                "place_count",
                compiled.workflow().net().places().len(),
            )?,
            has_plan_fork: SyntheticStepPresence::from_present(compiled.has_plan_fork()),
            has_plan_join: SyntheticStepPresence::from_present(compiled.has_plan_join()),
            steps,
        };
        return Ok(PlanExecutionOutput::DryRun(dry_run));
    }

    let persisted_bindings = build_persisted_plan_bindings(&compiled, &steps, options, &base_dir);
    let mut provider_config = build_cli_provider_config(
        options.provider.to_cli_provider_kind(),
        options.model.clone(),
        options.worker_mode,
    );
    provider_config.working_dir = Some(base_dir);
    if options.worker_mode == CliExecutionMode::WorkspaceWrite {
        router = router.with_unrouted_policy(UnroutedJobPolicy::FailClosed);
    }
    let worker = ConcurrentCliWorkerPort::with_clock(
        provider_config,
        PinnedWorktreeSpawner::new(spawner, clock.clone()),
        clock,
        catalog_ids_for_mode(options.catalog),
    )
    .with_task_router(router);
    let params = PlanLoopParams {
        options,
        compiled: &compiled,
        max_ticks: options.max_ticks,
        poll_ms: options.poll_ms,
        max_blocked_polls: options.max_blocked_polls,
    };

    let summary = match (&options.state_dir, options.resume) {
        (None, ResumeMode::Fresh) => {
            execute_fresh_in_memory(&params, worker, &mut sleep, &mut progress)?
        }
        (Some(state_dir), ResumeMode::Fresh) => execute_fresh_persistent(
            state_dir,
            &persisted_bindings,
            &params,
            worker,
            &mut sleep,
            &mut progress,
        )?,
        (Some(state_dir), ResumeMode::Resume) => execute_resumed_persistent(
            state_dir,
            &persisted_bindings,
            &params,
            worker,
            &mut sleep,
            &mut progress,
        )?,
        (None, ResumeMode::Resume) => {
            return Err(AppError::MissingConfig("--state-dir (required with --resume)"));
        }
    };

    Ok(PlanExecutionOutput::Executed(summary))
}

#[cfg(test)]
mod tests {
    use core::str::FromStr;
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Barrier, Mutex};

    use serde_json::{Value, json};
    use symbiote_adapter_cli::{
        CliExecutionMode, CommandSpec, FakeProcessRunner, ProcessError, ProcessExit, ProcessOutput,
        ProcessRunner, ProcessSpawner, SpawnedProcess, ThreadedProcessSpawner,
    };
    use symbiote_plan::PlanStepKind;
    use symbiote_scheduler::Capacity;

    use super::{
        BlockedPollCount, BoundedListError, CompiledStepList, InDoubtJobList, InDoubtJobSummary,
        MAX_COMPILED_STEPS, MAX_TOTAL_BLOCKED_POLLS, PlanExecutionOutput, PlanLoopParams,
        SyntheticStepPresence, build_plan_router, compiled_binding_for_job,
        execute_plan_with_spawner_and_clock, finalize_plan_summary, format_fact_progress_ndjson,
        format_fact_progress_ndjson_with_diagnostic, load_and_compile_plan,
    };

    fn execute_plan_with_spawner<S, P, O>(
        options: &RunPlanOptions,
        spawner: S,
        sleep: P,
        progress: O,
    ) -> Result<PlanExecutionOutput, AppError>
    where
        S: ProcessSpawner,
        P: FnMut(core::time::Duration),
        O: FnMut(&str),
    {
        execute_plan_with_spawner_and_clock(
            options,
            spawner,
            Arc::new(symbiote_runtime::ManualClock::new()),
            sleep,
            progress,
        )
    }

    struct SteppingTestClock {
        clock: Arc<symbiote_runtime::ManualClock>,
        step_ms: u64,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl SteppingTestClock {
        fn new(clock: Arc<symbiote_runtime::ManualClock>, step_ms: u64) -> Self {
            Self { clock, step_ms, calls: std::sync::atomic::AtomicUsize::new(0) }
        }
    }

    impl symbiote_runtime::ClockPort for SteppingTestClock {
        fn now(&self) -> symbiote_runtime::MonotonicInstant {
            let idx = self.calls.fetch_add(1, Ordering::AcqRel);
            if idx % 2 == 1 && self.step_ms > 0 {
                let _ = self.clock.advance_millis(self.step_ms);
            }
            self.clock.now()
        }

        fn now_epoch_millis(&self) -> symbiote_kernel::EpochMillis {
            self.clock.now_epoch_millis()
        }

        fn sleep(&self, duration: core::time::Duration) {
            self.clock.sleep(duration);
        }
    }
    use crate::cli::{
        CatalogMode, CliProviderChoice, ExecutionMode, MaxBlockedPolls, MaxTicks, OutputFormat,
        PlanFilterMode, PlanPath, PollIntervalMs, ResumeMode, RunPlanOptions, StateDirPath,
    };
    use crate::session::{
        AppError, BudgetStopResumability, EXIT_CODE_FAILURE, EXIT_CODE_RESUMABLE_STOP, HaltKind,
    };

    static PLAN_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);
    const MAX_PLAN_DIR_ATTEMPTS: usize = 64;

    struct TempPlanDir {
        path: PathBuf,
    }

    impl TempPlanDir {
        fn new(label: &str) -> io::Result<Self> {
            Self::create_in(&std::env::temp_dir(), label, &PLAN_TEST_COUNTER, MAX_PLAN_DIR_ATTEMPTS)
        }

        fn create_in(
            base: &Path,
            label: &str,
            counter: &AtomicU64,
            max_attempts: usize,
        ) -> io::Result<Self> {
            let pid = std::process::id();
            for _ in 0..max_attempts {
                let seq = counter.fetch_add(1, Ordering::Relaxed);
                let path = base.join(format!("symbiote-app-plan-{label}-{pid}-{seq}"));
                match fs::create_dir(&path) {
                    Ok(()) => return Ok(Self { path }),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err),
                }
            }
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "failed to create exclusive temp plan dir under `{}` after {max_attempts} attempts",
                    base.display()
                ),
            ))
        }

        fn write_plan(&self, name: &str, content: &str) -> Option<PlanPath> {
            let file_path = self.path.join(name);
            fs::write(&file_path, content).ok()?;
            PlanPath::try_new(file_path.to_str()?.to_owned()).ok()
        }

        fn state_dir(&self, name: &str) -> Option<StateDirPath> {
            StateDirPath::try_new(self.path.join(name).to_str()?.to_owned()).ok()
        }
    }

    impl Drop for TempPlanDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.path));
        }
    }

    fn agy_ok(delta: &str) -> String {
        json!({
            "status": "SUCCESS",
            "structured_output": { "outcome": 1, "context_delta": [delta] }
        })
        .to_string()
    }

    fn base_options(plan_path: PlanPath) -> RunPlanOptions {
        RunPlanOptions {
            plan_path,
            provider: CliProviderChoice::Agy,
            worker_mode: CliExecutionMode::ReadOnly,
            model: None,
            capacity: Capacity::const_new::<2>(),
            filter: PlanFilterMode::Runnable,
            catalog: CatalogMode::None,
            state_dir: None,
            resume: ResumeMode::Fresh,
            execution_mode: ExecutionMode::Execute,
            max_ticks: MaxTicks::const_new::<256>(),
            poll_ms: PollIntervalMs::const_new::<1>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<5_000>(),
            format: OutputFormat::Json,
        }
    }

    const DIAMOND_PLAN_YAML: &str = "\
tasks:
- id: T-DONE
  title: Already finished prerequisite
  status: completed
- id: T-LEFT
  title: Left parallel branch
  description: Implement left module
  status: pending
  depends_on:
  - T-DONE
  git_branch: dkubb/add/left
- id: T-RIGHT
  title: Right parallel branch
  description: Implement right module
  status: pending
  depends_on:
  - T-DONE
  git_branch: dkubb/add/right
- id: T-JOIN
  title: Final integration task
  description: Combine left and right outputs
  status: pending
  depends_on:
  - T-LEFT
  - T-RIGHT
";

    #[derive(Clone)]
    struct BarrierParallelRunner {
        barrier: Arc<Barrier>,
        recorded: Arc<Mutex<Vec<CommandSpec>>>,
    }

    impl ProcessRunner for BarrierParallelRunner {
        fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            if let Ok(mut guard) = self.recorded.lock() {
                guard.push(spec.clone());
            }
            let payload = format!("{}\n{}", spec.args.as_slice().join(" "), spec.stdin.as_str());
            let tag = if payload.contains("`T-LEFT`") {
                let _ = self.barrier.wait();
                "left-done"
            } else if payload.contains("`T-RIGHT`") {
                let _ = self.barrier.wait();
                "right-done"
            } else {
                "join-done"
            };
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, agy_ok(tag), String::new()))
        }
    }

    struct HangingHandle;

    impl SpawnedProcess for HangingHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    struct HangingSpawner;

    impl ProcessSpawner for HangingSpawner {
        type Handle = HangingHandle;

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            Ok(HangingHandle)
        }
    }

    mod blocked_poll_count {
        use super::*;

        mod saturating_new {
            use super::*;

            #[test]
            fn preserves_counts_above_event_count_max_and_saturates_at_domain_cap() {
                assert_eq!(BlockedPollCount::saturating_new(0).into_inner(), 0);
                assert_eq!(BlockedPollCount::saturating_new(1_000_002).into_inner(), 1_000_002);
                assert_eq!(
                    BlockedPollCount::saturating_new(MAX_TOTAL_BLOCKED_POLLS).into_inner(),
                    MAX_TOTAL_BLOCKED_POLLS
                );
                assert_eq!(
                    BlockedPollCount::saturating_new(MAX_TOTAL_BLOCKED_POLLS + 1).into_inner(),
                    MAX_TOTAL_BLOCKED_POLLS
                );
                assert_eq!(
                    BlockedPollCount::saturating_new(u64::MAX).into_inner(),
                    MAX_TOTAL_BLOCKED_POLLS
                );
            }
        }
    }

    mod bounded_types {
        use super::*;

        #[test]
        fn validates_synthetic_presence_and_bounded_list_caps() {
            assert_eq!(
                SyntheticStepPresence::members(),
                &[SyntheticStepPresence::Absent, SyntheticStepPresence::Present]
            );
            assert!(!SyntheticStepPresence::Absent.is_present());
            assert!(SyntheticStepPresence::Present.is_present());
            assert_eq!(SyntheticStepPresence::from_present(false), SyntheticStepPresence::Absent);
            assert_eq!(SyntheticStepPresence::from_present(true), SyntheticStepPresence::Present);

            let err = BoundedListError { actual: 65, max: 64 };
            assert_eq!(err.actual(), 65);
            assert_eq!(err.max(), 64);
            assert!(err.to_string().contains("65"));

            assert!(CompiledStepList::default().is_empty());
            let dummy = super::super::CompiledStepSummary::PlanFork {
                transition_id: symbiote_petri::TransitionId::const_new::<1>(),
            };
            assert_eq!(dummy.capability_id(), symbiote_plan::CAP_PLAN_FORK);
            assert_eq!(dummy.kind(), PlanStepKind::PlanFork);
            assert_eq!(dummy.task(), None);
            assert_eq!(dummy.joined_leaves(), None);
            assert_eq!(dummy.task_id(), None);
            assert_eq!(dummy.title(), None);
            assert_eq!(dummy.status(), None);
            assert_eq!(dummy.depends_on(), &[]);
            assert_eq!(dummy.git_branch(), None);
            assert_eq!(dummy.working_dir(), None);
            assert!(CompiledStepList::try_new(vec![dummy; MAX_COMPILED_STEPS + 1]).is_err());

            if let (Ok(t1), Ok(t2), Ok(title), Ok(branch), Ok(dir)) = (
                symbiote_plan::TaskId::try_new("T-1".to_owned()),
                symbiote_plan::TaskId::try_new("T-2".to_owned()),
                symbiote_plan::TaskTitle::try_new("Build".to_owned()),
                symbiote_plan::TaskBranch::try_new("dkubb/add/t1".to_owned()),
                symbiote_adapter_cli::WorkingDir::try_new(".".to_owned()),
            ) && let (Ok(bound), Ok(leaves)) = (
                symbiote_plan::BoundTask::try_from_plan_task(
                    symbiote_kernel::CapabilityId::const_new::<1001>(),
                    &symbiote_plan::PlanTask::new(
                        t1.clone(),
                        title.clone(),
                        symbiote_plan::TaskStatus::Pending,
                    )
                    .with_depends_on(vec![t2.clone()])
                    .with_git_branch(branch.clone()),
                ),
                symbiote_plan::JoinedLeaves::try_new(vec![t1.clone(), t2.clone()]),
            ) {
                let task_step = super::super::CompiledStepSummary::Task {
                    transition_id: symbiote_petri::TransitionId::const_new::<2>(),
                    task: bound.clone(),
                    working_dir: dir.clone(),
                };
                assert_eq!(
                    task_step.capability_id(),
                    symbiote_kernel::CapabilityId::const_new::<1001>()
                );
                assert_eq!(task_step.kind(), PlanStepKind::Task);
                assert_eq!(task_step.task(), Some(&bound));
                assert_eq!(task_step.joined_leaves(), None);
                assert_eq!(task_step.task_id(), Some(&t1));
                assert_eq!(task_step.title(), Some(&title));
                assert_eq!(task_step.status(), Some(symbiote_plan::TaskStatus::Pending));
                assert_eq!(task_step.depends_on(), core::slice::from_ref(&t2));
                assert_eq!(task_step.git_branch(), Some(&branch));
                assert_eq!(task_step.working_dir(), Some(&dir));

                let join_step = super::super::CompiledStepSummary::PlanJoin {
                    transition_id: symbiote_petri::TransitionId::const_new::<3>(),
                    leaves: leaves.clone(),
                };
                assert_eq!(join_step.capability_id(), symbiote_plan::CAP_PLAN_JOIN);
                assert_eq!(join_step.kind(), PlanStepKind::PlanJoin);
                assert_eq!(join_step.task(), None);
                assert_eq!(join_step.joined_leaves(), Some(&leaves));
                assert_eq!(join_step.task_id(), None);
                assert_eq!(join_step.title(), None);
                assert_eq!(join_step.status(), None);
                assert_eq!(join_step.depends_on(), &[t1, t2]);
                assert_eq!(join_step.git_branch(), None);
                assert_eq!(join_step.working_dir(), None);
            }

            assert!(InDoubtJobList::default().is_empty());
            let in_doubt_entry = InDoubtJobSummary {
                job_id: symbiote_kernel::JobId::const_new::<1>(),
                scope_id: symbiote_kernel::ROOT_SCOPE_ID,
                transition_id: symbiote_petri::TransitionId::const_new::<1>(),
                task_id: symbiote_plan::TaskId::try_new("T-1".to_owned()).ok(),
            };
            let ok_list = InDoubtJobList::try_new(vec![in_doubt_entry.clone()]);
            assert_eq!(ok_list.as_ref().map(|l| l.as_slice().len()), Ok(1));
            assert!(
                InDoubtJobList::try_new(vec![
                    in_doubt_entry;
                    symbiote_event_log::DEFAULT_MAX_EVENTS + 1
                ])
                .is_err()
            );
        }
    }

    mod compiled_binding_for_job {
        use super::*;

        #[test]
        fn requires_root_scope_and_matching_capability() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("scope-binding").ok()?;
                let plan_path = tmp.write_plan("diamond.yaml", DIAMOND_PLAN_YAML)?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let root = symbiote_kernel::ROOT_SCOPE_ID;
                let child = symbiote_kernel::ScopeInstanceId::const_new::<2>();
                let t_fork = symbiote_petri::TransitionId::const_new::<1>();
                let t_left = symbiote_petri::TransitionId::const_new::<2>();
                let t_spliced = symbiote_petri::TransitionId::const_new::<99>();

                let fork_binding = compiled_binding_for_job(&compiled, root, t_fork, None)?;
                assert_eq!(fork_binding.kind(), PlanStepKind::PlanFork);
                assert_eq!(
                    compiled_binding_for_job(
                        &compiled,
                        root,
                        t_fork,
                        Some(fork_binding.capability_id()),
                    ),
                    Some(fork_binding)
                );
                assert_eq!(
                    compiled_binding_for_job(
                        &compiled,
                        root,
                        t_fork,
                        Some(symbiote_kernel::CapabilityId::const_new::<9001>()),
                    ),
                    None
                );

                let left_binding = compiled_binding_for_job(&compiled, root, t_left, None)?;
                assert_eq!(left_binding.kind(), PlanStepKind::Task);
                assert_eq!(
                    left_binding.task_id().map(symbiote_plan::TaskId::as_str),
                    Some("T-LEFT")
                );
                assert_eq!(
                    compiled_binding_for_job(
                        &compiled,
                        root,
                        t_left,
                        Some(left_binding.capability_id()),
                    ),
                    Some(left_binding)
                );

                // Spliced root transition absent from compiled workflow returns None.
                assert_eq!(compiled_binding_for_job(&compiled, root, t_spliced, None), None);

                // Child scopes never match root compiled bindings, even with identical IDs.
                assert_eq!(compiled_binding_for_job(&compiled, child, t_fork, None), None);
                assert_eq!(
                    compiled_binding_for_job(
                        &compiled,
                        child,
                        t_fork,
                        Some(fork_binding.capability_id()),
                    ),
                    None
                );
                assert_eq!(
                    compiled_binding_for_job(
                        &compiled,
                        child,
                        t_left,
                        Some(left_binding.capability_id()),
                    ),
                    None
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod format_fact_progress_ndjson {
        use super::*;

        #[test]
        fn attributes_root_job_created_and_omits_binding_for_child_scope() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("ndjson-scope").ok()?;
                let plan_path = tmp.write_plan("diamond.yaml", DIAMOND_PLAN_YAML)?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let e1 = symbiote_event_log::EventId::try_new(1, 1).ok()?;
                let tok = symbiote_kernel::KernelToken::new(
                    e1,
                    symbiote_context::ContextId::const_new::<1>(),
                    symbiote_petri::GuardTag::const_new::<1>(),
                );
                let mut log = symbiote_event_log::EventLog::new();
                let cases = [
                    (1u64, 1u64, 1u16, Value::String("plan_fork".to_owned()), Value::Null),
                    (
                        2u64,
                        1u64,
                        2u16,
                        Value::String("task".to_owned()),
                        Value::String("T-LEFT".to_owned()),
                    ),
                    (3u64, 2u64, 1u16, Value::Null, Value::Null),
                    (4u64, 3u64, 1u16, Value::Null, Value::Null),
                ];

                for (seq, scope_raw, tr_raw, expected_kind, expected_task) in cases {
                    let event_id = symbiote_event_log::EventId::try_new(1, seq).ok()?;
                    let fact = log
                        .restore_accepted(
                            event_id,
                            symbiote_kernel::Fact::JobCreated {
                                scope: symbiote_kernel::ScopeInstanceId::try_new(scope_raw).ok()?,
                                revision: symbiote_kernel::INITIAL_REVISION_ID,
                                job: symbiote_kernel::JobId::try_new(seq).ok()?,
                                transition: symbiote_petri::TransitionId::try_new(tr_raw).ok()?,
                                input_tokens: vec![(symbiote_petri::PortKind::Dependency, tok)],
                                causes: vec![],
                            },
                        )
                        .ok()?;
                    let parsed: Value =
                        serde_json::from_str(&format_fact_progress_ndjson(&fact, &compiled))
                            .ok()?;
                    assert_eq!(parsed["scope_id"], scope_raw);
                    assert_eq!(parsed["transition_id"], tr_raw);
                    assert_eq!(parsed.get("step_kind"), Some(&expected_kind));
                    assert_eq!(parsed.get("task_id"), Some(&expected_task));
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod format_fact_progress_ndjson_with_diagnostic {
        use symbiote_adapter_cli::{
            CliFailureClass, CliFailureDiagnostic, CliFailureSummary, ExitCode,
        };
        use symbiote_kernel::FailureKind;

        use super::*;

        #[test]
        fn formats_job_failed_with_defaults_and_structured_cli_diagnostics() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("ndjson-fail-diag").ok()?;
                let plan_path = tmp.write_plan("diamond.yaml", DIAMOND_PLAN_YAML)?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let mut log = symbiote_event_log::EventLog::new();

                // Every FailureKind emits fallback failure_class, diagnostic, and null exit_code.
                for (seq, reason, expected_diag) in [
                    (
                        1u64,
                        FailureKind::CapabilityError,
                        "target capability returned a runtime error",
                    ),
                    (2u64, FailureKind::ValidationRejected, "job rejected by validation rules"),
                    (3u64, FailureKind::TimedOut, "execution exceeded timeout bound"),
                    (4u64, FailureKind::Cancelled, "execution terminated due to cancellation"),
                ] {
                    let id = symbiote_event_log::EventId::try_new(1, seq).ok()?;
                    let accepted = log
                        .restore_accepted(
                            id,
                            symbiote_kernel::Fact::JobFailed {
                                job: symbiote_kernel::JobId::const_new::<1>(),
                                reason,
                                causes: vec![],
                            },
                        )
                        .ok()?;
                    let val: Value = serde_json::from_str(
                        &format_fact_progress_ndjson_with_diagnostic(&accepted, &compiled, None),
                    )
                    .ok()?;
                    assert_eq!(val["event"], "job_failed");
                    assert_eq!(val["reason"], reason.as_str());
                    assert_eq!(val["failure_class"], reason.as_str());
                    assert_eq!(val["diagnostic"], expected_diag);
                    assert_eq!(val["exit_code"], Value::Null);
                }

                // Attached ProcessExit diagnostic surfaces failure_class, summary, and exit_code.
                let e5 = symbiote_event_log::EventId::try_new(1, 5).ok()?;
                let failed = log
                    .restore_accepted(
                        e5,
                        symbiote_kernel::Fact::JobFailed {
                            job: symbiote_kernel::JobId::const_new::<9>(),
                            reason: FailureKind::CapabilityError,
                            causes: vec![],
                        },
                    )
                    .ok()?;
                let detail = CliFailureSummary::try_new("exit code 2: bad flag".to_owned()).ok()?;
                let exit_diag = CliFailureDiagnostic::try_new(
                    CliFailureClass::ProcessExit,
                    Some(ProcessExit::Exited(ExitCode::const_new::<2>())),
                    Some(detail),
                )
                .ok()?;
                let exit_val: Value =
                    serde_json::from_str(&format_fact_progress_ndjson_with_diagnostic(
                        &failed,
                        &compiled,
                        Some(&exit_diag),
                    ))
                    .ok()?;
                assert_eq!(exit_val["event"], "job_failed");
                assert_eq!(exit_val["job_id"], 9);
                assert_eq!(exit_val["reason"], "capability_error");
                assert_eq!(exit_val["failure_class"], "process_exit");
                assert_eq!(exit_val["diagnostic"], "exit code 2: bad flag");
                assert_eq!(exit_val["exit_code"], 2);

                // Signaled process exit emits null exit_code with signaled summary.
                let sig_diag = CliFailureDiagnostic::try_new(
                    CliFailureClass::ProcessExit,
                    Some(ProcessExit::Signaled),
                    None,
                )
                .ok()?;
                let sig_val: Value =
                    serde_json::from_str(&format_fact_progress_ndjson_with_diagnostic(
                        &failed,
                        &compiled,
                        Some(&sig_diag),
                    ))
                    .ok()?;
                assert_eq!(sig_val["failure_class"], "process_exit");
                assert_eq!(sig_val["exit_code"], Value::Null);
                assert_eq!(sig_val["diagnostic"], CliFailureClass::ProcessExit.default_summary());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod build_plan_router {
        use super::*;

        #[test]
        fn resolves_relative_git_worktree_path_against_plan_directory() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("rel-worktree").ok()?;
                let nested = tmp.path.join("a");
                let rel_wt = nested.join("wt-1");
                fs::create_dir_all(&rel_wt).ok()?;
                let plan_file = nested.join("plan.yaml");
                let yaml = "\
tasks:
- id: T-REL
  title: Relative worktree task
  status: pending
  git_worktree_path: wt-1
";
                fs::write(&plan_file, yaml).ok()?;
                let plan_path = PlanPath::try_new(plan_file.to_str()?.to_owned()).ok()?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;

                let (router, dry_steps) =
                    build_plan_router(&plan_path, &compiled, ExecutionMode::DryRun).ok()?;
                let canon_rel_wt = fs::canonicalize(&rel_wt).ok()?;
                assert_eq!(
                    dry_steps[0].working_dir().map(symbiote_adapter_cli::WorkingDir::as_str),
                    canon_rel_wt.to_str()
                );
                let root_key = symbiote_adapter_cli::TaskRouteKey::root(
                    dry_steps[0].transition_id(),
                    dry_steps[0].capability_id(),
                );
                let child_key = symbiote_adapter_cli::TaskRouteKey::new(
                    symbiote_kernel::ScopeInstanceId::const_new::<2>(),
                    dry_steps[0].transition_id(),
                    dry_steps[0].capability_id(),
                );
                let spliced_key = symbiote_adapter_cli::TaskRouteKey::root(
                    symbiote_petri::TransitionId::const_new::<99>(),
                    dry_steps[0].capability_id(),
                );
                assert!(router.get(root_key).is_some());
                assert_eq!(router.get(child_key), None);
                assert_eq!(router.get(spliced_key), None);

                let (_, exec_steps) =
                    build_plan_router(&plan_path, &compiled, ExecutionMode::Execute).ok()?;
                assert_eq!(
                    exec_steps[0].working_dir().map(symbiote_adapter_cli::WorkingDir::as_str),
                    canon_rel_wt.to_str()
                );

                // Bare filename without parent pins canonical current directory instead of `.`.
                let bare_plan = PlanPath::try_new("plan.yaml".to_owned()).ok()?;
                let (_, bare_steps) =
                    build_plan_router(&bare_plan, &compiled, ExecutionMode::DryRun).ok()?;
                let expected_bare = fs::canonicalize(".").ok()?.join("wt-1");
                assert_eq!(
                    bare_steps[0].working_dir().map(symbiote_adapter_cli::WorkingDir::as_str),
                    expected_bare.to_str()
                );

                // Missing plan parent succeeds in DryRun via absolute path and fails closed in Execute.
                let missing_plan = PlanPath::try_new(
                    tmp.path.join("no-such-parent/plan.yaml").to_str()?.to_owned(),
                )
                .ok()?;
                assert!(build_plan_router(&missing_plan, &compiled, ExecutionMode::DryRun).is_ok());
                assert!(matches!(
                    build_plan_router(&missing_plan, &compiled, ExecutionMode::Execute),
                    Err(AppError::InvalidConfig { field: "plan_path", .. })
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod execute_plan_with_spawner_and_clock {
        use super::*;

        #[test]
        fn manual_clock_expires_hanging_job_deterministically_without_real_sleep() {
            use symbiote_adapter_cli::{CliTimeoutSecs, StdProcessRunner};
            use symbiote_runtime::{ClockPort as _, ManualClock};
            use symbiote_sim::{SimChildScript, SimProcessControlPort};

            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("clock-timeout").ok()?;
                let plan_path = tmp.write_plan(
                    "plan.yaml",
                    "tasks:\n  - id: T-TIMEOUT\n    title: Timeout task\n    status: pending\n    depends_on: []\n",
                )?;
                let clock = Arc::new(ManualClock::at_epoch(
                    symbiote_runtime::MonotonicInstant::ZERO,
                    symbiote_kernel::EpochMillis::from_millis(1_700_000_000_000),
                ));
                let mut control = SimProcessControlPort::new();
                control.push_child(SimChildScript::running());
                let runner = StdProcessRunner::with_clock_control_and_timeout(
                    Arc::clone(&clock),
                    control,
                    CliTimeoutSecs::const_new::<2>(),
                );

                let mut opts = base_options(plan_path);
                opts.max_ticks = MaxTicks::const_new::<64>();
                opts.max_blocked_polls = MaxBlockedPolls::const_new::<32>();
                let sleep_clock = Arc::clone(&clock);
                let mut events = Vec::new();
                let res = execute_plan_with_spawner_and_clock(
                    &opts,
                    runner,
                    Arc::clone(&clock),
                    move |dur| {
                        let _ = sleep_clock.advance(dur);
                        let _ = sleep_clock.advance_millis(500);
                    },
                    |line| events.push(line.to_owned()),
                );
                assert!(matches!(res, Err(AppError::SessionHalted(HaltKind::Idle))));
                assert!(clock.now().as_millis() >= 2_000);
                assert!(events.iter().any(|line| line.contains("\"event\":\"job_failed\"")
                    && line.contains("\"reason\":\"timed_out\"")));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn manual_clock_enforces_durable_deadline_across_resume_without_real_sleep() {
            use symbiote_adapter_cli::{CliTimeoutSecs, StdProcessRunner};
            use symbiote_runtime::{ClockPort as _, ManualClock};
            use symbiote_sim::{SimChildScript, SimProcessControlPort};

            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("clock-resume").ok()?;
                let plan_path = tmp.write_plan(
                    "plan.yaml",
                    "tasks:\n  - id: T-A\n    title: Step A\n    status: pending\n    depends_on: []\n  - id: T-B\n    title: Step B\n    status: pending\n    depends_on: [T-A]\n",
                )?;
                let state_dir = tmp.state_dir("durable-deadline")?;

                // Phase 1: submit and complete T-A, then stop right after T-B submits at epoch T0.
                let epoch_t0 = symbiote_kernel::EpochMillis::from_millis(1_700_000_000_000);
                let clock1 = Arc::new(ManualClock::at_epoch(
                    symbiote_runtime::MonotonicInstant::ZERO,
                    epoch_t0,
                ));
                let mut control1 = SimProcessControlPort::new();
                let ok_a = json!({
                    "status": "SUCCESS",
                    "structured_output": { "outcome": 1, "context_delta": ["done-a"] }
                })
                .to_string()
                .into_bytes();
                control1.push_child(SimChildScript::completed(
                    ProcessExit::SUCCESS,
                    ok_a,
                    Vec::new(),
                ));
                control1.push_child(SimChildScript::running());
                let runner1 = StdProcessRunner::with_clock_control_and_timeout(
                    Arc::clone(&clock1),
                    control1,
                    CliTimeoutSecs::const_new::<10>(),
                );

                let mut fresh_opts = base_options(plan_path.clone());
                fresh_opts.capacity = Capacity::const_new::<1>();
                fresh_opts.state_dir = Some(state_dir.clone());
                fresh_opts.max_ticks = MaxTicks::const_new::<8>();
                fresh_opts.max_blocked_polls = MaxBlockedPolls::const_new::<2>();
                let res1 = execute_plan_with_spawner_and_clock(
                    &fresh_opts,
                    runner1,
                    Arc::clone(&clock1),
                    |_| {},
                    |_| {},
                );
                assert!(matches!(res1, Err(AppError::JobsInDoubt(_))));

                let events_raw =
                    fs::read_to_string(Path::new(state_dir.as_str()).join("event_log.jsonl"))
                        .ok()?;
                let expected_deadline = epoch_t0.as_millis() + 10_000;
                assert!(events_raw.contains(&format!("\"deadline_epoch_ms\":{expected_deadline}")));

                // Phase 2: resume with ManualClock advanced 12s past epoch_t0 (> 10s deadline).
                let clock2 = Arc::new(ManualClock::at_epoch(
                    symbiote_runtime::MonotonicInstant::ZERO,
                    symbiote_kernel::EpochMillis::from_millis(epoch_t0.as_millis() + 12_000),
                ));
                let mut resume_opts = base_options(plan_path);
                resume_opts.capacity = Capacity::const_new::<1>();
                resume_opts.state_dir = Some(state_dir);
                resume_opts.resume = ResumeMode::Resume;
                resume_opts.max_ticks = MaxTicks::const_new::<32>();
                let runner2 = StdProcessRunner::with_clock_control_and_timeout(
                    Arc::clone(&clock2),
                    SimProcessControlPort::new(),
                    CliTimeoutSecs::const_new::<10>(),
                );
                assert!(clock2.now_epoch_millis().as_millis() > expected_deadline);
                let res2 = execute_plan_with_spawner_and_clock(
                    &resume_opts,
                    runner2,
                    Arc::clone(&clock2),
                    |_| {},
                    |_| {},
                );
                assert!(matches!(res2, Err(AppError::JobsInDoubt(_))));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn executes_diamond_plan_with_true_parallelism_and_synthetic_fork() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("diamond").ok()?;
                let plan_path = tmp.write_plan("plan.yaml", DIAMOND_PLAN_YAML)?;
                let mut opts = base_options(plan_path);
                opts.execution_mode = ExecutionMode::DryRun;

                let dry_out = execute_plan_with_spawner(
                    &opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                )
                .ok()?;
                if let PlanExecutionOutput::DryRun(dry) = dry_out {
                    assert_eq!(dry.task_count.into_inner(), 3);
                    assert_eq!(dry.transition_count.into_inner(), 4);
                    assert_eq!(dry.has_plan_fork, SyntheticStepPresence::Present);
                    assert_eq!(dry.has_plan_join, SyntheticStepPresence::Absent);
                    assert_eq!(dry.steps.len(), 4);
                } else {
                    return None;
                }

                // Execute with a 2-thread barrier proving T-LEFT and T-RIGHT run concurrently.
                opts.execution_mode = ExecutionMode::Execute;
                opts.capacity = Capacity::const_new::<2>();
                let recorded = Arc::new(Mutex::new(Vec::new()));
                let runner = BarrierParallelRunner {
                    barrier: Arc::new(Barrier::new(2)),
                    recorded: Arc::clone(&recorded),
                };
                let mut progress_lines = Vec::new();
                let run_out = execute_plan_with_spawner(
                    &opts,
                    ThreadedProcessSpawner::new(runner),
                    std::thread::sleep,
                    |line| progress_lines.push(line.to_owned()),
                )
                .ok()?;

                let PlanExecutionOutput::Executed(summary) = run_out else {
                    return None;
                };
                assert_eq!(summary.task_count.into_inner(), 3);
                assert_eq!(summary.scope_rollup.len(), 1);
                assert!(summary.scope_rollup[0].output_state.is_returned());
                assert!(summary.scope_rollup[0].drain_state.is_drained());
                assert!(summary.final_context.items().iter().any(|s| s == "left-done"));
                assert!(summary.final_context.items().iter().any(|s| s == "right-done"));
                assert!(summary.final_context.items().iter().any(|s| s == "join-done"));

                // Synthetic PlanFork never spawns a subprocess: only 3 CLI commands ran.
                let specs = recorded.lock().ok()?;
                assert_eq!(specs.len(), 3);
                for spec in specs.iter() {
                    let payload =
                        format!("{}\n{}", spec.args.as_slice().join(" "), spec.stdin.as_str());
                    assert!(!payload.contains("remediation"));
                    assert!(!payload.contains("fan-out-implement"));
                }
                drop(specs);
                assert!(progress_lines.iter().all(|l| serde_json::from_str::<Value>(l).is_ok()));
                assert!(progress_lines.iter().any(|l| l.contains("\"event\":\"session_started\"")));
                assert!(progress_lines.iter().any(|l| l.contains("\"event\":\"job_created\"")));
                assert!(progress_lines.iter().any(|l| l.contains("\"event\":\"completed\"")));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn persists_state_dir_and_resumes_after_tick_budget_interruption() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("resume").ok()?;
                let seq_yaml = "\
tasks:
- id: T-ONE
  title: First sequential task
  status: pending
- id: T-TWO
  title: Second sequential task
  status: pending
  depends_on:
  - T-ONE
";
                let plan_path = tmp.write_plan("seq.yaml", seq_yaml)?;
                let state_dir = tmp.state_dir("state")?;

                // First run stops after T-ONE finishes (5 ticks: CreateJob, SubmitJob, MarkRunning,
                // JobSucceeded, then CreateJob for T-TWO) using max_ticks = 5.
                let mut first_opts = base_options(plan_path.clone());
                first_opts.state_dir = Some(state_dir.clone());
                first_opts.max_ticks = MaxTicks::const_new::<5>();
                let mut runner1 = FakeProcessRunner::new();
                runner1.push_stdout(agy_ok("one-complete"));
                let first_res = execute_plan_with_spawner(
                    &first_opts,
                    ThreadedProcessSpawner::new(runner1),
                    std::thread::sleep,
                    |_| {},
                );
                assert_eq!(
                    first_res,
                    Err(AppError::TickBudgetExceeded {
                        limit: MaxTicks::const_new::<5>(),
                        resumability: BudgetStopResumability::Resumable,
                    })
                );
                assert_eq!(first_res.err().map(|e| e.exit_code()), Some(EXIT_CODE_RESUMABLE_STOP));

                // Starting fresh again on the non-empty state_dir fails closed.
                assert!(matches!(
                    execute_plan_with_spawner(
                        &first_opts,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "state_dir", .. })
                ));

                // Resume completes T-TWO without re-running T-ONE (only 1 scripted output!).
                let mut resume_opts = base_options(plan_path);
                resume_opts.state_dir = Some(state_dir);
                resume_opts.resume = ResumeMode::Resume;
                resume_opts.max_ticks = MaxTicks::const_new::<32>();
                let mut runner2 = FakeProcessRunner::new();
                runner2.push_stdout(agy_ok("two-complete"));
                let mut resume_events = Vec::new();
                let second_res = execute_plan_with_spawner(
                    &resume_opts,
                    ThreadedProcessSpawner::new(runner2),
                    std::thread::sleep,
                    |line| resume_events.push(line.to_owned()),
                )
                .ok()?;
                let PlanExecutionOutput::Executed(summary) = second_res else {
                    return None;
                };
                assert_eq!(summary.resume, ResumeMode::Resume);
                assert!(summary.final_context.items().iter().any(|s| s == "one-complete"));
                assert!(summary.final_context.items().iter().any(|s| s == "two-complete"));
                assert!(
                    resume_events.iter().any(|l| l.contains("\"event\":\"session_recovered\""))
                );

                // Resuming an already-completed state_dir succeeds with 0 progress ticks!
                let already_done = execute_plan_with_spawner(
                    &resume_opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                )
                .ok()?;
                let PlanExecutionOutput::Executed(done_summary) = already_done else {
                    return None;
                };
                assert_eq!(done_summary.ticks.into_inner(), 0);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn resume_fails_closed_when_plan_bindings_or_workflow_drifted() {
            const ORIG: &str = "tasks:\n- id: T-ONE\n  title: First\n  description: Desc 1\n  status: pending\n- id: T-TWO\n  title: Second\n  description: Desc 2\n  status: pending\n  depends_on:\n  - T-ONE\n";
            const REPLACED: &str = "tasks:\n- id: T-ONE\n  title: First\n  description: Desc 1\n  status: pending\n- id: T-REPLACED\n  title: Replaced\n  description: Different\n  status: pending\n  depends_on:\n  - T-ONE\n";
            const EXPANDED: &str = "tasks:\n- id: T-ONE\n  title: First\n  description: Desc 1\n  status: pending\n- id: T-TWO\n  title: Second\n  description: Desc 2\n  status: pending\n  depends_on:\n  - T-ONE\n- id: T-THREE\n  title: Third\n  status: pending\n  depends_on:\n  - T-TWO\n";

            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("resume-drift").ok()?;
                let plan_path = tmp.write_plan("seq.yaml", ORIG)?;
                let state_dir = tmp.state_dir("state")?;
                let mut first_opts = base_options(plan_path);
                first_opts.state_dir = Some(state_dir.clone());
                first_opts.max_ticks = MaxTicks::const_new::<5>();
                let mut runner1 = FakeProcessRunner::new();
                runner1.push_stdout(agy_ok("one-complete"));
                assert_eq!(
                    execute_plan_with_spawner(
                        &first_opts,
                        ThreadedProcessSpawner::new(runner1),
                        std::thread::sleep,
                        |_| {},
                    ),
                    Err(AppError::TickBudgetExceeded {
                        limit: MaxTicks::const_new::<5>(),
                        resumability: BudgetStopResumability::Resumable,
                    })
                );

                // 1. Replacing T-TWO at the same positional CapabilityId fails closed on bindings.
                let mut resume_opts = base_options(tmp.write_plan("seq.yaml", REPLACED)?);
                resume_opts.state_dir = Some(state_dir.clone());
                resume_opts.resume = ResumeMode::Resume;
                resume_opts.max_ticks = MaxTicks::const_new::<32>();
                let replaced_res =
                    execute_plan_with_spawner(&resume_opts, HangingSpawner, |_| {}, |_| {});
                assert!(matches!(
                    &replaced_res,
                    Err(AppError::InvalidConfig { field: "plan_path", detail })
                        if detail.contains("plan_bindings.json")
                ));

                // 2. Adding T-THREE changes WorkflowNet topology and fails closed on workflow check.
                resume_opts.plan_path = tmp.write_plan("seq.yaml", EXPANDED)?;
                let topo_res =
                    execute_plan_with_spawner(&resume_opts, HangingSpawner, |_| {}, |_| {});
                assert!(matches!(
                    &topo_res,
                    Err(AppError::InvalidConfig { field: "plan_path", detail })
                        if detail.contains("SessionStarted workflow")
                ));

                // 3. Unknown field or missing plan_bindings.json fails closed.
                resume_opts.plan_path = tmp.write_plan("seq.yaml", ORIG)?;
                let bindings_file = PathBuf::from(state_dir.as_str()).join("plan_bindings.json");
                let backup = fs::read(&bindings_file).ok()?;
                fs::write(
                    &bindings_file,
                    br#"{"filter":"runnable","bindings":[],"unexpected":true}"#,
                )
                .ok()?;
                assert!(matches!(
                    execute_plan_with_spawner(&resume_opts, HangingSpawner, |_| {}, |_| {}),
                    Err(AppError::InvalidConfig { field: "state_dir", .. })
                ));
                fs::remove_file(&bindings_file).ok()?;
                assert!(matches!(
                    execute_plan_with_spawner(&resume_opts, HangingSpawner, |_| {}, |_| {}),
                    Err(AppError::InvalidConfig { field: "state_dir", .. })
                ));

                // 4. Restoring original plan_bindings.json lets --resume complete cleanly.
                fs::write(&bindings_file, backup).ok()?;
                let mut runner2 = FakeProcessRunner::new();
                runner2.push_stdout(agy_ok("two-complete"));
                assert!(
                    execute_plan_with_spawner(
                        &resume_opts,
                        ThreadedProcessSpawner::new(runner2),
                        std::thread::sleep,
                        |_| {},
                    )
                    .is_ok()
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn fails_closed_on_missing_worktree_blocked_budget_and_invalid_resume() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("errors").ok()?;
                let wt_dir = tmp.path.join("existing-wt");
                fs::create_dir_all(&wt_dir).ok()?;
                let good_yaml = format!(
                    "tasks:\n- id: T-WT\n  title: Worktree task\n  status: pending\n  git_worktree_path: {}\n",
                    wt_dir.display()
                );
                let good_path = tmp.write_plan("good.yaml", &good_yaml)?;
                let compiled = load_and_compile_plan(&good_path, PlanFilterMode::Runnable).ok()?;
                let (_, steps) =
                    build_plan_router(&good_path, &compiled, ExecutionMode::Execute).ok()?;
                let canon_wt_dir = fs::canonicalize(&wt_dir).ok()?;
                assert_eq!(
                    steps[0].working_dir().map(symbiote_adapter_cli::WorkingDir::as_str),
                    canon_wt_dir.to_str()
                );

                let missing_wt = tmp.path.join("does-not-exist-wt");
                let bad_wt_yaml = format!(
                    "tasks:\n- id: T-BAD\n  title: Missing worktree\n  status: pending\n  git_worktree_path: {}\n",
                    missing_wt.display()
                );
                let bad_path = tmp.write_plan("bad-wt.yaml", &bad_wt_yaml)?;
                // DryRun allows non-existing worktree path syntax validation, while Execute fails closed.
                let bad_compiled =
                    load_and_compile_plan(&bad_path, PlanFilterMode::Runnable).ok()?;
                assert!(build_plan_router(&bad_path, &bad_compiled, ExecutionMode::DryRun).is_ok());
                assert!(matches!(
                    build_plan_router(&bad_path, &bad_compiled, ExecutionMode::Execute),
                    Err(AppError::InvalidConfig { field: "git_worktree_path", .. })
                ));

                // Hanging worker hits BlockedPollBudgetExceeded without consuming max_ticks.
                let mut hang_opts = base_options(good_path.clone());
                hang_opts.max_blocked_polls = MaxBlockedPolls::const_new::<3>();
                let mut sleep_calls = 0usize;
                let hang_res = execute_plan_with_spawner(
                    &hang_opts,
                    HangingSpawner,
                    |_| sleep_calls += 1,
                    |_| {},
                );
                assert_eq!(
                    hang_res,
                    Err(AppError::BlockedPollBudgetExceeded {
                        limit: MaxBlockedPolls::const_new::<3>(),
                        resumability: BudgetStopResumability::Transient,
                    })
                );
                assert_eq!(hang_res.err().map(|e| e.exit_code()), Some(EXIT_CODE_FAILURE));
                assert_eq!(sleep_calls, 2);

                // Resume without state_dir, missing state_dir, or empty state_dir fails closed.
                let mut no_dir = base_options(good_path.clone());
                no_dir.resume = ResumeMode::Resume;
                assert!(matches!(
                    execute_plan_with_spawner(&no_dir, HangingSpawner, |_| {}, |_| {}),
                    Err(AppError::MissingConfig(_))
                ));

                let mut missing_dir = base_options(good_path.clone());
                missing_dir.resume = ResumeMode::Resume;
                missing_dir.state_dir = tmp.state_dir("nonexistent-state");
                assert!(matches!(
                    execute_plan_with_spawner(&missing_dir, HangingSpawner, |_| {}, |_| {}),
                    Err(AppError::InvalidConfig { field: "state_dir", .. })
                ));

                let empty_state = tmp.path.join("empty-state");
                fs::create_dir_all(&empty_state).ok()?;
                let mut empty_dir_opts = base_options(good_path);
                empty_dir_opts.resume = ResumeMode::Resume;
                empty_dir_opts.state_dir =
                    StateDirPath::try_new(empty_state.to_str()?.to_owned()).ok();
                assert!(matches!(
                    execute_plan_with_spawner(&empty_dir_opts, HangingSpawner, |_| {}, |_| {}),
                    Err(AppError::InvalidConfig { field: "state_dir", .. })
                ));

                // Missing plan file fails closed with AppError::Io.
                let missing_plan =
                    PlanPath::from_str(tmp.path.join("no-such-plan.yaml").to_str()?).ok()?;
                assert!(matches!(
                    load_and_compile_plan(&missing_plan, PlanFilterMode::Runnable),
                    Err(AppError::Io { operation: "open plan file", .. })
                ));

                // Failed worker halts cleanly with HaltKind::Idle.
                let mut fail_opts = base_options(tmp.write_plan(
                    "fail.yaml",
                    "tasks:\n- id: T-F\n  title: Fail task\n  status: pending\n",
                )?);
                let mut fail_runner = FakeProcessRunner::new();
                fail_runner.push_error(ProcessError::NoScriptedResponse);
                let mut halt_lines = Vec::new();
                let fail_res = execute_plan_with_spawner(
                    &fail_opts,
                    ThreadedProcessSpawner::new(fail_runner),
                    std::thread::sleep,
                    |line| halt_lines.push(line.to_owned()),
                );
                assert_eq!(fail_res, Err(AppError::SessionHalted(HaltKind::Idle)));
                assert!(halt_lines.iter().any(|l| l.contains("\"event\":\"halted\"")));
                fail_opts.provider = CliProviderChoice::Codex;
                assert_eq!(fail_opts.provider, CliProviderChoice::Codex);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reports_terminal_idle_and_stuck_consistently_on_exact_last_tick() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("exact-last-tick").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-SINGLE\n  title: Single task\n  status: pending\n",
                )?;

                // A single-task failure takes 4 progress ticks (Create, Submit, Running, Failed).
                // Both max_ticks = 4 (exact last tick) and max_ticks = 5 must report HaltKind::Idle.
                for limit in [MaxTicks::const_new::<4>(), MaxTicks::const_new::<5>()] {
                    let mut opts = base_options(plan_path.clone());
                    opts.max_ticks = limit;
                    let mut runner = FakeProcessRunner::new();
                    runner.push_error(ProcessError::NoScriptedResponse);
                    let mut events = Vec::new();
                    let res = execute_plan_with_spawner(
                        &opts,
                        ThreadedProcessSpawner::new(runner),
                        std::thread::sleep,
                        |line| events.push(line.to_owned()),
                    );
                    assert_eq!(res, Err(AppError::SessionHalted(HaltKind::Idle)));
                    assert!(
                        events.iter().any(|l| l.contains("\"halt_kind\":\"idle\"")),
                        "expected idle halt event for limit={limit:?}, got {events:?}"
                    );
                }

                // Inline splice whose entry requires GuardTag(2) while outcome is GuardTag(1)
                // leaves an unmatched guarded token (Stuck) after 5 progress ticks
                // (Create, Submit, Running, Succeeded, SpliceAdmitted).
                let guarded_inline = json!({
                    "status": "SUCCESS",
                    "structured_output": {
                        "outcome": 1,
                        "context_delta": ["spliced"],
                        "expansion": {
                            "InlineWorkflow": {
                                "net": {
                                    "places": [10, 11],
                                    "transitions": [{
                                        "id": 10,
                                        "inputs": [{ "place": 10, "kind": "dependency", "guard": 2 }],
                                        "outputs": [11],
                                        "body": { "Atomic": 99 }
                                    }]
                                },
                                "entry": 10,
                                "exit": 11,
                                "terminals": []
                            }
                        }
                    }
                })
                .to_string();
                for limit in [MaxTicks::const_new::<5>(), MaxTicks::const_new::<6>()] {
                    let mut opts = base_options(plan_path.clone());
                    opts.max_ticks = limit;
                    let mut runner = FakeProcessRunner::new();
                    runner.push_stdout(guarded_inline.clone());
                    let mut events = Vec::new();
                    let res = execute_plan_with_spawner(
                        &opts,
                        ThreadedProcessSpawner::new(runner),
                        std::thread::sleep,
                        |line| events.push(line.to_owned()),
                    );
                    assert_eq!(res, Err(AppError::SessionHalted(HaltKind::Stuck)));
                    assert!(
                        events.iter().any(|l| l.contains("\"halt_kind\":\"stuck\"")),
                        "expected stuck halt event for limit={limit:?}, got {events:?}"
                    );
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn finalizes_summary_when_total_blocked_polls_exceeds_one_million() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("wide-blocked-polls").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-WAIT\n  title: Waited task\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let (router, _) =
                    build_plan_router(&plan_path, &compiled, ExecutionMode::Execute).ok()?;
                let opts = base_options(plan_path);
                let cfg = crate::session::build_cli_provider_config(
                    opts.provider.to_cli_provider_kind(),
                    None,
                    symbiote_adapter_cli::CliExecutionMode::ReadOnly,
                );
                let worker = symbiote_adapter_cli::ConcurrentCliWorkerPort::with_clock(
                    cfg,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    symbiote_runtime::ManualClock::new(),
                    Vec::new(),
                )
                .with_task_router(router);
                let mut coord = symbiote_runtime::Coordinator::with_context_sink(
                    symbiote_runtime::InMemoryEventLogStore::new(),
                    symbiote_atlas::InMemoryPatternCatalog::new(),
                    worker,
                    symbiote_runtime::DeterministicEnv::new(),
                    symbiote_scheduler::SchedulerPolicy::new(
                        opts.capacity,
                        symbiote_scheduler::CausalFifoRanker,
                    ),
                    symbiote_context::ContextStore::new(),
                    symbiote_runtime::NoopContextSink,
                );
                drop(
                    coord
                        .start_session(
                            symbiote_kernel::SessionId::const_new::<1>(),
                            compiled.workflow().clone(),
                            symbiote_context::Context::empty(),
                            symbiote_petri::GuardTag::const_new::<1>(),
                        )
                        .ok()?,
                );
                let params = PlanLoopParams {
                    options: &opts,
                    compiled: &compiled,
                    max_ticks: opts.max_ticks,
                    poll_ms: opts.poll_ms,
                    max_blocked_polls: opts.max_blocked_polls,
                };
                let mut events = Vec::new();
                let summary =
                    finalize_plan_summary(&params, &coord, 8, 1_000_002, &[], &mut |line| {
                        events.push(line.to_owned());
                    })
                    .ok()?;
                assert_eq!(summary.blocked_polls.into_inner(), 1_000_002);
                assert!(events.iter().any(|l| l.contains("\"blocked_polls\":1000002")));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        fn sample_all_facts(
            wf: &symbiote_petri::WorkflowNet<
                symbiote_kernel::CapabilityId,
                symbiote_petri::GuardTag,
            >,
            e1: symbiote_event_log::EventId,
            e2: symbiote_event_log::EventId,
        ) -> Vec<symbiote_kernel::Fact> {
            use symbiote_kernel::Fact;

            let ctx1 = symbiote_context::ContextId::const_new::<1>();
            let g1 = symbiote_petri::GuardTag::const_new::<1>();
            let tok = symbiote_kernel::KernelToken::new(e1, ctx1, g1);
            let t1 = symbiote_petri::TransitionId::const_new::<1>();
            let j1 = symbiote_kernel::JobId::const_new::<1>();
            let j2 = symbiote_kernel::JobId::const_new::<2>();
            let root = symbiote_kernel::ROOT_SCOPE_ID;
            let rev1 = symbiote_kernel::INITIAL_REVISION_ID;
            let child = symbiote_kernel::ScopeInstanceId::const_new::<2>();
            vec![
                Fact::SessionStarted {
                    session: symbiote_kernel::SessionId::const_new::<1>(),
                    workflow: wf.clone(),
                    initial_context_id: ctx1,
                    entry_outcome: g1,
                    run_salt: None,
                    causes: vec![],
                },
                Fact::JobCreated {
                    scope: root,
                    revision: rev1,
                    job: j1,
                    transition: t1,
                    input_tokens: vec![(symbiote_petri::PortKind::Dependency, tok)],
                    causes: vec![e1],
                },
                Fact::JobSubmitted { job: j1, deadline_epoch_ms: None, causes: vec![e1] },
                Fact::JobRunning { job: j1, causes: vec![e1] },
                Fact::JobInDoubt { job: j1, causes: vec![e1] },
                Fact::JobSucceeded {
                    job: j1,
                    outcome: g1,
                    output_context_id: ctx1,
                    proposed_expansion: None,
                    causes: vec![e1],
                },
                Fact::JobFailed {
                    job: j1,
                    reason: symbiote_kernel::FailureKind::TimedOut,
                    causes: vec![e1],
                },
                Fact::JobCancelled { job: j1, causes: vec![e1] },
                Fact::JobRetried {
                    superseded: j1,
                    replacement: j2,
                    evidence_event: e2,
                    causes: vec![e1],
                },
                Fact::CancelRequested { job: j1, causes: vec![e1] },
                Fact::CancelAcknowledged { job: j1, causes: vec![e1] },
                Fact::RetryEvidenceRecorded {
                    job: j1,
                    evidence: symbiote_kernel::RetrySafetyEvidence::typed_semantics(
                        symbiote_kernel::RetryWitnessId::const_new::<1>(),
                    ),
                    causes: vec![e1],
                },
                Fact::LateNotificationRecorded {
                    job: j1,
                    detail: "late".to_owned(),
                    causes: vec![e1],
                },
                Fact::SpliceAdmitted {
                    scope: root,
                    source_result_event: e2,
                    new_revision: symbiote_kernel::RevisionId::const_new::<2>(),
                    causes: vec![e1],
                },
                Fact::SpliceRejected {
                    scope: root,
                    source_result_event: e2,
                    reason: symbiote_kernel::SpliceRejectionReason::PlaceLimitExceeded,
                    causes: vec![e1],
                },
                Fact::CompositeEntered {
                    parent_scope: root,
                    child_scope: child,
                    parent_revision: rev1,
                    transition: t1,
                    consumed_tokens: vec![tok],
                    entry_context_id: ctx1,
                    entry_outcome: g1,
                    causes: vec![e1],
                },
                Fact::CompositeEntryRejected {
                    parent_scope: root,
                    parent_revision: rev1,
                    transition: t1,
                    consumed_tokens: vec![tok],
                    reason: symbiote_kernel::CompositeEntryRejectionReason::ContextLimitExceeded,
                    causes: vec![e1],
                },
                Fact::CompositeExited {
                    parent_scope: root,
                    child_scope: child,
                    exit_token: tok,
                    causes: vec![e1],
                },
            ]
        }

        #[test]
        fn formats_all_fact_variants_as_valid_ndjson() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("ndjson").ok()?;
                let plan_path = tmp.write_plan("diamond.yaml", DIAMOND_PLAN_YAML)?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let e1 = symbiote_event_log::EventId::try_new(1, 1).ok()?;
                let e2 = symbiote_event_log::EventId::try_new(1, 2).ok()?;
                let mut log = symbiote_event_log::EventLog::new();
                for (idx, fact) in
                    sample_all_facts(compiled.workflow(), e1, e2).into_iter().enumerate()
                {
                    let seq = u64::try_from(idx + 1).ok()?;
                    let id = symbiote_event_log::EventId::try_new(1, seq).ok()?;
                    let accepted = log.restore_accepted(id, fact).ok()?;
                    let line = format_fact_progress_ndjson(&accepted, &compiled);
                    assert!(!line.contains('\n'));
                    let parsed = serde_json::from_str::<Value>(&line).ok()?;
                    assert!(parsed["event"].is_string());
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn forwards_worker_mode_to_agy_codex_and_enforces_resume_consistency() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("worker-mode").ok()?;
                let plan_path = tmp.write_plan(
                    "two.yaml",
                    "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n  depends_on:\n  - T-A\n",
                )?;

                // Dry-run reflects configured worker_mode.
                let mut dry_opts = base_options(plan_path.clone());
                dry_opts.execution_mode = ExecutionMode::DryRun;
                dry_opts.worker_mode = CliExecutionMode::WorkspaceWrite;
                let dry_out = execute_plan_with_spawner(
                    &dry_opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                )
                .ok()?;
                assert!(matches!(
                    dry_out,
                    PlanExecutionOutput::DryRun(dry)
                        if dry.worker_mode == CliExecutionMode::WorkspaceWrite
                ));

                // Workspace-write execution forwards `--mode auto` for agy and persists worker_mode.
                let state_dir = tmp.state_dir("state-agy")?;
                let mut agy_fake = FakeProcessRunner::new();
                agy_fake.push_stdout(agy_ok("a-done"));
                let agy_shared = symbiote_adapter_cli::SharedProcessRunner::new(agy_fake);
                let mut part1 = base_options(plan_path.clone());
                part1.state_dir = Some(state_dir.clone());
                part1.worker_mode = CliExecutionMode::WorkspaceWrite;
                part1.max_ticks = MaxTicks::const_new::<4>();
                let interrupted = execute_plan_with_spawner(
                    &part1,
                    ThreadedProcessSpawner::new(agy_shared.clone()),
                    std::thread::sleep,
                    |_| {},
                );
                assert_eq!(
                    interrupted,
                    Err(AppError::TickBudgetExceeded {
                        limit: MaxTicks::const_new::<4>(),
                        resumability: BudgetStopResumability::Resumable,
                    })
                );
                let agy_recorded = agy_shared.inspect(|r| r.recorded().to_vec()).ok()?;
                assert_eq!(agy_recorded.len(), 1);
                assert_eq!(
                    &agy_recorded[0].args.as_slice()[..5],
                    &["--sandbox", "--output-format", "json", "--mode", "auto"]
                );

                let persisted_raw =
                    fs::read_to_string(tmp.path.join("state-agy/plan_bindings.json")).ok()?;
                let persisted_json = serde_json::from_str::<Value>(&persisted_raw).ok()?;
                assert_eq!(persisted_json["worker_mode"], "workspace-write");

                // Resuming with mismatched worker_mode fails closed with field == "worker_mode".
                let mut mismatched_resume = part1.clone();
                mismatched_resume.resume = ResumeMode::Resume;
                mismatched_resume.worker_mode = CliExecutionMode::ReadOnly;
                mismatched_resume.max_ticks = MaxTicks::const_new::<32>();
                assert!(matches!(
                    execute_plan_with_spawner(
                        &mismatched_resume,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "worker_mode", .. })
                ));

                // Resuming with matching workspace-write completes T-B.
                let mut resume_fake = FakeProcessRunner::new();
                resume_fake.push_stdout(agy_ok("b-done"));
                let resume_shared = symbiote_adapter_cli::SharedProcessRunner::new(resume_fake);
                let mut matched_resume = part1;
                matched_resume.resume = ResumeMode::Resume;
                matched_resume.max_ticks = MaxTicks::const_new::<32>();
                let resumed = execute_plan_with_spawner(
                    &matched_resume,
                    ThreadedProcessSpawner::new(resume_shared.clone()),
                    std::thread::sleep,
                    |_| {},
                )
                .ok()?;
                assert!(matches!(
                    resumed,
                    PlanExecutionOutput::Executed(summary)
                        if summary.worker_mode == CliExecutionMode::WorkspaceWrite
                ));
                let resume_recorded = resume_shared.inspect(|r| r.recorded().to_vec()).ok()?;
                assert_eq!(resume_recorded.len(), 1);
                assert_eq!(
                    &resume_recorded[0].args.as_slice()[..5],
                    &["--sandbox", "--output-format", "json", "--mode", "auto"]
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn forwards_worker_mode_workspace_write_to_codex() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("worker-mode-codex").ok()?;
                let plan_path = tmp.write_plan(
                    "two.yaml",
                    "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n  depends_on:\n  - T-A\n",
                )?;
                let mut codex_fake = FakeProcessRunner::new();
                for delta in ["ca", "cb"] {
                    codex_fake.push_stdout(
                        json!({
                            "type": "item.completed",
                            "item": {
                                "type": "agent_message",
                                "text": json!({ "outcome": 1, "context_delta": [delta] }).to_string()
                            }
                        })
                        .to_string(),
                    );
                }
                let codex_shared = symbiote_adapter_cli::SharedProcessRunner::new(codex_fake);
                let mut codex_opts = base_options(plan_path);
                codex_opts.provider = CliProviderChoice::Codex;
                codex_opts.worker_mode = CliExecutionMode::WorkspaceWrite;
                let codex_out = execute_plan_with_spawner(
                    &codex_opts,
                    ThreadedProcessSpawner::new(codex_shared.clone()),
                    std::thread::sleep,
                    |_| {},
                )
                .ok()?;
                assert!(matches!(
                    codex_out,
                    PlanExecutionOutput::Executed(summary)
                        if summary.worker_mode == CliExecutionMode::WorkspaceWrite
                ));
                let codex_recorded = codex_shared.inspect(|r| r.recorded().to_vec()).ok()?;
                assert_eq!(codex_recorded.len(), 2);
                for spec in codex_recorded {
                    assert_eq!(
                        &spec.args.as_slice()[..7],
                        &[
                            "exec",
                            "--json",
                            "--ephemeral",
                            "--sandbox",
                            "workspace-write",
                            "--color",
                            "never",
                        ]
                    );
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn pre_dispatch_context_overflow_emits_neutral_validation_fallback_diagnostic() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("ctx-overflow-diag").ok()?;
                let plan_path = tmp.write_plan("diamond.yaml", DIAMOND_PLAN_YAML)?;
                let mut opts = base_options(plan_path);
                opts.capacity = Capacity::const_new::<1>();

                let big_a: Vec<String> = (0..140).map(|i| format!("a-{i}")).collect();
                let big_b: Vec<String> = (0..140).map(|i| format!("b-{i}")).collect();
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(
                    json!({
                        "status": "SUCCESS",
                        "structured_output": { "outcome": 1, "context_delta": big_a }
                    })
                    .to_string(),
                );
                runner.push_stdout(
                    json!({
                        "status": "SUCCESS",
                        "structured_output": { "outcome": 1, "context_delta": big_b }
                    })
                    .to_string(),
                );

                let mut events = Vec::new();
                let res = execute_plan_with_spawner(
                    &opts,
                    ThreadedProcessSpawner::new(runner),
                    std::thread::sleep,
                    |line| {
                        if let Ok(val) = serde_json::from_str::<Value>(line) {
                            events.push(val);
                        }
                    },
                );
                assert_eq!(res, Err(AppError::SessionHalted(HaltKind::Idle)));
                let failed = events.iter().find(|ev| ev["event"] == "job_failed")?;
                assert_eq!(failed["reason"], "validation_rejected");
                assert_eq!(failed["failure_class"], "validation_rejected");
                assert_eq!(failed["diagnostic"], "job rejected by validation rules");
                assert_eq!(failed["exit_code"], Value::Null);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn legacy_plan_bindings_without_worker_mode_defaults_to_read_only() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("legacy-bindings").ok()?;
                let plan_path = tmp.write_plan(
                    "two.yaml",
                    "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n  depends_on:\n  - T-A\n",
                )?;
                let state_dir = tmp.state_dir("state")?;
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout(agy_ok("a-done"));
                let mut part1 = base_options(plan_path);
                part1.state_dir = Some(state_dir);
                part1.max_ticks = MaxTicks::const_new::<4>();
                assert_eq!(
                    execute_plan_with_spawner(
                        &part1,
                        ThreadedProcessSpawner::new(fake),
                        std::thread::sleep,
                        |_| {},
                    ),
                    Err(AppError::TickBudgetExceeded {
                        limit: MaxTicks::const_new::<4>(),
                        resumability: BudgetStopResumability::Resumable,
                    })
                );

                // Strip `worker_mode` from plan_bindings.json to simulate pre-worker-mode state.
                let bindings_path = tmp.path.join("state/plan_bindings.json");
                let mut raw_val =
                    serde_json::from_str::<Value>(&fs::read_to_string(&bindings_path).ok()?)
                        .ok()?;
                if let Some(obj) = raw_val.as_object_mut() {
                    drop(obj.remove("worker_mode"));
                }
                fs::write(&bindings_path, serde_json::to_vec(&raw_val).ok()?).ok()?;

                // Resuming with workspace-write fails closed against legacy read-only state.
                let mut bad_resume = part1.clone();
                bad_resume.resume = ResumeMode::Resume;
                bad_resume.worker_mode = CliExecutionMode::WorkspaceWrite;
                bad_resume.max_ticks = MaxTicks::const_new::<32>();
                assert!(matches!(
                    execute_plan_with_spawner(
                        &bad_resume,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "worker_mode", .. })
                ));

                // Resuming with read-only succeeds cleanly.
                let mut resume_fake = FakeProcessRunner::new();
                resume_fake.push_stdout(agy_ok("b-done"));
                let mut ok_resume = part1;
                ok_resume.resume = ResumeMode::Resume;
                ok_resume.max_ticks = MaxTicks::const_new::<32>();
                assert!(
                    execute_plan_with_spawner(
                        &ok_resume,
                        ThreadedProcessSpawner::new(resume_fake),
                        std::thread::sleep,
                        |_| {},
                    )
                    .is_ok()
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn persisted_plan_bindings_rejects_null_and_unknown_catalog_while_defaulting_omission() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("catalog-bindings-validation").ok()?;
                let plan_path = tmp.write_plan(
                    "two.yaml",
                    "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n  depends_on:\n  - T-A\n",
                )?;
                let state_dir = tmp.state_dir("state")?;
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout(agy_ok("a-done"));
                let mut part1 = base_options(plan_path);
                part1.catalog = CatalogMode::Starter;
                part1.state_dir = Some(state_dir);
                part1.max_ticks = MaxTicks::const_new::<4>();
                assert_eq!(
                    execute_plan_with_spawner(
                        &part1,
                        ThreadedProcessSpawner::new(fake),
                        std::thread::sleep,
                        |_| {},
                    ),
                    Err(AppError::TickBudgetExceeded {
                        limit: MaxTicks::const_new::<4>(),
                        resumability: BudgetStopResumability::Resumable,
                    })
                );

                let bindings_path = tmp.path.join("state/plan_bindings.json");
                let original_bytes = fs::read(&bindings_path).ok()?;
                let original_val = serde_json::from_slice::<Value>(&original_bytes).ok()?;

                let mut resume_none = part1.clone();
                resume_none.catalog = CatalogMode::None;
                resume_none.resume = ResumeMode::Resume;
                resume_none.max_ticks = MaxTicks::const_new::<32>();

                // 1. Mismatching persisted "starter" vs resumed "none" fails with field="catalog".
                assert!(matches!(
                    execute_plan_with_spawner(
                        &resume_none,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "catalog", .. })
                ));

                // 2. Explicit JSON null and unknown catalog strings fail closed as corrupt.
                for bad_val in [Value::Null, Value::String("rogue".to_owned())] {
                    let mut mutated = original_val.clone();
                    if let Some(obj) = mutated.as_object_mut() {
                        drop(obj.insert("catalog".to_owned(), bad_val));
                    }
                    fs::write(&bindings_path, serde_json::to_vec(&mutated).ok()?).ok()?;
                    assert!(matches!(
                        execute_plan_with_spawner(
                            &resume_none,
                            ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                            |_| {},
                            |_| {},
                        ),
                        Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                            if detail.contains("plan_bindings.json")
                    ));
                }

                // 3. Omitted catalog key (legacy file) defaults to CatalogMode::None:
                //    rejects --catalog starter, accepts --catalog none.
                let mut legacy_val = original_val;
                if let Some(obj) = legacy_val.as_object_mut() {
                    drop(obj.remove("catalog"));
                }
                fs::write(&bindings_path, serde_json::to_vec(&legacy_val).ok()?).ok()?;
                let mut resume_starter = part1;
                resume_starter.resume = ResumeMode::Resume;
                resume_starter.max_ticks = MaxTicks::const_new::<32>();
                assert!(matches!(
                    execute_plan_with_spawner(
                        &resume_starter,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "catalog", .. })
                ));

                // 4. Omitted catalog key resumes cleanly to completion with --catalog none
                //    without restoring starter bindings.
                let mut resume_fake = FakeProcessRunner::new();
                resume_fake.push_stdout(agy_ok("b-done"));
                assert!(matches!(
                    execute_plan_with_spawner(
                        &resume_none,
                        ThreadedProcessSpawner::new(resume_fake),
                        std::thread::sleep,
                        |_| {},
                    ),
                    Ok(PlanExecutionOutput::Executed(_))
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn programmatic_dry_run_rejects_starter_catalog_with_workspace_write() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("dry-run-catalog-conflict").ok()?;
                let plan_path = tmp.write_plan(
                    "one.yaml",
                    "tasks:\n- id: T-A\n  title: One\n  status: pending\n",
                )?;
                let mut opts = base_options(plan_path);
                opts.execution_mode = ExecutionMode::DryRun;
                for (catalog, worker_mode, expect_conflict) in [
                    (CatalogMode::None, CliExecutionMode::ReadOnly, false),
                    (CatalogMode::None, CliExecutionMode::WorkspaceWrite, false),
                    (CatalogMode::Starter, CliExecutionMode::ReadOnly, false),
                    (CatalogMode::Starter, CliExecutionMode::WorkspaceWrite, true),
                ] {
                    opts.catalog = catalog;
                    opts.worker_mode = worker_mode;
                    let res = execute_plan_with_spawner(
                        &opts,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    );
                    if expect_conflict {
                        assert!(matches!(
                            res,
                            Err(AppError::InvalidConfig { field: "catalog", .. })
                        ));
                    } else {
                        assert!(matches!(res, Ok(PlanExecutionOutput::DryRun(_))));
                    }
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn temp_plan_dir_preserves_preexisting_marker_on_collision_and_early_error() {
            let checked = (|| -> Option<()> {
                let sandbox = TempPlanDir::new("collision-sandbox").ok()?;
                let pid = std::process::id();
                let colliding = sandbox.path.join(format!("symbiote-app-plan-audit-{pid}-0"));
                let marker = colliding.join("owner");
                fs::create_dir(&colliding).ok()?;
                fs::write(&marker, b"previous owner").ok()?;

                // 1. Early-error startup (exhausted retry budget): Drop is never armed.
                assert!(
                    TempPlanDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 1).is_err()
                );
                assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

                // 2. Normal completion: skips colliding candidate, removes owned dir only.
                let owned =
                    TempPlanDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 4).ok()?;
                let owned_path = owned.path.clone();
                assert_ne!(owned_path, colliding);
                let plan_path = owned.write_plan("diamond.yaml", DIAMOND_PLAN_YAML)?;
                assert!(load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).is_ok());
                drop(owned);
                assert!(!owned_path.exists());
                assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

                // 3. Early-error exit after exclusive creation (invalid YAML fails load):
                let owned_err =
                    TempPlanDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 4).ok()?;
                let err_path = owned_err.path.clone();
                let bad_plan = owned_err.write_plan("bad.yaml", "not: [valid")?;
                assert!(load_and_compile_plan(&bad_plan, PlanFilterMode::Runnable).is_err());
                drop(owned_err);
                assert!(!err_path.exists());
                assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        fn snapshot_dir_contents(
            dir: &Path,
        ) -> Option<std::collections::BTreeMap<String, Vec<u8>>> {
            let mut map = std::collections::BTreeMap::new();
            for entry in fs::read_dir(dir).ok()? {
                let entry = entry.ok()?;
                let name = entry.file_name().to_string_lossy().into_owned();
                let bytes = fs::read(entry.path()).ok()?;
                map.insert(name, bytes);
            }
            Some(map)
        }

        #[test]
        fn refused_resume_and_fresh_run_leave_state_dir_byte_for_byte_unchanged() {
            use symbiote_runtime::EventLogStore as _;

            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("refused-non-mutating").ok()?;
                let plan_path = tmp.write_plan("diamond.yaml", DIAMOND_PLAN_YAML)?;

                // 1. Refused --resume on an empty directory must create zero files.
                let empty_state = tmp.path.join("empty-state");
                fs::create_dir_all(&empty_state).ok()?;
                let before_empty = snapshot_dir_contents(&empty_state)?;
                let empty_opts = RunPlanOptions {
                    state_dir: Some(StateDirPath::try_new(empty_state.to_str()?.to_owned()).ok()?),
                    resume: ResumeMode::Resume,
                    ..base_options(plan_path.clone())
                };
                assert!(matches!(
                    execute_plan_with_spawner(
                        &empty_opts,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "state_dir", .. })
                ));
                assert_eq!(snapshot_dir_contents(&empty_state)?, before_empty);

                // 2. Refused --resume on a rejected-only event_log.jsonl (BUG-033 / PROOF-CANDIDATE-010)
                //    must NOT create contexts.jsonl or lock files.
                let staging = tmp.path.join("rejected-staging");
                let mut staging_log = symbiote_runtime::FileEventLogStore::open(&staging).ok()?;
                staging_log
                    .persist_rejected(symbiote_event_log::EventId::try_new(1, 1).ok()?, "prior")
                    .ok()?;
                drop(staging_log);
                let rej_state = tmp.path.join("rejected-only-state");
                fs::create_dir_all(&rej_state).ok()?;
                fs::copy(staging.join("event_log.jsonl"), rej_state.join("event_log.jsonl"))
                    .ok()?;
                let before_rej = snapshot_dir_contents(&rej_state)?;
                let rej_opts = RunPlanOptions {
                    state_dir: Some(StateDirPath::try_new(rej_state.to_str()?.to_owned()).ok()?),
                    resume: ResumeMode::Resume,
                    ..base_options(plan_path.clone())
                };
                assert!(matches!(
                    execute_plan_with_spawner(
                        &rej_opts,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "state_dir", .. })
                ));
                assert_eq!(snapshot_dir_contents(&rej_state)?, before_rej);

                // 3. Refused fresh run-plan on a populated state dir must NOT mutate or create files.
                let fresh_opts = RunPlanOptions {
                    state_dir: Some(StateDirPath::try_new(rej_state.to_str()?.to_owned()).ok()?),
                    resume: ResumeMode::Fresh,
                    ..base_options(plan_path)
                };
                assert!(matches!(
                    execute_plan_with_spawner(
                        &fresh_opts,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "state_dir", .. })
                ));
                assert_eq!(snapshot_dir_contents(&rej_state)?, before_rej);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn resume_enforces_provider_and_model_parity_and_preserves_legacy_absolute_bindings() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("resume-provider-model").ok()?;
                let plan_path = tmp.write_plan(
                    "two.yaml",
                    "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n  depends_on:\n  - T-A\n",
                )?;
                let state_dir = tmp.state_dir("state")?;
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout(agy_ok("a-done"));
                let mut part1 = base_options(plan_path);
                part1.state_dir = Some(state_dir);
                part1.model =
                    Some(symbiote_adapter_cli::ModelName::try_new("model-a".to_owned()).ok()?);
                part1.max_ticks = MaxTicks::const_new::<4>();
                assert_eq!(
                    execute_plan_with_spawner(
                        &part1,
                        ThreadedProcessSpawner::new(fake),
                        std::thread::sleep,
                        |_| {},
                    ),
                    Err(AppError::TickBudgetExceeded {
                        limit: MaxTicks::const_new::<4>(),
                        resumability: BudgetStopResumability::Resumable,
                    })
                );

                // 1. Resuming with a different provider fails closed.
                let mut bad_provider = part1.clone();
                bad_provider.resume = ResumeMode::Resume;
                bad_provider.provider = CliProviderChoice::Codex;
                bad_provider.max_ticks = MaxTicks::const_new::<32>();
                assert!(matches!(
                    execute_plan_with_spawner(
                        &bad_provider,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "provider", .. })
                ));

                // 2. Resuming with missing or different model fails closed.
                let mut bad_model_none = part1.clone();
                bad_model_none.resume = ResumeMode::Resume;
                bad_model_none.model = None;
                bad_model_none.max_ticks = MaxTicks::const_new::<32>();
                assert!(matches!(
                    execute_plan_with_spawner(
                        &bad_model_none,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "model", .. })
                ));

                let mut bad_model_other = part1.clone();
                bad_model_other.resume = ResumeMode::Resume;
                bad_model_other.model =
                    Some(symbiote_adapter_cli::ModelName::try_new("model-b".to_owned()).ok()?);
                bad_model_other.max_ticks = MaxTicks::const_new::<32>();
                assert!(matches!(
                    execute_plan_with_spawner(
                        &bad_model_other,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "model", .. })
                ));

                // 3. Stripping base_dir/provider/model (legacy absolute-path bindings) still resumes cleanly.
                let bindings_path = tmp.path.join("state/plan_bindings.json");
                let mut raw_val =
                    serde_json::from_str::<Value>(&fs::read_to_string(&bindings_path).ok()?)
                        .ok()?;
                if let Some(obj) = raw_val.as_object_mut() {
                    drop(obj.remove("base_dir"));
                    drop(obj.remove("provider"));
                    drop(obj.remove("model"));
                }
                fs::write(&bindings_path, serde_json::to_vec(&raw_val).ok()?).ok()?;

                let mut legacy_ok = part1;
                legacy_ok.resume = ResumeMode::Resume;
                legacy_ok.max_ticks = MaxTicks::const_new::<32>();
                let mut fake2 = FakeProcessRunner::new();
                fake2.push_stdout(agy_ok("b-done"));
                let resumed = execute_plan_with_spawner(
                    &legacy_ok,
                    ThreadedProcessSpawner::new(fake2),
                    std::thread::sleep,
                    |_| {},
                );
                assert!(matches!(resumed, Ok(PlanExecutionOutput::Executed(_))));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_whitespace_trimmed_working_dirs_and_rechecks_canonical_worktree_at_dispatch() {
            let checked = (|| -> Option<()> {
                // 1. Canonical path ending in ASCII whitespace fails closed instead of silently trimming.
                let tmp = TempPlanDir::new("ws-worktree").ok()?;
                let trailing_ws_dir = tmp.path.join("wt-trailing ");
                fs::create_dir(&trailing_ws_dir).ok()?;
                let trailing_plan = trailing_ws_dir.join("plan.yaml");
                fs::write(&trailing_plan, "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n")
                    .ok()?;
                let trailing_plan_path =
                    PlanPath::try_new(trailing_plan.to_str()?.to_owned()).ok()?;
                let ws_opts = base_options(trailing_plan_path);
                assert!(matches!(
                    execute_plan_with_spawner(
                        &ws_opts,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "plan_path", ref detail })
                        if detail.contains("ASCII whitespace")
                ));

                // 2. PinnedWorktreeSpawner rejects a pinned worktree swapped to a symlink or removed at dispatch.
                let pinned_dir = tmp.path.join("pinned");
                let other_dir = tmp.path.join("other");
                fs::create_dir(&pinned_dir).ok()?;
                fs::create_dir(&other_dir).ok()?;
                let canon_pinned = fs::canonicalize(&pinned_dir).ok()?;
                let mut spawner = super::super::PinnedWorktreeSpawner::new(
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    symbiote_runtime::ManualClock::new(),
                );
                let spec = CommandSpec {
                    program: symbiote_adapter_cli::ProgramName::try_new("agy".to_owned()).ok()?,
                    args: symbiote_adapter_cli::CommandArgs::empty(),
                    stdin: symbiote_adapter_cli::CommandStdin::try_new(String::new()).ok()?,
                    working_dir: Some(
                        symbiote_adapter_cli::WorkingDir::try_new(
                            canon_pinned.to_str()?.to_owned(),
                        )
                        .ok()?,
                    ),
                };

                // Remove the pinned directory -> dispatch fails closed before calling inner spawner.
                fs::remove_dir(&pinned_dir).ok()?;
                assert!(matches!(
                    spawner.spawn(&spec),
                    Err(ProcessError::SpawnFailed { ref detail, .. }) if detail.contains("no longer exists")
                ));

                // Replace the pinned path with a symlink pointing to `other_dir` -> dispatch detects drift!
                #[cfg(unix)]
                {
                    std::os::unix::fs::symlink(&other_dir, &pinned_dir).ok()?;
                    assert!(matches!(
                        spawner.spawn(&spec),
                        Err(ProcessError::SpawnFailed { ref detail, .. }) if detail.contains("drifted")
                    ));
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[derive(Clone, Default)]
        struct TimeoutRecordingRunner {
            plain: Arc<Mutex<usize>>,
            timed: Arc<Mutex<Vec<symbiote_adapter_cli::CliTimeoutSecs>>>,
            cancellable_timed: Arc<Mutex<Vec<symbiote_adapter_cli::CliTimeoutSecs>>>,
        }

        impl ProcessRunner for TimeoutRecordingRunner {
            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                if let Ok(mut count) = self.plain.lock() {
                    *count += 1;
                }
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, agy_ok("plain"), String::new()))
            }

            fn run_with_timeout(
                &mut self,
                _spec: &CommandSpec,
                timeout: symbiote_adapter_cli::CliTimeoutSecs,
            ) -> Result<ProcessOutput, ProcessError> {
                if let Ok(mut calls) = self.timed.lock() {
                    calls.push(timeout);
                }
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, agy_ok("timed"), String::new()))
            }

            fn run_cancellable_with_timeout(
                &mut self,
                _spec: &CommandSpec,
                timeout: symbiote_adapter_cli::CliTimeoutSecs,
                _cancelled: &std::sync::atomic::AtomicBool,
            ) -> Result<Option<ProcessOutput>, ProcessError> {
                if let Ok(mut calls) = self.cancellable_timed.lock() {
                    calls.push(timeout);
                }
                Ok(Some(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    agy_ok("cancellable-timed"),
                    String::new(),
                )))
            }
        }

        #[test]
        fn pinned_worktree_spawner_delegates_spawn_with_timeout_through_plan_execution() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("pinned-timeout").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;
                let opts = base_options(plan_path);

                // 1. ThreadedProcessSpawner receives run_cancellable_with_timeout via PinnedWorktreeSpawner.
                let runner = TimeoutRecordingRunner::default();
                let output = execute_plan_with_spawner(
                    &opts,
                    ThreadedProcessSpawner::new(runner.clone()),
                    std::thread::sleep,
                    |_| {},
                )
                .ok()?;
                assert!(matches!(output, PlanExecutionOutput::Executed(_)));
                assert_eq!(*runner.plain.lock().ok()?, 0);
                assert_eq!(runner.cancellable_timed.lock().ok()?.len(), 1);

                // 2. SyncRunnerSpawner via execute_command_with receives run_with_timeout (not plain run).
                let sync_runner = TimeoutRecordingRunner::default();
                let cmd = crate::CliCommand::RunPlan(opts);
                let rendered =
                    crate::execute_command_with(&cmd, sync_runner.clone(), |_| None).ok()?;
                assert!(rendered.contains("timed"));
                assert_eq!(*sync_runner.plain.lock().ok()?, 0);
                assert_eq!(sync_runner.timed.lock().ok()?.len(), 1);

                // 3. PinnedWorktreeSpawner::spawn_with_timeout rejects a missing worktree before calling inner.
                let missing_dir = tmp.path.join("vanished");
                fs::create_dir(&missing_dir).ok()?;
                let canon_missing = fs::canonicalize(&missing_dir).ok()?;
                fs::remove_dir(&missing_dir).ok()?;
                let mut pinned = super::super::PinnedWorktreeSpawner::new(
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    symbiote_runtime::ManualClock::new(),
                );
                let bad_spec = CommandSpec {
                    program: symbiote_adapter_cli::ProgramName::try_new("agy".to_owned()).ok()?,
                    args: symbiote_adapter_cli::CommandArgs::empty(),
                    stdin: symbiote_adapter_cli::CommandStdin::try_new(String::new()).ok()?,
                    working_dir: Some(
                        symbiote_adapter_cli::WorkingDir::try_new(
                            canon_missing.to_str()?.to_owned(),
                        )
                        .ok()?,
                    ),
                };
                assert!(matches!(
                    pinned.spawn_with_timeout(
                        &bad_spec,
                        symbiote_adapter_cli::CliTimeoutSecs::const_new::<30>(),
                    ),
                    Err(ProcessError::SpawnFailed { ref detail, .. }) if detail.contains("no longer exists")
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[derive(Debug, PartialEq, Eq)]
        struct StubPinnedProc;

        impl symbiote_adapter_cli::SpawnedProcess for StubPinnedProc {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(Some(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    "pinned-ok".to_owned(),
                    String::new(),
                )))
            }
            fn kill(&mut self) -> Result<(), ProcessError> {
                Ok(())
            }
        }

        #[derive(Default)]
        struct ForwardingPinnedSpySpawner {
            ceiling: Option<symbiote_adapter_cli::CliTimeoutSecs>,
            last_budget_ms: Option<u64>,
            dispatch_calls: usize,
            fail_with_stop_handle: bool,
        }

        impl symbiote_adapter_cli::ProcessSpawner for ForwardingPinnedSpySpawner {
            type Handle = StubPinnedProc;

            fn max_timeout(&self) -> Option<symbiote_adapter_cli::CliTimeoutSecs> {
                self.ceiling
            }

            fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                self.dispatch_calls += 1;
                Ok(StubPinnedProc)
            }

            fn spawn_with_budget(
                &mut self,
                _spec: &CommandSpec,
                _timeout: symbiote_adapter_cli::CliTimeoutSecs,
                budget_ms: u64,
            ) -> Result<Self::Handle, ProcessError> {
                self.dispatch_calls += 1;
                self.last_budget_ms = Some(budget_ms);
                Ok(StubPinnedProc)
            }

            fn spawn_with_stop_handle(
                &mut self,
                _spec: &CommandSpec,
                _timeout: Option<symbiote_adapter_cli::CliTimeoutSecs>,
                budget_ms: Option<u64>,
            ) -> Result<Self::Handle, symbiote_adapter_cli::ProcessFailure> {
                self.dispatch_calls += 1;
                self.last_budget_ms = budget_ms;
                if self.fail_with_stop_handle {
                    Err(symbiote_adapter_cli::ProcessFailure::with_unconfirmed_stop(
                        ProcessError::UnconfirmedTermination("pinned still alive".to_owned()),
                        symbiote_adapter_cli::BoxedSpawnedProcess::new(Box::new(StubPinnedProc)),
                    ))
                } else {
                    Ok(StubPinnedProc)
                }
            }
        }

        #[test]
        fn pinned_worktree_spawner_forwards_ceiling_budget_and_stop_handle() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("pinned-forward").ok()?;
                let canon_dir = fs::canonicalize(&tmp.path).ok()?;
                let ceiling = symbiote_adapter_cli::CliTimeoutSecs::const_new::<15>();
                let limit = symbiote_adapter_cli::CliTimeoutSecs::const_new::<9>();
                let valid_spec = CommandSpec {
                    program: symbiote_adapter_cli::ProgramName::try_new("agy".to_owned()).ok()?,
                    args: symbiote_adapter_cli::CommandArgs::empty(),
                    stdin: symbiote_adapter_cli::CommandStdin::try_new(String::new()).ok()?,
                    working_dir: Some(
                        symbiote_adapter_cli::WorkingDir::try_new(canon_dir.to_str()?.to_owned())
                            .ok()?,
                    ),
                };

                // Validation delay of 56ms is deducted from remaining budget before dispatch.
                let clock = Arc::new(symbiote_runtime::ManualClock::new());
                let mut pinned = super::super::PinnedWorktreeSpawner::new(
                    ForwardingPinnedSpySpawner { ceiling: Some(ceiling), ..Default::default() },
                    SteppingTestClock::new(Arc::clone(&clock), 56),
                );
                assert_eq!(pinned.max_timeout(), Some(ceiling));
                assert!(pinned.spawn_with_budget(&valid_spec, limit, 456).is_ok());
                assert_eq!(pinned.inner.last_budget_ms, Some(400));
                assert!(pinned.spawn_with_stop_handle(&valid_spec, Some(limit), Some(789)).is_ok());
                assert_eq!(pinned.inner.last_budget_ms, Some(733));
                assert_eq!(pinned.inner.dispatch_calls, 2);

                // Validation taking 30ms when only 10ms remain rejects pre-dispatch with TimedOut.
                let mut exhausted = super::super::PinnedWorktreeSpawner::new(
                    ForwardingPinnedSpySpawner { ceiling: Some(ceiling), ..Default::default() },
                    SteppingTestClock::new(Arc::clone(&clock), 30),
                );
                assert_eq!(
                    exhausted.spawn_with_budget(&valid_spec, limit, 10),
                    Err(ProcessError::TimedOut { timeout: limit })
                );
                assert!(matches!(
                    exhausted.spawn_with_stop_handle(&valid_spec, Some(limit), Some(10)),
                    Err(symbiote_adapter_cli::ProcessFailure::Terminal(
                        ProcessError::TimedOut { timeout }
                    )) if timeout == limit
                ));
                assert_eq!(exhausted.inner.dispatch_calls, 0);

                // Zero initial budget rejects immediately before validation or dispatch.
                assert_eq!(
                    pinned.spawn_with_budget(&valid_spec, limit, 0),
                    Err(ProcessError::TimedOut { timeout: limit })
                );

                pinned.inner.fail_with_stop_handle = true;
                assert!(matches!(
                    pinned.spawn_with_stop_handle(&valid_spec, Some(limit), Some(321)),
                    Err(symbiote_adapter_cli::ProcessFailure::Unconfirmed {
                        error: ProcessError::UnconfirmedTermination(_),
                        stop_handle: Some(_)
                    })
                ));
                assert_eq!(pinned.inner.last_budget_ms, Some(265));

                // Unbounded spawner (max_timeout() == None) forwards None budgets cleanly.
                let mut unbounded = super::super::PinnedWorktreeSpawner::new(
                    ForwardingPinnedSpySpawner::default(),
                    Arc::clone(&clock),
                );
                assert!(
                    unbounded
                        .spawn_with_env_policy(
                            &valid_spec,
                            &symbiote_adapter_cli::ChildEnvPolicy::minimal(),
                            None,
                            None,
                        )
                        .is_ok()
                );
                assert!(unbounded.spawn_with_stop_handle(&valid_spec, None, None).is_ok());
                assert!(unbounded.spawn(&valid_spec).is_ok());

                // Missing directory fails before reaching inner spawner for both budget & stop paths.
                let missing = tmp.path.join("gone");
                fs::create_dir(&missing).ok()?;
                let canon_missing = fs::canonicalize(&missing).ok()?;
                fs::remove_dir(&missing).ok()?;
                let bad_spec = CommandSpec {
                    working_dir: Some(
                        symbiote_adapter_cli::WorkingDir::try_new(
                            canon_missing.to_str()?.to_owned(),
                        )
                        .ok()?,
                    ),
                    ..valid_spec
                };
                assert!(pinned.spawn_with_budget(&bad_spec, limit, 100).is_err());
                assert!(matches!(
                    pinned.spawn_with_stop_handle(&bad_spec, Some(limit), Some(100)),
                    Err(symbiote_adapter_cli::ProcessFailure::Terminal(
                        ProcessError::SpawnFailed { .. }
                    ))
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn fresh_run_accepts_existing_empty_state_dir_and_rejects_non_empty_dirs() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("fresh-empty-state").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;

                // 1. Existing completely empty directory succeeds on fresh run-plan.
                let empty_dir = tmp.path.join("preexisting-empty");
                fs::create_dir(&empty_dir).ok()?;
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(agy_ok("empty-dir-ok"));
                let opts = RunPlanOptions {
                    state_dir: Some(StateDirPath::try_new(empty_dir.to_str()?.to_owned()).ok()?),
                    resume: ResumeMode::Fresh,
                    ..base_options(plan_path.clone())
                };
                let output = execute_plan_with_spawner(
                    &opts,
                    ThreadedProcessSpawner::new(runner),
                    std::thread::sleep,
                    |_| {},
                )
                .ok()?;
                assert!(matches!(output, PlanExecutionOutput::Executed(_)));

                // 2. Existing non-empty directory (stray file) fails closed byte-for-byte unchanged.
                let stray_dir = tmp.path.join("non-empty-stray");
                fs::create_dir(&stray_dir).ok()?;
                fs::write(stray_dir.join("notes.txt"), b"keep me").ok()?;
                let before_stray = snapshot_dir_contents(&stray_dir)?;
                let stray_opts = RunPlanOptions {
                    state_dir: Some(StateDirPath::try_new(stray_dir.to_str()?.to_owned()).ok()?),
                    resume: ResumeMode::Fresh,
                    ..base_options(plan_path.clone())
                };
                assert!(matches!(
                    execute_plan_with_spawner(
                        &stray_opts,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                        if detail.contains("not empty")
                ));
                assert_eq!(snapshot_dir_contents(&stray_dir)?, before_stray);

                // 3. Existing directory with empty event_log.jsonl + watermark contexts.jsonl fails closed.
                let watermark_dir = tmp.path.join("watermark-only");
                fs::create_dir(&watermark_dir).ok()?;
                fs::write(watermark_dir.join("event_log.jsonl"), b"").ok()?;
                fs::write(
                    watermark_dir.join("contexts.jsonl"),
                    b"{\"kind\":\"watermark\",\"next_id\":null}\n",
                )
                .ok()?;
                let before_wm = snapshot_dir_contents(&watermark_dir)?;
                let wm_opts = RunPlanOptions {
                    state_dir: Some(
                        StateDirPath::try_new(watermark_dir.to_str()?.to_owned()).ok()?,
                    ),
                    resume: ResumeMode::Fresh,
                    ..base_options(plan_path)
                };
                assert!(matches!(
                    execute_plan_with_spawner(
                        &wm_opts,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                        if detail.contains("not empty")
                ));
                assert_eq!(snapshot_dir_contents(&watermark_dir)?, before_wm);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn save_plan_bindings_propagates_parent_directory_fsync_errors() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("bindings-dir-sync").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let opts = base_options(plan_path.clone());
                let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                )
                .ok()?;
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                let state_dir = tmp.path.join("state");
                fs::create_dir(&state_dir).ok()?;

                let mut sync_calls = 0usize;
                let err = super::super::save_plan_bindings_with_dir_sync(
                    &state_dir,
                    &bindings,
                    |anchor, dir| {
                        sync_calls += 1;
                        if sync_calls == 1 {
                            Err(AppError::Io {
                                operation: "sync plan bindings directory",
                                detail: format!("`{}`: simulated EIO", dir.display()),
                            })
                        } else {
                            anchor.sync_all(dir)
                        }
                    },
                );
                assert_eq!(sync_calls, 2);
                assert!(matches!(
                    err,
                    Err(AppError::Io { operation: "sync plan bindings directory", ref detail })
                        if detail.contains("simulated EIO")
                ));
                assert!(!state_dir.join("plan_bindings.json").exists());

                // Rollback directory-sync failure is propagated alongside the primary sync error.
                let mut fail_both_calls = 0usize;
                let err_both = super::super::save_plan_bindings_with_dir_sync(
                    &state_dir,
                    &bindings,
                    |_, dir| {
                        fail_both_calls += 1;
                        if fail_both_calls == 1 {
                            Err(AppError::Io {
                                operation: "sync plan bindings directory",
                                detail: format!("`{}`: primary EIO", dir.display()),
                            })
                        } else {
                            Err(AppError::Io {
                                operation: "sync plan bindings directory",
                                detail: format!("`{}`: rollback EIO", dir.display()),
                            })
                        }
                    },
                );
                assert_eq!(fail_both_calls, 2);
                assert!(matches!(
                    err_both,
                    Err(AppError::Io { operation: "sync plan bindings directory", ref detail })
                        if detail.contains("primary EIO")
                            && detail.contains("sync directory after rollback")
                            && detail.contains("rollback EIO")
                ));
                assert!(!state_dir.join("plan_bindings.json").exists());

                #[cfg(unix)]
                {
                    let vanished_dir = tmp.path.join("vanished-sync-dir");
                    fs::create_dir(&vanished_dir).ok()?;
                    let vanished_anchor = super::super::PlanDirAnchor::open(&vanished_dir).ok()?;
                    assert!(matches!(
                        vanished_anchor.sync_all_with(&vanished_dir, |_| {
                            Err(io::Error::other("fd sync fail"))
                        }),
                        Err(AppError::Io { operation: "sync plan bindings directory", ref detail })
                            if detail.contains("fd sync fail")
                    ));
                    fs::remove_dir(&vanished_dir).ok()?;
                    assert_eq!(vanished_anchor.sync_all(&vanished_dir), Ok(()));
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn save_plan_bindings_surfaces_write_and_unlink_cleanup_errors() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("bindings-write-cleanup").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let opts = base_options(plan_path.clone());
                let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                )
                .ok()?;
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                let state_dir = tmp.path.join("state");
                fs::create_dir(&state_dir).ok()?;
                let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
                let bindings_path = state_dir.join("plan_bindings.json");

                assert!(matches!(
                    super::super::save_plan_bindings_bytes_with_ops(
                        &state_dir,
                        &encoded,
                        super::super::PlanBindingsSaveOps {
                            write_and_sync: |_: &mut fs::File, _: &[u8]| {
                                Err(io::Error::other("simulated write fail"))
                            },
                            sync_dir: super::super::PlanDirAnchor::sync_all,
                            remove: super::super::remove_plan_path,
                        },
                    ),
                    Err(AppError::Io { operation: "write temporary plan bindings file", ref detail })
                        if detail.contains("simulated write fail")
                ));
                assert!(matches!(
                    super::super::save_plan_bindings_bytes_with_ops(
                        &state_dir,
                        &encoded,
                        super::super::PlanBindingsSaveOps {
                            write_and_sync: |_: &mut fs::File, _: &[u8]| {
                                Err(io::Error::other("simulated write fail"))
                            },
                            sync_dir: super::super::PlanDirAnchor::sync_all,
                            remove: |_: &Path| Err(io::Error::other("tmp unlink denied")),
                        },
                    ),
                    Err(AppError::Io { operation: "write temporary plan bindings file", ref detail })
                        if detail.contains("tmp unlink denied")
                ));
                let mut unlink_rb_sync_calls = 0usize;
                assert!(matches!(
                    super::super::save_plan_bindings_bytes_with_ops(
                        &state_dir,
                        &encoded,
                        super::super::PlanBindingsSaveOps {
                            write_and_sync: super::super::write_and_sync_plan_file,
                            sync_dir: |anchor: &super::super::PlanDirAnchor, d: &Path| {
                                unlink_rb_sync_calls += 1;
                                anchor.sync_all(d)
                            },
                            remove: |p: &Path| {
                                if p == bindings_path {
                                    fs::remove_file(p)
                                } else {
                                    Err(io::Error::other("tmp remove denied"))
                                }
                            },
                        },
                    ),
                    Err(AppError::Io { operation: "remove temporary plan bindings file", ref detail })
                        if detail.contains("tmp remove denied")
                ));
                assert_eq!(unlink_rb_sync_calls, 1);
                assert!(!bindings_path.exists());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn save_plan_bindings_surfaces_target_rollback_and_post_link_cleanup_errors() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("bindings-rollback-cleanup").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let opts = base_options(plan_path.clone());
                let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                )
                .ok()?;
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                let state_dir = tmp.path.join("state");
                fs::create_dir(&state_dir).ok()?;
                let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
                let bindings_path = state_dir.join("plan_bindings.json");

                assert!(matches!(
                    super::super::save_plan_bindings_bytes_with_ops(
                        &state_dir,
                        &encoded,
                        super::super::PlanBindingsSaveOps {
                            write_and_sync: super::super::write_and_sync_plan_file,
                            sync_dir: super::super::PlanDirAnchor::sync_all,
                            remove: |_: &Path| Err(io::Error::other("all removes denied")),
                        },
                    ),
                    Err(AppError::Io { operation: "remove temporary plan bindings file", ref detail })
                        if detail.contains("all removes denied") && detail.contains("roll back")
                ));
                assert!(matches!(
                    super::super::save_plan_bindings_bytes_with_ops(
                        &state_dir,
                        &encoded,
                        super::super::PlanBindingsSaveOps {
                            write_and_sync: super::super::write_and_sync_plan_file,
                            sync_dir: super::super::PlanDirAnchor::sync_all,
                            remove: |_: &Path| Err(io::Error::other("post-link tmp remove denied")),
                        },
                    ),
                    Err(AppError::Io { operation: "atomically publish plan bindings file", ref detail })
                        if detail.contains("post-link tmp remove denied")
                ));
                fs::remove_file(&bindings_path).ok()?;
                assert!(matches!(
                    super::super::save_plan_bindings_bytes_with_ops(
                        &state_dir,
                        &encoded,
                        super::super::PlanBindingsSaveOps {
                            write_and_sync: super::super::write_and_sync_plan_file,
                            sync_dir: |_: &super::super::PlanDirAnchor, dir: &Path| Err(
                                AppError::Io {
                                    operation: "sync plan bindings directory",
                                    detail: format!("`{}`: simulated sync err", dir.display()),
                                }
                            ),
                            remove: |p: &Path| {
                                if p == bindings_path {
                                    Err(io::Error::other("target rollback denied"))
                                } else {
                                    fs::remove_file(p)
                                }
                            },
                        },
                    ),
                    Err(AppError::Io { operation: "sync plan bindings directory", ref detail })
                        if detail.contains("simulated sync err")
                            && detail.contains("target rollback denied")
                ));
                assert!(
                    super::super::remove_plan_file_ignoring_not_found_with(
                        &bindings_path,
                        |_: &Path| Err(io::Error::new(io::ErrorKind::NotFound, "gone")),
                    )
                    .is_ok()
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn fresh_startup_validates_initial_context_bounds_before_writing_plan_bindings() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("ctx-before-bindings").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let opts = base_options(plan_path.clone());
                let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                )
                .ok()?;
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                let state_path = tmp.path.join("state");
                fs::create_dir(&state_path).ok()?;
                let state_dir = tmp.state_dir("state")?;
                let bindings_path = state_path.join("plan_bindings.json");
                let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
                let empty_snap = symbiote_runtime::EventLogSnapshot::new();

                // 1. Production fresh-state guard rejects an exhausted ContextStore watermark
                //    before any logs or plan_bindings.json are created.
                let exhausted =
                    symbiote_context::ContextStore::<String>::from_entries_with_next_id([], None)
                        .ok()?;
                let small_ctx = symbiote_context::Context::try_new(vec!["init".to_owned()]).ok()?;
                assert!(matches!(
                    super::super::validate_fresh_state_under_guard(
                        &state_dir,
                        &state_path,
                        &empty_snap,
                        &exhausted,
                        &small_ctx,
                    ),
                    Err(AppError::Runtime(symbiote_runtime::RuntimeError::Context(
                        symbiote_context::ContextError::LimitExceeded
                    )))
                ));
                assert!(!bindings_path.exists());

                // 2. Both the production fresh-state guard and full fresh startup helper reject an
                //    oversized initial Context without creating logs or plan_bindings.json.
                let fresh_store = symbiote_context::ContextStore::<String>::new();
                let oversized = symbiote_context::Context::try_new(vec![
                    "x".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES + 1),
                ])
                .ok()?;
                assert!(matches!(
                    super::super::validate_fresh_state_under_guard(
                        &state_dir,
                        &state_path,
                        &empty_snap,
                        &fresh_store,
                        &oversized,
                    ),
                    Err(AppError::Runtime(symbiote_runtime::RuntimeError::Context(
                        symbiote_context::ContextError::ByteLimitExceeded
                    )))
                ));
                assert!(matches!(
                    super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                        &state_dir,
                        &encoded,
                        &oversized,
                        |_| Ok(()),
                        |_| Ok(()),
                    ),
                    Err(AppError::Runtime(symbiote_runtime::RuntimeError::Context(
                        symbiote_context::ContextError::ByteLimitExceeded
                    )))
                ));
                assert!(!bindings_path.exists());
                assert!(!state_path.join("event_log.jsonl").exists());
                assert!(!state_path.join("contexts.jsonl").exists());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn full_fresh_startup_invokes_under_lock_guard_after_readonly_preflight() {
            use symbiote_runtime::EventLogStore as _;

            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("full-startup-under-guard").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let opts = base_options(plan_path.clone());
                let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                )
                .ok()?;
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
                let small_ctx = symbiote_context::Context::try_new(vec!["init".to_owned()]).ok()?;

                // 1. Full startup path MUST invoke validate_fresh_state_under_guard under the
                //    session locks when the directory becomes populated after readonly preflight.
                let raced_dir = tmp.path.join("raced-nonempty");
                fs::create_dir(&raced_dir).ok()?;
                let raced_state = tmp.state_dir("raced-nonempty")?;
                let competing_bindings = raced_dir.join("plan_bindings.json");
                let mut after_guard_called = false;
                let mut before_commit_called = false;
                let raced_res =
                    super::super::open_fresh_persistent_logs_and_bindings_with_race_hooks(
                        &raced_state,
                        &encoded,
                        &small_ctx,
                        || {
                            drop(fs::write(&competing_bindings, b"{\"raced\":true}"));
                        },
                        |_| {
                            after_guard_called = true;
                            Ok(())
                        },
                        |_| {
                            before_commit_called = true;
                            Ok(())
                        },
                    );
                assert!(matches!(
                    raced_res,
                    Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                        if detail.contains("not empty")
                ));
                assert!(!after_guard_called);
                assert!(!before_commit_called);
                assert!(!raced_dir.join("event_log.jsonl").exists());
                assert!(!raced_dir.join("contexts.jsonl").exists());
                assert_eq!(
                    fs::read(&competing_bindings).ok().as_deref(),
                    Some(&b"{\"raced\":true}"[..])
                );

                // 2. Full startup path rejects a non-empty event log snapshot raced in after
                //    readonly preflight before materializing contexts or plan bindings.
                let raced_ev_dir = tmp.path.join("raced-event-log");
                fs::create_dir(&raced_ev_dir).ok()?;
                let raced_ev_state = tmp.state_dir("raced-event-log")?;
                let mut ev_after_guard = false;
                let raced_ev_res =
                    super::super::open_fresh_persistent_logs_and_bindings_with_race_hooks(
                        &raced_ev_state,
                        &encoded,
                        &small_ctx,
                        || {
                            if let Ok(mut store) =
                                symbiote_runtime::FileEventLogStore::open(&raced_ev_dir)
                                && let Ok(id) = symbiote_event_log::EventId::try_new(1, 1)
                            {
                                drop(store.persist_rejected(id, "raced"));
                            }
                        },
                        |_| {
                            ev_after_guard = true;
                            Ok(())
                        },
                        |_| Ok(()),
                    );
                assert!(matches!(
                    raced_ev_res,
                    Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                        if detail.contains("already contains an event log")
                ));
                assert!(!ev_after_guard);
                assert!(!raced_ev_dir.join("contexts.jsonl").exists());
                assert!(!raced_ev_dir.join("plan_bindings.json").exists());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn full_fresh_startup_observes_exclusive_lock_contention() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("full-startup-lock-contention").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let opts = base_options(plan_path.clone());
                let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                )
                .ok()?;
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
                let small_ctx = symbiote_context::Context::try_new(vec!["init".to_owned()]).ok()?;

                // 1. A live writer holding event_log.jsonl lock after readonly preflight causes
                //    lock contention (proving the guard acquires the OS lock rather than
                //    performing a second read-only validation).
                let contended_dir = tmp.path.join("raced-contended-lock");
                fs::create_dir(&contended_dir).ok()?;
                let contended_state = tmp.state_dir("raced-contended-lock")?;
                let mut live_holder: Option<symbiote_runtime::FileEventLogStore> = None;
                let mut contended_after_guard = false;
                let contended_res =
                    super::super::open_fresh_persistent_logs_and_bindings_with_race_hooks(
                        &contended_state,
                        &encoded,
                        &small_ctx,
                        || {
                            live_holder =
                                symbiote_runtime::FileEventLogStore::open(&contended_dir).ok();
                        },
                        |_| {
                            contended_after_guard = true;
                            Ok(())
                        },
                        |_| Ok(()),
                    );
                assert!(live_holder.is_some());
                assert!(matches!(
                    contended_res,
                    Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                        symbiote_runtime::StoreError::Backend(ref msg)
                    ))) if msg.contains("exclusive lock")
                ));
                assert!(!contended_after_guard);
                assert!(!contended_dir.join("contexts.jsonl").exists());
                assert!(!contended_dir.join("plan_bindings.json").exists());
                drop(live_holder);

                // 2. Inside the guarded commit operation, probing either session log with a second
                //    handle observes active exclusive lock contention (WouldBlock).
                let locked_dir = tmp.path.join("observe-held-locks");
                fs::create_dir(&locked_dir).ok()?;
                let locked_state = tmp.state_dir("observe-held-locks")?;
                let mut observed_event_lock = false;
                let mut observed_context_lock = false;
                let (ev_store, ctx_log, _) =
                    super::super::open_fresh_persistent_logs_and_bindings_with_race_hooks(
                        &locked_state,
                        &encoded,
                        &small_ctx,
                        || {},
                        |_| Ok(()),
                        |canonical_dir| {
                            let ev_probe = fs::OpenOptions::new()
                                .read(true)
                                .append(true)
                                .open(canonical_dir.join("event_log.jsonl"))
                                .map_err(|err| AppError::Io {
                                    operation: "probe event log lock",
                                    detail: err.to_string(),
                                })?;
                            observed_event_lock =
                                matches!(ev_probe.try_lock(), Err(fs::TryLockError::WouldBlock));
                            let ctx_probe = fs::OpenOptions::new()
                                .read(true)
                                .append(true)
                                .open(canonical_dir.join("contexts.jsonl"))
                                .map_err(|err| AppError::Io {
                                    operation: "probe context log lock",
                                    detail: err.to_string(),
                                })?;
                            observed_context_lock =
                                matches!(ctx_probe.try_lock(), Err(fs::TryLockError::WouldBlock));
                            Ok(())
                        },
                    )
                    .ok()?;
                assert!(observed_event_lock);
                assert!(observed_context_lock);
                drop((ev_store, ctx_log));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn refused_resume_on_locked_context_log_preserves_torn_event_log_bytes() {
            use std::io::Write as _;

            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("locked-resume-no-trunc").ok()?;
                let plan_path = tmp.write_plan(
                    "two.yaml",
                    "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n  depends_on:\n  - T-A\n",
                )?;
                let state_dir = tmp.state_dir("state")?;
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout(agy_ok("a-done"));
                let mut part1 = base_options(plan_path);
                part1.state_dir = Some(state_dir.clone());
                part1.max_ticks = MaxTicks::const_new::<4>();
                assert_eq!(
                    execute_plan_with_spawner(
                        &part1,
                        ThreadedProcessSpawner::new(fake),
                        std::thread::sleep,
                        |_| {},
                    ),
                    Err(AppError::TickBudgetExceeded {
                        limit: MaxTicks::const_new::<4>(),
                        resumability: BudgetStopResumability::Resumable,
                    })
                );

                // Append a torn trailing line to event_log.jsonl and hold an exclusive lock on contexts.jsonl.
                let state_path = Path::new(state_dir.as_str());
                let mut ev_file = fs::OpenOptions::new()
                    .append(true)
                    .open(state_path.join("event_log.jsonl"))
                    .ok()?;
                ev_file.write_all(b"{\"kind\":\"accepted\",\"torn_tail").ok()?;
                drop(ev_file);
                let before = snapshot_dir_contents(state_path)?;

                let ctx_lock = fs::OpenOptions::new()
                    .read(true)
                    .append(true)
                    .open(state_path.join("contexts.jsonl"))
                    .ok()?;
                ctx_lock.try_lock().ok()?;

                let mut resume_opts = part1;
                resume_opts.resume = ResumeMode::Resume;
                resume_opts.max_ticks = MaxTicks::const_new::<32>();
                let res = execute_plan_with_spawner(
                    &resume_opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                );
                #[cfg(unix)]
                assert!(matches!(
                    res,
                    Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                        symbiote_runtime::StoreError::Backend(ref msg)
                    ))) if msg.contains("exclusive lock")
                ));
                #[cfg(not(unix))]
                assert!(matches!(
                    res,
                    Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                        symbiote_runtime::StoreError::Backend(_)
                    )))
                ));
                drop(ctx_lock.unlock());
                drop(ctx_lock);
                assert_eq!(snapshot_dir_contents(state_path)?, before);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn oversized_escaped_plan_bindings_fail_closed_before_creating_session_logs() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("oversized-escaped-bindings").ok()?;
                let small_plan = tmp.write_plan(
                    "small.yaml",
                    "tasks:\n- id: T-1\n  title: Small\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&small_plan, PlanFilterMode::Runnable).ok()?;
                let (router, steps, base_dir) = super::super::build_plan_router_with_base(
                    &small_plan,
                    &compiled,
                    ExecutionMode::Execute,
                )
                .ok()?;

                let empty_dir = tmp.path.join("empty-state");
                fs::create_dir(&empty_dir).ok()?;
                let empty_state = tmp.state_dir("empty-state")?;
                let mut oversized_opts = base_options(small_plan.clone());
                oversized_opts.state_dir = Some(empty_state.clone());
                let mut oversized_bindings = super::super::build_persisted_plan_bindings(
                    &compiled,
                    &steps,
                    &oversized_opts,
                    &base_dir,
                );
                oversized_bindings.bindings[0].description =
                    Some("a".repeat(super::super::MAX_PLAN_BINDINGS_BYTES + 1));

                let make_worker = || {
                    let mut cfg = super::super::build_cli_provider_config(
                        oversized_opts.provider.to_cli_provider_kind(),
                        oversized_opts.model.clone(),
                        oversized_opts.worker_mode,
                    );
                    cfg.working_dir = Some(base_dir.clone());
                    let clock = Arc::new(symbiote_runtime::ManualClock::new());
                    super::super::ConcurrentCliWorkerPort::with_clock(
                        cfg,
                        super::super::PinnedWorktreeSpawner::new(
                            ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                            Arc::clone(&clock),
                        ),
                        clock,
                        Vec::new(),
                    )
                    .with_task_router(router.clone())
                };
                let params = super::super::PlanLoopParams {
                    options: &oversized_opts,
                    compiled: &compiled,
                    max_ticks: oversized_opts.max_ticks,
                    poll_ms: oversized_opts.poll_ms,
                    max_blocked_polls: oversized_opts.max_blocked_polls,
                };

                // 1. Existing empty state directory stays empty and reusable after refusal.
                assert!(matches!(
                    super::super::execute_fresh_persistent(
                        &empty_state,
                        &oversized_bindings,
                        &params,
                        make_worker(),
                        &mut |_| {},
                        &mut |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "plan_bindings", ref detail })
                        if detail.contains("exceed maximum")
                ));
                assert_eq!(snapshot_dir_contents(&empty_dir)?, std::collections::BTreeMap::new());

                // 2. Non-existent state directory is never created on refusal.
                let missing_dir = tmp.path.join("never-created");
                let missing_state = tmp.state_dir("never-created")?;
                assert!(matches!(
                    super::super::execute_fresh_persistent(
                        &missing_state,
                        &oversized_bindings,
                        &params,
                        make_worker(),
                        &mut |_| {},
                        &mut |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "plan_bindings", .. })
                ));
                assert!(!missing_dir.exists());

                // 3. Corrected fresh run immediately reuses empty_state cleanly!
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout(agy_ok("done"));
                let mut good_opts = base_options(small_plan);
                good_opts.state_dir = Some(empty_state);
                let out = execute_plan_with_spawner(
                    &good_opts,
                    ThreadedProcessSpawner::new(fake),
                    |_| {},
                    |_| {},
                )
                .ok()?;
                assert!(matches!(out, PlanExecutionOutput::Executed(_)));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn fresh_startup_rejects_parent_traversal_and_guard_revalidates_dir_emptiness() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("fresh-traversal-and-guard").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;
                let existing_dir = tmp.path.join("existing");
                fs::create_dir(&existing_dir).ok()?;
                let sentinel = br#"{"sentinel":"do-not-overwrite"}"#;
                let sentinel_path = existing_dir.join("plan_bindings.json");
                fs::write(&sentinel_path, sentinel).ok()?;
                let before_existing = snapshot_dir_contents(&existing_dir)?;

                // 1. Fresh run with `--state-dir D/missing/..` fails closed and leaves
                //    `D/plan_bindings.json` byte-for-byte intact with zero stray dirs or logs.
                let sneaky_str = existing_dir.join("missing").join("..").to_str()?.to_owned();
                let sneaky_state = StateDirPath::try_new(sneaky_str).ok()?;
                let mut opts = base_options(plan_path.clone());
                opts.state_dir = Some(sneaky_state.clone());
                assert!(matches!(
                    execute_plan_with_spawner(
                        &opts,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                        if detail.contains("traverses parent")
                ));
                assert_eq!(fs::read(&sentinel_path).ok().as_deref(), Some(&sentinel[..]));
                assert_eq!(snapshot_dir_contents(&existing_dir)?, before_existing);
                assert!(!existing_dir.join("missing").exists());

                // 1b. Fresh run with `--state-dir D/existing_file/..` also fails closed cleanly.
                let file_traversal_str = sentinel_path.join("..").to_str()?.to_owned();
                let file_traversal_state = StateDirPath::try_new(file_traversal_str).ok()?;
                let mut file_traversal_opts = base_options(plan_path.clone());
                file_traversal_opts.state_dir = Some(file_traversal_state);
                assert!(matches!(
                    execute_plan_with_spawner(
                        &file_traversal_opts,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                        if detail.contains("traverses parent")
                ));
                assert_eq!(snapshot_dir_contents(&existing_dir)?, before_existing);

                // 2. Even after `create_dir_all` resolves `D/missing/..` (or another process
                //    populates `D` after prevalidation), the fresh-start guard inside
                //    `open_session_logs_with_guard` canonicalizes and revalidates emptiness
                //    before creating logs or writing bindings.
                let persistence =
                    symbiote_runtime::SessionPersistence::open(sneaky_state.as_str()).ok()?;
                let init_ctx = symbiote_context::Context::try_new(vec!["init".to_owned()]).ok()?;
                let guard_res = persistence
                    .open_session_logs_with_commit::<String, super::super::LockedOpenError, _, _, _, ()>(
                        |canonical_dir, snapshot, contexts| {
                            super::super::validate_fresh_state_under_guard(
                                &sneaky_state,
                                canonical_dir,
                                snapshot,
                                contexts,
                                &init_ctx,
                            )?;
                            Ok(())
                        },
                        |_, _| Ok(()),
                        |()| Ok(()),
                    );
                assert!(matches!(
                    guard_res.err().map(|e| e.0),
                    Some(AppError::InvalidConfig { field: "state_dir", ref detail })
                        if detail.contains("not empty")
                ));
                assert_eq!(fs::read(&sentinel_path).ok().as_deref(), Some(&sentinel[..]));
                assert!(!existing_dir.join("event_log.jsonl").exists());
                assert!(!existing_dir.join("contexts.jsonl").exists());

                // 3. `save_plan_bindings` never overwrites an existing `plan_bindings.json`.
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                )
                .ok()?;
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                assert!(matches!(
                    super::super::save_plan_bindings(&existing_dir, &bindings),
                    Err(AppError::Io { operation: "atomically publish plan bindings file", .. })
                ));
                assert_eq!(fs::read(&sentinel_path).ok().as_deref(), Some(&sentinel[..]));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn symlink_state_dir_redirect_mid_init_never_splits_logs_and_bindings() {
            use std::os::unix::fs::symlink;

            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("symlink-no-split").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let opts = base_options(plan_path.clone());
                let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                )
                .ok()?;
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
                let init_ctx = super::super::initial_plan_context(&opts).ok()?;

                let dir_a = tmp.path.join("dir-a");
                let dir_b = tmp.path.join("dir-b");
                let link = tmp.path.join("current");
                fs::create_dir(&dir_a).ok()?;
                fs::create_dir(&dir_b).ok()?;
                symlink(&dir_a, &link).ok()?;
                let link_state = StateDirPath::try_new(link.to_str()?.to_owned()).ok()?;

                let (store, ctx_log, _) =
                    super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                        &link_state,
                        &encoded,
                        &init_ctx,
                        |_| {
                            fs::remove_file(&link).and_then(|()| symlink(&dir_b, &link)).map_err(
                                |err| AppError::Io {
                                    operation: "redirect test symlink",
                                    detail: err.to_string(),
                                },
                            )
                        },
                        |_| Ok(()),
                    )
                    .ok()?;

                let canonical_a = fs::canonicalize(&dir_a).ok()?;
                assert_eq!(store.dir(), canonical_a);
                assert_eq!(ctx_log.dir(), canonical_a);
                assert!(dir_a.join("event_log.jsonl").is_file());
                assert!(dir_a.join("contexts.jsonl").is_file());
                assert!(dir_a.join("plan_bindings.json").is_file());
                assert!(!dir_b.join("event_log.jsonl").exists());
                assert!(!dir_b.join("contexts.jsonl").exists());
                assert!(!dir_b.join("plan_bindings.json").exists());
                drop((store, ctx_log));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn failed_binding_publication_rolls_back_empty_logs_so_fresh_startup_recovers() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("bindings-fail-rollback-logs").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let opts = base_options(plan_path.clone());
                let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                )
                .ok()?;
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
                let init_ctx = super::super::initial_plan_context(&opts).ok()?;

                // 1. Competing plan_bindings.json injected before hard_link fails publication and
                //    rolls back BOTH newly created empty logs while holding their exclusive locks.
                let competed_dir = tmp.path.join("competed-state");
                fs::create_dir(&competed_dir).ok()?;
                let competed_state = tmp.state_dir("competed-state")?;
                let sentinel = br#"{"competing":true}"#;
                let res_competed = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                    &competed_state,
                    &encoded,
                    &init_ctx,
                    |_| Ok(()),
                    |canonical_dir| {
                        fs::write(canonical_dir.join("plan_bindings.json"), sentinel).map_err(
                            |err| AppError::Io {
                                operation: "inject competing bindings",
                                detail: err.to_string(),
                            },
                        )
                    },
                );
                assert!(matches!(
                    res_competed,
                    Err(AppError::Io { operation: "atomically publish plan bindings file", .. })
                ));
                assert!(!competed_dir.join("event_log.jsonl").exists());
                assert!(!competed_dir.join("contexts.jsonl").exists());
                assert_eq!(
                    fs::read(competed_dir.join("plan_bindings.json")).ok().as_deref(),
                    Some(&sentinel[..])
                );

                // 2. Transient binding publication I/O failure leaves fresh dir completely empty
                //    so a subsequent fresh execute_plan_with_spawner succeeds cleanly.
                let fresh_dir = tmp.path.join("recoverable-state");
                fs::create_dir(&fresh_dir).ok()?;
                let fresh_state = tmp.state_dir("recoverable-state")?;
                let res_io = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                    &fresh_state,
                    &encoded,
                    &init_ctx,
                    |_| Ok(()),
                    |_| {
                        Err(AppError::Io {
                            operation: "write temporary plan bindings file",
                            detail: "simulated transient disk full".to_owned(),
                        })
                    },
                );
                assert!(matches!(
                    res_io,
                    Err(AppError::Io { operation: "write temporary plan bindings file", .. })
                ));
                assert_eq!(snapshot_dir_contents(&fresh_dir)?, std::collections::BTreeMap::new());

                // Verify Display on LockedOpenError is exercised cleanly.
                let wrapped = super::super::LockedOpenError::from(AppError::Io {
                    operation: "display check",
                    detail: "ok".to_owned(),
                });
                assert_ne!(wrapped.to_string(), "");

                let mut fake = FakeProcessRunner::new();
                fake.push_stdout(agy_ok("recovered"));
                let mut run_opts = base_options(plan_path);
                run_opts.state_dir = Some(fresh_state);
                let out = execute_plan_with_spawner(
                    &run_opts,
                    ThreadedProcessSpawner::new(fake),
                    |_| {},
                    |_| {},
                )
                .ok()?;
                assert!(matches!(out, PlanExecutionOutput::Executed(_)));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn directory_replacement_before_commit_never_splits_or_deletes_other_session() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("dir-replace-before-commit").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let opts = base_options(plan_path.clone());
                let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                )
                .ok()?;
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
                let init_ctx = super::super::initial_plan_context(&opts).ok()?;

                // 1. Pass 47 exact reproduction (populated replacement): rename state -> old,
                //    move populated session into state, let bindings commit run. Replacement
                //    session's logs AND bindings MUST stay 100% byte-for-byte intact!
                let state = tmp.path.join("state");
                let old = tmp.path.join("old");
                let other = tmp.path.join("other");
                fs::create_dir(&state).ok()?;
                fs::create_dir(&other).ok()?;
                let other_ev = b"{\"kind\":\"other-event\"}\n";
                let other_ctx = b"{\"kind\":\"other-context\"}\n";
                let other_bindings = br#"{"other":true}"#;
                fs::write(other.join("event_log.jsonl"), other_ev).ok()?;
                fs::write(other.join("contexts.jsonl"), other_ctx).ok()?;
                fs::write(other.join("plan_bindings.json"), other_bindings).ok()?;

                let state_dir = tmp.state_dir("state")?;
                let res_pop = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                    &state_dir,
                    &encoded,
                    &init_ctx,
                    |_| Ok(()),
                    |canonical_dir| {
                        fs::rename(canonical_dir, &old)
                            .and_then(|()| fs::rename(&other, canonical_dir))
                            .map_err(|err| AppError::Io {
                                operation: "swap test session dir",
                                detail: err.to_string(),
                            })
                    },
                );
                assert!(matches!(
                    res_pop,
                    Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                        symbiote_runtime::StoreError::Backend(ref msg)
                    ))) if msg.contains("removed or replaced")
                        && msg.contains("refused to unlink logs")
                ));
                assert_eq!(
                    fs::read(state.join("event_log.jsonl")).ok().as_deref(),
                    Some(&other_ev[..])
                );
                assert_eq!(
                    fs::read(state.join("contexts.jsonl")).ok().as_deref(),
                    Some(&other_ctx[..])
                );
                assert_eq!(
                    fs::read(state.join("plan_bindings.json")).ok().as_deref(),
                    Some(&other_bindings[..])
                );
                assert!(old.join("event_log.jsonl").is_file());

                // 2. Pass 47 second case (empty replacement): rename state -> old, move empty
                //    dir into state, let bindings commit run -> fails closed with zero split files!
                let state2 = tmp.path.join("state2");
                let old2 = tmp.path.join("old2");
                let empty2 = tmp.path.join("empty2");
                fs::create_dir(&state2).ok()?;
                fs::create_dir(&empty2).ok()?;
                let state_dir2 = tmp.state_dir("state2")?;
                let res_empty = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                    &state_dir2,
                    &encoded,
                    &init_ctx,
                    |_| Ok(()),
                    |canonical_dir| {
                        fs::rename(canonical_dir, &old2)
                            .and_then(|()| fs::rename(&empty2, canonical_dir))
                            .map_err(|err| AppError::Io {
                                operation: "swap empty test session dir",
                                detail: err.to_string(),
                            })
                    },
                );
                assert!(res_empty.is_err());
                assert_eq!(snapshot_dir_contents(&state2)?, std::collections::BTreeMap::new());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn fresh_startup_verifies_logs_before_bindings_and_rolls_back_bindings_on_drift() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("bindings-tx-rollback").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let opts = base_options(plan_path.clone());
                let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                )
                .ok()?;
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
                let init_ctx = super::super::initial_plan_context(&opts).ok()?;

                // 1. Pass 54 P1 #2a: removing event_log.jsonl in before_commit while keeping
                //    the directory intact MUST fail closed BEFORE publishing plan_bindings.json
                //    and roll back contexts.jsonl so zero orphan plan_bindings.json remains!
                let state3 = tmp.path.join("state3-remove-ev");
                fs::create_dir(&state3).ok()?;
                let state_dir3 = tmp.state_dir("state3-remove-ev")?;
                let res_rm_ev = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                    &state_dir3,
                    &encoded,
                    &init_ctx,
                    |_| Ok(()),
                    |canonical_dir| {
                        fs::remove_file(canonical_dir.join("event_log.jsonl")).map_err(|err| {
                            AppError::Io {
                                operation: "remove event log before commit",
                                detail: err.to_string(),
                            }
                        })
                    },
                );
                assert!(matches!(
                    res_rm_ev,
                    Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                        symbiote_runtime::StoreError::Backend(ref msg)
                    ))) if msg.contains("unlinked or replaced")
                ));
                assert_eq!(snapshot_dir_contents(&state3)?, std::collections::BTreeMap::new());

                // 2. Pass 54 P1 #2 + P2 #6: if BOTH logs disappear during bindings dir sync
                //    (after plan_bindings.json is already published), final verification fails,
                //    PublishedPlanBindings::rollback_with removes plan_bindings.json AND
                //    independently fsyncs the directory even when pair rollback unlinks nothing!
                let state4 = tmp.path.join("state4-post-publish-rb");
                fs::create_dir(&state4).ok()?;
                let state_dir4 = tmp.state_dir("state4-post-publish-rb")?;
                let mut bindings_sync_calls = 0usize;
                let res_post_rb =
                    super::super::open_fresh_persistent_logs_and_bindings_with_sync_hook(
                        &state_dir4,
                        &encoded,
                        &init_ctx,
                        || {},
                        |_| Ok(()),
                        |_| Ok(()),
                        |anchor, dir| {
                            bindings_sync_calls += 1;
                            anchor.sync_all(dir)?;
                            if bindings_sync_calls == 1 {
                                fs::remove_file(dir.join("event_log.jsonl"))
                                    .and_then(|()| fs::remove_file(dir.join("contexts.jsonl")))
                                    .map_err(|err| AppError::Io {
                                        operation: "remove both logs during bindings sync",
                                        detail: err.to_string(),
                                    })?;
                            }
                            Ok(())
                        },
                    );
                assert_eq!(bindings_sync_calls, 2);
                assert!(matches!(
                    res_post_rb,
                    Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                        symbiote_runtime::StoreError::Backend(ref msg)
                    ))) if msg.contains("unlinked or replaced")
                ));
                assert_eq!(snapshot_dir_contents(&state4)?, std::collections::BTreeMap::new());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn fresh_startup_surfaces_bindings_rollback_sync_error_on_post_publish_drift() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("bindings-tx-rollback-sync-err").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let opts = base_options(plan_path.clone());
                let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                )
                .ok()?;
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
                let init_ctx = super::super::initial_plan_context(&opts).ok()?;

                let state5 = tmp.path.join("state5-post-publish-rb-sync-err");
                fs::create_dir(&state5).ok()?;
                let state_dir5 = tmp.state_dir("state5-post-publish-rb-sync-err")?;
                let mut sync_calls5 = 0usize;
                let res_post_rb_err =
                    super::super::open_fresh_persistent_logs_and_bindings_with_sync_hook(
                        &state_dir5,
                        &encoded,
                        &init_ctx,
                        || {},
                        |_| Ok(()),
                        |_| Ok(()),
                        |anchor, dir| {
                            sync_calls5 += 1;
                            if sync_calls5 == 1 {
                                anchor.sync_all(dir)?;
                                fs::remove_file(dir.join("event_log.jsonl")).map_err(|err| {
                                    AppError::Io {
                                        operation: "remove event log during bindings sync",
                                        detail: err.to_string(),
                                    }
                                })
                            } else {
                                Err(AppError::Io {
                                    operation: "sync plan bindings directory",
                                    detail: "bindings rollback sync fail".to_owned(),
                                })
                            }
                        },
                    );
                assert_eq!(sync_calls5, 2);
                assert!(matches!(
                    res_post_rb_err,
                    Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                        symbiote_runtime::StoreError::Backend(ref msg)
                    ))) if msg.contains("unlinked or replaced")
                        && msg.contains("failed to roll back commit")
                        && msg.contains("bindings rollback sync fail")
                ));
                assert_eq!(snapshot_dir_contents(&state5)?, std::collections::BTreeMap::new());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn save_plan_bindings_preserves_replaced_target_on_publish_and_rollback() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("bindings-identity-rollback").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let opts = base_options(plan_path.clone());
                let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                )
                .ok()?;
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
                let replacement = br#"{"owner":"replacement"}"#;

                // 1. Swapping tmp_path in before_publish fails closed without publishing or
                //    deleting the replacement file.
                let dir1 = tmp.path.join("swap-tmp");
                fs::create_dir(&dir1).ok()?;
                let anchor1 = super::super::PlanDirAnchor::open(&dir1).ok()?;
                let mut captured_tmp: Option<PathBuf> = None;
                let res1 = super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                    &dir1,
                    &anchor1,
                    &encoded,
                    |tmp_path| {
                        captured_tmp = Some(tmp_path.to_path_buf());
                        drop(fs::remove_file(tmp_path));
                        drop(fs::write(tmp_path, replacement));
                    },
                    super::super::PlanBindingsSaveOps {
                        write_and_sync: super::super::write_and_sync_plan_file,
                        sync_dir: super::super::PlanDirAnchor::sync_all,
                        remove: super::super::remove_plan_path,
                    },
                );
                assert!(matches!(
                    res1,
                    Err(AppError::Io { operation: "atomically publish plan bindings file", ref detail })
                        if detail.contains("unlinked or replaced")
                ));
                assert!(!dir1.join("plan_bindings.json").exists());
                let replaced_tmp = captured_tmp?;
                assert_eq!(fs::read(&replaced_tmp).ok().as_deref(), Some(&replacement[..]));

                // 2. Post-link replacement during tmp unlink fails closed without unlinking target.
                let dir2 = tmp.path.join("swap-post-link");
                fs::create_dir(&dir2).ok()?;
                let anchor2 = super::super::PlanDirAnchor::open(&dir2).ok()?;
                let target2 = dir2.join("plan_bindings.json");
                let res2 = super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                    &dir2,
                    &anchor2,
                    &encoded,
                    |_| {},
                    super::super::PlanBindingsSaveOps {
                        write_and_sync: super::super::write_and_sync_plan_file,
                        sync_dir: super::super::PlanDirAnchor::sync_all,
                        remove: |p: &Path| {
                            fs::remove_file(p)?;
                            fs::remove_file(&target2)?;
                            fs::write(&target2, replacement)
                        },
                    },
                );
                assert!(matches!(
                    res2,
                    Err(AppError::Io { operation: "verify published plan bindings file", ref detail })
                        if detail.contains("unlinked or replaced")
                ));
                assert_eq!(fs::read(&target2).ok().as_deref(), Some(&replacement[..]));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn save_plan_bindings_rejects_target_replaced_during_dir_sync() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("bindings-swap-during-sync").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let opts = base_options(plan_path.clone());
                let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                )
                .ok()?;
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
                let replacement = br#"{"owner":"replacement"}"#;
                let dir3 = tmp.path.join("swap-during-sync");
                fs::create_dir(&dir3).ok()?;
                let anchor3 = super::super::PlanDirAnchor::open(&dir3).ok()?;
                let target3 = dir3.join("plan_bindings.json");
                let res3 = super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                    &dir3,
                    &anchor3,
                    &encoded,
                    |_| {},
                    super::super::PlanBindingsSaveOps {
                        write_and_sync: super::super::write_and_sync_plan_file,
                        sync_dir: |anchor: &super::super::PlanDirAnchor, d: &Path| {
                            anchor.sync_all(d)?;
                            fs::remove_file(&target3)
                                .and_then(|()| fs::write(&target3, replacement))
                                .map_err(|err| AppError::Io {
                                    operation: "swap target during sync",
                                    detail: err.to_string(),
                                })
                        },
                        remove: super::super::remove_plan_path,
                    },
                );
                assert!(matches!(
                    res3,
                    Err(AppError::Io { operation: "verify published plan bindings file", ref detail })
                        if detail.contains("unlinked or replaced")
                ));
                assert_eq!(fs::read(&target3).ok().as_deref(), Some(&replacement[..]));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn save_plan_bindings_rollback_refuses_to_unlink_replaced_target() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("bindings-rollback-owner").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let opts = base_options(plan_path.clone());
                let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                )
                .ok()?;
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
                let replacement = br#"{"owner":"replacement"}"#;

                // 1. Replacing target before sync_dir fails -> rollback refuses to unlink replacement.
                let dir3 = tmp.path.join("swap-sync-rb");
                fs::create_dir(&dir3).ok()?;
                let anchor3 = super::super::PlanDirAnchor::open(&dir3).ok()?;
                let target3 = dir3.join("plan_bindings.json");
                let res3 = super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                    &dir3,
                    &anchor3,
                    &encoded,
                    |_| {},
                    super::super::PlanBindingsSaveOps {
                        write_and_sync: super::super::write_and_sync_plan_file,
                        sync_dir: |_: &super::super::PlanDirAnchor, _: &Path| {
                            drop(fs::remove_file(&target3));
                            drop(fs::write(&target3, replacement));
                            Err(AppError::Io {
                                operation: "sync plan bindings directory",
                                detail: "sync failed".to_owned(),
                            })
                        },
                        remove: super::super::remove_plan_path,
                    },
                );
                assert!(matches!(
                    res3,
                    Err(AppError::Io { operation: "sync plan bindings directory", ref detail })
                        if detail.contains("refused to unlink replaced")
                ));
                assert_eq!(fs::read(&target3).ok().as_deref(), Some(&replacement[..]));

                // 2. Replacing target when tmp unlink fails -> rollback refuses to unlink replacement.
                let dir4 = tmp.path.join("swap-unlink-rb");
                fs::create_dir(&dir4).ok()?;
                let anchor4 = super::super::PlanDirAnchor::open(&dir4).ok()?;
                let target4 = dir4.join("plan_bindings.json");
                let res4 = super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                    &dir4,
                    &anchor4,
                    &encoded,
                    |_| {},
                    super::super::PlanBindingsSaveOps {
                        write_and_sync: super::super::write_and_sync_plan_file,
                        sync_dir: super::super::PlanDirAnchor::sync_all,
                        remove: |_: &Path| {
                            drop(fs::remove_file(&target4));
                            drop(fs::write(&target4, replacement));
                            Err(io::Error::other("tmp unlink failed"))
                        },
                    },
                );
                assert!(matches!(
                    res4,
                    Err(AppError::Io { operation: "remove temporary plan bindings file", ref detail })
                        if detail.contains("refused to unlink replaced")
                ));
                assert_eq!(fs::read(&target4).ok().as_deref(), Some(&replacement[..]));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn rollback_owned_plan_file_skips_dir_sync_when_target_already_missing() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("bindings-rollback-already-missing").ok()?;
                let anchor = super::super::PlanDirAnchor::open(&tmp.path).ok()?;
                let target = tmp.path.join("plan_bindings.json");
                let file = fs::File::create(&target).ok()?;
                let identity = super::super::PlanFileIdentity::from_file_with(
                    &file,
                    &target,
                    fs::File::metadata,
                )
                .ok()?;
                drop(file);
                fs::remove_file(&target).ok()?;
                let mut sync_calls = 0usize;
                let res = super::super::rollback_owned_plan_file_with_sync(
                    &anchor,
                    &tmp.path,
                    identity,
                    &target,
                    &mut super::super::remove_plan_path,
                    &mut |_: &super::super::PlanDirAnchor, _: &Path| {
                        sync_calls += 1;
                        Ok(())
                    },
                );
                assert_eq!(res, Ok(()));
                assert_eq!(sync_calls, 0);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn save_plan_bindings_preserves_replaced_symlink_and_write_fail_dir_swap() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("bindings-symlink-write-swap").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let opts = base_options(plan_path.clone());
                let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                )
                .ok()?;
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
                let replacement = br#"{"owner":"replacement"}"#;

                // 1. Pass 54 P1 #4: replacing plan_bindings.json with a symlink pointing to the
                //    renamed original inode MUST fail identity check and preserve the symlink!
                let dir5 = tmp.path.join("swap-symlink-rb");
                fs::create_dir(&dir5).ok()?;
                let anchor5 = super::super::PlanDirAnchor::open(&dir5).ok()?;
                let target5 = dir5.join("plan_bindings.json");
                let moved5 = dir5.join("plan_bindings.orig");
                let res5 = super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                    &dir5,
                    &anchor5,
                    &encoded,
                    |_| {},
                    super::super::PlanBindingsSaveOps {
                        write_and_sync: super::super::write_and_sync_plan_file,
                        sync_dir: |_: &super::super::PlanDirAnchor, _: &Path| {
                            drop(fs::rename(&target5, &moved5));
                            drop(std::os::unix::fs::symlink(&moved5, &target5));
                            Err(AppError::Io {
                                operation: "sync plan bindings directory",
                                detail: "sync failed after symlink swap".to_owned(),
                            })
                        },
                        remove: super::super::remove_plan_path,
                    },
                );
                assert!(matches!(
                    res5,
                    Err(AppError::Io { operation: "sync plan bindings directory", ref detail })
                        if detail.contains("refused to unlink replaced")
                ));
                assert!(fs::symlink_metadata(&target5).ok()?.file_type().is_symlink());
                assert!(moved5.is_file());

                // 2. Pass 54 P1 #3: replacing the directory during write_and_sync failure MUST
                //    preserve the replacement directory's temp file untouched!
                let dir6 = tmp.path.join("write-fail-dir-swap");
                let old6 = tmp.path.join("write-fail-dir-old");
                let other6 = tmp.path.join("write-fail-dir-other");
                fs::create_dir(&dir6).ok()?;
                fs::create_dir(&other6).ok()?;
                let anchor6 = super::super::PlanDirAnchor::open(&dir6).ok()?;
                let mut replaced_tmp_name6: Option<std::ffi::OsString> = None;
                let res6 = super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                    &dir6,
                    &anchor6,
                    &encoded,
                    |_| {},
                    super::super::PlanBindingsSaveOps {
                        write_and_sync: |_: &mut fs::File, _: &[u8]| {
                            if let Ok(entries) = fs::read_dir(&dir6) {
                                for entry in entries.flatten() {
                                    let name = entry.file_name();
                                    replaced_tmp_name6 = Some(name.clone());
                                    drop(fs::write(other6.join(&name), replacement));
                                }
                            }
                            drop(fs::rename(&dir6, &old6));
                            drop(fs::rename(&other6, &dir6));
                            Err(io::Error::other("write failed mid-swap"))
                        },
                        sync_dir: super::super::PlanDirAnchor::sync_all,
                        remove: super::super::remove_plan_path,
                    },
                );
                assert!(matches!(
                    res6,
                    Err(AppError::Io { operation: "write temporary plan bindings file", ref detail })
                        if detail.contains("write failed mid-swap")
                            && detail.contains("removed or replaced")
                ));
                let tmp_name6 = replaced_tmp_name6?;
                assert_eq!(fs::read(dir6.join(&tmp_name6)).ok().as_deref(), Some(&replacement[..]));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn covers_plan_dir_anchor_and_identity_helper_error_paths() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("plan-anchor-helpers").ok()?;
                let dir = tmp.path.join("state");
                fs::create_dir(&dir).ok()?;
                let meta_ok = fs::metadata(&dir).ok()?;
                assert_eq!(
                    super::super::plan_path_identity_check((0, 0), Ok(meta_ok), &dir, "op"),
                    Ok(super::super::PlanPathIdentityCheck::Mismatch)
                );
                assert_eq!(
                    super::super::plan_path_identity_check(
                        (0, 0),
                        Err(io::Error::new(io::ErrorKind::NotFound, "gone")),
                        &dir,
                        "op",
                    ),
                    Ok(super::super::PlanPathIdentityCheck::Missing)
                );
                assert!(matches!(
                    super::super::plan_path_identity_check(
                        (0, 0),
                        Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
                        &dir,
                        "op",
                    ),
                    Err(AppError::Io { operation: "op", .. })
                ));
                assert!(super::super::PlanDirAnchor::open(&tmp.path.join("missing")).is_err());
                assert!(
                    super::super::PlanDirAnchor::open_with(&dir, fs::File::open, |_| {
                        Err(io::Error::other("meta err"))
                    })
                    .is_err()
                );
                let anchor = super::super::PlanDirAnchor::open(&dir).ok()?;
                let mut rm = super::super::remove_plan_path;
                assert!(
                    super::super::create_temp_plan_bindings_file_with(
                        &anchor,
                        &dir,
                        &dir.join("missing/f.tmp"),
                        |p| fs::OpenOptions::new().create_new(true).write(true).open(p),
                        fs::File::metadata,
                        &mut rm,
                    )
                    .is_err()
                );
                let tmp_meta_path = dir.join("f.tmp");
                assert!(matches!(
                    super::super::create_temp_plan_bindings_file_with(
                        &anchor,
                        &dir,
                        &tmp_meta_path,
                        |p| fs::OpenOptions::new().create_new(true).write(true).open(p),
                        |_| Err(io::Error::other("tmp meta err")),
                        &mut rm,
                    ),
                    Err(AppError::Io { operation: "inspect temporary plan bindings file", ref detail })
                        if detail.contains("tmp meta err")
                ));
                // Pass 54 P2 #5: zero leftover .tmp file after metadata failure!
                assert!(!tmp_meta_path.exists());
                let state_dir = tmp.state_dir("state")?;
                assert!(
                    super::super::open_session_persistence_and_anchor_with(&state_dir, |_| {
                        Err(AppError::Io { operation: "anchor", detail: "fail".to_owned() })
                    })
                    .is_err()
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn covers_uninspected_temp_plan_file_cleanup_branches() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("plan-uninspected-tmp-cleanup").ok()?;
                let dir = tmp.path.join("state");
                fs::create_dir(&dir).ok()?;
                let anchor = super::super::PlanDirAnchor::open(&dir).ok()?;
                let mut rm = super::super::remove_plan_path;
                let other_dir = tmp.path.join("other-state");
                fs::create_dir(&other_dir).ok()?;
                let primary_meta = AppError::Io {
                    operation: "inspect temporary plan bindings file",
                    detail: "primary meta fail".to_owned(),
                };
                assert!(matches!(
                    super::super::cleanup_uninspected_temp_plan_file_for_meta(
                        &anchor,
                        &other_dir,
                        &other_dir.join("f.tmp"),
                        Err(io::Error::new(io::ErrorKind::NotFound, "missing")),
                        primary_meta.clone(),
                        &mut rm,
                    ),
                    AppError::Io { ref detail, .. } if detail.contains("refused to remove")
                ));
                let link_target = dir.join("real.txt");
                fs::write(&link_target, b"real").ok()?;
                let sym_tmp = dir.join("sym.tmp");
                std::os::unix::fs::symlink(&link_target, &sym_tmp).ok()?;
                let sym_meta = fs::symlink_metadata(&sym_tmp).ok()?;
                assert!(matches!(
                    super::super::cleanup_uninspected_temp_plan_file_for_meta(
                        &anchor,
                        &dir,
                        &sym_tmp,
                        Ok(sym_meta),
                        primary_meta.clone(),
                        &mut rm,
                    ),
                    AppError::Io { ref detail, .. } if detail.contains("replaced symlink")
                ));
                assert!(fs::symlink_metadata(&sym_tmp).ok()?.file_type().is_symlink());
                let regular_meta = fs::symlink_metadata(&link_target).ok()?;
                assert!(matches!(
                    super::super::cleanup_uninspected_temp_plan_file_for_meta(
                        &anchor,
                        &dir,
                        &link_target,
                        Ok(regular_meta),
                        primary_meta.clone(),
                        &mut |_: &Path| Err(io::Error::other("unlink denied")),
                    ),
                    AppError::Io { ref detail, .. }
                        if detail.contains("primary meta fail") && detail.contains("unlink denied")
                ));
                assert_eq!(
                    super::super::cleanup_uninspected_temp_plan_file_for_meta(
                        &anchor,
                        &dir,
                        &dir.join("already-gone.tmp"),
                        Err(io::Error::new(io::ErrorKind::NotFound, "gone")),
                        primary_meta.clone(),
                        &mut rm,
                    ),
                    primary_meta
                );
                assert!(matches!(
                    super::super::cleanup_uninspected_temp_plan_file_for_meta(
                        &anchor,
                        &dir,
                        &dir.join("stat-denied.tmp"),
                        Err(io::Error::new(io::ErrorKind::PermissionDenied, "lstat denied")),
                        primary_meta,
                        &mut rm,
                    ),
                    AppError::Io { ref detail, .. } if detail.contains("lstat denied")
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn covers_plan_dir_and_file_identity_check_helper_branches() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("plan-identity-helpers").ok()?;
                let dir = tmp.path.join("state");
                fs::create_dir(&dir).ok()?;
                let anchor = super::super::PlanDirAnchor::open(&dir).ok()?;
                let io_err = AppError::Io { operation: "check", detail: "boom".to_owned() };
                assert!(
                    super::super::ensure_plan_dir_identity_matches(Err(io_err.clone()), &dir)
                        .is_err()
                );
                let mut rm = super::super::remove_plan_path;

                // Pre-link temp verification: Unowned (dir missing), MetadataError + cleanup Ok,
                // MetadataError + cleanup Err.
                let tmp_f1 = dir.join("pre1.tmp");
                let (h1, id1) =
                    super::super::create_temp_plan_bindings_file(&anchor, &dir, &tmp_f1, &mut rm)
                        .ok()?;
                assert!(matches!(
                    super::super::verify_temp_plan_file_with_recovery(
                        &anchor,
                        &dir,
                        id1,
                        Ok(super::super::PlanPathIdentityCheck::Missing),
                        Ok(super::super::PlanPathIdentityCheck::Matches),
                        &tmp_f1,
                        "op",
                        &mut rm,
                    ),
                    Err(AppError::Io { ref detail, .. }) if detail.contains("removed or replaced")
                ));
                assert!(tmp_f1.is_file());
                assert!(matches!(
                    super::super::verify_temp_plan_file_with_recovery(
                        &anchor,
                        &dir,
                        id1,
                        Err(io_err.clone()),
                        Ok(super::super::PlanPathIdentityCheck::Matches),
                        &tmp_f1,
                        "op",
                        &mut rm,
                    ),
                    Err(AppError::Io { operation: "check", ref detail }) if detail == "boom"
                ));
                assert!(!tmp_f1.exists());
                drop(h1);

                let tmp_f2 = dir.join("pre2.tmp");
                let (h2, id2) =
                    super::super::create_temp_plan_bindings_file(&anchor, &dir, &tmp_f2, &mut rm)
                        .ok()?;
                assert!(matches!(
                    super::super::verify_temp_plan_file_with_recovery(
                        &anchor,
                        &dir,
                        id2,
                        Ok(super::super::PlanPathIdentityCheck::Matches),
                        Err(io_err.clone()),
                        &tmp_f2,
                        "op",
                        &mut |_: &Path| Err(io::Error::other("pre cleanup denied")),
                    ),
                    Err(AppError::Io { operation: "op", ref detail })
                        if detail.contains("boom") && detail.contains("pre cleanup denied")
                ));
                drop(h2);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn covers_published_plan_target_recovery_and_owned_remove_branches() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("plan-pub-recovery-helpers").ok()?;
                let dir = tmp.path.join("state");
                fs::create_dir(&dir).ok()?;
                let anchor = super::super::PlanDirAnchor::open(&dir).ok()?;
                let io_err = AppError::Io { operation: "check", detail: "boom".to_owned() };
                let mut rm = super::super::remove_plan_path;
                let mut sd = super::super::PlanDirAnchor::sync_all;

                let pub_f1 = dir.join("pub1.json");
                let (p1, pid1) =
                    super::super::create_temp_plan_bindings_file(&anchor, &dir, &pub_f1, &mut rm)
                        .ok()?;
                assert!(matches!(
                    super::super::verify_published_plan_target_with_recovery(
                        &anchor,
                        &dir,
                        pid1,
                        Ok(super::super::PlanPathIdentityCheck::Matches),
                        Err(io_err.clone()),
                        &pub_f1,
                        "pub-op",
                        &mut rm,
                        &mut sd,
                    ),
                    Err(AppError::Io { operation: "check", ref detail }) if detail == "boom"
                ));
                assert!(!pub_f1.exists());
                drop(p1);

                let pub_f2 = dir.join("pub2.json");
                let (p2, pid2) =
                    super::super::create_temp_plan_bindings_file(&anchor, &dir, &pub_f2, &mut rm)
                        .ok()?;
                assert!(matches!(
                    super::super::verify_published_plan_target_with_recovery(
                        &anchor,
                        &dir,
                        pid2,
                        Err(io_err.clone()),
                        Ok(super::super::PlanPathIdentityCheck::Matches),
                        &pub_f2,
                        "pub-op",
                        &mut |_: &Path| Err(io::Error::other("pub rb denied")),
                        &mut sd,
                    ),
                    Err(AppError::Io { operation: "pub-op", ref detail })
                        if detail.contains("boom") && detail.contains("pub rb denied")
                ));
                drop(p2);
                assert!(
                    super::super::remove_owned_plan_file_for_check(
                        Ok(super::super::PlanPathIdentityCheck::Mismatch),
                        Ok(super::super::PlanPathIdentityCheck::Matches),
                        &dir,
                        &mut rm,
                    )
                    .is_err()
                );
                assert!(
                    super::super::remove_owned_plan_file_for_check(
                        Err(io_err.clone()),
                        Ok(super::super::PlanPathIdentityCheck::Matches),
                        &dir,
                        &mut rm,
                    )
                    .is_err()
                );
                assert_eq!(
                    super::super::remove_owned_plan_file_for_check(
                        Ok(super::super::PlanPathIdentityCheck::Matches),
                        Ok(super::super::PlanPathIdentityCheck::Missing),
                        &dir,
                        &mut rm,
                    ),
                    Ok(false)
                );
                assert!(
                    super::super::remove_owned_plan_file_for_check(
                        Ok(super::super::PlanPathIdentityCheck::Matches),
                        Err(io_err),
                        &dir,
                        &mut rm,
                    )
                    .is_err()
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn mid_flight_durable_budget_drains_healthy_jobs_and_strands_hung_workers() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("budget-drain-unit").ok()?;
                let two_yaml = "\
tasks:
- id: T-A
  title: First task
  status: pending
- id: T-B
  title: Second task
  status: pending
  depends_on:
  - T-A
";
                let plan_path = tmp.write_plan("two.yaml", two_yaml)?;

                // 1. Healthy worker hitting max_ticks=2 while T-A is Submitted drains T-A cleanly,
                //    returns Resumable (rc=3) with zero in-flight jobs, and plain --resume finishes T-B.
                let state_healthy = tmp.state_dir("state-healthy")?;
                let mut healthy_opts = base_options(plan_path.clone());
                healthy_opts.state_dir = Some(state_healthy.clone());
                healthy_opts.max_ticks = MaxTicks::const_new::<2>();
                let mut runner1 = FakeProcessRunner::new();
                runner1.push_stdout(agy_ok("a-drained"));
                assert_eq!(
                    execute_plan_with_spawner(
                        &healthy_opts,
                        ThreadedProcessSpawner::new(runner1),
                        std::thread::sleep,
                        |_| {},
                    ),
                    Err(AppError::TickBudgetExceeded {
                        limit: MaxTicks::const_new::<2>(),
                        resumability: BudgetStopResumability::Resumable,
                    })
                );
                let mut resume_opts = healthy_opts;
                resume_opts.resume = ResumeMode::Resume;
                resume_opts.max_ticks = MaxTicks::const_new::<32>();
                let mut runner2 = FakeProcessRunner::new();
                runner2.push_stdout(agy_ok("b-resumed"));
                assert!(matches!(
                    execute_plan_with_spawner(
                        &resume_opts,
                        ThreadedProcessSpawner::new(runner2),
                        std::thread::sleep,
                        |_| {},
                    ),
                    Ok(PlanExecutionOutput::Executed(_))
                ));

                // 2. Hung worker hitting max_ticks=2 or max_blocked_polls=2 on durable --state-dir
                //    must NEVER return Resumable (rc=3); it returns JobsInDoubt (rc=4).
                let state_hung = tmp.state_dir("state-hung")?;
                let mut hung_opts = base_options(plan_path);
                hung_opts.state_dir = Some(state_hung);
                hung_opts.max_ticks = MaxTicks::const_new::<2>();
                hung_opts.max_blocked_polls = MaxBlockedPolls::const_new::<2>();
                let hung_res =
                    execute_plan_with_spawner(&hung_opts, HangingSpawner, |_| {}, |_| {});
                assert!(matches!(hung_res, Err(AppError::JobsInDoubt(ref j)) if j.len() == 1));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn persists_and_validates_capacity_in_plan_bindings_with_legacy_default() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("capacity-bindings").ok()?;
                let plan_path = tmp.write_plan(
                    "two.yaml",
                    "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n  depends_on:\n  - T-A\n",
                )?;
                let state_dir = tmp.state_dir("state")?;
                let mut opts = base_options(plan_path);
                opts.capacity = Capacity::const_new::<4>();
                opts.state_dir = Some(state_dir.clone());
                opts.max_ticks = MaxTicks::const_new::<1>();
                assert_eq!(
                    execute_plan_with_spawner(
                        &opts,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::TickBudgetExceeded {
                        limit: MaxTicks::const_new::<1>(),
                        resumability: BudgetStopResumability::Resumable,
                    })
                );

                let state_path = Path::new(state_dir.as_str());
                assert_eq!(
                    super::super::load_persisted_plan_capacity(state_path),
                    Capacity::const_new::<4>()
                );
                let bindings_path = state_path.join("plan_bindings.json");
                let mut raw_val =
                    serde_json::from_str::<Value>(&fs::read_to_string(&bindings_path).ok()?)
                        .ok()?;
                assert_eq!(raw_val["capacity"], 4);

                // Omitting capacity (legacy file) defaults to Capacity(1).
                if let Some(obj) = raw_val.as_object_mut() {
                    drop(obj.remove("capacity"));
                }
                fs::write(&bindings_path, serde_json::to_vec(&raw_val).ok()?).ok()?;
                assert_eq!(
                    super::super::load_persisted_plan_capacity(state_path),
                    Capacity::const_new::<1>()
                );

                // Invalid capacity values fail closed on --resume and fall back safely in status loader.
                let mut resume_opts = opts;
                resume_opts.resume = ResumeMode::Resume;
                resume_opts.max_ticks = MaxTicks::const_new::<32>();
                for bad in [Value::Null, serde_json::json!(0), serde_json::json!(2048)] {
                    let mut bad_val = raw_val.clone();
                    if let Some(obj) = bad_val.as_object_mut() {
                        drop(obj.insert("capacity".to_owned(), bad));
                    }
                    fs::write(&bindings_path, serde_json::to_vec(&bad_val).ok()?).ok()?;
                    assert!(matches!(
                        execute_plan_with_spawner(
                            &resume_opts,
                            ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                            |_| {},
                            |_| {},
                        ),
                        Err(AppError::InvalidConfig { field: "state_dir", .. })
                    ));
                    assert_eq!(
                        super::super::load_persisted_plan_capacity(state_path),
                        Capacity::const_new::<1>()
                    );
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[derive(Default)]
        struct PassiveBudgetWorker;

        impl symbiote_runtime::WorkerPort<String> for PassiveBudgetWorker {
            fn dispatch(
                &mut self,
                _job: symbiote_runtime::DispatchedJob<String>,
            ) -> Result<(), symbiote_runtime::WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, _job: symbiote_kernel::JobId) {}

            fn poll_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
                None
            }
        }

        type PassiveBudgetCoordinator = symbiote_runtime::Coordinator<
            String,
            symbiote_runtime::InMemoryEventLogStore,
            symbiote_atlas::InMemoryPatternCatalog<
                symbiote_kernel::CapabilityId,
                symbiote_petri::GuardTag,
            >,
            PassiveBudgetWorker,
            symbiote_runtime::DeterministicEnv,
            symbiote_scheduler::CausalFifoRanker,
        >;

        fn setup_in_doubt_plan_coord(
            tmp: &TempPlanDir,
            name: &str,
            yaml: &str,
            sid: symbiote_kernel::SessionId,
        ) -> Option<(symbiote_plan::CompiledPlan, PassiveBudgetCoordinator)> {
            let path = tmp.write_plan(name, yaml)?;
            let compiled = load_and_compile_plan(&path, PlanFilterMode::Runnable).ok()?;
            let policy = symbiote_scheduler::SchedulerPolicy::new(
                Capacity::const_new::<1>(),
                symbiote_scheduler::CausalFifoRanker,
            );
            let mut coord = symbiote_runtime::Coordinator::new(
                symbiote_runtime::InMemoryEventLogStore::new(),
                symbiote_atlas::InMemoryPatternCatalog::new(),
                PassiveBudgetWorker,
                symbiote_runtime::DeterministicEnv::new(),
                policy,
                symbiote_context::ContextStore::<String>::new(),
            );
            coord
                .start_session(
                    sid,
                    compiled.workflow().clone(),
                    symbiote_context::Context::empty(),
                    symbiote_petri::GuardTag::const_new::<1>(),
                )
                .ok()?;
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(symbiote_runtime::TickKind::Progressed));
            assert!(
                super::super::check_normal_in_doubt_halt(coord.view(), &compiled, &mut |_| {})
                    .is_ok()
            );
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(symbiote_runtime::TickKind::Progressed));
            coord.mark_in_doubt(symbiote_kernel::JobId::const_new::<1>()).ok()?;
            Some((compiled, coord))
        }

        #[test]
        fn classifies_external_and_synthetic_in_doubt_budget_stops() {
            use symbiote_kernel::SessionId;
            use symbiote_scheduler::{CausalFifoRanker, SchedulerPolicy};

            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("budget-stop-classify").ok()?;
                let policy = SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker);

                let (ext_compiled, ext_coord) = setup_in_doubt_plan_coord(
                    &tmp,
                    "ext.yaml",
                    "tasks:\n- id: T-1\n  title: Ext\n  status: pending\n",
                    SessionId::const_new::<1>(),
                )?;
                let ext_stop = super::super::classify_budget_stop(
                    ext_coord.view(),
                    &ext_compiled,
                    policy,
                    true,
                )
                .ok()?;
                assert!(matches!(
                    ext_stop,
                    super::super::BudgetStopDisposition::Stranded(ref list) if list.len() == 1
                ));

                let (fork_compiled, fork_coord) = setup_in_doubt_plan_coord(
                    &tmp,
                    "fork.yaml",
                    "tasks:\n- id: T-1\n  title: A\n  status: pending\n- id: T-2\n  title: B\n  status: pending\n",
                    SessionId::const_new::<2>(),
                )?;
                assert!(
                    super::super::check_normal_in_doubt_halt(
                        fork_coord.view(),
                        &fork_compiled,
                        &mut |_| {}
                    )
                    .is_ok()
                );
                let fork_stop = super::super::classify_budget_stop(
                    fork_coord.view(),
                    &fork_compiled,
                    policy,
                    true,
                )
                .ok()?;
                assert!(matches!(
                    fork_stop,
                    super::super::BudgetStopDisposition::Stopped(BudgetStopResumability::Resumable)
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

#[cfg(test)]
mod proptests {
    use core::fmt::Write as _;
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use proptest::prelude::*;
    use symbiote_adapter_cli::{FakeProcessRunner, ThreadedProcessSpawner};
    use symbiote_scheduler::Capacity;

    use super::{
        BlockedPollCount, MAX_TOTAL_BLOCKED_POLLS, PlanExecutionOutput, build_plan_router,
        compiled_binding_for_job, execute_plan_with_spawner_and_clock, format_fact_progress_ndjson,
        format_fact_progress_ndjson_with_diagnostic, load_and_compile_plan,
    };

    fn execute_plan_with_spawner<S, P, O>(
        options: &RunPlanOptions,
        spawner: S,
        sleep: P,
        progress: O,
    ) -> Result<PlanExecutionOutput, crate::session::AppError>
    where
        S: symbiote_adapter_cli::ProcessSpawner,
        P: FnMut(core::time::Duration),
        O: FnMut(&str),
    {
        execute_plan_with_spawner_and_clock(
            options,
            spawner,
            std::sync::Arc::new(symbiote_runtime::ManualClock::new()),
            sleep,
            progress,
        )
    }
    use crate::cli::{
        CliProviderChoice, ExecutionMode, MaxBlockedPolls, MaxTicks, OutputFormat, PlanFilterMode,
        PlanPath, PollIntervalMs, ResumeMode, RunPlanOptions,
    };

    static PROP_PLAN_COUNTER: AtomicU64 = AtomicU64::new(0);
    const MAX_PROP_PLAN_ATTEMPTS: usize = 64;

    struct PropPlanDir(PathBuf);

    impl PropPlanDir {
        fn new() -> io::Result<Self> {
            Self::create_in(&std::env::temp_dir(), &PROP_PLAN_COUNTER, MAX_PROP_PLAN_ATTEMPTS)
        }

        fn create_in(base: &Path, counter: &AtomicU64, max_attempts: usize) -> io::Result<Self> {
            let pid = std::process::id();
            for _ in 0..max_attempts {
                let seq = counter.fetch_add(1, Ordering::Relaxed);
                let path = base.join(format!("symbiote-plan-prop-{pid}-{seq}"));
                match fs::create_dir(&path) {
                    Ok(()) => return Ok(Self(path)),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err),
                }
            }
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "failed to create exclusive prop plan dir under `{}` after {max_attempts} attempts",
                    base.display()
                ),
            ))
        }
    }

    impl Drop for PropPlanDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    mod blocked_poll_count {
        use super::*;

        mod saturating_new {
            use super::*;

            proptest! {
                #[test]
                fn matches_min_with_domain_cap(raw in any::<u64>()) {
                    let count = BlockedPollCount::saturating_new(raw);
                    prop_assert_eq!(count.into_inner(), raw.min(MAX_TOTAL_BLOCKED_POLLS));
                }
            }
        }
    }

    mod compiled_binding_for_job {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn rejects_non_root_scopes_and_mismatched_capabilities(
                scope_raw in 1u64..=8,
                tr_raw in 1u16..=6,
                cap_raw in prop::option::of(prop_oneof![
                    Just(1u16),
                    Just(2u16),
                    1001u16..=1004,
                    9000u16..=9005,
                ]),
            ) {
                let tmp = PropPlanDir::new();
                prop_assert!(tmp.is_ok());
                if let Ok(tmp) = tmp {
                    let file_path = tmp.0.join("diamond.yaml");
                    let yaml = "\
tasks:
- id: T-A
  title: Branch A
  status: pending
- id: T-B
  title: Branch B
  status: pending
- id: T-C
  title: Merge C
  status: pending
  depends_on:
  - T-A
  - T-B
";
                    prop_assert!(fs::write(&file_path, yaml).is_ok());
                    if let (Some(raw), Ok(scope), Ok(tr)) = (
                        file_path.to_str(),
                        symbiote_kernel::ScopeInstanceId::try_new(scope_raw),
                        symbiote_petri::TransitionId::try_new(tr_raw),
                    ) && let Ok(plan_path) = PlanPath::try_new(raw.to_owned())
                        && let Ok(compiled) =
                            load_and_compile_plan(&plan_path, PlanFilterMode::Runnable)
                    {
                        let cap =
                            cap_raw.and_then(|c| symbiote_kernel::CapabilityId::try_new(c).ok());
                        let actual = compiled_binding_for_job(&compiled, scope, tr, cap);
                        if scope == symbiote_kernel::ROOT_SCOPE_ID {
                            let expected = compiled
                                .binding_for_transition(tr)
                                .filter(|b| cap.is_none_or(|c| b.capability_id() == c));
                            prop_assert_eq!(actual, expected);
                        } else {
                            prop_assert_eq!(actual, None);
                        }
                    }
                }
            }
        }
    }

    mod format_fact_progress_ndjson {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(24))]

            #[test]
            fn emits_null_plan_metadata_for_all_non_root_job_created_facts(
                scope_raw in 1u64..=8,
                tr_raw in 1u16..=6,
            ) {
                let tmp = PropPlanDir::new();
                prop_assert!(tmp.is_ok());
                if let Ok(tmp) = tmp {
                    let file_path = tmp.0.join("diamond.yaml");
                    let yaml = "\
tasks:
- id: T-A
  title: Branch A
  status: pending
- id: T-B
  title: Branch B
  status: pending
";
                    prop_assert!(fs::write(&file_path, yaml).is_ok());
                    let raw = file_path.to_str();
                    let scope = symbiote_kernel::ScopeInstanceId::try_new(scope_raw);
                    let tr = symbiote_petri::TransitionId::try_new(tr_raw);
                    let e1 = symbiote_event_log::EventId::try_new(1, 1);
                    prop_assert!(raw.is_some());
                    prop_assert!(scope.is_ok());
                    prop_assert!(tr.is_ok());
                    prop_assert!(e1.is_ok());
                    if let (Some(raw), Ok(scope), Ok(tr), Ok(e1)) = (raw, scope, tr, e1) {
                        let plan_path = PlanPath::try_new(raw.to_owned());
                        prop_assert!(plan_path.is_ok());
                        if let Ok(plan_path) = plan_path {
                            let compiled =
                                load_and_compile_plan(&plan_path, PlanFilterMode::Runnable);
                            prop_assert!(compiled.is_ok());
                            if let Ok(compiled) = compiled {
                                let tok = symbiote_kernel::KernelToken::new(
                                    e1,
                                    symbiote_context::ContextId::const_new::<1>(),
                                    symbiote_petri::GuardTag::const_new::<1>(),
                                );
                                let mut log = symbiote_event_log::EventLog::new();
                                let accepted = log.restore_accepted(
                                    e1,
                                    symbiote_kernel::Fact::JobCreated {
                                        scope,
                                        revision: symbiote_kernel::INITIAL_REVISION_ID,
                                        job: symbiote_kernel::JobId::const_new::<1>(),
                                        transition: tr,
                                        input_tokens: vec![(
                                            symbiote_petri::PortKind::Dependency,
                                            tok,
                                        )],
                                        causes: vec![],
                                    },
                                );
                                prop_assert!(accepted.is_ok());
                                if let Ok(accepted) = accepted {
                                    let line = format_fact_progress_ndjson(&accepted, &compiled);
                                    prop_assert!(!line.contains('\n'));
                                    let parsed = serde_json::from_str::<serde_json::Value>(&line);
                                    prop_assert!(parsed.is_ok());
                                    if let Ok(val) = parsed {
                                        prop_assert_eq!(val["scope_id"].as_u64(), Some(scope_raw));
                                        prop_assert_eq!(
                                            val["transition_id"].as_u64(),
                                            Some(u64::from(tr_raw))
                                        );
                                        let expected =
                                            compiled_binding_for_job(&compiled, scope, tr, None);
                                        let expected_step_kind =
                                            expected.map_or(serde_json::Value::Null, |b| {
                                                serde_json::Value::String(
                                                    b.kind().as_str().to_owned(),
                                                )
                                            });
                                        let expected_task_id = expected
                                            .and_then(symbiote_plan::TaskBinding::task_id)
                                            .map_or(serde_json::Value::Null, |id| {
                                                serde_json::Value::String(id.as_str().to_owned())
                                            });
                                        prop_assert_eq!(
                                            val.get("step_kind"),
                                            Some(&expected_step_kind)
                                        );
                                        prop_assert_eq!(
                                            val.get("task_id"),
                                            Some(&expected_task_id)
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    mod format_fact_progress_ndjson_with_diagnostic {
        use symbiote_adapter_cli::{
            CliFailureClass, CliFailureDiagnostic, CliFailureSummary, ExitCode, ProcessExit,
        };
        use symbiote_kernel::FailureKind;

        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn emits_structured_failure_fields_for_all_reasons_and_diagnostics(
                reason_idx in 0usize..4,
                class_idx in prop::option::of(0usize..CliFailureClass::members().len()),
                exit_raw in prop::option::of(1u8..=255),
                detail_raw in prop::option::of("[a-zA-Z0-9 _.:/-]{1,40}"),
            ) {
                let tmp = PropPlanDir::new();
                prop_assert!(tmp.is_ok());
                if let Ok(tmp) = tmp {
                    let file_path = tmp.0.join("single.yaml");
                    let yaml = "tasks:\n- id: T-1\n  title: Task 1\n  status: pending\n";
                    prop_assert!(fs::write(&file_path, yaml).is_ok());
                    if let (Some(raw), Ok(e1)) =
                        (file_path.to_str(), symbiote_event_log::EventId::try_new(1, 1))
                        && let Ok(plan_path) = PlanPath::try_new(raw.to_owned())
                        && let Ok(compiled) =
                            load_and_compile_plan(&plan_path, PlanFilterMode::Runnable)
                    {
                        let reason = FailureKind::members()[reason_idx];
                        let diag = class_idx.and_then(|idx| {
                            let class = CliFailureClass::members()[idx];
                            let exit = if class == CliFailureClass::ProcessExit {
                                Some(
                                    exit_raw
                                        .map(ExitCode::new)
                                        .filter(|c| c.as_u8() != 0)
                                        .map_or(ProcessExit::Signaled, ProcessExit::Exited),
                                )
                            } else {
                                None
                            };
                            let detail = detail_raw
                                .as_ref()
                                .and_then(|s| CliFailureSummary::try_new(s.clone()).ok());
                            CliFailureDiagnostic::try_new(class, exit, detail).ok()
                        });
                        let mut log = symbiote_event_log::EventLog::new();
                        if let Ok(accepted) = log.restore_accepted(
                            e1,
                            symbiote_kernel::Fact::JobFailed {
                                job: symbiote_kernel::JobId::const_new::<1>(),
                                reason,
                                causes: vec![],
                            },
                        ) {
                            let line = format_fact_progress_ndjson_with_diagnostic(
                                &accepted,
                                &compiled,
                                diag.as_ref(),
                            );
                            prop_assert!(!line.contains('\n'));
                            let parsed = serde_json::from_str::<serde_json::Value>(&line);
                            prop_assert!(parsed.is_ok());
                            if let Ok(val) = parsed {
                                prop_assert_eq!(val["event"].as_str(), Some("job_failed"));
                                prop_assert_eq!(val["reason"].as_str(), Some(reason.as_str()));
                                let expected_class =
                                    diag.as_ref().map_or(reason.as_str(), |d| d.class().as_str());
                                prop_assert_eq!(val["failure_class"].as_str(), Some(expected_class));
                                let expected_exit = diag
                                    .as_ref()
                                    .and_then(CliFailureDiagnostic::exit)
                                    .and_then(ProcessExit::exit_code)
                                    .map_or(serde_json::Value::Null, |c| {
                                        serde_json::Value::from(u64::from(c.as_u8()))
                                    });
                                prop_assert_eq!(val.get("exit_code"), Some(&expected_exit));
                                prop_assert!(val["diagnostic"].as_str().is_some_and(|s| !s.is_empty()));
                                if let Some(d) = diag.as_ref() {
                                    prop_assert_eq!(val["diagnostic"].as_str(), Some(d.summary()));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    mod build_plan_router {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(12))]

            #[test]
            fn resolves_any_relative_worktree_under_plan_parent_dir(
                wt_name in "wt-[a-z0-9]{1,12}",
            ) {
                let tmp = PropPlanDir::new();
                prop_assert!(tmp.is_ok());
                if let Ok(tmp) = tmp {
                    let plan_dir = tmp.0.join("nested");
                    prop_assert!(fs::create_dir_all(&plan_dir).is_ok());
                    let file_path = plan_dir.join("plan.yaml");
                    let yaml = format!(
                        "tasks:\n- id: T-1\n  title: Task 1\n  status: pending\n  git_worktree_path: {wt_name}\n"
                    );
                    prop_assert!(fs::write(&file_path, yaml).is_ok());
                    if let Some(raw) = file_path.to_str()
                        && let Ok(plan_path) = PlanPath::try_new(raw.to_owned())
                        && let Ok(compiled) =
                            load_and_compile_plan(&plan_path, PlanFilterMode::Runnable)
                    {
                        let res = build_plan_router(&plan_path, &compiled, ExecutionMode::DryRun);
                        prop_assert!(res.is_ok());
                        if let Ok((router, steps)) = res {
                            let canon_plan_dir = fs::canonicalize(&plan_dir);
                            prop_assert!(canon_plan_dir.is_ok());
                            if let Ok(canon_plan_dir) = canon_plan_dir {
                                let expected = canon_plan_dir.join(&wt_name);
                                prop_assert_eq!(
                                    steps[0]
                                        .working_dir()
                                        .map(symbiote_adapter_cli::WorkingDir::as_str),
                                    expected.to_str()
                                );
                            }
                            let root_key = symbiote_adapter_cli::TaskRouteKey::root(
                                steps[0].transition_id(),
                                steps[0].capability_id(),
                            );
                            let child_key = symbiote_adapter_cli::TaskRouteKey::new(
                                symbiote_kernel::ScopeInstanceId::const_new::<2>(),
                                steps[0].transition_id(),
                                steps[0].capability_id(),
                            );
                            prop_assert!(router.get(root_key).is_some());
                            prop_assert_eq!(router.get(child_key), None);
                        }
                    }
                }
            }
        }
    }

    mod execute_plan_with_spawner_and_clock {
        use super::*;

        #[test]
        fn prop_plan_dir_preserves_preexisting_marker_on_collision_and_early_error() {
            let sandbox = PropPlanDir::new();
            assert!(sandbox.is_ok());
            if let Ok(sandbox) = sandbox {
                let pid = std::process::id();
                let colliding = sandbox.0.join(format!("symbiote-plan-prop-{pid}-0"));
                let marker = colliding.join("owner");
                assert!(fs::create_dir(&colliding).is_ok());
                assert!(fs::write(&marker, b"previous owner").is_ok());

                assert!(PropPlanDir::create_in(&sandbox.0, &AtomicU64::new(0), 1).is_err());
                assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

                let owned = PropPlanDir::create_in(&sandbox.0, &AtomicU64::new(0), 4);
                assert!(owned.is_ok());
                if let Ok(dir) = owned {
                    let owned_path = dir.0.clone();
                    let bad_file = owned_path.join("bad.yaml");
                    assert!(fs::write(&bad_file, "not: [valid").is_ok());
                    let raw = bad_file.to_str();
                    assert!(raw.is_some());
                    if let Some(raw) = raw {
                        let plan_path = PlanPath::try_new(raw.to_owned());
                        assert!(plan_path.is_ok());
                        if let Ok(plan_path) = plan_path {
                            assert!(
                                load_and_compile_plan(&plan_path, PlanFilterMode::Runnable)
                                    .is_err()
                            );
                        }
                    }
                    drop(dir);
                    assert!(!owned_path.exists());
                }
                assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(12))]

            #[test]
            fn dry_run_compiles_any_parallel_fan_of_pending_tasks_deterministically(
                count in 1usize..=8,
                cap in 1usize..=8,
            ) {
                let tmp = PropPlanDir::new();
                prop_assert!(tmp.is_ok());
                if let Ok(tmp) = tmp {
                    let mut yaml = String::from("tasks:\n");
                    for idx in 1..=count {
                        let _ = writeln!(yaml, "- id: T-{idx}\n  title: Task {idx}\n  status: pending");
                    }
                    let file_path = tmp.0.join("plan.yaml");
                    prop_assert!(fs::write(&file_path, yaml).is_ok());
                    if let (Some(raw), Ok(capacity)) = (file_path.to_str(), Capacity::try_new(cap))
                        && let Ok(plan_path) = PlanPath::try_new(raw.to_owned())
                    {
                        let base_opts = RunPlanOptions {
                            plan_path,
                            provider: CliProviderChoice::Agy,
                            worker_mode: symbiote_adapter_cli::CliExecutionMode::ReadOnly,
                            model: None,
                            capacity,
                            filter: PlanFilterMode::Runnable,
                            catalog: crate::cli::CatalogMode::None,
                            state_dir: None,
                            resume: ResumeMode::Fresh,
                            execution_mode: ExecutionMode::DryRun,
                            max_ticks: MaxTicks::const_new::<256>(),
                            poll_ms: PollIntervalMs::const_new::<1>(),
                            max_blocked_polls: MaxBlockedPolls::const_new::<100>(),
                            format: OutputFormat::Json,
                        };
                        for (catalog, worker_mode, expect_conflict) in [
                            (
                                crate::cli::CatalogMode::None,
                                symbiote_adapter_cli::CliExecutionMode::ReadOnly,
                                false,
                            ),
                            (
                                crate::cli::CatalogMode::None,
                                symbiote_adapter_cli::CliExecutionMode::WorkspaceWrite,
                                false,
                            ),
                            (
                                crate::cli::CatalogMode::Starter,
                                symbiote_adapter_cli::CliExecutionMode::ReadOnly,
                                false,
                            ),
                            (
                                crate::cli::CatalogMode::Starter,
                                symbiote_adapter_cli::CliExecutionMode::WorkspaceWrite,
                                true,
                            ),
                        ] {
                            let case_opts =
                                RunPlanOptions { worker_mode, catalog, ..base_opts.clone() };
                            let out = execute_plan_with_spawner(
                                &case_opts,
                                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                                |_| {},
                                |_| {},
                            );
                            if expect_conflict {
                                let is_catalog_err = matches!(
                                    out,
                                    Err(crate::AppError::InvalidConfig { field: "catalog", .. })
                                );
                                prop_assert!(is_catalog_err);
                            } else {
                                prop_assert!(out.is_ok());
                                if let Ok(PlanExecutionOutput::DryRun(dry)) = out {
                                    prop_assert_eq!(dry.task_count.into_inner(), count);
                                    let expected_synthetic = usize::from(count > 1) * 2;
                                    prop_assert_eq!(
                                        dry.transition_count.into_inner(),
                                        count + expected_synthetic
                                    );
                                    prop_assert_eq!(dry.has_plan_fork.is_present(), count > 1);
                                    prop_assert_eq!(dry.has_plan_join.is_present(), count > 1);
                                }
                            }
                        }
                    }
                }
            }

            #[test]
            fn failed_fresh_binding_commit_rolls_back_empty_logs_for_any_task_count(
                count in 1usize..=4,
                fail_commit in any::<bool>(),
            ) {
                let Ok(tmp) = PropPlanDir::new() else {
                    return Err(TestCaseError::fail("failed to create PropPlanDir"));
                };
                let mut yaml = String::from("tasks:\n");
                for idx in 1..=count {
                    let _ = writeln!(yaml, "- id: T-{idx}\n  title: Task {idx}\n  status: pending");
                }
                let file_path = tmp.0.join("plan.yaml");
                prop_assert!(fs::write(&file_path, yaml).is_ok());
                let Some(raw) = file_path.to_str() else {
                    return Err(TestCaseError::fail("non-UTF-8 plan path"));
                };
                let Ok(plan_path) = PlanPath::try_new(raw.to_owned()) else {
                    return Err(TestCaseError::fail("invalid PlanPath"));
                };
                let state_path = tmp.0.join("state");
                prop_assert!(fs::create_dir(&state_path).is_ok());
                let Some(state_raw) = state_path.to_str() else {
                    return Err(TestCaseError::fail("non-UTF-8 state path"));
                };
                let Ok(state_dir) = crate::cli::StateDirPath::try_new(state_raw.to_owned()) else {
                    return Err(TestCaseError::fail("invalid StateDirPath"));
                };
                let opts = RunPlanOptions {
                    plan_path: plan_path.clone(),
                    provider: CliProviderChoice::Agy,
                    worker_mode: symbiote_adapter_cli::CliExecutionMode::ReadOnly,
                    model: None,
                    capacity: Capacity::const_new::<1>(),
                    filter: PlanFilterMode::Runnable,
                    catalog: crate::cli::CatalogMode::None,
                    state_dir: Some(state_dir.clone()),
                    resume: ResumeMode::Fresh,
                    execution_mode: ExecutionMode::Execute,
                    max_ticks: MaxTicks::const_new::<256>(),
                    poll_ms: PollIntervalMs::const_new::<1>(),
                    max_blocked_polls: MaxBlockedPolls::const_new::<100>(),
                    format: OutputFormat::Json,
                };
                let Ok(compiled) = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable)
                else {
                    return Err(TestCaseError::fail("failed to compile plan"));
                };
                let Ok((_, steps, base_dir)) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                ) else {
                    return Err(TestCaseError::fail("failed to build plan router"));
                };
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                let Ok(encoded) = super::super::SerializedPlanBindings::try_encode(&bindings)
                else {
                    return Err(TestCaseError::fail("failed to encode bindings"));
                };
                let Ok(init_ctx) = super::super::initial_plan_context(&opts) else {
                    return Err(TestCaseError::fail("failed to build initial context"));
                };

                let res = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                    &state_dir,
                    &encoded,
                    &init_ctx,
                    |_| Ok(()),
                    |_| {
                        if fail_commit {
                            Err(crate::session::AppError::Io {
                                operation: "simulated commit",
                                detail: "injected failure".to_owned(),
                            })
                        } else {
                            Ok(())
                        }
                    },
                );
                if fail_commit {
                    prop_assert!(res.is_err());
                    prop_assert!(!state_path.join("event_log.jsonl").exists());
                    prop_assert!(!state_path.join("contexts.jsonl").exists());
                    prop_assert!(!state_path.join("plan_bindings.json").exists());
                } else {
                    let Ok((store, ctx_log, _)) = res else {
                        return Err(TestCaseError::fail("expected fresh open to succeed"));
                    };
                    prop_assert!(state_path.join("event_log.jsonl").is_file());
                    prop_assert!(state_path.join("contexts.jsonl").is_file());
                    prop_assert!(state_path.join("plan_bindings.json").is_file());
                    drop((store, ctx_log));
                }
            }

            #[test]
            fn persisted_plan_bindings_catalog_rejects_null_and_unknown_values(
                unknown in "[a-z0-9_-]{1,20}".prop_filter(
                    "exclude valid catalog modes",
                    |s| s != "none" && s != "starter"
                ),
            ) {
                let omitted = r#"{"filter":"runnable","bindings":[]}"#;
                let parsed_omitted: Result<super::super::PersistedPlanBindings, _> =
                    serde_json::from_str(omitted);
                prop_assert!(parsed_omitted.is_ok());
                if let Ok(bindings) = parsed_omitted {
                    prop_assert_eq!(bindings.catalog, crate::cli::CatalogMode::None);
                }

                let explicit_null = r#"{"filter":"runnable","catalog":null,"bindings":[]}"#;
                prop_assert!(
                    serde_json::from_str::<super::super::PersistedPlanBindings>(explicit_null)
                        .is_err()
                );

                let bad_json = format!(
                    "{{\"filter\":\"runnable\",\"catalog\":\"{unknown}\",\"bindings\":[]}}"
                );
                prop_assert!(
                    serde_json::from_str::<super::super::PersistedPlanBindings>(&bad_json).is_err()
                );

                for &mode in crate::cli::CatalogMode::members() {
                    let valid_json = format!(
                        "{{\"filter\":\"runnable\",\"catalog\":\"{}\",\"bindings\":[]}}",
                        mode.as_str()
                    );
                    let decoded: Result<super::super::PersistedPlanBindings, _> =
                        serde_json::from_str(&valid_json);
                    prop_assert_eq!(decoded.ok().map(|b| b.catalog), Some(mode));
                }
            }

            #[cfg(unix)]
            #[test]
            fn directory_replacement_before_commit_preserves_any_replacement_session(
                populated in any::<bool>(),
                sentinel in "[a-z0-9]{4,24}",
            ) {
                let Ok(tmp) = PropPlanDir::new() else {
                    return Err(TestCaseError::fail("failed to create PropPlanDir"));
                };
                let file_path = tmp.0.join("plan.yaml");
                prop_assert!(
                    fs::write(&file_path, "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n")
                        .is_ok()
                );
                let Some(raw) = file_path.to_str() else {
                    return Err(TestCaseError::fail("non-UTF-8 plan path"));
                };
                let Ok(plan_path) = PlanPath::try_new(raw.to_owned()) else {
                    return Err(TestCaseError::fail("invalid PlanPath"));
                };
                let state_path = tmp.0.join("state");
                let old_path = tmp.0.join("old");
                let other_path = tmp.0.join("other");
                prop_assert!(fs::create_dir(&state_path).is_ok());
                prop_assert!(fs::create_dir(&other_path).is_ok());
                let ev_bytes = format!("{{\"sentinel\":\"{sentinel}-ev\"}}\n").into_bytes();
                let ctx_bytes = format!("{{\"sentinel\":\"{sentinel}-ctx\"}}\n").into_bytes();
                let bind_bytes = format!("{{\"sentinel\":\"{sentinel}-bind\"}}").into_bytes();
                if populated {
                    prop_assert!(fs::write(other_path.join("event_log.jsonl"), &ev_bytes).is_ok());
                    prop_assert!(fs::write(other_path.join("contexts.jsonl"), &ctx_bytes).is_ok());
                    prop_assert!(
                        fs::write(other_path.join("plan_bindings.json"), &bind_bytes).is_ok()
                    );
                }
                let Some(state_raw) = state_path.to_str() else {
                    return Err(TestCaseError::fail("non-UTF-8 state path"));
                };
                let Ok(state_dir) = crate::cli::StateDirPath::try_new(state_raw.to_owned()) else {
                    return Err(TestCaseError::fail("invalid StateDirPath"));
                };
                let opts = RunPlanOptions {
                    plan_path: plan_path.clone(),
                    provider: CliProviderChoice::Agy,
                    worker_mode: symbiote_adapter_cli::CliExecutionMode::ReadOnly,
                    model: None,
                    capacity: Capacity::const_new::<1>(),
                    filter: PlanFilterMode::Runnable,
                    catalog: crate::cli::CatalogMode::None,
                    state_dir: Some(state_dir.clone()),
                    resume: ResumeMode::Fresh,
                    execution_mode: ExecutionMode::Execute,
                    max_ticks: MaxTicks::const_new::<256>(),
                    poll_ms: PollIntervalMs::const_new::<1>(),
                    max_blocked_polls: MaxBlockedPolls::const_new::<100>(),
                    format: OutputFormat::Json,
                };
                let Ok(compiled) = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable)
                else {
                    return Err(TestCaseError::fail("failed to compile plan"));
                };
                let Ok((_, steps, base_dir)) = super::super::build_plan_router_with_base(
                    &plan_path,
                    &compiled,
                    ExecutionMode::Execute,
                ) else {
                    return Err(TestCaseError::fail("failed to build plan router"));
                };
                let bindings = super::super::build_persisted_plan_bindings(
                    &compiled, &steps, &opts, &base_dir,
                );
                let Ok(encoded) = super::super::SerializedPlanBindings::try_encode(&bindings)
                else {
                    return Err(TestCaseError::fail("failed to encode bindings"));
                };
                let Ok(init_ctx) = super::super::initial_plan_context(&opts) else {
                    return Err(TestCaseError::fail("failed to build initial context"));
                };
                let res = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                    &state_dir,
                    &encoded,
                    &init_ctx,
                    |_| Ok(()),
                    |canonical_dir| {
                        fs::rename(canonical_dir, &old_path)
                            .and_then(|()| fs::rename(&other_path, canonical_dir))
                            .map_err(|err| crate::session::AppError::Io {
                                operation: "swap prop dir",
                                detail: err.to_string(),
                            })
                    },
                );
                prop_assert!(res.is_err());
                if populated {
                    prop_assert_eq!(fs::read(state_path.join("event_log.jsonl")).ok(), Some(ev_bytes));
                    prop_assert_eq!(fs::read(state_path.join("contexts.jsonl")).ok(), Some(ctx_bytes));
                    prop_assert_eq!(
                        fs::read(state_path.join("plan_bindings.json")).ok(),
                        Some(bind_bytes)
                    );
                } else {
                    prop_assert!(!state_path.join("event_log.jsonl").exists());
                    prop_assert!(!state_path.join("contexts.jsonl").exists());
                    prop_assert!(!state_path.join("plan_bindings.json").exists());
                }
            }

            #[test]
            fn pinned_worktree_spawner_deducts_validation_delay_and_rejects_exhaustion(
                budget_ms in 0u64..=2_000,
                delay_ms in 0u64..=2_000,
            ) {
                use symbiote_adapter_cli::{
                    CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ProcessError,
                    ProcessExit, ProcessOutput, ProcessSpawner, ProgramName, SpawnedProcess,
                };

                struct PropPinnedProc;

                impl SpawnedProcess for PropPinnedProc {
                    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                        Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new())))
                    }

                    fn kill(&mut self) -> Result<(), ProcessError> {
                        Ok(())
                    }
                }

                #[derive(Default)]
                struct PropPinnedSpy {
                    observed_budget_ms: Option<u64>,
                }

                impl ProcessSpawner for PropPinnedSpy {
                    type Handle = PropPinnedProc;

                    fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                        Ok(PropPinnedProc)
                    }

                    fn spawn_with_budget(
                        &mut self,
                        _spec: &CommandSpec,
                        _timeout: CliTimeoutSecs,
                        budget_ms: u64,
                    ) -> Result<Self::Handle, ProcessError> {
                        self.observed_budget_ms = Some(budget_ms);
                        Ok(PropPinnedProc)
                    }
                }

                struct PropSteppingClock {
                    clock: std::sync::Arc<symbiote_runtime::ManualClock>,
                    step_ms: u64,
                    calls: std::sync::atomic::AtomicUsize,
                }

                impl symbiote_runtime::ClockPort for PropSteppingClock {
                    fn now(&self) -> symbiote_runtime::MonotonicInstant {
                        let idx = self.calls.fetch_add(1, Ordering::AcqRel);
                        if idx % 2 == 1 && self.step_ms > 0 {
                            let _ = self.clock.advance_millis(self.step_ms);
                        }
                        self.clock.now()
                    }

                    fn now_epoch_millis(&self) -> symbiote_kernel::EpochMillis {
                        self.clock.now_epoch_millis()
                    }

                    fn sleep(&self, duration: core::time::Duration) {
                        self.clock.sleep(duration);
                    }
                }

                if let Ok(program) = ProgramName::try_new("agy".to_owned()) {
                    let spec = CommandSpec {
                        program,
                        args: CommandArgs::empty(),
                        stdin: CommandStdin::empty(),
                        working_dir: None,
                    };
                    let clock = std::sync::Arc::new(symbiote_runtime::ManualClock::new());
                    let mut pinned = super::super::PinnedWorktreeSpawner::new(
                        PropPinnedSpy::default(),
                        PropSteppingClock {
                            clock,
                            step_ms: delay_ms,
                            calls: std::sync::atomic::AtomicUsize::new(0),
                        },
                    );
                    let limit = CliTimeoutSecs::const_new::<5>();
                    let res = pinned.spawn_with_budget(&spec, limit, budget_ms);
                    let remaining = budget_ms.saturating_sub(delay_ms);
                    if remaining == 0 {
                        let is_timeout = matches!(res, Err(ProcessError::TimedOut { .. }));
                        prop_assert!(is_timeout);
                        prop_assert_eq!(pinned.inner.observed_budget_ms, None);
                    } else {
                        prop_assert!(res.is_ok());
                        prop_assert_eq!(pinned.inner.observed_budget_ms, Some(remaining));
                    }
                }
            }
        }
    }
}
