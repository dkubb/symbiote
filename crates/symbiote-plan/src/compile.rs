//! Deterministic `TaskGraph` to validated `WorkflowNet` compiler and `TaskBinding` catalog.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;
use core::ops::Deref;

use symbiote_kernel::CapabilityId;
use symbiote_petri::{
    GuardTag, InputPort, MAX_INPUT_PORTS, MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS, PetriNet,
    PetriNetError, PlaceId, Transition, TransitionError, TransitionId, WorkflowNet,
    WorkflowNetError,
};

use crate::domain::{
    CAP_PLAN_FORK, CAP_PLAN_JOIN, FIRST_TASK_CAPABILITY_ID, LAST_TASK_CAPABILITY_ID,
    MAX_DEPENDS_PER_TASK, PlanFilter, PlanStepKind, PlanTask, TaskAssignee, TaskBranch,
    TaskDescription, TaskId, TaskStatus, TaskTitle, TaskWorktreePath,
};
use crate::graph::TaskGraph;
use crate::proofs::task_capability_raw;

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
                        alloc_places
                            .edge_places
                            .get(&(u_idx, idx))
                            .copied()
                            .map(|p| InputPort::dependency(p, None))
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

fn assemble_compiled_plan(
    filter: PlanFilter,
    sub: &TaskGraph,
    layout: &SubgraphLayout,
    allocated: AllocatedPlaces,
) -> Result<CompiledPlan, CompileError> {
    let entry = allocated.entry;
    let exit = allocated.exit;
    let places = allocated.places.clone();
    let built = build_transitions_and_bindings(sub, layout, allocated)?;

    let net = PetriNet::try_new(places, built.transitions).map_err(CompileError::PetriNet)?;
    let workflow =
        WorkflowNet::try_new(net, entry, exit, Vec::new()).map_err(CompileError::WorkflowNet)?;

    Ok(CompiledPlan {
        filter,
        workflow,
        bindings: built.bindings,
        task_order: built.task_order,
        has_plan_fork: layout.has_plan_fork,
        has_plan_join: layout.has_plan_join,
    })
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
        let sub = self.filter(filter);
        let layout = analyze_subgraph(&sub, filter)?;
        let allocated = allocate_places(&layout);
        assemble_compiled_plan(filter, &sub, &layout, allocated)
    }
}

#[cfg(test)]
#[path = "../tests/unit/compile.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/compile.rs"]
mod proptests;
