//! Deterministic `TaskGraph` to validated `WorkflowNet` compiler and `TaskBinding` catalog.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;
use core::ops::Deref;

use symbiote_kernel::CapabilityId;
use symbiote_petri::{
    DensePlaces, GuardTag, InputPort, MAX_INPUT_PORTS, MAX_OUTPUT_PLACES, MAX_PLACES,
    MAX_TRANSITIONS, PetriNet, PetriNetError, PlaceId, Transition, TransitionError, TransitionId,
    WorkflowNet, WorkflowNetError, dense_transition_ids,
};

use crate::domain::{
    CAP_PLAN_FORK, CAP_PLAN_JOIN, CompileMode, FIRST_GATE_CAPABILITY_ID,
    FIRST_GATE_PASS_CAPABILITY_ID, FIRST_TASK_CAPABILITY_ID, GATE_FAIL_GUARD, GATE_PASS_GUARD,
    LAST_GATE_CAPABILITY_ID, LAST_GATE_PASS_CAPABILITY_ID, LAST_TASK_CAPABILITY_ID,
    MAX_DEPENDS_PER_TASK, MaxTaskTries, PlanFilter, PlanStepKind, PlanTask, TaskAssignee,
    TaskAttempt, TaskBranch, TaskDescription, TaskId, TaskStatus, TaskTitle, TaskTryNumber,
    TaskWorktreePath, WORK_DONE_GUARD,
};
use crate::graph::{Connections, TaskGraph};
use crate::net_size::{
    GateLoopNetSize, NetSize, NetSizeError, OutputPortOverflow, ValidatedOutputPorts,
};
use crate::proofs::gate_trial_capability;

struct OutputPortLimitDisplay<'a> {
    task_id: Option<&'a TaskId>,
    count: usize,
    max: usize,
}

impl fmt::Display for OutputPortLimitDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.task_id {
            Some(id) => write!(
                f,
                "task `{}` has {} direct dependents, maximum is {}",
                id.as_str(),
                self.count,
                self.max
            ),
            None => write!(
                f,
                "{} tasks can start at once, maximum is {}; add a dependency",
                self.count, self.max
            ),
        }
    }
}

/// Rejection returned when compiling a filtered `TaskGraph` into a `WorkflowNet` fails.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CompileError {
    /// Applying `filter` yielded zero tasks to compile.
    #[error("filter `{}` selected zero tasks to compile", .filter.as_str())]
    EmptySubgraph {
        /// Filter that selected zero tasks.
        filter: PlanFilter,
    },
    /// Compiled `WorkflowNet` would require more than `MAX_PLACES` places.
    #[error("compiled plan requires {required} places, exceeding maximum {max}")]
    PlaceLimitExceeded {
        /// Required `Place` count.
        required: usize,
        /// Maximum permitted `Place` count.
        max: usize,
    },
    /// Compiled `WorkflowNet` would require more than `MAX_TRANSITIONS` transitions.
    #[error("compiled plan requires {required} transitions, exceeding maximum {max}")]
    TransitionLimitExceeded {
        /// Required `Transition` count.
        required: usize,
        /// Maximum permitted `Transition` count.
        max: usize,
    },
    /// Synthetic `PlanJoin` requires more than `MAX_INPUT_PORTS` input ports.
    #[error("synthetic plan join requires {count} input ports, exceeding maximum {max}")]
    InputPortLimitExceeded {
        /// Required input port count.
        count: usize,
        /// Maximum permitted input port count.
        max: usize,
    },
    /// A task or synthetic `PlanFork` requires more than `MAX_OUTPUT_PLACES` output places.
    #[error(
        "{}",
        OutputPortLimitDisplay { task_id: .task_id.as_ref(), count: *.count, max: *.max }
    )]
    OutputPortLimitExceeded {
        /// Violating `TaskId`, or `None` when synthetic `PlanFork` exceeded the limit.
        task_id: Option<TaskId>,
        /// Required output place count.
        count: usize,
        /// Maximum permitted output place count.
        max: usize,
    },
    /// Underlying `Transition` validation failed.
    #[error("transition validation failed: {0}")]
    Transition(TransitionError),
    /// Underlying `PetriNet` validation failed.
    #[error("petri net validation failed: {0}")]
    PetriNet(PetriNetError),
    /// Underlying `WorkflowNet` validation failed.
    #[error("workflow net validation failed: {0}")]
    WorkflowNet(WorkflowNetError),
}

/// Rejection returned when constructing or decoding a [`TaskBinding`] violates role invariants.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TaskBindingError {
    /// A synthetic `PlanFork` or `PlanJoin` binding carried the wrong reserved [`CapabilityId`].
    #[error(
        "synthetic `{}` binding requires capability {}, got {}",
        .kind.as_str(),
        .expected.as_u16(),
        .actual.as_u16()
    )]
    InvalidSyntheticCapability {
        /// Expected synthetic [`PlanStepKind`].
        kind: PlanStepKind,
        /// Reserved [`CapabilityId`] required for `kind`.
        expected: CapabilityId,
        /// Supplied [`CapabilityId`].
        actual: CapabilityId,
    },
    /// A `PlanStepKind::Task` binding carried a capability below [`FIRST_TASK_CAPABILITY_ID`].
    #[error(
        "task binding capability {} is below minimum task capability {FIRST_TASK_CAPABILITY_ID}",
        .0.as_u16()
    )]
    ReservedTaskCapability(CapabilityId),
    /// A `PlanStepKind::Task` binding carried a capability above [`LAST_TASK_CAPABILITY_ID`].
    #[error(
        "task binding capability {} exceeds maximum task capability {LAST_TASK_CAPABILITY_ID}",
        .0.as_u16()
    )]
    TaskCapabilityOutOfRange(CapabilityId),
    /// A `PlanStepKind::Gate` binding carried a capability outside `FIRST_GATE_CAPABILITY_ID..=LAST_GATE_CAPABILITY_ID`.
    #[error(
        "gate binding capability {} is outside gate capability range {FIRST_GATE_CAPABILITY_ID}..={LAST_GATE_CAPABILITY_ID}",
        .0.as_u16()
    )]
    GateCapabilityOutOfRange(CapabilityId),
    /// A `PlanStepKind::GatePass` binding carried a capability outside `FIRST_GATE_PASS_CAPABILITY_ID..=LAST_GATE_PASS_CAPABILITY_ID`.
    #[error(
        "gate pass binding capability {} is outside gate pass capability range {FIRST_GATE_PASS_CAPABILITY_ID}..={LAST_GATE_PASS_CAPABILITY_ID}",
        .0.as_u16()
    )]
    GatePassCapabilityOutOfRange(CapabilityId),
    /// A `PlanStepKind::Task` binding declared more than [`MAX_DEPENDS_PER_TASK`] prerequisites.
    #[error(
        "task `{}` declares {count} dependencies, exceeding maximum {max}",
        .task_id.as_str()
    )]
    TooManyDependencies {
        /// Identifier of the violating task.
        task_id: TaskId,
        /// Number of supplied dependencies.
        count: usize,
        /// Maximum permitted dependencies per task.
        max: usize,
    },
    /// A `PlanStepKind::Task` binding listed itself as a prerequisite.
    #[error("task `{}` must not depend on itself", .0.as_str())]
    SelfDependency(TaskId),
    /// A binding repeated the same prerequisite [`TaskId`].
    #[error("binding declares duplicate dependency `{}`", .0.as_str())]
    DuplicateDependency(TaskId),
    /// A `PlanStepKind::PlanJoin` binding declared fewer than two joined leaves.
    #[error("synthetic plan join requires at least 2 leaves, got {count}")]
    TooFewJoinedLeaves {
        /// Number of supplied leaf identifiers.
        count: usize,
    },
    /// A `PlanStepKind::PlanJoin` binding exceeded [`MAX_INPUT_PORTS`] joined leaves.
    #[error("synthetic plan join declares {count} leaves, exceeding maximum {max}")]
    TooManyJoinedLeaves {
        /// Number of supplied leaf identifiers.
        count: usize,
        /// Maximum permitted joined leaves.
        max: usize,
    },
}

/// Validated ordered list of `2..=MAX_INPUT_PORTS` distinct leaf [`TaskId`]s
/// synchronized by a synthetic `PlanJoin` transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinedLeaves {
    leaves: Vec<TaskId>,
}

impl JoinedLeaves {
    /// Validate and wrap `2..=MAX_INPUT_PORTS` distinct leaf [`TaskId`]s.
    ///
    /// # Errors
    ///
    /// Returns [`TaskBindingError`] when `leaves` has fewer than 2 items, exceeds
    /// [`MAX_INPUT_PORTS`], or contains a duplicate [`TaskId`].
    pub fn try_new(leaves: Vec<TaskId>) -> Result<Self, TaskBindingError> {
        if leaves.len() < 2 {
            return Err(TaskBindingError::TooFewJoinedLeaves { count: leaves.len() });
        }
        if leaves.len() > MAX_INPUT_PORTS {
            return Err(TaskBindingError::TooManyJoinedLeaves {
                count: leaves.len(),
                max: MAX_INPUT_PORTS,
            });
        }
        let mut seen = BTreeSet::new();
        for leaf in &leaves {
            if !seen.insert(leaf) {
                return Err(TaskBindingError::DuplicateDependency(leaf.clone()));
            }
        }
        Ok(Self { leaves })
    }

    const fn from_verified_leaves(leaves: Vec<TaskId>) -> Self {
        Self { leaves }
    }

    /// Borrow the validated joined leaf [`TaskId`] slice in canonical port order.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[TaskId] {
        &self.leaves
    }
}

impl Deref for JoinedLeaves {
    type Target = [TaskId];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.leaves
    }
}

/// Validated metadata payload carried exclusively by a compiled `PlanStepKind::Task` binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundTask {
    capability_id: CapabilityId,
    task_id: TaskId,
    title: TaskTitle,
    description: Option<TaskDescription>,
    status: TaskStatus,
    depends_on: Vec<TaskId>,
    git_branch: Option<TaskBranch>,
    git_worktree_path: Option<TaskWorktreePath>,
    assignee: Option<TaskAssignee>,
    attempt: Option<TaskAttempt>,
}

impl BoundTask {
    /// Validate and build a [`BoundTask`] from a `CapabilityId` and [`PlanTask`].
    ///
    /// # Errors
    ///
    /// Returns [`TaskBindingError`] when `capability_id` falls outside
    /// `FIRST_TASK_CAPABILITY_ID..=LAST_TASK_CAPABILITY_ID` (`1001..=2024`)
    /// or `task.depends_on()` violates bound, self-dependency, or uniqueness invariants.
    pub fn try_from_plan_task(
        capability_id: CapabilityId,
        task: &PlanTask,
    ) -> Result<Self, TaskBindingError> {
        if capability_id.as_u16() < FIRST_TASK_CAPABILITY_ID {
            return Err(TaskBindingError::ReservedTaskCapability(capability_id));
        }
        if capability_id.as_u16() > LAST_TASK_CAPABILITY_ID {
            return Err(TaskBindingError::TaskCapabilityOutOfRange(capability_id));
        }
        let deps = task.depends_on();
        if deps.len() > MAX_DEPENDS_PER_TASK {
            return Err(TaskBindingError::TooManyDependencies {
                task_id: task.id().clone(),
                count: deps.len(),
                max: MAX_DEPENDS_PER_TASK,
            });
        }
        let mut seen = BTreeSet::new();
        for dep in deps {
            if dep == task.id() {
                return Err(TaskBindingError::SelfDependency(task.id().clone()));
            }
            if !seen.insert(dep) {
                return Err(TaskBindingError::DuplicateDependency(dep.clone()));
            }
        }
        Ok(Self {
            capability_id,
            task_id: task.id().clone(),
            title: task.title().clone(),
            description: task.description().cloned(),
            status: task.status(),
            depends_on: deps.to_vec(),
            git_branch: task.git_branch().cloned(),
            git_worktree_path: task.git_worktree_path().cloned(),
            assignee: task.assignee().cloned(),
            attempt: None,
        })
    }

    fn from_compiled_task(
        capability_id: CapabilityId,
        task: &PlanTask,
        attempt: Option<TaskAttempt>,
    ) -> Self {
        Self {
            capability_id,
            task_id: task.id().clone(),
            title: task.title().clone(),
            description: task.description().cloned(),
            status: task.status(),
            depends_on: task.depends_on().to_vec(),
            git_branch: task.git_branch().cloned(),
            git_worktree_path: task.git_worktree_path().cloned(),
            assignee: task.assignee().cloned(),
            attempt,
        }
    }

    /// Attach a validated gate-loop [`TaskAttempt`] to this [`BoundTask`].
    #[inline]
    #[must_use]
    pub const fn with_attempt(mut self, attempt: TaskAttempt) -> Self {
        self.attempt = Some(attempt);
        self
    }

    /// Return the optional gate-loop [`TaskAttempt`] (`None` for direct single-transition plans).
    #[inline]
    #[must_use]
    pub const fn attempt(&self) -> Option<TaskAttempt> {
        self.attempt
    }

    /// Return the deterministic task [`CapabilityId`] (`FIRST_TASK_CAPABILITY_ID..=LAST_TASK_CAPABILITY_ID`).
    #[inline]
    #[must_use]
    pub const fn capability_id(&self) -> CapabilityId {
        self.capability_id
    }

    /// Return the required [`TaskId`].
    #[inline]
    #[must_use]
    pub const fn task_id(&self) -> &TaskId {
        &self.task_id
    }

    /// Return the required [`TaskTitle`].
    #[inline]
    #[must_use]
    pub const fn title(&self) -> &TaskTitle {
        &self.title
    }

    /// Return the optional [`TaskDescription`].
    #[inline]
    #[must_use]
    pub const fn description(&self) -> Option<&TaskDescription> {
        self.description.as_ref()
    }

    /// Return the required [`TaskStatus`].
    #[inline]
    #[must_use]
    pub const fn status(&self) -> TaskStatus {
        self.status
    }

    /// Return the in-subgraph prerequisite [`TaskId`] slice in declared port order.
    #[inline]
    #[must_use]
    pub fn depends_on(&self) -> &[TaskId] {
        &self.depends_on
    }

    /// Return the optional [`TaskBranch`].
    #[inline]
    #[must_use]
    pub const fn git_branch(&self) -> Option<&TaskBranch> {
        self.git_branch.as_ref()
    }

    /// Return the optional [`TaskWorktreePath`].
    #[inline]
    #[must_use]
    pub const fn git_worktree_path(&self) -> Option<&TaskWorktreePath> {
        self.git_worktree_path.as_ref()
    }

    /// Return the optional [`TaskAssignee`].
    #[inline]
    #[must_use]
    pub const fn assignee(&self) -> Option<&TaskAssignee> {
        self.assignee.as_ref()
    }
}

/// Validated payload carried by a product-executed `PlanStepKind::Gate` binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundGate {
    capability_id: CapabilityId,
    task_id: TaskId,
    attempt: TaskAttempt,
}

impl BoundGate {
    /// Validate and construct a [`BoundGate`] for `task_id` and `attempt`.
    ///
    /// # Errors
    ///
    /// Returns [`TaskBindingError::GateCapabilityOutOfRange`] when `capability_id` falls
    /// outside `FIRST_GATE_CAPABILITY_ID..=LAST_GATE_CAPABILITY_ID` (`2025..=3048`).
    pub fn try_new(
        capability_id: CapabilityId,
        task_id: TaskId,
        attempt: TaskAttempt,
    ) -> Result<Self, TaskBindingError> {
        let raw = capability_id.as_u16();
        if !(FIRST_GATE_CAPABILITY_ID..=LAST_GATE_CAPABILITY_ID).contains(&raw) {
            return Err(TaskBindingError::GateCapabilityOutOfRange(capability_id));
        }
        Ok(Self { capability_id, task_id, attempt })
    }

    const fn from_compiled(
        capability_id: CapabilityId,
        task_id: TaskId,
        attempt: TaskAttempt,
    ) -> Self {
        Self { capability_id, task_id, attempt }
    }

    /// Return the deterministic gate [`CapabilityId`] (`FIRST_GATE_CAPABILITY_ID..=LAST_GATE_CAPABILITY_ID`).
    #[inline]
    #[must_use]
    pub const fn capability_id(&self) -> CapabilityId {
        self.capability_id
    }

    /// Return the bound [`TaskId`] verified by this gate `Transition`.
    #[inline]
    #[must_use]
    pub const fn task_id(&self) -> &TaskId {
        &self.task_id
    }

    /// Return the bounded [`TaskAttempt`] verified by this gate `Transition`.
    #[inline]
    #[must_use]
    pub const fn attempt(&self) -> TaskAttempt {
        self.attempt
    }
}

/// Validated payload carried by a synthetic `PlanStepKind::GatePass` binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundGatePass {
    capability_id: CapabilityId,
    task_id: TaskId,
    attempt: TaskAttempt,
}

impl BoundGatePass {
    /// Validate and construct a [`BoundGatePass`] for `task_id` and `attempt`.
    ///
    /// # Errors
    ///
    /// Returns [`TaskBindingError::GatePassCapabilityOutOfRange`] when `capability_id` falls
    /// outside `FIRST_GATE_PASS_CAPABILITY_ID..=LAST_GATE_PASS_CAPABILITY_ID` (`3049..=4072`).
    pub fn try_new(
        capability_id: CapabilityId,
        task_id: TaskId,
        attempt: TaskAttempt,
    ) -> Result<Self, TaskBindingError> {
        let raw = capability_id.as_u16();
        if !(FIRST_GATE_PASS_CAPABILITY_ID..=LAST_GATE_PASS_CAPABILITY_ID).contains(&raw) {
            return Err(TaskBindingError::GatePassCapabilityOutOfRange(capability_id));
        }
        Ok(Self { capability_id, task_id, attempt })
    }

    const fn from_compiled(
        capability_id: CapabilityId,
        task_id: TaskId,
        attempt: TaskAttempt,
    ) -> Self {
        Self { capability_id, task_id, attempt }
    }

    /// Return the deterministic gate-pass [`CapabilityId`] (`FIRST_GATE_PASS_CAPABILITY_ID..=LAST_GATE_PASS_CAPABILITY_ID`).
    #[inline]
    #[must_use]
    pub const fn capability_id(&self) -> CapabilityId {
        self.capability_id
    }

    /// Return the bound [`TaskId`] advanced by this gate-pass `Transition`.
    #[inline]
    #[must_use]
    pub const fn task_id(&self) -> &TaskId {
        &self.task_id
    }

    /// Return the bounded [`TaskAttempt`] advanced by this gate-pass `Transition`.
    #[inline]
    #[must_use]
    pub const fn attempt(&self) -> TaskAttempt {
        self.attempt
    }
}

/// Closed role payload inside [`TaskBinding`] where role determines field presence by construction.
///
/// - `PlanFork`: carries zero task metadata and zero prerequisites (`CAP_PLAN_FORK`).
/// - `Task`: carries required `TaskId`, `TaskTitle`, and `TaskStatus` plus optional metadata and attempt.
/// - `GateTrial`: carries only a `TaskId`. Its capability follows from the transition ID.
/// - `Gate`: carries `TaskId` and `TaskAttempt` (`FIRST_GATE_CAPABILITY_ID..=LAST_GATE_CAPABILITY_ID`).
/// - `GatePass`: carries `TaskId` and `TaskAttempt` (`FIRST_GATE_PASS_CAPABILITY_ID..=LAST_GATE_PASS_CAPABILITY_ID`).
/// - `PlanJoin`: carries only `2..=MAX_INPUT_PORTS` distinct joined leaves (`CAP_PLAN_JOIN`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskBindingBody {
    /// Synthetic multi-root `PlanFork` `Transition` (`CAP_PLAN_FORK`).
    PlanFork,
    /// Real compiled `PlanTask` work `Transition` (`1001..=2024`).
    Task(BoundTask),
    /// One marked command, in manifest order, without an attempt number.
    GateTrial(TaskId),
    /// Product-executed external verification gate `Transition` (`2025..=3048`).
    Gate(BoundGate),
    /// Synthetic pass-through `Transition` advancing a passed gate `Token` (`3049..=4072`).
    GatePass(BoundGatePass),
    /// Synthetic multi-leaf `PlanJoin` `Transition` (`CAP_PLAN_JOIN`).
    PlanJoin(JoinedLeaves),
}

/// Deterministic binding between one compiled `Transition` and its closed plan role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskBinding {
    transition_id: TransitionId,
    body: TaskBindingBody,
}

impl TaskBinding {
    /// Construct a synthetic `PlanFork` binding for `transition_id`.
    #[inline]
    #[must_use]
    pub const fn plan_fork(transition_id: TransitionId) -> Self {
        Self { transition_id, body: TaskBindingBody::PlanFork }
    }

    /// Construct a validated `PlanStepKind::Task` binding for `transition_id`.
    #[inline]
    #[must_use]
    pub const fn for_task(transition_id: TransitionId, task: BoundTask) -> Self {
        Self { transition_id, body: TaskBindingBody::Task(task) }
    }

    /// Construct a validated `PlanStepKind::Gate` binding for `transition_id`.
    #[inline]
    #[must_use]
    pub const fn for_gate(transition_id: TransitionId, gate: BoundGate) -> Self {
        Self { transition_id, body: TaskBindingBody::Gate(gate) }
    }

    /// Construct a validated `PlanStepKind::GatePass` binding for `transition_id`.
    #[inline]
    #[must_use]
    pub const fn for_gate_pass(transition_id: TransitionId, gate_pass: BoundGatePass) -> Self {
        Self { transition_id, body: TaskBindingBody::GatePass(gate_pass) }
    }

    /// Construct a synthetic `PlanJoin` binding for `transition_id` and validated `leaves`.
    #[inline]
    #[must_use]
    pub const fn plan_join(transition_id: TransitionId, leaves: JoinedLeaves) -> Self {
        Self { transition_id, body: TaskBindingBody::PlanJoin(leaves) }
    }

    /// Borrow the closed [`TaskBindingBody`] role payload.
    #[inline]
    #[must_use]
    pub const fn body(&self) -> &TaskBindingBody {
        &self.body
    }

    /// Borrow the [`BoundTask`] payload for `PlanStepKind::Task`, or `None` for other roles.
    #[inline]
    #[must_use]
    pub const fn task(&self) -> Option<&BoundTask> {
        match &self.body {
            TaskBindingBody::Task(task) => Some(task),
            TaskBindingBody::PlanFork
            | TaskBindingBody::GateTrial(_)
            | TaskBindingBody::Gate(_)
            | TaskBindingBody::GatePass(_)
            | TaskBindingBody::PlanJoin(_) => None,
        }
    }

    /// Borrow the [`BoundGate`] payload for `PlanStepKind::Gate`, or `None` for other roles.
    #[inline]
    #[must_use]
    pub const fn gate(&self) -> Option<&BoundGate> {
        match &self.body {
            TaskBindingBody::Gate(gate) => Some(gate),
            TaskBindingBody::PlanFork
            | TaskBindingBody::GateTrial(_)
            | TaskBindingBody::Task(_)
            | TaskBindingBody::GatePass(_)
            | TaskBindingBody::PlanJoin(_) => None,
        }
    }

    /// Borrow the [`BoundGatePass`] payload for `PlanStepKind::GatePass`, or `None` for other roles.
    #[inline]
    #[must_use]
    pub const fn gate_pass(&self) -> Option<&BoundGatePass> {
        match &self.body {
            TaskBindingBody::GatePass(gate_pass) => Some(gate_pass),
            TaskBindingBody::PlanFork
            | TaskBindingBody::GateTrial(_)
            | TaskBindingBody::Task(_)
            | TaskBindingBody::Gate(_)
            | TaskBindingBody::PlanJoin(_) => None,
        }
    }

    /// Return the bounded [`TaskAttempt`] for gate-loop work, gate, or gate-pass bindings.
    #[inline]
    #[must_use]
    pub const fn attempt(&self) -> Option<TaskAttempt> {
        match &self.body {
            TaskBindingBody::Task(task) => task.attempt(),
            TaskBindingBody::Gate(gate) => Some(gate.attempt()),
            TaskBindingBody::GatePass(pass) => Some(pass.attempt()),
            TaskBindingBody::PlanFork
            | TaskBindingBody::GateTrial(_)
            | TaskBindingBody::PlanJoin(_) => None,
        }
    }

    /// Return the deterministic [`CapabilityId`] bound to this `Transition`.
    #[inline]
    #[must_use]
    pub fn capability_id(&self) -> CapabilityId {
        match &self.body {
            TaskBindingBody::GateTrial(_) => gate_trial_capability(self.transition_id),
            TaskBindingBody::PlanFork => CAP_PLAN_FORK,
            TaskBindingBody::Task(task) => task.capability_id(),
            TaskBindingBody::Gate(gate) => gate.capability_id(),
            TaskBindingBody::GatePass(pass) => pass.capability_id(),
            TaskBindingBody::PlanJoin(_) => CAP_PLAN_JOIN,
        }
    }

    /// Return the [`TransitionId`] in `CompiledPlan::workflow` bound to this entry.
    #[inline]
    #[must_use]
    pub const fn transition_id(&self) -> TransitionId {
        self.transition_id
    }

    /// Return the [`PlanStepKind`] classifying this compiled `Transition`.
    #[inline]
    #[must_use]
    pub const fn kind(&self) -> PlanStepKind {
        match &self.body {
            TaskBindingBody::PlanFork => PlanStepKind::PlanFork,
            TaskBindingBody::Task(_) => PlanStepKind::Task,
            TaskBindingBody::GateTrial(_) => PlanStepKind::GateTrial,
            TaskBindingBody::Gate(_) => PlanStepKind::Gate,
            TaskBindingBody::GatePass(_) => PlanStepKind::GatePass,
            TaskBindingBody::PlanJoin(_) => PlanStepKind::PlanJoin,
        }
    }

    /// Return the bound [`TaskId`] for `Task`, `GateTrial`, `Gate`, or `GatePass`, or `None` for `PlanFork` / `PlanJoin`.
    #[inline]
    #[must_use]
    pub const fn task_id(&self) -> Option<&TaskId> {
        match &self.body {
            TaskBindingBody::Task(task) => Some(task.task_id()),
            TaskBindingBody::GateTrial(id) => Some(id),
            TaskBindingBody::Gate(gate) => Some(gate.task_id()),
            TaskBindingBody::GatePass(pass) => Some(pass.task_id()),
            TaskBindingBody::PlanFork | TaskBindingBody::PlanJoin(_) => None,
        }
    }

    /// Return the [`TaskTitle`] for `PlanStepKind::Task`, or `None` for non-work bindings.
    #[inline]
    #[must_use]
    pub const fn title(&self) -> Option<&TaskTitle> {
        match &self.body {
            TaskBindingBody::Task(task) => Some(task.title()),
            TaskBindingBody::PlanFork
            | TaskBindingBody::GateTrial(_)
            | TaskBindingBody::Gate(_)
            | TaskBindingBody::GatePass(_)
            | TaskBindingBody::PlanJoin(_) => None,
        }
    }

    /// Return the optional [`TaskDescription`] of the bound `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn description(&self) -> Option<&TaskDescription> {
        match &self.body {
            TaskBindingBody::Task(task) => task.description(),
            TaskBindingBody::PlanFork
            | TaskBindingBody::GateTrial(_)
            | TaskBindingBody::Gate(_)
            | TaskBindingBody::GatePass(_)
            | TaskBindingBody::PlanJoin(_) => None,
        }
    }

    /// Return the [`TaskStatus`] of the bound `PlanTask`, or `None` for non-work bindings.
    #[inline]
    #[must_use]
    pub const fn status(&self) -> Option<TaskStatus> {
        match &self.body {
            TaskBindingBody::Task(task) => Some(task.status()),
            TaskBindingBody::PlanFork
            | TaskBindingBody::GateTrial(_)
            | TaskBindingBody::Gate(_)
            | TaskBindingBody::GatePass(_)
            | TaskBindingBody::PlanJoin(_) => None,
        }
    }

    /// Return the in-subgraph prerequisite [`TaskId`] slice in declared port order.
    #[inline]
    #[must_use]
    pub fn depends_on(&self) -> &[TaskId] {
        match &self.body {
            TaskBindingBody::PlanFork
            | TaskBindingBody::GateTrial(_)
            | TaskBindingBody::Gate(_)
            | TaskBindingBody::GatePass(_) => &[],
            TaskBindingBody::Task(task) => task.depends_on(),
            TaskBindingBody::PlanJoin(leaves) => leaves.as_slice(),
        }
    }

    /// Return the optional [`TaskBranch`] of the bound `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn git_branch(&self) -> Option<&TaskBranch> {
        match &self.body {
            TaskBindingBody::Task(task) => task.git_branch(),
            TaskBindingBody::PlanFork
            | TaskBindingBody::GateTrial(_)
            | TaskBindingBody::Gate(_)
            | TaskBindingBody::GatePass(_)
            | TaskBindingBody::PlanJoin(_) => None,
        }
    }

    /// Return the optional [`TaskWorktreePath`] of the bound `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn git_worktree_path(&self) -> Option<&TaskWorktreePath> {
        match &self.body {
            TaskBindingBody::Task(task) => task.git_worktree_path(),
            TaskBindingBody::PlanFork
            | TaskBindingBody::GateTrial(_)
            | TaskBindingBody::Gate(_)
            | TaskBindingBody::GatePass(_)
            | TaskBindingBody::PlanJoin(_) => None,
        }
    }

    /// Return the optional [`TaskAssignee`] of the bound `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn assignee(&self) -> Option<&TaskAssignee> {
        match &self.body {
            TaskBindingBody::Task(task) => task.assignee(),
            TaskBindingBody::PlanFork
            | TaskBindingBody::GateTrial(_)
            | TaskBindingBody::Gate(_)
            | TaskBindingBody::GatePass(_)
            | TaskBindingBody::PlanJoin(_) => None,
        }
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
enum RawTaskBinding {
    #[serde(rename = "plan_fork")]
    PlanFork { capability_id: CapabilityId, transition_id: TransitionId },
    #[serde(rename = "task")]
    Task {
        capability_id: CapabilityId,
        transition_id: TransitionId,
        task_id: TaskId,
        title: TaskTitle,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<TaskDescription>,
        status: TaskStatus,
        #[serde(default)]
        depends_on: Vec<TaskId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        git_branch: Option<TaskBranch>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        git_worktree_path: Option<TaskWorktreePath>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        assignee: Option<TaskAssignee>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<TaskAttempt>,
    },
    #[serde(rename = "gate_trial")]
    GateTrial { capability_id: CapabilityId, transition_id: TransitionId, task_id: TaskId },
    #[serde(rename = "gate")]
    Gate {
        capability_id: CapabilityId,
        transition_id: TransitionId,
        task_id: TaskId,
        attempt: TaskAttempt,
    },
    #[serde(rename = "gate_pass")]
    GatePass {
        capability_id: CapabilityId,
        transition_id: TransitionId,
        task_id: TaskId,
        attempt: TaskAttempt,
    },
    #[serde(rename = "plan_join")]
    PlanJoin { capability_id: CapabilityId, transition_id: TransitionId, depends_on: Vec<TaskId> },
}

#[cfg(feature = "serde")]
impl serde::Serialize for TaskBinding {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let raw = match &self.body {
            TaskBindingBody::PlanFork => RawTaskBinding::PlanFork {
                capability_id: CAP_PLAN_FORK,
                transition_id: self.transition_id,
            },
            TaskBindingBody::Task(task) => RawTaskBinding::Task {
                capability_id: task.capability_id(),
                transition_id: self.transition_id,
                task_id: task.task_id().clone(),
                title: task.title().clone(),
                description: task.description().cloned(),
                status: task.status(),
                depends_on: task.depends_on().to_vec(),
                git_branch: task.git_branch().cloned(),
                git_worktree_path: task.git_worktree_path().cloned(),
                assignee: task.assignee().cloned(),
                attempt: task.attempt(),
            },
            TaskBindingBody::GateTrial(id) => RawTaskBinding::GateTrial {
                capability_id: self.capability_id(),
                transition_id: self.transition_id,
                task_id: id.clone(),
            },
            TaskBindingBody::Gate(gate) => RawTaskBinding::Gate {
                capability_id: gate.capability_id(),
                transition_id: self.transition_id,
                task_id: gate.task_id().clone(),
                attempt: gate.attempt(),
            },
            TaskBindingBody::GatePass(pass) => RawTaskBinding::GatePass {
                capability_id: pass.capability_id(),
                transition_id: self.transition_id,
                task_id: pass.task_id().clone(),
                attempt: pass.attempt(),
            },
            TaskBindingBody::PlanJoin(leaves) => RawTaskBinding::PlanJoin {
                capability_id: CAP_PLAN_JOIN,
                transition_id: self.transition_id,
                depends_on: leaves.as_slice().to_vec(),
            },
        };
        raw.serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for TaskBinding {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match RawTaskBinding::deserialize(deserializer)? {
            RawTaskBinding::PlanFork { capability_id, transition_id } => {
                if capability_id != CAP_PLAN_FORK {
                    return Err(serde::de::Error::custom(
                        TaskBindingError::InvalidSyntheticCapability {
                            kind: PlanStepKind::PlanFork,
                            expected: CAP_PLAN_FORK,
                            actual: capability_id,
                        },
                    ));
                }
                Ok(Self::plan_fork(transition_id))
            }
            RawTaskBinding::Task {
                capability_id,
                transition_id,
                task_id,
                title,
                description,
                status,
                depends_on,
                git_branch,
                git_worktree_path,
                assignee,
                attempt,
            } => {
                let mut plan_task =
                    PlanTask::new(task_id, title, status).with_depends_on(depends_on);
                if let Some(desc) = description {
                    plan_task = plan_task.with_description(desc);
                }
                if let Some(branch) = git_branch {
                    plan_task = plan_task.with_git_branch(branch);
                }
                if let Some(wt) = git_worktree_path {
                    plan_task = plan_task.with_git_worktree_path(wt);
                }
                if let Some(who) = assignee {
                    plan_task = plan_task.with_assignee(who);
                }
                let mut bound = BoundTask::try_from_plan_task(capability_id, &plan_task)
                    .map_err(serde::de::Error::custom)?;
                if let Some(att) = attempt {
                    bound = bound.with_attempt(att);
                }
                Ok(Self::for_task(transition_id, bound))
            }
            RawTaskBinding::GateTrial { capability_id, transition_id, task_id } => {
                if capability_id != gate_trial_capability(transition_id) {
                    return Err(serde::de::Error::custom(
                        "gate trial capability does not match transition",
                    ));
                }
                Ok(Self { transition_id, body: TaskBindingBody::GateTrial(task_id) })
            }
            RawTaskBinding::Gate { capability_id, transition_id, task_id, attempt } => {
                let bound = BoundGate::try_new(capability_id, task_id, attempt)
                    .map_err(serde::de::Error::custom)?;
                Ok(Self::for_gate(transition_id, bound))
            }
            RawTaskBinding::GatePass { capability_id, transition_id, task_id, attempt } => {
                let bound = BoundGatePass::try_new(capability_id, task_id, attempt)
                    .map_err(serde::de::Error::custom)?;
                Ok(Self::for_gate_pass(transition_id, bound))
            }
            RawTaskBinding::PlanJoin { capability_id, transition_id, depends_on } => {
                if capability_id != CAP_PLAN_JOIN {
                    return Err(serde::de::Error::custom(
                        TaskBindingError::InvalidSyntheticCapability {
                            kind: PlanStepKind::PlanJoin,
                            expected: CAP_PLAN_JOIN,
                            actual: capability_id,
                        },
                    ));
                }
                let leaves = JoinedLeaves::try_new(depends_on).map_err(serde::de::Error::custom)?;
                Ok(Self::plan_join(transition_id, leaves))
            }
        }
    }
}

/// Validated `WorkflowNet` compiled from a filtered `TaskGraph` plus its `TaskBinding` catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct CompiledPlan {
    filter: PlanFilter,
    workflow: WorkflowNet<CapabilityId, GuardTag>,
    bindings: BTreeMap<CapabilityId, TaskBinding>,
    task_order: Vec<TaskId>,
    has_plan_fork: bool,
    has_plan_join: bool,
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    gate_loop_max_tries: Option<MaxTaskTries>,
}

impl CompiledPlan {
    /// Return the [`PlanFilter`] that produced this compiled subgraph.
    #[inline]
    #[must_use]
    pub const fn filter(&self) -> PlanFilter {
        self.filter
    }

    /// Return the validated `WorkflowNet` ready for `symbiote-kernel` and `symbiote-runtime`.
    #[inline]
    #[must_use]
    pub const fn workflow(&self) -> &WorkflowNet<CapabilityId, GuardTag> {
        &self.workflow
    }

    /// Return the complete deterministic `CapabilityId`-to-[`TaskBinding`] catalog.
    #[inline]
    #[must_use]
    pub const fn bindings(&self) -> &BTreeMap<CapabilityId, TaskBinding> {
        &self.bindings
    }

    /// Look up the [`TaskBinding`] for `capability_id`.
    #[inline]
    #[must_use]
    pub fn binding(&self, capability_id: CapabilityId) -> Option<&TaskBinding> {
        self.bindings.get(&capability_id)
    }

    /// Look up the primary `PlanStepKind::Task` [`TaskBinding`] associated with `task_id`
    /// (the unique binding in direct mode, or try 1's work binding in gate-loop mode).
    #[must_use]
    pub fn binding_for_task(&self, task_id: &TaskId) -> Option<&TaskBinding> {
        self.bindings
            .values()
            .find(|binding| binding.kind().is_task() && binding.task_id() == Some(task_id))
    }

    /// Return every [`TaskBinding`] (`Task`, `GateTrial`, `Gate`, and `GatePass`) belonging to `task_id`
    /// sorted by `TransitionId`.
    #[must_use]
    pub fn bindings_for_task(&self, task_id: &TaskId) -> Vec<&TaskBinding> {
        let mut found: Vec<&TaskBinding> =
            self.bindings.values().filter(|binding| binding.task_id() == Some(task_id)).collect();
        found.sort_by_key(|binding| binding.transition_id());
        found
    }

    /// Look up the `PlanStepKind::Task` work [`TaskBinding`] for `task_id` at `try_number`.
    #[must_use]
    pub fn work_binding_for_task(
        &self,
        task_id: &TaskId,
        try_number: TaskTryNumber,
    ) -> Option<&TaskBinding> {
        self.bindings.values().find(|binding| {
            binding.kind().is_task()
                && binding.task_id() == Some(task_id)
                && binding.attempt().is_some_and(|a| *a.try_number() == try_number)
        })
    }

    /// Look up the `PlanStepKind::Gate` [`TaskBinding`] for `task_id` at `try_number`.
    #[must_use]
    pub fn gate_binding_for_task(
        &self,
        task_id: &TaskId,
        try_number: TaskTryNumber,
    ) -> Option<&TaskBinding> {
        self.bindings.values().find(|binding| {
            binding.kind() == PlanStepKind::Gate
                && binding.task_id() == Some(task_id)
                && binding.attempt().is_some_and(|a| *a.try_number() == try_number)
        })
    }

    /// Look up the `PlanStepKind::GatePass` [`TaskBinding`] for `task_id` at `try_number`.
    #[must_use]
    pub fn gate_pass_binding_for_task(
        &self,
        task_id: &TaskId,
        try_number: TaskTryNumber,
    ) -> Option<&TaskBinding> {
        self.bindings.values().find(|binding| {
            binding.kind() == PlanStepKind::GatePass
                && binding.task_id() == Some(task_id)
                && binding.attempt().is_some_and(|a| *a.try_number() == try_number)
        })
    }

    /// Look up the [`TaskBinding`] associated with `transition_id`.
    #[must_use]
    pub fn binding_for_transition(&self, transition_id: TransitionId) -> Option<&TaskBinding> {
        self.bindings.values().find(|binding| binding.transition_id() == transition_id)
    }

    /// Return the canonical topological order of compiled `PlanTask` identifiers.
    #[inline]
    #[must_use]
    pub fn task_order(&self) -> &[TaskId] {
        &self.task_order
    }

    /// Return `true` when compilation inserted a synthetic `PlanFork` `Transition`.
    #[inline]
    #[must_use]
    pub const fn has_plan_fork(&self) -> bool {
        self.has_plan_fork
    }

    /// Return `true` when compilation inserted a synthetic `PlanJoin` `Transition`.
    #[inline]
    #[must_use]
    pub const fn has_plan_join(&self) -> bool {
        self.has_plan_join
    }

    /// Return the bounded [`MaxTaskTries`] when compiled as an unrolled gate loop, or `None` in direct mode.
    #[inline]
    #[must_use]
    pub const fn gate_loop_max_tries(&self) -> Option<MaxTaskTries> {
        self.gate_loop_max_tries
    }

    /// Consume this `CompiledPlan` and return `(workflow, bindings)`.
    #[inline]
    #[must_use]
    pub fn into_parts(
        self,
    ) -> (WorkflowNet<CapabilityId, GuardTag>, BTreeMap<CapabilityId, TaskBinding>) {
        (self.workflow, self.bindings)
    }
}

const fn size_error(error: NetSizeError) -> CompileError {
    match error {
        NetSizeError::JoinInputs(count) => {
            CompileError::InputPortLimitExceeded { count, max: MAX_INPUT_PORTS }
        }
        NetSizeError::Transitions(required) => {
            CompileError::TransitionLimitExceeded { required, max: MAX_TRANSITIONS }
        }
        NetSizeError::Places(required) => {
            CompileError::PlaceLimitExceeded { required, max: MAX_PLACES }
        }
    }
}

fn output_port_error(sub: &TaskGraph, error: OutputPortOverflow) -> CompileError {
    match error {
        OutputPortOverflow::Fork(count) => {
            CompileError::OutputPortLimitExceeded { task_id: None, count, max: MAX_OUTPUT_PLACES }
        }
        OutputPortOverflow::Task { task_index, count } => CompileError::OutputPortLimitExceeded {
            task_id: Some(sub.tasks()[task_index].id().clone()),
            count,
            max: MAX_OUTPUT_PLACES,
        },
    }
}

/// Validate emptiness plus output-port limits in topological emission order (`PlanFork`, then
/// tasks) before mode-specific sizing diverges.
fn validate_subgraph(
    sub: &TaskGraph,
    filter: PlanFilter,
) -> Result<(Connections, ValidatedOutputPorts), CompileError> {
    if sub.is_empty() {
        return Err(CompileError::EmptySubgraph { filter });
    }
    let links = sub.connections();
    let output_ports = ValidatedOutputPorts::try_from_plan(links.roots.len(), &links.dependents)
        .map_err(|err| output_port_error(sub, err))?;
    Ok((links, output_ports))
}

/// One place of the compiled net, named by the two steps it connects.
///
/// Steps are the transitions in order: `PlanFork` if present, the tasks, `PlanJoin` if present.
struct Wire {
    from: usize,
    to: usize,
    /// Position among the input ports of `to`.
    port: usize,
}

/// List the wires in `Place` order: fork to roots, then dependencies, then leaves to join.
fn list_wires(sub: &TaskGraph, links: &Connections, size: NetSize) -> Vec<Wire> {
    let first_task = usize::from(size.has_fork());
    let mut wires: Vec<Wire> = Vec::with_capacity(size.places());
    if size.has_fork() {
        wires.extend(links.roots.iter().map(|&root| Wire {
            from: 0,
            to: first_task + root,
            port: 0,
        }));
    }
    let dependencies = wires.len();
    for (task, prerequisites) in sub.prerequisites().iter().enumerate() {
        wires.extend(prerequisites.iter().enumerate().map(|(port, &prerequisite)| Wire {
            from: first_task + prerequisite,
            to: first_task + task,
            port,
        }));
    }
    wires[dependencies..].sort_unstable_by_key(|wire| (wire.from, wire.to));
    if size.has_join() {
        wires.extend(links.leaves.iter().enumerate().map(|(port, &leaf)| Wire {
            from: first_task + leaf,
            to: size.transitions() - 1,
            port,
        }));
    }
    wires
}

/// Places of the compiled net and the ports of each step.
struct WiredSteps {
    places: DensePlaces,
    inputs: Vec<Vec<InputPort<GuardTag>>>,
    outputs: Vec<Vec<PlaceId>>,
}

/// Give every wire its own place and connect that place at both ends.
///
/// The only step without a producer reads `entry`, and the only step without a consumer
/// writes `exit`.
fn connect_wires(wires: Vec<Wire>, steps: usize) -> WiredSteps {
    let places = DensePlaces::with_interior(wires.len());
    let mut connected: Vec<(Wire, PlaceId)> =
        wires.into_iter().zip(places.interior().iter().copied()).collect();

    let mut outputs: Vec<Vec<PlaceId>> = vec![Vec::new(); steps];
    for (wire, place) in &connected {
        outputs[wire.from].push(*place);
    }
    connected.sort_unstable_by_key(|(wire, _)| (wire.to, wire.port));
    let mut inputs: Vec<Vec<InputPort<GuardTag>>> = vec![Vec::new(); steps];
    for (wire, place) in &connected {
        inputs[wire.to].push(InputPort::dependency(*place, None));
    }

    for ports in inputs.iter_mut().filter(|ports| ports.is_empty()) {
        ports.push(InputPort::dependency(places.entry(), None));
    }
    for ports in outputs.iter_mut().filter(|ports| ports.is_empty()) {
        ports.push(places.exit());
    }
    WiredSteps { places, inputs, outputs }
}

/// List what each transition runs, in the transition order used by [`Wire`].
fn list_bodies(sub: &TaskGraph, links: &Connections, size: NetSize) -> Vec<TaskBindingBody> {
    let mut bodies = Vec::with_capacity(size.transitions());
    if size.has_fork() {
        bodies.push(TaskBindingBody::PlanFork);
    }
    bodies.extend(
        size.task_capabilities().into_iter().zip(sub.tasks()).map(|(cap, task)| {
            TaskBindingBody::Task(BoundTask::from_compiled_task(cap, task, None))
        }),
    );
    if size.has_join() {
        let leaves = links.leaves.iter().map(|&leaf| sub.tasks()[leaf].id().clone()).collect();
        bodies.push(TaskBindingBody::PlanJoin(JoinedLeaves::from_verified_leaves(leaves)));
    }
    bodies
}

fn assemble_compiled_plan(
    filter: PlanFilter,
    sub: &TaskGraph,
    has_plan_fork: bool,
    has_plan_join: bool,
    gate_loop_max_tries: Option<MaxTaskTries>,
    wired: WiredSteps,
    bodies: Vec<TaskBindingBody>,
) -> Result<CompiledPlan, CompileError> {
    let (entry, exit) = (wired.places.entry(), wired.places.exit());
    let mut bindings = BTreeMap::new();
    let ids = dense_transition_ids(bodies.len());
    ids.into_iter()
        .zip(bodies)
        .zip(wired.inputs)
        .zip(wired.outputs)
        .map(|(((transition_id, body), inputs), outputs)| {
            let binding = TaskBinding { transition_id, body };
            let cap_id = binding.capability_id();
            let _prev = bindings.insert(cap_id, binding);
            Transition::try_atomic(transition_id, inputs, outputs, cap_id)
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(CompileError::Transition)
        .and_then(|transitions| {
            PetriNet::try_new(wired.places.into_vec(), transitions).map_err(CompileError::PetriNet)
        })
        .and_then(|net| {
            WorkflowNet::try_new(net, entry, exit, Vec::new()).map_err(CompileError::WorkflowNet)
        })
        .map(|workflow| CompiledPlan {
            filter,
            workflow,
            bindings,
            task_order: sub.tasks().iter().map(|task| task.id().clone()).collect(),
            has_plan_fork,
            has_plan_join,
            gate_loop_max_tries,
        })
}

fn compile_gate_loop_subgraph(
    filter: PlanFilter,
    sub: &TaskGraph,
    max_tries: MaxTaskTries,
    trial_counts: &[usize],
) -> Result<CompiledPlan, CompileError> {
    let (links, output_ports) = validate_subgraph(sub, filter)?;
    compile_gate_loop_prepared(filter, sub, &links, output_ports, max_tries, trial_counts)
}

fn compile_gate_loop_prepared(
    filter: PlanFilter,
    sub: &TaskGraph,
    links: &Connections,
    output_ports: ValidatedOutputPorts,
    max_tries: MaxTaskTries,
    trial_counts: &[usize],
) -> Result<CompiledPlan, CompileError> {
    let mut total = 0usize;
    let mut trials = Vec::with_capacity(sub.len());
    for &count in trial_counts {
        let start = total;
        total = total.saturating_add(count);
        trials.push(start..total);
    }
    let size = GateLoopNetSize::try_new(
        sub.len(),
        links.edges,
        output_ports,
        links.leaves.len(),
        max_tries,
        total,
    )
    .map_err(size_error)?;
    let wired = connect_gate_loop(sub, links, size, max_tries, &trials);
    let bodies = list_gate_loop_bodies(sub, links, size, max_tries, &trials);
    assemble_compiled_plan(
        filter,
        sub,
        size.has_fork(),
        size.has_join(),
        Some(max_tries),
        wired,
        bodies,
    )
}

fn connect_gate_loop(
    sub: &TaskGraph,
    links: &Connections,
    size: GateLoopNetSize,
    max_tries: MaxTaskTries,
    trials: &[core::ops::Range<usize>],
) -> WiredSteps {
    let k = max_tries.as_usize();
    let first_task = usize::from(size.has_fork());
    let steps = size.transitions();
    let places = DensePlaces::with_interior(size.places() - 2);
    let mut interior = places.interior().iter().copied();

    let entry_idx = |task: usize| first_task + 3 * task * k + trials[task].start;
    let work_idx =
        |task: usize, try_idx: usize| first_task + 3 * (task * k + try_idx) + trials[task].end;
    let gate_idx = |task: usize, try_idx: usize| work_idx(task, try_idx) + 1;
    let pass_idx = |task: usize, try_idx: usize| work_idx(task, try_idx) + 2;

    let mut inputs: Vec<Vec<InputPort<GuardTag>>> = vec![Vec::new(); steps];
    let mut outputs: Vec<Vec<PlaceId>> = vec![Vec::new(); steps];

    // 1. Fork-to-root or direct entry wiring into each root task's first attempt.
    if size.has_fork() {
        inputs[0].push(InputPort::dependency(places.entry(), None));
        for (&root, p) in links.roots.iter().zip(interior.by_ref()) {
            outputs[0].push(p);
            inputs[entry_idx(root)].push(InputPort::dependency(p, None));
        }
    } else {
        inputs[entry_idx(links.roots[0])].push(InputPort::dependency(places.entry(), None));
    }

    // 2. Inter-task dependency places in canonical (prereq, task) order, preserving
    //    each task's declared `depends_on` input-port order.
    let mut dep_wires: Vec<(usize, usize, usize)> = Vec::with_capacity(links.edges);
    for (task, prerequisites) in sub.prerequisites().iter().enumerate() {
        for (port, &prereq) in prerequisites.iter().enumerate() {
            dep_wires.push((prereq, task, port));
        }
    }
    dep_wires.sort_unstable_by_key(|&(prereq, task, _)| (prereq, task));
    let mut assigned_deps: Vec<(usize, usize, usize, PlaceId)> =
        Vec::with_capacity(dep_wires.len());
    for ((prereq, task, port), p) in dep_wires.into_iter().zip(interior.by_ref()) {
        for try_idx in 0..k {
            outputs[pass_idx(prereq, try_idx)].push(p);
        }
        assigned_deps.push((prereq, task, port, p));
    }
    assigned_deps.sort_unstable_by_key(|&(_, task, port, _)| (task, port));
    for (_, task, _, p) in assigned_deps {
        inputs[entry_idx(task)].push(InputPort::dependency(p, None));
    }

    // 3. Leaf-to-join or direct exit wiring from every attempt's GatePass transition.
    if size.has_join() {
        let join_step = steps - 1;
        outputs[join_step].push(places.exit());
        for (&leaf, p) in links.leaves.iter().zip(interior.by_ref()) {
            for try_idx in 0..k {
                outputs[pass_idx(leaf, try_idx)].push(p);
            }
            inputs[join_step].push(InputPort::dependency(p, None));
        }
    } else {
        let leaf = links.leaves[0];
        for try_idx in 0..k {
            outputs[pass_idx(leaf, try_idx)].push(places.exit());
        }
    }

    // 4. Only an observed failure feeds the next trial or the first worker.
    for task in 0..sub.len() {
        for (trial, place) in (entry_idx(task)..work_idx(task, 0)).zip(interior.by_ref()) {
            outputs[trial].push(place);
            inputs[trial + 1].push(InputPort::dependency(place, Some(GATE_FAIL_GUARD)));
        }
    }

    // 5. Intra-task unrolled work -> gate -> (gate_pass | next work) guarded chain.
    let intra: Vec<PlaceId> = interior.collect();
    let mut intra_pairs = intra.as_chunks::<2>().0.iter();
    for task in 0..sub.len() {
        for (try_idx, &[p_wg, p_gd]) in (0..k).zip(intra_pairs.by_ref()) {
            outputs[work_idx(task, try_idx)].push(p_wg);
            inputs[gate_idx(task, try_idx)]
                .push(InputPort::dependency(p_wg, Some(WORK_DONE_GUARD)));
            outputs[gate_idx(task, try_idx)].push(p_gd);
            inputs[pass_idx(task, try_idx)]
                .push(InputPort::dependency(p_gd, Some(GATE_PASS_GUARD)));
            if try_idx + 1 < k {
                inputs[work_idx(task, try_idx + 1)]
                    .push(InputPort::dependency(p_gd, Some(GATE_FAIL_GUARD)));
            }
        }
    }

    WiredSteps { places, inputs, outputs }
}

fn list_gate_loop_bodies(
    sub: &TaskGraph,
    links: &Connections,
    size: GateLoopNetSize,
    max_tries: MaxTaskTries,
    trials: &[core::ops::Range<usize>],
) -> Vec<TaskBindingBody> {
    let k = max_tries.as_usize();
    let mut bodies = Vec::with_capacity(size.transitions());
    if size.has_fork() {
        bodies.push(TaskBindingBody::PlanFork);
    }
    let caps = size.attempt_capabilities();
    for (task_idx, task) in sub.tasks().iter().enumerate() {
        bodies.extend(
            trials[task_idx].clone().map(|_| TaskBindingBody::GateTrial(task.id().clone())),
        );
        let mut maybe_attempt = TaskAttempt::try_new(TaskTryNumber::FIRST, max_tries).ok();
        let mut try_idx = 0usize;
        while let Some(attempt) = maybe_attempt {
            let slot = task_idx * k + try_idx;
            let (work_cap, gate_cap, pass_cap) = caps[slot];
            bodies.push(TaskBindingBody::Task(BoundTask::from_compiled_task(
                work_cap,
                task,
                Some(attempt),
            )));
            bodies.push(TaskBindingBody::Gate(BoundGate::from_compiled(
                gate_cap,
                task.id().clone(),
                attempt,
            )));
            bodies.push(TaskBindingBody::GatePass(BoundGatePass::from_compiled(
                pass_cap,
                task.id().clone(),
                attempt,
            )));
            try_idx += 1;
            maybe_attempt = attempt.next_try();
        }
    }
    if size.has_join() {
        let leaves = links.leaves.iter().map(|&leaf| sub.tasks()[leaf].id().clone()).collect();
        bodies.push(TaskBindingBody::PlanJoin(JoinedLeaves::from_verified_leaves(leaves)));
    }
    bodies
}

impl TaskGraph {
    /// Filter this `TaskGraph` with `filter` and compile it into a validated [`CompiledPlan`].
    ///
    /// Every internal dependency edge `(u, v)` owns one dedicated `Place` with
    /// in-degree 1 and out-degree 1, guaranteeing `ConflictsResolved` by
    /// construction. Input ports follow each task's declared `depends_on` order
    /// as `PortKind::Dependency` so direct ancestor `Context` stays preserved
    /// even when an intermediate transition splices a `PortKind::Control`-entry
    /// child `WorkflowNet`, while provenance-aware kernel joins deduplicate
    /// shared ancestor events with zero repeats. Synthetic `PlanFork`
    /// (`CAP_PLAN_FORK`) and `PlanJoin` (`CAP_PLAN_JOIN`) transitions are
    /// inserted only when the filtered subgraph has more than one root or more
    /// than one leaf.
    ///
    /// # Errors
    ///
    /// Returns [`CompileError`] when the filtered subgraph is empty or exceeds
    /// `symbiote-petri` place, transition, or port limits.
    pub fn compile(&self, filter: PlanFilter) -> Result<CompiledPlan, CompileError> {
        self.compile_with_mode(filter, CompileMode::Direct)
    }

    /// Filter this `TaskGraph` with `filter` and compile each `PlanTask` as a
    /// bounded, acyclic, statically unrolled work-gates-feedback loop up to
    /// `max_tries` attempts.
    ///
    /// Each attempt `k` in `1..=max_tries` compiles into three transitions:
    /// 1. `PlanStepKind::Task` (`W_k`): provider work attempt whose outcome `1`
    ///    (`WORK_DONE_GUARD`) routes into the product-executed gate.
    /// 2. `PlanStepKind::Gate` (`G_k`): product-executed external verification gate
    ///    emitting `GATE_PASS_GUARD` (`1`) on pass or `GATE_FAIL_GUARD` (`2`) with
    ///    structured failure feedback appended to `Context` on failure.
    /// 3. `PlanStepKind::GatePass` (`Pass_k`): synthetic zero-subprocess pass-through
    ///    guarded by `GATE_PASS_GUARD` advancing the `Token` to dependent tasks or `exit`.
    ///
    /// For `k < max_tries`, `W_{k+1}` reads `G_k`'s decision `Place` with
    /// `GATE_FAIL_GUARD` (`2`), disjoint from `Pass_k`'s `GATE_PASS_GUARD` (`1`),
    /// preserving `ConflictsResolved` and feeding gate failure output into `W_{k+1}`'s
    /// `Context`. Failing `G_{max_tries}` leaves an unmatched `Token` without
    /// unblocking dependent tasks.
    ///
    /// # Errors
    ///
    /// Returns [`CompileError`] when the filtered subgraph is empty or the
    /// unrolled net exceeds `symbiote-petri` place, transition, or port limits.
    pub fn compile_with_gate_loop(
        &self,
        filter: PlanFilter,
        max_tries: MaxTaskTries,
    ) -> Result<CompiledPlan, CompileError> {
        self.compile_with_mode(filter, CompileMode::GateLoop(max_tries))
    }

    /// Precede each task's first attempt with one gate trial per marked command.
    /// The count is read once per selected task in topological order.
    ///
    /// # Errors
    ///
    /// Returns [`CompileError`] for an empty selection or a net outside the Petri limits.
    pub fn compile_with_gate_trials(
        &self,
        filter: PlanFilter,
        max_tries: MaxTaskTries,
        trial_count: impl Fn(&TaskId) -> usize,
    ) -> Result<CompiledPlan, CompileError> {
        let sub = self.filter(filter);
        let counts: Vec<usize> = sub.tasks().iter().map(|task| trial_count(task.id())).collect();
        compile_gate_loop_subgraph(filter, &sub, max_tries, &counts)
    }

    /// Filter this `TaskGraph` with `filter` and compile it under `mode`.
    ///
    /// # Errors
    ///
    /// Returns [`CompileError`] when the filtered subgraph is empty or exceeds
    /// `symbiote-petri` place, transition, or port limits.
    pub fn compile_with_mode(
        &self,
        filter: PlanFilter,
        mode: CompileMode,
    ) -> Result<CompiledPlan, CompileError> {
        let sub = self.filter(filter);
        let (links, output_ports) = validate_subgraph(&sub, filter)?;
        match mode {
            CompileMode::Direct => {
                let size =
                    NetSize::try_new(sub.len(), links.edges, output_ports, links.leaves.len())
                        .map_err(size_error)?;
                let wired = connect_wires(list_wires(&sub, &links, size), size.transitions());
                assemble_compiled_plan(
                    filter,
                    &sub,
                    size.has_fork(),
                    size.has_join(),
                    None,
                    wired,
                    list_bodies(&sub, &links, size),
                )
            }
            CompileMode::GateLoop(max_tries) => {
                let counts = vec![0usize; sub.len()];
                compile_gate_loop_prepared(filter, &sub, &links, output_ports, max_tries, &counts)
            }
        }
    }
}
