//! Plan compilation, dry-run/run summary types, and bounded list wrappers.

use core::fmt;
use core::ops::Deref;
use std::fs::File;
use std::io::Read as _;
use std::path::Path;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, View, int};

use symbiote_adapter_cli::{CliExecutionMode, WorkingDir};
use symbiote_context::Context;
use symbiote_event_log::EventCapacity;
use symbiote_kernel::{CapabilityId, JobId, ScopeInstanceId, SessionId};
use symbiote_petri::TransitionId;
use symbiote_plan::{
    BoundGate, BoundGatePass, BoundTask, CAP_PLAN_FORK, CAP_PLAN_JOIN, CompileMode, CompiledPlan,
    JoinedLeaves, MAX_PLAN_TASKS, MAX_PLAN_YAML_BYTES, PlanStepKind, PlanYaml, TaskAttempt,
    TaskBranch, TaskGraph, TaskId, TaskStatus, TaskTitle, parse_plan_yaml,
};
use symbiote_scheduler::Capacity;

use crate::cli::{CliProviderChoice, PlanFilterMode, PlanPath, ResumeMode, StateDirPath};
#[cfg(doc)]
use crate::execute_plan_with_spawner_and_clock;
use crate::session::{AppError, EventCount, ScopeRollupList};

verin::verus! {
    /// Maximum number of compiled transitions permitted in a [`CompiledStepList`]
    /// (`MAX_PLAN_TASKS + 2`: real tasks plus optional synthetic `PlanFork` and `PlanJoin`).
    pub const MAX_COMPILED_STEPS: usize = 1_026;

    /// Maximum number of [`InDoubtJobSummary`] entries permitted in an [`InDoubtJobList`]
    /// (`65_536`), derived from [`EventCapacity::MAX`].
    const MAX_IN_DOUBT_JOBS: usize = 65_536;

    /// Maximum total `TickKind::Blocked` polls tracked across all waits (`10_000_000_000`).
    pub const MAX_TOTAL_BLOCKED_POLLS: u64 = 10_000_000_000;

    /// Formal proof that the worst-case product of `(MAX_SESSION_TICKS + 1)` and
    /// `MAX_BLOCKED_POLLS` fits inside [`MAX_TOTAL_BLOCKED_POLLS`] (`PROOF-CANDIDATE-004`),
    /// so every single blocked-poll increment within budget succeeds via
    /// [`BlockedPollCount::checked_increment`] without saturation.
    proof fn lemma_max_blocked_polls_product_fits()
        ensures
            ((crate::cli::MAX_SESSION_TICKS as u64) + 1) * (crate::cli::MAX_BLOCKED_POLLS as u64)
                <= MAX_TOTAL_BLOCKED_POLLS,
            (crate::cli::MAX_SESSION_TICKS as u64) * (crate::cli::MAX_BLOCKED_POLLS as u64)
                <= MAX_TOTAL_BLOCKED_POLLS,
    {
        crate::cli::lemma_cli_defaults_in_bounds();
        assert(
            ((crate::cli::MAX_SESSION_TICKS as u64) + 1) * (crate::cli::MAX_BLOCKED_POLLS as u64)
                == 1_728_172_800u64
        ) by (compute_only);
    }

    /// Formal proof that compiled plan transition bindings (at most
    /// `PETRI_MAX_TRANSITIONS == 1_024`) and in-doubt jobs (at most
    /// `EventCapacity::MAX == 65_536`) always fit inside their bounded list caps.
    proof fn lemma_compiled_steps_and_in_doubt_caps_hold(
        compiled_transitions: usize,
        in_doubt_jobs: usize,
        accepted_events: usize,
    )
        requires
            compiled_transitions <= 1_024,
            in_doubt_jobs <= accepted_events,
            accepted_events <= MAX_IN_DOUBT_JOBS,
        ensures
            compiled_transitions <= MAX_COMPILED_STEPS,
            in_doubt_jobs <= MAX_IN_DOUBT_JOBS,
    {
    }
}

const _: () = assert!(
    MAX_COMPILED_STEPS == MAX_PLAN_TASKS + 2,
    "MAX_COMPILED_STEPS must equal MAX_PLAN_TASKS + 2"
);

const _: () = assert!(
    MAX_IN_DOUBT_JOBS == EventCapacity::MAX.as_usize(),
    "MAX_IN_DOUBT_JOBS must match EventCapacity::MAX"
);

/// Bounded total count of `TickKind::Blocked` wait polls across a `run-plan` invocation
/// (`0..=10_000_000_000`), accommodating up to `MaxTicks` (`10_000`) consecutive
/// `MaxBlockedPolls` (`172_800`) waits without overflowing [`EventCount`].
#[verin::domain(0..=10_000_000_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockedPollCount(u64);

impl BlockedPollCount {
    /// Zero blocked polls (`0`).
    pub const ZERO: Self = Self::const_new::<0>();
}

impl Default for BlockedPollCount {
    #[inline]
    fn default() -> Self {
        Self::ZERO
    }
}

verin::verus! {
    impl BlockedPollCount {
        /// Return the underlying bounded total blocked-poll count (`0..=10_000_000_000`).
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                out <= MAX_TOTAL_BLOCKED_POLLS,
        {
            *self.as_inner()
        }

        /// Advance this [`BlockedPollCount`] by one poll without silent saturation,
        /// returning `None` if the counter is already at [`MAX_TOTAL_BLOCKED_POLLS`].
        #[inline]
        #[must_use]
        pub const fn checked_increment(self) -> (out: Option<Self>)
            ensures
                (self@ < MAX_TOTAL_BLOCKED_POLLS) <==> out is Some,
                out matches Some(next) ==> next@ == self@ + 1,
        {
            match Self::try_new(*self.as_inner() + 1) {
                Ok(next) => Some(next),
                Err(_) => None,
            }
        }
    }

    /// Prove that incrementing a [`BlockedPollCount`] strictly below any valid
    /// `(max_ticks + 1) * max_blocked_polls` budget bound always stays strictly
    /// below [`MAX_TOTAL_BLOCKED_POLLS`] so [`BlockedPollCount::checked_increment`]
    /// succeeds without silent saturation.
    pub proof fn lemma_checked_increment_within_budget(
        current: BlockedPollCount,
        max_ticks: int,
        max_blocked_polls: int,
    )
        requires
            1 <= max_ticks <= crate::cli::MAX_SESSION_TICKS,
            1 <= max_blocked_polls <= crate::cli::MAX_BLOCKED_POLLS,
            (current@ as int) < (max_ticks + 1) * max_blocked_polls,
        ensures
            current@ < MAX_TOTAL_BLOCKED_POLLS,
    {
        lemma_max_blocked_polls_product_fits();
        assert(
            (max_ticks + 1) * max_blocked_polls
                <= ((crate::cli::MAX_SESSION_TICKS as int) + 1)
                    * (crate::cli::MAX_BLOCKED_POLLS as int)
        ) by (nonlinear_arith)
            requires
                1 <= max_ticks <= crate::cli::MAX_SESSION_TICKS,
                1 <= max_blocked_polls <= crate::cli::MAX_BLOCKED_POLLS;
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

verin::verus! {
    impl SyntheticStepPresence {
        /// Convert a boolean presence indicator into [`SyntheticStepPresence`].
        #[inline]
        #[must_use]
        pub(crate) const fn from_present(present: bool) -> (out: Self)
            ensures
                out == Self::Present <==> present,
                out == Self::Absent <==> !present,
        {
            if present { Self::Present } else { Self::Absent }
        }

        /// Return `true` when this synthetic transition is present.
        #[inline]
        #[must_use]
        pub const fn is_present(self) -> (out: bool)
            ensures
                out <==> self == Self::Present,
        {
            matches!(self, Self::Present)
        }
    }

    /// Error returned when a bounded plan summary collection exceeds its capacity.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct BoundedListError {
        pub(super) actual: usize,
        pub(super) max: usize,
    }

    impl BoundedListError {
        /// Ghost view of the rejected item count.
        pub closed spec fn spec_actual(&self) -> usize {
            self.actual
        }

        /// Ghost view of the maximum permitted item count.
        pub closed spec fn spec_max(&self) -> usize {
            self.max
        }

        /// Construct a bounded list error with observed and maximum item counts.
        #[inline]
        #[must_use]
        pub(crate) const fn new(actual: usize, max: usize) -> (out: Self)
            ensures
                out.spec_actual() == actual,
                out.spec_max() == max,
        {
            Self { actual, max }
        }

        /// Return the rejected item count.
        #[inline]
        #[must_use]
        pub const fn actual(&self) -> (out: usize)
            ensures
                out == self.spec_actual(),
        {
            self.actual
        }

        /// Return the maximum permitted item count.
        #[inline]
        #[must_use]
        pub const fn max(&self) -> (out: usize)
            ensures
                out == self.spec_max(),
        {
            self.max
        }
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
    /// One command that must fail before this task can start.
    GateTrial {
        /// Transition of this command in the compiled plan.
        transition_id: TransitionId,
        /// Capability of this trial.
        capability_id: CapabilityId,
        /// Task that receives the trial output.
        task_id: TaskId,
        /// Working directory shared with the worker.
        working_dir: WorkingDir,
        /// Command to name in diagnostics.
        command: String,
    },
    /// Product-executed external verification gate step (`2025..=3048`).
    Gate {
        /// `TransitionId` inside the compiled `WorkflowNet`.
        transition_id: TransitionId,
        /// Validated gate binding payload (`task_id` and bounded [`TaskAttempt`]).
        gate: BoundGate,
        /// Resolved [`WorkingDir`] where the external gate commands execute.
        working_dir: WorkingDir,
    },
    /// Synthetic pass-through step advancing a passed gate `Token` to task exit (`3049..=4072`).
    GatePass {
        /// `TransitionId` inside the compiled `WorkflowNet`.
        transition_id: TransitionId,
        /// Validated gate-pass binding payload (`task_id` and bounded [`TaskAttempt`]).
        gate_pass: BoundGatePass,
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
            Self::GateTrial { capability_id, .. } => *capability_id,
            Self::Gate { gate, .. } => gate.capability_id(),
            Self::GatePass { gate_pass, .. } => gate_pass.capability_id(),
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
            | Self::GateTrial { transition_id, .. }
            | Self::Gate { transition_id, .. }
            | Self::GatePass { transition_id, .. }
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
            Self::GateTrial { .. } => PlanStepKind::GateTrial,
            Self::Gate { .. } => PlanStepKind::Gate,
            Self::GatePass { .. } => PlanStepKind::GatePass,
            Self::PlanJoin { .. } => PlanStepKind::PlanJoin,
        }
    }

    /// Borrow the validated [`BoundTask`] payload for `Task`, or `None` for other steps.
    #[inline]
    #[must_use]
    pub const fn task(&self) -> Option<&BoundTask> {
        match self {
            Self::Task { task, .. } => Some(task),
            Self::PlanFork { .. }
            | Self::GateTrial { .. }
            | Self::Gate { .. }
            | Self::GatePass { .. }
            | Self::PlanJoin { .. } => None,
        }
    }

    /// Borrow the validated [`JoinedLeaves`] payload for `PlanJoin`, or `None` for other steps.
    #[inline]
    #[must_use]
    pub const fn joined_leaves(&self) -> Option<&JoinedLeaves> {
        match self {
            Self::PlanJoin { leaves, .. } => Some(leaves),
            Self::PlanFork { .. }
            | Self::Task { .. }
            | Self::GateTrial { .. }
            | Self::Gate { .. }
            | Self::GatePass { .. } => None,
        }
    }

    /// Return the bound [`TaskAttempt`] for gate-loop work, gate, or gate-pass steps.
    #[inline]
    #[must_use]
    pub const fn attempt(&self) -> Option<TaskAttempt> {
        match self {
            Self::Task { task, .. } => task.attempt(),
            Self::Gate { gate, .. } => Some(gate.attempt()),
            Self::GatePass { gate_pass, .. } => Some(gate_pass.attempt()),
            Self::PlanFork { .. } | Self::GateTrial { .. } | Self::PlanJoin { .. } => None,
        }
    }

    /// Return the bound [`TaskId`] for `Task`, `GateTrial`, `Gate`, or `GatePass`, or `None` for fork/join.
    #[inline]
    #[must_use]
    pub const fn task_id(&self) -> Option<&TaskId> {
        match self {
            Self::Task { task, .. } => Some(task.task_id()),
            Self::GateTrial { task_id, .. } => Some(task_id),
            Self::Gate { gate, .. } => Some(gate.task_id()),
            Self::GatePass { gate_pass, .. } => Some(gate_pass.task_id()),
            Self::PlanFork { .. } | Self::PlanJoin { .. } => None,
        }
    }

    /// Return the bound [`TaskTitle`] for `Task`, or `None` for non-work steps.
    #[inline]
    #[must_use]
    pub const fn title(&self) -> Option<&TaskTitle> {
        match self {
            Self::Task { task, .. } => Some(task.title()),
            Self::PlanFork { .. }
            | Self::GateTrial { .. }
            | Self::Gate { .. }
            | Self::GatePass { .. }
            | Self::PlanJoin { .. } => None,
        }
    }

    /// Return the bound [`TaskStatus`] for `Task`, or `None` for non-work steps.
    #[inline]
    #[must_use]
    pub const fn status(&self) -> Option<TaskStatus> {
        match self {
            Self::Task { task, .. } => Some(task.status()),
            Self::PlanFork { .. }
            | Self::GateTrial { .. }
            | Self::Gate { .. }
            | Self::GatePass { .. }
            | Self::PlanJoin { .. } => None,
        }
    }

    /// Return the prerequisite [`TaskId`] slice (`depends_on` for `Task`, joined leaves for `PlanJoin`).
    #[inline]
    #[must_use]
    pub fn depends_on(&self) -> &[TaskId] {
        match self {
            Self::PlanFork { .. }
            | Self::GateTrial { .. }
            | Self::Gate { .. }
            | Self::GatePass { .. } => &[],
            Self::Task { task, .. } => task.depends_on(),
            Self::PlanJoin { leaves, .. } => leaves.as_slice(),
        }
    }

    /// Return the optional Git [`TaskBranch`] for `Task`, or `None` for non-work steps.
    #[inline]
    #[must_use]
    pub const fn git_branch(&self) -> Option<&TaskBranch> {
        match self {
            Self::Task { task, .. } => task.git_branch(),
            Self::PlanFork { .. }
            | Self::GateTrial { .. }
            | Self::Gate { .. }
            | Self::GatePass { .. }
            | Self::PlanJoin { .. } => None,
        }
    }

    /// Return the resolved [`WorkingDir`] for `Task`, `GateTrial`, or `Gate`, or `None` for synthetic steps.
    #[inline]
    #[must_use]
    pub const fn working_dir(&self) -> Option<&WorkingDir> {
        match self {
            Self::Task { working_dir, .. }
            | Self::GateTrial { working_dir, .. }
            | Self::Gate { working_dir, .. } => Some(working_dir),
            Self::PlanFork { .. } | Self::GatePass { .. } | Self::PlanJoin { .. } => None,
        }
    }
}

verin::verus! {
    /// Generic Verus-verified bounded list enforcing `items@.len() <= MAX` via
    /// `#[verifier::type_invariant]` for any element type `T`.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct BoundedList<T, const MAX: usize> {
        items: Vec<T>,
    }

    #[cfg(verus_keep_ghost)]
    impl<T, const MAX: usize> View for BoundedList<T, MAX> {
        type V = Seq<T>;

        closed spec fn view(&self) -> Seq<T> {
            self.items@
        }
    }

    impl<T, const MAX: usize> BoundedList<T, MAX> {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.items@.len() <= MAX
        }

        /// Construct an empty [`BoundedList`].
        #[inline]
        #[must_use]
        pub(crate) fn empty() -> (out: Self)
            ensures
                out@.len() == 0,
        {
            Self { items: Vec::new() }
        }

        /// Validate `items.len() <= MAX` and construct a [`BoundedList`].
        pub(crate) fn try_new(items: Vec<T>) -> (out: Result<Self, BoundedListError>)
            ensures
                match out {
                    Ok(valid) => items@.len() <= MAX && valid@ == items@,
                    Err(err) => {
                        items@.len() > MAX
                            && err.spec_actual() == items@.len()
                            && err.spec_max() == MAX
                    }
                },
        {
            if items.len() > MAX {
                return Err(BoundedListError::new(items.len(), MAX));
            }
            Ok(Self { items })
        }

        /// Construct a [`BoundedList`] directly when the caller's derived bound is
        /// proven (`items@.len() <= MAX`), eliminating unreachable error arms.
        #[inline]
        #[must_use]
        pub(crate) fn from_proven_bounded(items: Vec<T>) -> (out: Self)
            requires
                items@.len() <= MAX,
            ensures
                out@ == items@,
                out@.len() <= MAX,
        {
            Self { items }
        }

        /// Borrow the validated element slice, propagating `out@.len() <= MAX`.
        #[inline]
        #[must_use]
        pub(crate) fn as_slice(&self) -> (out: &[T])
            ensures
                out@ == self@,
                out@.len() <= MAX,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.items.as_slice()
        }
    }
}

impl<T: Clone, const MAX: usize> Clone for BoundedList<T, MAX> {
    #[inline]
    fn clone(&self) -> Self {
        Self { items: self.items.clone() }
    }
}

impl<T: core::hash::Hash, const MAX: usize> core::hash::Hash for BoundedList<T, MAX> {
    #[inline]
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.items.hash(state);
    }
}

impl<T, const MAX: usize> Default for BoundedList<T, MAX> {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

/// Bounded collection of [`CompiledStepSummary`] entries (`0..=MAX_COMPILED_STEPS`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompiledStepList {
    inner: BoundedList<CompiledStepSummary, MAX_COMPILED_STEPS>,
}

impl CompiledStepList {
    /// Validate and wrap compiled binding summaries.
    ///
    /// # Errors
    ///
    /// Returns [`BoundedListError`] if `items.len() > MAX_COMPILED_STEPS`.
    pub fn try_new(items: Vec<CompiledStepSummary>) -> Result<Self, BoundedListError> {
        BoundedList::try_new(items).map(|inner| Self { inner })
    }

    /// Construct a [`CompiledStepList`] from compiled plan bindings already proven to
    /// contain at most `PETRI_MAX_TRANSITIONS <= MAX_COMPILED_STEPS` transitions.
    #[inline]
    #[must_use]
    pub(crate) fn from_proven_bounded(items: Vec<CompiledStepSummary>) -> Self {
        Self { inner: BoundedList::from_proven_bounded(items) }
    }

    /// Borrow the validated [`CompiledStepSummary`] slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[CompiledStepSummary] {
        self.inner.as_slice()
    }
}

impl Deref for CompiledStepList {
    type Target = [CompiledStepSummary];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

verin::verus! {
    /// Observable summary of an unowned external `InDoubt` `Job` blocking `Session` completion.
    #[derive(Debug, PartialEq, Eq)]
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
    #[derive(Debug, PartialEq, Eq)]
    pub struct InDoubtJobList {
        items: Vec<InDoubtJobSummary>,
    }

    #[cfg(verus_keep_ghost)]
    impl View for InDoubtJobList {
        type V = Seq<InDoubtJobSummary>;

        closed spec fn view(&self) -> Seq<InDoubtJobSummary> {
            self.items@
        }
    }

    impl InDoubtJobList {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.items@.len() <= MAX_IN_DOUBT_JOBS
        }

        /// Validate and wrap unowned `InDoubt` job summaries.
        ///
        /// # Errors
        ///
        /// Returns [`BoundedListError`] if `items.len() > EventCapacity::MAX`.
        pub fn try_new(items: Vec<InDoubtJobSummary>) -> (out: Result<Self, BoundedListError>)
            ensures
                match out {
                    Ok(valid) => items@.len() <= 65_536 && valid@ == items@,
                    Err(err) => {
                        items@.len() > 65_536
                            && err.spec_actual() == items@.len()
                            && err.spec_max() == 65_536
                    }
                },
        {
            if items.len() > MAX_IN_DOUBT_JOBS {
                return Err(BoundedListError::new(items.len(), MAX_IN_DOUBT_JOBS));
            }
            Ok(Self { items })
        }

        /// Construct an [`InDoubtJobList`] directly when `items` is derived from an
        /// `ExecutionView` bounded by `EventCapacity::MAX` (`65_536`).
        #[inline]
        #[must_use]
        pub(crate) fn from_proven_bounded(items: Vec<InDoubtJobSummary>) -> (out: Self)
            requires
                items@.len() <= 65_536,
            ensures
                out@ == items@,
                out@.len() <= 65_536,
        {
            Self { items }
        }

        /// Borrow the validated [`InDoubtJobSummary`] slice.
        #[inline]
        #[must_use]
        pub fn as_slice(&self) -> (out: &[InDoubtJobSummary])
            ensures
                out@ == self@,
                out@.len() <= 65_536,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.items.as_slice()
        }
    }
}

impl Clone for InDoubtJobSummary {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            job_id: self.job_id,
            scope_id: self.scope_id,
            transition_id: self.transition_id,
            task_id: self.task_id.clone(),
        }
    }
}

impl Clone for InDoubtJobList {
    #[inline]
    fn clone(&self) -> Self {
        Self { items: self.items.clone() }
    }
}

impl Default for InDoubtJobList {
    #[inline]
    fn default() -> Self {
        Self { items: Vec::new() }
    }
}

impl Deref for InDoubtJobList {
    type Target = [InDoubtJobSummary];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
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
    /// Hard limit per try, from which the soft limit is derived.
    pub task_timeout: crate::cli::TaskTimeout,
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

/// Read, bound-check, parse, and compile a `dag-chart` `plan.yaml` file under `mode`.
///
/// # Errors
///
/// Returns [`AppError`] if the file cannot be read, exceeds
/// `MAX_PLAN_YAML_BYTES`, fails UTF-8 or YAML validation, or yields a
/// compilation error under `filter` and `mode`.
pub fn load_and_compile_plan_with_mode(
    plan_path: &PlanPath,
    filter: PlanFilterMode,
    mode: CompileMode,
) -> Result<CompiledPlan, AppError> {
    Ok(load_plan_graph(plan_path)?.compile_with_mode(filter.to_plan_filter(), mode)?)
}

pub(super) fn load_plan_graph(plan_path: &PlanPath) -> Result<TaskGraph, AppError> {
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
    Ok(parse_plan_yaml(&yaml)?)
}

/// Read, bound-check, parse, and compile a `dag-chart` `plan.yaml` file in direct mode.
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
    load_and_compile_plan_with_mode(plan_path, filter, CompileMode::Direct)
}
