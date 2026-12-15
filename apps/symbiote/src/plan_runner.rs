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
    FileEventLogStore, FormatVersion, FormatVersionProbeError, InMemoryEventLogStore,
    NoopContextSink, PersistedArtifactKind, RuntimeError, SessionPersistence, TickMode,
    TickOutcome, probe_json_format_version,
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
    #[serde(default = "FormatVersion::legacy_v0")]
    format_version: FormatVersion,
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
        format_version: FormatVersion::CURRENT,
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

fn decode_plan_bindings_bytes(
    bytes: &[u8],
    path: &Path,
) -> Result<PersistedPlanBindings, AppError> {
    let _format_version = probe_json_format_version(bytes, PersistedArtifactKind::PlanBindings)
        .map_err(|err| match err {
            FormatVersionProbeError::Unsupported(unsupported) => {
                AppError::UnsupportedFormatVersion(unsupported)
            }
            FormatVersionProbeError::InvalidField(msg) => AppError::InvalidConfig {
                field: "format_version",
                detail: format!(
                    "corrupt `{PLAN_BINDINGS_FILE_NAME}` at `{}`: {msg}",
                    path.display()
                ),
            },
            FormatVersionProbeError::MalformedJson(msg) => AppError::InvalidConfig {
                field: "state_dir",
                detail: format!(
                    "corrupt `{PLAN_BINDINGS_FILE_NAME}` at `{}`: {msg}",
                    path.display()
                ),
            },
        })?;
    let bindings: PersistedPlanBindings =
        serde_json::from_slice(bytes).map_err(|err| AppError::InvalidConfig {
            field: "state_dir",
            detail: format!("corrupt `{PLAN_BINDINGS_FILE_NAME}` at `{}`: {err}", path.display()),
        })?;
    let _ = bindings.format_version;
    Ok(bindings)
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
    decode_plan_bindings_bytes(&bytes, &path)
}

pub(crate) fn load_persisted_plan_capacity(state_dir: &Path) -> Result<Capacity, AppError> {
    match load_plan_bindings(state_dir) {
        Ok(bindings) => Ok(bindings.capacity),
        Err(
            err @ (AppError::UnsupportedFormatVersion(_)
            | AppError::InvalidConfig { field: "format_version", .. }),
        ) => Err(err),
        Err(_) => Ok(default_legacy_plan_capacity()),
    }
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
#[path = "../tests/unit/plan_runner.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/plan_runner.rs"]
mod proptests;
