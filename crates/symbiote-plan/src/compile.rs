//! Deterministic `TaskGraph` to validated `WorkflowNet` compiler and `TaskBinding` catalog.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;
use core::ops::Deref;

use symbiote_kernel::CapabilityId;
use symbiote_petri::{
    GuardTag, InputPort, MAX_INPUT_PORTS, MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS, PetriNet,
    PetriNetError, PlaceId, PortKind, Transition, TransitionError, TransitionId, WorkflowNet,
    WorkflowNetError,
};

use crate::domain::{
    CAP_PLAN_FORK, CAP_PLAN_JOIN, FIRST_TASK_CAPABILITY_ID, LAST_TASK_CAPABILITY_ID,
    MAX_DEPENDS_PER_TASK, PlanFilter, PlanStepKind, PlanTask, TaskAssignee, TaskBranch,
    TaskDescription, TaskId, TaskStatus, TaskTitle, TaskWorktreePath,
};
use crate::graph::TaskGraph;
use crate::proofs::{classify_dependency_ports, task_capability_raw};

/// Rejection returned when compiling a filtered `TaskGraph` into a `WorkflowNet` fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompileError {
    /// Applying `filter` yielded zero tasks to compile.
    EmptySubgraph {
        /// Filter that selected zero tasks.
        filter: PlanFilter,
    },
    /// Compiled `WorkflowNet` would require more than `MAX_PLACES` places.
    PlaceLimitExceeded {
        /// Required `Place` count.
        required: usize,
        /// Maximum permitted `Place` count.
        max: usize,
    },
    /// Compiled `WorkflowNet` would require more than `MAX_TRANSITIONS` transitions.
    TransitionLimitExceeded {
        /// Required `Transition` count.
        required: usize,
        /// Maximum permitted `Transition` count.
        max: usize,
    },
    /// Synthetic `PlanJoin` requires more than `MAX_INPUT_PORTS` input ports.
    InputPortLimitExceeded {
        /// Required input port count.
        count: usize,
        /// Maximum permitted input port count.
        max: usize,
    },
    /// A task or synthetic `PlanFork` requires more than `MAX_OUTPUT_PLACES` output places.
    OutputPortLimitExceeded {
        /// Violating `TaskId`, or `None` when synthetic `PlanFork` exceeded the limit.
        task_id: Option<TaskId>,
        /// Required output place count.
        count: usize,
        /// Maximum permitted output place count.
        max: usize,
    },
    /// Underlying `Transition` validation failed.
    Transition(TransitionError),
    /// Underlying `PetriNet` validation failed.
    PetriNet(PetriNetError),
    /// Underlying `WorkflowNet` validation failed.
    WorkflowNet(WorkflowNetError),
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySubgraph { filter } => {
                write!(f, "filter `{}` selected zero tasks to compile", filter.as_str())
            }
            Self::PlaceLimitExceeded { required, max } => {
                write!(f, "compiled plan requires {required} places, exceeding maximum {max}")
            }
            Self::TransitionLimitExceeded { required, max } => {
                write!(f, "compiled plan requires {required} transitions, exceeding maximum {max}")
            }
            Self::InputPortLimitExceeded { count, max } => write!(
                f,
                "synthetic plan join requires {count} input ports, exceeding maximum {max}"
            ),
            Self::OutputPortLimitExceeded { task_id, count, max } => match task_id {
                Some(id) => write!(
                    f,
                    "task `{}` requires {count} output places, exceeding maximum {max}",
                    id.as_str()
                ),
                None => write!(
                    f,
                    "synthetic plan fork requires {count} output places, exceeding maximum {max}"
                ),
            },
            Self::Transition(err) => write!(f, "transition validation failed: {err}"),
            Self::PetriNet(err) => write!(f, "petri net validation failed: {err}"),
            Self::WorkflowNet(err) => write!(f, "workflow net validation failed: {err}"),
        }
    }
}

impl core::error::Error for CompileError {}

/// Rejection returned when constructing or decoding a [`TaskBinding`] violates role invariants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskBindingError {
    /// A synthetic `PlanFork` or `PlanJoin` binding carried the wrong reserved [`CapabilityId`].
    InvalidSyntheticCapability {
        /// Expected synthetic [`PlanStepKind`].
        kind: PlanStepKind,
        /// Reserved [`CapabilityId`] required for `kind`.
        expected: CapabilityId,
        /// Supplied [`CapabilityId`].
        actual: CapabilityId,
    },
    /// A `PlanStepKind::Task` binding carried a capability below [`FIRST_TASK_CAPABILITY_ID`].
    ReservedTaskCapability(CapabilityId),
    /// A `PlanStepKind::Task` binding carried a capability above [`LAST_TASK_CAPABILITY_ID`].
    TaskCapabilityOutOfRange(CapabilityId),
    /// A `PlanStepKind::Task` binding declared more than [`MAX_DEPENDS_PER_TASK`] prerequisites.
    TooManyDependencies {
        /// Identifier of the violating task.
        task_id: TaskId,
        /// Number of supplied dependencies.
        count: usize,
        /// Maximum permitted dependencies per task.
        max: usize,
    },
    /// A `PlanStepKind::Task` binding listed itself as a prerequisite.
    SelfDependency(TaskId),
    /// A binding repeated the same prerequisite [`TaskId`].
    DuplicateDependency(TaskId),
    /// A `PlanStepKind::PlanJoin` binding declared fewer than two joined leaves.
    TooFewJoinedLeaves {
        /// Number of supplied leaf identifiers.
        count: usize,
    },
    /// A `PlanStepKind::PlanJoin` binding exceeded [`MAX_INPUT_PORTS`] joined leaves.
    TooManyJoinedLeaves {
        /// Number of supplied leaf identifiers.
        count: usize,
        /// Maximum permitted joined leaves.
        max: usize,
    },
}

impl fmt::Display for TaskBindingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSyntheticCapability { kind, expected, actual } => write!(
                f,
                "synthetic `{}` binding requires capability {}, got {}",
                kind.as_str(),
                expected.as_u16(),
                actual.as_u16()
            ),
            Self::ReservedTaskCapability(cap) => write!(
                f,
                "task binding capability {} is below minimum task capability {FIRST_TASK_CAPABILITY_ID}",
                cap.as_u16()
            ),
            Self::TaskCapabilityOutOfRange(cap) => write!(
                f,
                "task binding capability {} exceeds maximum task capability {LAST_TASK_CAPABILITY_ID}",
                cap.as_u16()
            ),
            Self::TooManyDependencies { task_id, count, max } => write!(
                f,
                "task `{}` declares {count} dependencies, exceeding maximum {max}",
                task_id.as_str()
            ),
            Self::SelfDependency(id) => {
                write!(f, "task `{}` must not depend on itself", id.as_str())
            }
            Self::DuplicateDependency(id) => {
                write!(f, "binding declares duplicate dependency `{}`", id.as_str())
            }
            Self::TooFewJoinedLeaves { count } => {
                write!(f, "synthetic plan join requires at least 2 leaves, got {count}")
            }
            Self::TooManyJoinedLeaves { count, max } => {
                write!(f, "synthetic plan join declares {count} leaves, exceeding maximum {max}")
            }
        }
    }
}

impl core::error::Error for TaskBindingError {}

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
}

impl BoundTask {
    /// Validate and build a [`BoundTask`] from a `CapabilityId` and [`PlanTask`].
    ///
    /// # Errors
    ///
    /// Returns [`TaskBindingError`] when `capability_id` falls outside
    /// `FIRST_TASK_CAPABILITY_ID..=LAST_TASK_CAPABILITY_ID` (`1001..=1256`)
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
        })
    }

    fn from_compiled_task(capability_id: CapabilityId, task: &PlanTask) -> Self {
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
        }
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

/// Closed role payload inside [`TaskBinding`] where role determines field presence by construction.
///
/// - `PlanFork`: carries zero task metadata and zero prerequisites (`CAP_PLAN_FORK`).
/// - `Task`: carries required `TaskId`, `TaskTitle`, and `TaskStatus` plus optional metadata.
/// - `PlanJoin`: carries only `2..=MAX_INPUT_PORTS` distinct joined leaves (`CAP_PLAN_JOIN`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskBindingBody {
    /// Synthetic multi-root `PlanFork` step (`CAP_PLAN_FORK`).
    PlanFork,
    /// Real compiled `PlanTask` step (`capability_id >= FIRST_TASK_CAPABILITY_ID`).
    Task(BoundTask),
    /// Synthetic multi-leaf `PlanJoin` step (`CAP_PLAN_JOIN`).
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

    /// Borrow the [`BoundTask`] payload for `PlanStepKind::Task`, or `None` for synthetic steps.
    #[inline]
    #[must_use]
    pub const fn task(&self) -> Option<&BoundTask> {
        match &self.body {
            TaskBindingBody::Task(task) => Some(task),
            TaskBindingBody::PlanFork | TaskBindingBody::PlanJoin(_) => None,
        }
    }

    /// Return the deterministic [`CapabilityId`] bound to this `Transition`.
    #[inline]
    #[must_use]
    pub const fn capability_id(&self) -> CapabilityId {
        match &self.body {
            TaskBindingBody::PlanFork => CAP_PLAN_FORK,
            TaskBindingBody::Task(task) => task.capability_id(),
            TaskBindingBody::PlanJoin(_) => CAP_PLAN_JOIN,
        }
    }

    /// Return the [`TransitionId`] in `CompiledPlan::workflow` bound to this entry.
    #[inline]
    #[must_use]
    pub const fn transition_id(&self) -> TransitionId {
        self.transition_id
    }

    /// Return the [`PlanStepKind`] distinguishing synthetic fork/join transitions from real tasks.
    #[inline]
    #[must_use]
    pub const fn kind(&self) -> PlanStepKind {
        match &self.body {
            TaskBindingBody::PlanFork => PlanStepKind::PlanFork,
            TaskBindingBody::Task(_) => PlanStepKind::Task,
            TaskBindingBody::PlanJoin(_) => PlanStepKind::PlanJoin,
        }
    }

    /// Return the bound [`TaskId`] for `PlanStepKind::Task`, or `None` for synthetic steps.
    #[inline]
    #[must_use]
    pub const fn task_id(&self) -> Option<&TaskId> {
        match &self.body {
            TaskBindingBody::Task(task) => Some(task.task_id()),
            TaskBindingBody::PlanFork | TaskBindingBody::PlanJoin(_) => None,
        }
    }

    /// Return the [`TaskTitle`] for `PlanStepKind::Task`, or `None` for synthetic steps.
    #[inline]
    #[must_use]
    pub const fn title(&self) -> Option<&TaskTitle> {
        match &self.body {
            TaskBindingBody::Task(task) => Some(task.title()),
            TaskBindingBody::PlanFork | TaskBindingBody::PlanJoin(_) => None,
        }
    }

    /// Return the optional [`TaskDescription`] of the bound `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn description(&self) -> Option<&TaskDescription> {
        match &self.body {
            TaskBindingBody::Task(task) => task.description(),
            TaskBindingBody::PlanFork | TaskBindingBody::PlanJoin(_) => None,
        }
    }

    /// Return the [`TaskStatus`] of the bound `PlanTask`, or `None` for synthetic steps.
    #[inline]
    #[must_use]
    pub const fn status(&self) -> Option<TaskStatus> {
        match &self.body {
            TaskBindingBody::Task(task) => Some(task.status()),
            TaskBindingBody::PlanFork | TaskBindingBody::PlanJoin(_) => None,
        }
    }

    /// Return the in-subgraph prerequisite [`TaskId`] slice in declared port order.
    #[inline]
    #[must_use]
    pub fn depends_on(&self) -> &[TaskId] {
        match &self.body {
            TaskBindingBody::PlanFork => &[],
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
            TaskBindingBody::PlanFork | TaskBindingBody::PlanJoin(_) => None,
        }
    }

    /// Return the optional [`TaskWorktreePath`] of the bound `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn git_worktree_path(&self) -> Option<&TaskWorktreePath> {
        match &self.body {
            TaskBindingBody::Task(task) => task.git_worktree_path(),
            TaskBindingBody::PlanFork | TaskBindingBody::PlanJoin(_) => None,
        }
    }

    /// Return the optional [`TaskAssignee`] of the bound `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn assignee(&self) -> Option<&TaskAssignee> {
        match &self.body {
            TaskBindingBody::Task(task) => task.assignee(),
            TaskBindingBody::PlanFork | TaskBindingBody::PlanJoin(_) => None,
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
                let bound = BoundTask::try_from_plan_task(capability_id, &plan_task)
                    .map_err(serde::de::Error::custom)?;
                Ok(Self::for_task(transition_id, bound))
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

    /// Look up the [`TaskBinding`] associated with `task_id`.
    #[must_use]
    pub fn binding_for_task(&self, task_id: &TaskId) -> Option<&TaskBinding> {
        self.bindings.values().find(|binding| binding.task_id() == Some(task_id))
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

    /// Consume this `CompiledPlan` and return `(workflow, bindings)`.
    #[inline]
    #[must_use]
    pub fn into_parts(
        self,
    ) -> (WorkflowNet<CapabilityId, GuardTag>, BTreeMap<CapabilityId, TaskBinding>) {
        (self.workflow, self.bindings)
    }
}

fn place_id(raw: usize) -> PlaceId {
    u16::try_from(raw)
        .ok()
        .and_then(|value| PlaceId::try_new(value).ok())
        .unwrap_or(PlaceId::const_new::<1>())
}

fn transition_id(raw: usize) -> TransitionId {
    u16::try_from(raw)
        .ok()
        .and_then(|value| TransitionId::try_new(value).ok())
        .unwrap_or(TransitionId::const_new::<1>())
}

fn task_capability_id(task_index: usize) -> CapabilityId {
    task_capability_raw(task_index)
        .and_then(|raw| CapabilityId::try_new(raw).ok())
        .unwrap_or(CapabilityId::const_new::<1001>())
}

struct SubgraphLayout {
    dependents_of: Vec<Vec<usize>>,
    roots: Vec<usize>,
    leaves: Vec<usize>,
    has_plan_fork: bool,
    has_plan_join: bool,
    required_places: usize,
    required_transitions: usize,
}

fn analyze_subgraph(sub: &TaskGraph, filter: PlanFilter) -> Result<SubgraphLayout, CompileError> {
    let tasks = sub.tasks();
    if tasks.is_empty() {
        return Err(CompileError::EmptySubgraph { filter });
    }

    let n = tasks.len();
    let mut dependents_of: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut roots: Vec<usize> = Vec::new();
    let mut edge_count = 0usize;

    for (v_idx, task) in tasks.iter().enumerate() {
        let in_deg = task.depends_on().len();
        if in_deg == 0 {
            roots.push(v_idx);
        }
        edge_count += in_deg;
        for u_idx in task.depends_on().iter().filter_map(|dep| sub.index_of(dep)) {
            dependents_of[u_idx].push(v_idx);
        }
    }

    let mut leaves: Vec<usize> = Vec::new();
    for (idx, deps_out) in dependents_of.iter().enumerate() {
        if deps_out.is_empty() {
            leaves.push(idx);
        } else if deps_out.len() > MAX_OUTPUT_PLACES {
            return Err(CompileError::OutputPortLimitExceeded {
                task_id: Some(tasks[idx].id().clone()),
                count: deps_out.len(),
                max: MAX_OUTPUT_PLACES,
            });
        }
    }

    let has_plan_fork = roots.len() > 1;
    let has_plan_join = leaves.len() > 1;

    if has_plan_fork && roots.len() > MAX_OUTPUT_PLACES {
        return Err(CompileError::OutputPortLimitExceeded {
            task_id: None,
            count: roots.len(),
            max: MAX_OUTPUT_PLACES,
        });
    }
    if has_plan_join && leaves.len() > MAX_INPUT_PORTS {
        return Err(CompileError::InputPortLimitExceeded {
            count: leaves.len(),
            max: MAX_INPUT_PORTS,
        });
    }

    let required_transitions = n + usize::from(has_plan_fork) + usize::from(has_plan_join);
    if required_transitions > MAX_TRANSITIONS {
        return Err(CompileError::TransitionLimitExceeded {
            required: required_transitions,
            max: MAX_TRANSITIONS,
        });
    }

    let fork_places = if has_plan_fork { roots.len() } else { 0 };
    let join_places = if has_plan_join { leaves.len() } else { 0 };
    let required_places = 2 + edge_count + fork_places + join_places;
    if required_places > MAX_PLACES {
        return Err(CompileError::PlaceLimitExceeded {
            required: required_places,
            max: MAX_PLACES,
        });
    }

    debug_assert_eq!(
        sub.compiled_budget().map(|b| (*b.places(), *b.transitions())),
        Some((required_places, required_transitions))
    );

    Ok(SubgraphLayout {
        dependents_of,
        roots,
        leaves,
        has_plan_fork,
        has_plan_join,
        required_places,
        required_transitions,
    })
}

struct AllocatedPlaces {
    entry: PlaceId,
    exit: PlaceId,
    places: Vec<PlaceId>,
    root_place_by_idx: BTreeMap<usize, PlaceId>,
    fork_outputs: Vec<PlaceId>,
    edge_places: BTreeMap<(usize, usize), PlaceId>,
    leaf_place_by_idx: BTreeMap<usize, PlaceId>,
    join_inputs: Vec<InputPort<GuardTag>>,
}

fn allocate_places(layout: &SubgraphLayout) -> AllocatedPlaces {
    let mut next_place = 1usize;
    let mut alloc_place = || {
        let p = place_id(next_place);
        next_place += 1;
        p
    };

    let entry = alloc_place();

    let mut root_place_by_idx = BTreeMap::new();
    let mut fork_outputs = Vec::new();
    if layout.has_plan_fork {
        for &root_idx in &layout.roots {
            let p = alloc_place();
            let _prev = root_place_by_idx.insert(root_idx, p);
            fork_outputs.push(p);
        }
    }

    let mut edge_places = BTreeMap::new();
    for (u_idx, targets) in layout.dependents_of.iter().enumerate() {
        for &v_idx in targets {
            let p = alloc_place();
            let _prev = edge_places.insert((u_idx, v_idx), p);
        }
    }

    let mut leaf_place_by_idx = BTreeMap::new();
    let mut join_inputs = Vec::new();
    if layout.has_plan_join {
        for &leaf_idx in &layout.leaves {
            let p = alloc_place();
            let _prev = leaf_place_by_idx.insert(leaf_idx, p);
            join_inputs.push(InputPort::dependency(p, None));
        }
    }

    let exit = alloc_place();
    let places: Vec<PlaceId> = (1..=layout.required_places).map(place_id).collect();

    AllocatedPlaces {
        entry,
        exit,
        places,
        root_place_by_idx,
        fork_outputs,
        edge_places,
        leaf_place_by_idx,
        join_inputs,
    }
}

struct BuiltTransitions {
    transitions: Vec<Transition<CapabilityId, GuardTag>>,
    bindings: BTreeMap<CapabilityId, TaskBinding>,
    task_order: Vec<TaskId>,
}

fn build_transitions_and_bindings(
    sub: &TaskGraph,
    layout: &SubgraphLayout,
    alloc_places: AllocatedPlaces,
) -> Result<BuiltTransitions, CompileError> {
    let tasks = sub.tasks();
    let mut transitions = Vec::with_capacity(layout.required_transitions);
    let mut bindings = BTreeMap::new();
    let mut next_tr = 1usize;

    if layout.has_plan_fork {
        let tr_id = transition_id(next_tr);
        next_tr += 1;
        let tr = Transition::try_atomic(
            tr_id,
            vec![InputPort::dependency(alloc_places.entry, None)],
            alloc_places.fork_outputs,
            CAP_PLAN_FORK,
        )
        .map_err(CompileError::Transition)?;
        transitions.push(tr);
        let _prev = bindings.insert(CAP_PLAN_FORK, TaskBinding::plan_fork(tr_id));
    }

    let mut all_edges = Vec::new();
    for (v_idx, task) in tasks.iter().enumerate() {
        for u_idx in task.depends_on().iter().filter_map(|dep| sub.index_of(dep)) {
            all_edges.push((u_idx, v_idx));
        }
    }
    let edge_port_kinds: BTreeMap<(usize, usize), PortKind> =
        classify_dependency_ports(tasks.len(), &all_edges)
            .into_iter()
            .flatten()
            .zip(all_edges.iter().copied())
            .map(|(kind, edge)| (edge, kind))
            .collect();

    let mut task_order = Vec::with_capacity(tasks.len());
    for (idx, task) in tasks.iter().enumerate() {
        let tr_id = transition_id(next_tr);
        next_tr += 1;
        let cap_id = task_capability_id(idx);
        task_order.push(task.id().clone());

        let inputs = if task.depends_on().is_empty() {
            let in_place = if layout.has_plan_fork {
                alloc_places.root_place_by_idx.get(&idx).copied().unwrap_or(alloc_places.entry)
            } else {
                alloc_places.entry
            };
            vec![InputPort::dependency(in_place, None)]
        } else {
            task.depends_on()
                .iter()
                .filter_map(|dep| {
                    sub.index_of(dep).and_then(|u_idx| {
                        alloc_places.edge_places.get(&(u_idx, idx)).copied().map(|p| {
                            let kind = edge_port_kinds
                                .get(&(u_idx, idx))
                                .copied()
                                .unwrap_or(PortKind::Dependency);
                            InputPort::new(p, kind, None)
                        })
                    })
                })
                .collect()
        };

        let outputs = if layout.dependents_of[idx].is_empty() {
            let out_place = if layout.has_plan_join {
                alloc_places.leaf_place_by_idx.get(&idx).copied().unwrap_or(alloc_places.exit)
            } else {
                alloc_places.exit
            };
            vec![out_place]
        } else {
            layout.dependents_of[idx]
                .iter()
                .filter_map(|&v_idx| alloc_places.edge_places.get(&(idx, v_idx)).copied())
                .collect()
        };

        let tr = Transition::try_atomic(tr_id, inputs, outputs, cap_id)
            .map_err(CompileError::Transition)?;
        transitions.push(tr);

        let _prev = bindings.insert(
            cap_id,
            TaskBinding::for_task(tr_id, BoundTask::from_compiled_task(cap_id, task)),
        );
    }

    if layout.has_plan_join {
        let tr_id = transition_id(next_tr);
        let tr = Transition::try_atomic(
            tr_id,
            alloc_places.join_inputs,
            vec![alloc_places.exit],
            CAP_PLAN_JOIN,
        )
        .map_err(CompileError::Transition)?;
        transitions.push(tr);
        let joined_leaves: Vec<TaskId> =
            layout.leaves.iter().map(|&leaf_idx| tasks[leaf_idx].id().clone()).collect();
        let _prev = bindings.insert(
            CAP_PLAN_JOIN,
            TaskBinding::plan_join(tr_id, JoinedLeaves::from_verified_leaves(joined_leaves)),
        );
    }

    Ok(BuiltTransitions { transitions, bindings, task_order })
}

impl TaskGraph {
    /// Filter this `TaskGraph` with `filter` and compile it into a validated [`CompiledPlan`].
    ///
    /// Every internal dependency edge `(u, v)` owns one dedicated `Place` with
    /// in-degree 1 and out-degree 1, guaranteeing `ConflictsResolved` by
    /// construction. Input ports follow each task's declared `depends_on` order:
    /// non-transitive dependencies lower to `PortKind::Dependency`, while
    /// transitively redundant dependencies (`u ->+ w -> v`) lower to
    /// `PortKind::Control` so causal ordering stays exact without duplicating
    /// ancestor `Context` across redundant arcs. Synthetic `PlanFork`
    /// (`CAP_PLAN_FORK`) and `PlanJoin` (`CAP_PLAN_JOIN`) transitions are
    /// inserted only when the filtered subgraph has more than one root or more
    /// than one leaf.
    ///
    /// # Errors
    ///
    /// Returns [`CompileError`] when the filtered subgraph is empty or exceeds
    /// `symbiote-petri` place, transition, or port limits.
    pub fn compile(&self, filter: PlanFilter) -> Result<CompiledPlan, CompileError> {
        let sub = self.filter(filter);
        let layout = analyze_subgraph(&sub, filter)?;
        let allocated = allocate_places(&layout);
        let entry = allocated.entry;
        let exit = allocated.exit;
        let places = allocated.places.clone();
        let built = build_transitions_and_bindings(&sub, &layout, allocated)?;

        let net = PetriNet::try_new(places, built.transitions).map_err(CompileError::PetriNet)?;
        let workflow = WorkflowNet::try_new(net, entry, exit, Vec::new())
            .map_err(CompileError::WorkflowNet)?;

        Ok(CompiledPlan {
            filter,
            workflow,
            bindings: built.bindings,
            task_order: built.task_order,
            has_plan_fork: layout.has_plan_fork,
            has_plan_join: layout.has_plan_join,
        })
    }
}

#[cfg(test)]
mod tests {
    use alloc::boxed::Box;
    use alloc::format;
    use alloc::string::ToString;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::error::Error;
    use core::str::FromStr;

    use symbiote_kernel::CapabilityId;
    use symbiote_petri::{
        ColoredToken, GuardTag, MAX_INPUT_PORTS, MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS,
        PetriNetError, PlaceId, PortKind, TransitionBody, TransitionError, TransitionId,
        WorkflowNetError,
    };

    use crate::domain::{
        CAP_PLAN_FORK, CAP_PLAN_JOIN, FIRST_TASK_CAPABILITY_ID, PlanFilter, PlanStepKind, PlanTask,
        TaskAssignee, TaskBranch, TaskDescription, TaskId, TaskStatus, TaskTitle, TaskWorktreePath,
    };
    use crate::graph::TaskGraph;

    use super::{CompileError, CompiledPlan};

    type TestResult = Result<(), Box<dyn Error>>;

    fn id(raw: &str) -> Result<TaskId, Box<dyn Error>> {
        Ok(TaskId::from_str(raw)?)
    }

    fn make_task(
        raw_id: &str,
        status: TaskStatus,
        deps: &[&str],
    ) -> Result<PlanTask, Box<dyn Error>> {
        let mut dep_ids = Vec::with_capacity(deps.len());
        for d in deps {
            dep_ids.push(id(d)?);
        }
        Ok(PlanTask::new(id(raw_id)?, TaskTitle::try_new(format!("Title {raw_id}"))?, status)
            .with_depends_on(dep_ids))
    }

    fn fire_compiled_end_to_end(compiled: &CompiledPlan) -> Result<usize, Box<dyn Error>> {
        let wf = compiled.workflow();
        let g = GuardTag::const_new::<1>();
        let mut marking = wf.initial_marking(ColoredToken::new(1u64, 1u64, g));
        for (next_event, tr) in (2u64..).zip(wf.net().transitions().iter()) {
            let picks = vec![0usize; tr.inputs().len()];
            let out_tok = ColoredToken::new(next_event, next_event * 10, g);
            let outcome = wf.fire(&marking, tr.id(), &picks, &out_tok)?;
            marking = outcome.marking().clone();
        }

        let mut total_tokens = 0usize;
        for &place in wf.net().places() {
            total_tokens += marking.count_at(place);
        }
        assert_eq!(total_tokens, 1);
        Ok(marking.count_at(wf.exit()))
    }

    mod error_display {
        use super::*;

        #[test]
        fn formats_every_compile_error_variant() -> TestResult {
            let t1 = id("T-1")?;
            let p1 = PlaceId::const_new::<1>();
            let variants = [
                CompileError::EmptySubgraph { filter: PlanFilter::Runnable },
                CompileError::PlaceLimitExceeded { required: 257, max: MAX_PLACES },
                CompileError::TransitionLimitExceeded { required: 257, max: MAX_TRANSITIONS },
                CompileError::InputPortLimitExceeded { count: 65, max: MAX_INPUT_PORTS },
                CompileError::OutputPortLimitExceeded {
                    task_id: Some(t1),
                    count: 65,
                    max: MAX_OUTPUT_PLACES,
                },
                CompileError::OutputPortLimitExceeded {
                    task_id: None,
                    count: 65,
                    max: MAX_OUTPUT_PLACES,
                },
                CompileError::Transition(TransitionError::EmptyInputs),
                CompileError::PetriNet(PetriNetError::EmptyPlaces),
                CompileError::WorkflowNet(WorkflowNetError::SameEntryAndExit(p1)),
            ];
            for variant in variants {
                assert_ne!(variant.to_string(), "");
            }
            Ok(())
        }
    }

    mod compilation {
        use super::*;

        #[test]
        fn compiles_diamond_without_synthetic_steps_and_preserves_declared_port_order() -> TestResult
        {
            let rich_root =
                PlanTask::new(id("T-A")?, TaskTitle::from_str("Root A")?, TaskStatus::Pending)
                    .with_description(TaskDescription::from_str("Root description")?)
                    .with_git_branch(TaskBranch::from_str("dkubb/add/a")?)
                    .with_git_worktree_path(TaskWorktreePath::from_str("worktrees/a")?)
                    .with_assignee(TaskAssignee::from_str("worker-a")?);

            let graph = TaskGraph::try_new(vec![
                rich_root,
                make_task("T-B", TaskStatus::Pending, &["T-A"])?,
                make_task("T-C", TaskStatus::Pending, &["T-A"])?,
                // Declare T-C before T-B to prove declared depends_on order is preserved on input ports.
                make_task("T-D", TaskStatus::Pending, &["T-C", "T-B"])?,
            ])?;

            let compiled = graph.compile(PlanFilter::All)?;
            assert_eq!(compiled.filter(), PlanFilter::All);
            assert!(!compiled.has_plan_fork());
            assert!(!compiled.has_plan_join());
            assert_eq!(compiled.workflow().net().places().len(), 6);
            assert_eq!(compiled.workflow().net().transitions().len(), 4);
            assert_eq!(compiled.bindings().len(), 4);
            assert_eq!(compiled.task_order(), &[id("T-A")?, id("T-B")?, id("T-C")?, id("T-D")?]);

            let root_cap = CapabilityId::try_new(FIRST_TASK_CAPABILITY_ID)?;
            let root_binding = compiled.binding(root_cap).ok_or("missing root binding")?;
            assert_eq!(root_binding.capability_id(), root_cap);
            assert_eq!(root_binding.transition_id(), TransitionId::const_new::<1>());
            assert_eq!(root_binding.kind(), PlanStepKind::Task);
            assert_eq!(root_binding.task_id(), Some(&id("T-A")?));
            assert_eq!(root_binding.title().map(TaskTitle::as_str), Some("Root A"));
            assert_eq!(
                root_binding.description().map(TaskDescription::as_str),
                Some("Root description")
            );
            assert_eq!(root_binding.status(), Some(TaskStatus::Pending));
            assert_eq!(root_binding.depends_on(), &[]);
            assert_eq!(root_binding.git_branch().map(TaskBranch::as_str), Some("dkubb/add/a"));
            assert_eq!(
                root_binding.git_worktree_path().map(TaskWorktreePath::as_str),
                Some("worktrees/a")
            );
            assert_eq!(root_binding.assignee().map(TaskAssignee::as_str), Some("worker-a"));

            let join_binding = compiled.binding_for_task(&id("T-D")?).ok_or("missing T-D")?;
            assert_eq!(join_binding.depends_on(), &[id("T-C")?, id("T-B")?]);
            let join_tr = compiled
                .workflow()
                .net()
                .transition(join_binding.transition_id())
                .ok_or("missing T-D transition")?;
            assert_eq!(join_tr.inputs().len(), 2);
            assert!(join_tr.inputs().iter().all(|p| p.kind() == PortKind::Dependency));

            // Confirm input[0] comes from T-C and input[1] comes from T-B.
            let right_binding = compiled.binding_for_task(&id("T-C")?).ok_or("missing T-C")?;
            let left_binding = compiled.binding_for_task(&id("T-B")?).ok_or("missing T-B")?;
            let right_out = compiled
                .workflow()
                .net()
                .transition(right_binding.transition_id())
                .ok_or("missing T-C tr")?
                .outputs()[0];
            let left_out = compiled
                .workflow()
                .net()
                .transition(left_binding.transition_id())
                .ok_or("missing T-B tr")?
                .outputs()[0];
            assert_eq!(join_tr.inputs()[0].place(), right_out);
            assert_eq!(join_tr.inputs()[1].place(), left_out);

            assert_eq!(
                compiled.binding_for_transition(TransitionId::const_new::<1>()),
                Some(root_binding)
            );
            assert_eq!(fire_compiled_end_to_end(&compiled)?, 1);

            #[cfg(feature = "serde")]
            {
                let encoded = serde_json::to_string(&compiled)?;
                assert!(encoded.contains("Root A"));
                let binding_json = serde_json::to_string(root_binding)?;
                assert_eq!(
                    serde_json::from_str::<crate::TaskBinding>(&binding_json)?,
                    root_binding.clone()
                );
            }

            let (wf, map) = compiled.into_parts();
            assert_eq!(wf.net().transitions().len(), map.len());
            Ok(())
        }

        #[test]
        fn compiles_multi_root_multi_leaf_with_plan_fork_and_plan_join() -> TestResult {
            let graph = TaskGraph::try_new(vec![
                make_task("T-R1", TaskStatus::Pending, &[])?,
                make_task("T-R2", TaskStatus::Pending, &[])?,
                make_task("T-L1", TaskStatus::Pending, &["T-R1"])?,
                make_task("T-L2", TaskStatus::Pending, &["T-R1", "T-R2"])?,
            ])?;
            let compiled = graph.compile(PlanFilter::All)?;
            assert!(compiled.has_plan_fork());
            assert!(compiled.has_plan_join());
            // 2 endpoints + 2 fork places + 3 internal edges + 2 join places = 9 places; 4 + 2 = 6 transitions.
            assert_eq!(compiled.workflow().net().places().len(), 9);
            assert_eq!(compiled.workflow().net().transitions().len(), 6);
            assert_eq!(compiled.bindings().len(), 6);

            let fork = compiled.binding(CAP_PLAN_FORK).ok_or("missing fork")?;
            assert_eq!(fork.kind(), PlanStepKind::PlanFork);
            assert_eq!(fork.task_id(), None);
            assert_eq!(fork.title(), None);
            assert_eq!(fork.status(), None);

            let join = compiled.binding(CAP_PLAN_JOIN).ok_or("missing join")?;
            assert_eq!(join.kind(), PlanStepKind::PlanJoin);
            assert_eq!(join.task_id(), None);
            assert_eq!(join.title(), None);
            assert_eq!(join.depends_on(), &[id("T-L1")?, id("T-L2")?]);

            for tr in compiled.workflow().net().transitions() {
                if let TransitionBody::Atomic(cap) = tr.body() {
                    let b = compiled.binding(*cap).ok_or("unbound capability")?;
                    assert_eq!(b.transition_id(), tr.id());
                }
            }

            assert_eq!(fire_compiled_end_to_end(&compiled)?, 1);
            Ok(())
        }

        #[test]
        fn rejects_empty_subgraph_and_capacity_overflows() -> TestResult {
            let done_only =
                TaskGraph::try_new(vec![make_task("T-1", TaskStatus::Completed, &[])?])?;
            assert_eq!(
                done_only.compile(PlanFilter::Runnable),
                Err(CompileError::EmptySubgraph { filter: PlanFilter::Runnable })
            );

            // > 64 roots overflows PlanFork output places.
            let mut many_roots = Vec::new();
            for i in 0..=MAX_OUTPUT_PLACES {
                many_roots.push(make_task(&format!("R-{i:03}"), TaskStatus::Pending, &[])?);
            }
            let g_roots = TaskGraph::try_new(many_roots)?;
            assert_eq!(
                g_roots.compile(PlanFilter::All),
                Err(CompileError::OutputPortLimitExceeded {
                    task_id: None,
                    count: MAX_OUTPUT_PLACES + 1,
                    max: MAX_OUTPUT_PLACES,
                })
            );

            // Single root fanning out to 65 leaves overflows task output places.
            let mut fanout = vec![make_task("A-ROOT", TaskStatus::Pending, &[])?];
            for i in 0..=MAX_OUTPUT_PLACES {
                fanout.push(make_task(&format!("L-{i:03}"), TaskStatus::Pending, &["A-ROOT"])?);
            }
            let g_fanout = TaskGraph::try_new(fanout)?;
            assert_eq!(
                g_fanout.compile(PlanFilter::All),
                Err(CompileError::OutputPortLimitExceeded {
                    task_id: Some(id("A-ROOT")?),
                    count: MAX_OUTPUT_PLACES + 1,
                    max: MAX_OUTPUT_PLACES,
                })
            );

            // 1 root -> 2 mid -> 65 leaves (33 from M1, 32 from M2) overflows PlanJoin input ports.
            let mut many_leaves = vec![
                make_task("A-ROOT", TaskStatus::Pending, &[])?,
                make_task("M-1", TaskStatus::Pending, &["A-ROOT"])?,
                make_task("M-2", TaskStatus::Pending, &["A-ROOT"])?,
            ];
            for i in 0..33 {
                many_leaves.push(make_task(&format!("L1-{i:02}"), TaskStatus::Pending, &["M-1"])?);
            }
            for i in 0..32 {
                many_leaves.push(make_task(&format!("L2-{i:02}"), TaskStatus::Pending, &["M-2"])?);
            }
            let g_leaves = TaskGraph::try_new(many_leaves)?;
            assert_eq!(
                g_leaves.compile(PlanFilter::All),
                Err(CompileError::InputPortLimitExceeded {
                    count: MAX_INPUT_PORTS + 1,
                    max: MAX_INPUT_PORTS,
                })
            );

            // 257-node linear chain overflows MAX_TRANSITIONS.
            let mut chain = vec![make_task("N-000", TaskStatus::Pending, &[])?];
            for i in 1..=MAX_TRANSITIONS {
                let prev = format!("N-{:03}", i - 1);
                chain.push(make_task(&format!("N-{i:03}"), TaskStatus::Pending, &[&prev])?);
            }
            let g_chain = TaskGraph::try_new(chain)?;
            assert_eq!(
                g_chain.compile(PlanFilter::All),
                Err(CompileError::TransitionLimitExceeded {
                    required: MAX_TRANSITIONS + 1,
                    max: MAX_TRANSITIONS,
                })
            );

            // 256-node linear chain has 256 transitions (ok) but 257 places -> overflows MAX_PLACES.
            let mut chain256 = vec![make_task("N-000", TaskStatus::Pending, &[])?];
            for i in 1..MAX_TRANSITIONS {
                let prev = format!("N-{:03}", i - 1);
                chain256.push(make_task(&format!("N-{i:03}"), TaskStatus::Pending, &[&prev])?);
            }
            let g_chain256 = TaskGraph::try_new(chain256)?;
            assert_eq!(
                g_chain256.compile(PlanFilter::All),
                Err(CompileError::PlaceLimitExceeded { required: MAX_PLACES + 1, max: MAX_PLACES })
            );
            Ok(())
        }

        #[test]
        fn compiles_seven_independent_tasks_into_nine_bindings_with_fork_and_join() -> TestResult {
            let mut tasks = Vec::with_capacity(7);
            for idx in 0..7 {
                tasks.push(make_task(&format!("T-{idx:02}"), TaskStatus::Pending, &[])?);
            }
            let graph = TaskGraph::try_new(tasks)?;
            let compiled = graph.compile(PlanFilter::All)?;
            assert!(compiled.has_plan_fork());
            assert!(compiled.has_plan_join());
            assert_eq!(compiled.bindings().len(), 9);
            assert_eq!(compiled.workflow().net().transitions().len(), 9);
            assert_eq!(fire_compiled_end_to_end(&compiled)?, 1);
            Ok(())
        }

        #[test]
        fn lowers_transitively_redundant_edges_to_control_ports_preserving_depends_on() -> TestResult
        {
            // T-A -> T-B -> T-D, T-A -> T-C -> T-D, plus transitive shortcut T-A -> T-D.
            let graph = TaskGraph::try_new(vec![
                make_task("T-A", TaskStatus::Pending, &[])?,
                make_task("T-B", TaskStatus::Pending, &["T-A"])?,
                make_task("T-C", TaskStatus::Pending, &["T-A"])?,
                make_task("T-D", TaskStatus::Pending, &["T-A", "T-C", "T-B"])?,
            ])?;
            let compiled = graph.compile(PlanFilter::All)?;

            let td_binding = compiled.binding_for_task(&id("T-D")?).ok_or("missing T-D")?;
            // Full declared depends_on order stays intact on TaskBinding metadata.
            assert_eq!(td_binding.depends_on(), &[id("T-A")?, id("T-C")?, id("T-B")?]);

            let td_tr = compiled
                .workflow()
                .net()
                .transition(td_binding.transition_id())
                .ok_or("missing T-D transition")?;
            let kinds: Vec<PortKind> =
                td_tr.inputs().iter().map(symbiote_petri::InputPort::kind).collect();
            assert_eq!(kinds, vec![PortKind::Control, PortKind::Dependency, PortKind::Dependency]);
            assert_eq!(fire_compiled_end_to_end(&compiled)?, 1);
            Ok(())
        }
    }

    mod task_binding {
        use super::*;
        use crate::compile::{
            BoundTask, JoinedLeaves, TaskBinding, TaskBindingBody, TaskBindingError,
        };
        use crate::domain::MAX_DEPENDS_PER_TASK;

        #[test]
        fn enforces_closed_role_payloads_and_error_variants() -> TestResult {
            let t1 = id("T-1")?;
            let t2 = id("T-2")?;
            let tr1 = TransitionId::const_new::<1>();
            let tr2 = TransitionId::const_new::<2>();
            let tr3 = TransitionId::const_new::<3>();
            let cap_task = CapabilityId::const_new::<1001>();

            let fork = TaskBinding::plan_fork(tr1);
            assert_eq!(fork.body(), &TaskBindingBody::PlanFork);
            assert_eq!(fork.capability_id(), CAP_PLAN_FORK);
            assert_eq!(fork.kind(), PlanStepKind::PlanFork);
            assert_eq!(fork.task(), None);
            assert_eq!(fork.task_id(), None);
            assert_eq!(fork.title(), None);
            assert_eq!(fork.description(), None);
            assert_eq!(fork.status(), None);
            assert_eq!(fork.depends_on(), []);
            assert_eq!(fork.git_branch(), None);
            assert_eq!(fork.git_worktree_path(), None);
            assert_eq!(fork.assignee(), None);

            let leaves = JoinedLeaves::try_new(vec![t1.clone(), t2.clone()])?;
            assert_eq!(leaves.as_slice(), &[t1.clone(), t2.clone()]);
            assert_eq!(&*leaves, &[t1.clone(), t2.clone()]);
            let join = TaskBinding::plan_join(tr3, leaves);
            assert!(matches!(join.body(), TaskBindingBody::PlanJoin(_)));
            assert_eq!(join.capability_id(), CAP_PLAN_JOIN);
            assert_eq!(join.kind(), PlanStepKind::PlanJoin);
            assert_eq!(join.task(), None);
            assert_eq!(join.depends_on(), &[t1.clone(), t2.clone()]);

            let plan_task =
                PlanTask::new(t1.clone(), TaskTitle::from_str("Work")?, TaskStatus::Pending)
                    .with_depends_on(vec![t2.clone()]);
            let bound = BoundTask::try_from_plan_task(cap_task, &plan_task)?;
            let task_b = TaskBinding::for_task(tr2, bound.clone());
            assert_eq!(task_b.task(), Some(&bound));
            assert_eq!(task_b.capability_id(), cap_task);
            assert_eq!(task_b.kind(), PlanStepKind::Task);
            assert_eq!(task_b.task_id(), Some(&t1));
            assert_eq!(task_b.depends_on(), core::slice::from_ref(&t2));
            Ok(())
        }

        #[test]
        fn rejects_invalid_joined_leaves_and_bound_task_inputs_with_clear_display() -> TestResult {
            let t1 = id("T-1")?;
            let t2 = id("T-2")?;
            let cap_task = CapabilityId::const_new::<1001>();

            // JoinedLeaves rejections.
            assert_eq!(
                JoinedLeaves::try_new(Vec::new()),
                Err(TaskBindingError::TooFewJoinedLeaves { count: 0 })
            );
            assert_eq!(
                JoinedLeaves::try_new(vec![t1.clone()]),
                Err(TaskBindingError::TooFewJoinedLeaves { count: 1 })
            );
            assert_eq!(
                JoinedLeaves::try_new(vec![t1.clone(), t1.clone()]),
                Err(TaskBindingError::DuplicateDependency(t1.clone()))
            );
            let mut too_many_leaves = Vec::new();
            for i in 0..=MAX_INPUT_PORTS {
                too_many_leaves.push(id(&format!("L-{i:03}"))?);
            }
            assert_eq!(
                JoinedLeaves::try_new(too_many_leaves),
                Err(TaskBindingError::TooManyJoinedLeaves {
                    count: MAX_INPUT_PORTS + 1,
                    max: MAX_INPUT_PORTS,
                })
            );

            // BoundTask rejections.
            let plan_task =
                PlanTask::new(t1.clone(), TaskTitle::from_str("Work")?, TaskStatus::Pending)
                    .with_depends_on(vec![t2.clone()]);
            assert_eq!(
                BoundTask::try_from_plan_task(CAP_PLAN_FORK, &plan_task),
                Err(TaskBindingError::ReservedTaskCapability(CAP_PLAN_FORK))
            );
            assert_eq!(
                BoundTask::try_from_plan_task(CapabilityId::const_new::<1000>(), &plan_task),
                Err(TaskBindingError::ReservedTaskCapability(CapabilityId::const_new::<1000>()))
            );
            assert!(
                BoundTask::try_from_plan_task(CapabilityId::const_new::<1256>(), &plan_task)
                    .is_ok()
            );
            assert_eq!(
                BoundTask::try_from_plan_task(CapabilityId::const_new::<1257>(), &plan_task),
                Err(TaskBindingError::TaskCapabilityOutOfRange(CapabilityId::const_new::<1257>()))
            );
            let self_dep =
                PlanTask::new(t1.clone(), TaskTitle::from_str("Self")?, TaskStatus::Pending)
                    .with_depends_on(vec![t1.clone()]);
            assert_eq!(
                BoundTask::try_from_plan_task(cap_task, &self_dep),
                Err(TaskBindingError::SelfDependency(t1.clone()))
            );
            let dup_dep =
                PlanTask::new(t1.clone(), TaskTitle::from_str("Dup")?, TaskStatus::Pending)
                    .with_depends_on(vec![t2.clone(), t2.clone()]);
            assert_eq!(
                BoundTask::try_from_plan_task(cap_task, &dup_dep),
                Err(TaskBindingError::DuplicateDependency(t2.clone()))
            );
            let mut too_many_deps = Vec::new();
            for i in 0..=MAX_DEPENDS_PER_TASK {
                too_many_deps.push(id(&format!("D-{i:03}"))?);
            }
            let over_dep =
                PlanTask::new(t1.clone(), TaskTitle::from_str("Over")?, TaskStatus::Pending)
                    .with_depends_on(too_many_deps);
            assert_eq!(
                BoundTask::try_from_plan_task(cap_task, &over_dep),
                Err(TaskBindingError::TooManyDependencies {
                    task_id: t1.clone(),
                    count: MAX_DEPENDS_PER_TASK + 1,
                    max: MAX_DEPENDS_PER_TASK,
                })
            );

            let errs = [
                TaskBindingError::InvalidSyntheticCapability {
                    kind: PlanStepKind::PlanFork,
                    expected: CAP_PLAN_FORK,
                    actual: CAP_PLAN_JOIN,
                },
                TaskBindingError::ReservedTaskCapability(CAP_PLAN_FORK),
                TaskBindingError::TaskCapabilityOutOfRange(CapabilityId::const_new::<1257>()),
                TaskBindingError::TooManyDependencies { task_id: t1.clone(), count: 65, max: 64 },
                TaskBindingError::SelfDependency(t1),
                TaskBindingError::DuplicateDependency(t2),
                TaskBindingError::TooFewJoinedLeaves { count: 0 },
                TaskBindingError::TooManyJoinedLeaves { count: 65, max: 64 },
            ];
            for err in errs {
                assert_ne!(err.to_string(), "");
            }

            Ok(())
        }

        #[cfg(feature = "serde")]
        #[test]
        fn serde_round_trips_and_rejects_impossible_role_payloads() -> TestResult {
            let t1 = id("T-1")?;
            let t2 = id("T-2")?;
            let fork = TaskBinding::plan_fork(TransitionId::const_new::<1>());
            let leaves = JoinedLeaves::try_new(vec![t1.clone(), t2.clone()])?;
            let join = TaskBinding::plan_join(TransitionId::const_new::<3>(), leaves);
            let plan_task = PlanTask::new(t1, TaskTitle::from_str("Work")?, TaskStatus::Pending)
                .with_depends_on(vec![t2]);
            let bound =
                BoundTask::try_from_plan_task(CapabilityId::const_new::<1001>(), &plan_task)?;
            let task_b = TaskBinding::for_task(TransitionId::const_new::<2>(), bound);

            for binding in [&fork, &task_b, &join] {
                let wire = serde_json::to_string(binding)?;
                assert_eq!(serde_json::from_str::<TaskBinding>(&wire)?, *binding);
            }

            // Astra audit_planmodel.log attack witnesses must all fail closed.
            let invalid_payloads = [
                r#"{"kind":"task","capability_id":1001,"transition_id":2,"title":"A","status":"pending","depends_on":[]}"#,
                r#"{"kind":"task","capability_id":1001,"transition_id":2,"task_id":null,"title":"A","status":"pending","depends_on":[]}"#,
                r#"{"kind":"task","capability_id":1,"transition_id":1,"task_id":"T-1","title":"A","status":"pending","depends_on":[]}"#,
                r#"{"kind":"task","capability_id":1000,"transition_id":1,"task_id":"T-1","title":"A","status":"pending","depends_on":[]}"#,
                r#"{"kind":"task","capability_id":1257,"transition_id":1,"task_id":"T-1","title":"A","status":"pending","depends_on":[]}"#,
                r#"{"kind":"plan_join","capability_id":2,"transition_id":4,"depends_on":[]}"#,
                r#"{"kind":"plan_join","capability_id":2,"transition_id":4,"depends_on":["T-1"]}"#,
                r#"{"kind":"plan_join","capability_id":2,"transition_id":4,"depends_on":["T-1","T-1"]}"#,
                r#"{"kind":"plan_join","capability_id":1001,"transition_id":4,"depends_on":["T-1","T-2"]}"#,
                r#"{"kind":"plan_fork","capability_id":2,"transition_id":1}"#,
                r#"{"kind":"plan_fork","capability_id":1,"transition_id":1,"task_id":"T-1"}"#,
                r#"{"kind":"plan_fork","capability_id":1,"transition_id":1,"depends_on":[]}"#,
                r#"{"kind":"plan_join","capability_id":2,"transition_id":4,"depends_on":["T-1","T-2"],"title":"X"}"#,
                r#"{"kind":"task","capability_id":1001,"transition_id":2,"task_id":"T-1","title":"A","status":"pending","depends_on":["T-1"]}"#,
                r#"{"kind":"task","capability_id":1001,"transition_id":2,"task_id":"T-1","title":"A","status":"pending","depends_on":["T-2","T-2"]}"#,
            ];
            for payload in invalid_payloads {
                assert!(
                    serde_json::from_str::<TaskBinding>(payload).is_err(),
                    "expected TaskBinding serde rejection for: {payload}"
                );
            }

            let deps65: Vec<alloc::string::String> =
                (0..65).map(|i| format!("\"D-{i:03}\"")).collect();
            let over65 = format!(
                r#"{{"kind":"task","capability_id":1001,"transition_id":2,"task_id":"T-1","title":"A","status":"pending","depends_on":[{}]}}"#,
                deps65.join(",")
            );
            assert!(serde_json::from_str::<TaskBinding>(&over65).is_err());

            Ok(())
        }
    }
}

#[cfg(test)]
mod proptests {
    use alloc::format;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::str::FromStr;

    use proptest::prelude::*;
    use symbiote_petri::{ColoredToken, GuardTag, PortKind, TransitionBody};

    use crate::domain::{PlanFilter, PlanTask, TaskId, TaskStatus, TaskTitle};
    use crate::graph::TaskGraph;
    use crate::proofs::classify_dependency_ports;

    proptest! {
        #[test]
        fn any_small_acyclic_dag_compiles_and_fires_cleanly_to_single_exit_token(
            n in 1usize..10,
            edge_mask in prop::collection::vec(any::<bool>(), 0..45),
        ) {
            let mut tasks = Vec::with_capacity(n);
            let mut bit_idx = 0usize;
            for i in 0..n {
                let mut deps = Vec::new();
                for j in 0..i {
                    if bit_idx < edge_mask.len() && edge_mask[bit_idx] {
                        let dep_id = TaskId::from_str(&format!("T-{j:02}"));
                        prop_assert!(dep_id.is_ok());
                        if let Ok(dep_id) = dep_id {
                            deps.push(dep_id);
                        }
                    }
                    bit_idx += 1;
                }
                let tid = TaskId::from_str(&format!("T-{i:02}"));
                let title = TaskTitle::from_str(&format!("Task {i}"));
                prop_assert!(tid.is_ok());
                prop_assert!(title.is_ok());
                if let (Ok(tid), Ok(title)) = (tid, title) {
                    tasks.push(PlanTask::new(tid, title, TaskStatus::Pending).with_depends_on(deps));
                }
            }
            prop_assert_eq!(tasks.len(), n);

            let graph = TaskGraph::try_new(tasks);
            prop_assert!(graph.is_ok(), "in-bounds acyclic tasks must form a valid TaskGraph: {graph:?}");
            if let Ok(graph) = graph {
                let compiled = graph.compile(PlanFilter::All);
                prop_assert!(
                    compiled.is_ok(),
                    "in-bounds {n}-task DAG must compile cleanly: {compiled:?}"
                );
                if let Ok(compiled) = compiled {
                    let expected_bindings = n
                        + usize::from(compiled.has_plan_fork())
                        + usize::from(compiled.has_plan_join());
                    prop_assert_eq!(compiled.bindings().len(), expected_bindings);

                    let wf = compiled.workflow();
                    prop_assert_eq!(wf.net().transitions().len(), compiled.bindings().len());
                    for tr in wf.net().transitions() {
                        if let TransitionBody::Atomic(cap) = tr.body() {
                            prop_assert!(compiled.binding(*cap).is_some());
                        }
                    }

                    // Every task transition must match Verus-verified transitive-reduction port kinds
                    // and retain at least one Dependency input port.
                    let mut all_edges = Vec::new();
                    for (v_idx, task) in graph.tasks().iter().enumerate() {
                        for dep in task.depends_on() {
                            if let Some(u_idx) = graph.index_of(dep) {
                                all_edges.push((u_idx, v_idx));
                            }
                        }
                    }
                    let expected_kinds = classify_dependency_ports(graph.len(), &all_edges);
                    prop_assert!(expected_kinds.is_some());
                    if let Some(expected_kinds) = expected_kinds {
                        let mut edge_cursor = 0usize;
                        for task in graph.tasks() {
                            let binding = compiled.binding_for_task(task.id());
                            prop_assert!(binding.is_some());
                            if let Some(binding) = binding {
                                prop_assert_eq!(binding.depends_on(), task.depends_on());
                                let tr = wf.net().transition(binding.transition_id());
                                prop_assert!(tr.is_some());
                                if let Some(tr) = tr {
                                    prop_assert!(
                                        tr.inputs().iter().any(|p| p.kind() == PortKind::Dependency)
                                    );
                                    if !task.depends_on().is_empty() {
                                        let actual_kinds: Vec<PortKind> = tr
                                            .inputs()
                                            .iter()
                                            .map(symbiote_petri::InputPort::kind)
                                            .collect();
                                        let dep_count = task.depends_on().len();
                                        prop_assert_eq!(
                                            actual_kinds.as_slice(),
                                            &expected_kinds[edge_cursor..(edge_cursor + dep_count)]
                                        );
                                        edge_cursor += dep_count;
                                    }
                                }
                            }
                        }
                    }

                    let g = GuardTag::const_new::<1>();
                    let mut marking = wf.initial_marking(ColoredToken::new(1u64, 1u64, g));
                    for (next_ev, tr) in (2u64..).zip(wf.net().transitions().iter()) {
                        let picks = vec![0usize; tr.inputs().len()];
                        let tok = ColoredToken::new(next_ev, next_ev * 10, g);
                        let fired = wf.fire(&marking, tr.id(), &picks, &tok);
                        prop_assert!(fired.is_ok());
                        if let Ok(outcome) = fired {
                            marking = outcome.marking().clone();
                        }
                    }
                    prop_assert_eq!(marking.count_at(wf.exit()), 1);
                    let total: usize = wf.net().places().iter().map(|&p| marking.count_at(p)).sum();
                    prop_assert_eq!(total, 1);

                    #[cfg(feature = "serde")]
                    for binding in compiled.bindings().values() {
                        let wire = serde_json::to_string(binding);
                        prop_assert!(wire.is_ok());
                        if let Ok(json) = wire {
                            let decoded = serde_json::from_str::<crate::TaskBinding>(&json).ok();
                            prop_assert_eq!(decoded.as_ref(), Some(binding));
                        }
                    }
                }
            }
        }
    }

    mod bound_task {
        use core::str::FromStr;

        use proptest::prelude::*;
        use symbiote_kernel::CapabilityId;

        use crate::compile::{BoundTask, TaskBindingError};
        use crate::domain::{
            FIRST_TASK_CAPABILITY_ID, LAST_TASK_CAPABILITY_ID, PlanTask, TaskId, TaskStatus,
            TaskTitle,
        };

        proptest! {
            #[test]
            fn try_from_plan_task_enforces_compiler_capability_range(
                raw_cap in prop_oneof![1u16..=1005, 1250u16..=1270, 65_000u16..=u16::MAX]
            ) {
                if let (Ok(cap), Ok(tid), Ok(title)) = (
                    CapabilityId::try_new(raw_cap),
                    TaskId::from_str("T-1"),
                    TaskTitle::from_str("Work"),
                ) {
                    let task = PlanTask::new(tid, title, TaskStatus::Pending);
                    let res = BoundTask::try_from_plan_task(cap, &task);
                    if raw_cap < FIRST_TASK_CAPABILITY_ID {
                        prop_assert_eq!(res, Err(TaskBindingError::ReservedTaskCapability(cap)));
                    } else if raw_cap > LAST_TASK_CAPABILITY_ID {
                        prop_assert_eq!(res, Err(TaskBindingError::TaskCapabilityOutOfRange(cap)));
                    } else {
                        prop_assert!(res.is_ok_and(|b| b.capability_id() == cap));
                    }
                }
            }
        }
    }
}
