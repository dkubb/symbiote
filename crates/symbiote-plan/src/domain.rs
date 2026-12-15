//! Bounded `verin` domain types, closed sets, and `PlanTask` records for `symbiote-plan`.

use alloc::string::String;
use alloc::vec::Vec;

use symbiote_kernel::CapabilityId;

/// Maximum UTF-8 byte length permitted in a raw [`PlanYaml`] document (`1 MiB`).
pub const MAX_PLAN_YAML_BYTES: usize = 1_048_576;

/// Maximum number of `PlanTask` entries permitted in one [`PlanYaml`] document.
pub const MAX_PLAN_TASKS: usize = 1024;

/// Maximum number of `depends_on` entries permitted on one `PlanTask`.
pub const MAX_DEPENDS_PER_TASK: usize = 64;

/// Reserved `CapabilityId` assigned to synthetic `PlanStepKind::PlanFork` transitions.
pub const CAP_PLAN_FORK: CapabilityId = CapabilityId::const_new::<1>();

/// Reserved `CapabilityId` assigned to synthetic `PlanStepKind::PlanJoin` transitions.
pub const CAP_PLAN_JOIN: CapabilityId = CapabilityId::const_new::<2>();

/// First `CapabilityId` value assigned to compiled `PlanTask` transitions (`1001`).
pub const FIRST_TASK_CAPABILITY_ID: u16 = 1001;

/// Last `CapabilityId` value assignable to compiled `PlanTask` transitions (`2024`).
pub const LAST_TASK_CAPABILITY_ID: u16 = 2024;

/// Bounded UTF-8 YAML document representing a `dag-chart` task plan (`1..=1_048_576` bytes).
///
/// Leading whitespace is preserved so YAML indentation remains intact before parsing.
#[verin::domain(bytes(1..=1_048_576))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PlanYaml(String);

/// Normalized, bounded identifier for a `PlanTask` (`1..=128` ASCII bytes).
///
/// Leading and trailing ASCII whitespace is trimmed on construction. Valid
/// values contain only ASCII letters, digits, `-`, `_`, `.`, and `/`.
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=128),
    each_char(ascii_alphanumeric | '-' | '_' | '.' | '/')
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskId(String);

/// Normalized, bounded single-line title for a `PlanTask` (`1..=256` printable bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=256), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskTitle(String);

/// Normalized, bounded description text for a `PlanTask` (`1..=16_384` UTF-8 bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=16_384))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskDescription(String);

/// Normalized, bounded Git branch name attached to a `PlanTask` (`1..=256` printable bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=256), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskBranch(String);

/// Normalized, bounded Git worktree path attached to a `PlanTask` (`1..=1024` printable bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=1024), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskWorktreePath(String);

/// Normalized, bounded assignee label attached to a `PlanTask` (`1..=256` printable bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=256), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskAssignee(String);

/// Closed lifecycle classification of a `PlanTask` in a `dag-chart` plan.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TaskStatus {
    /// Task has not been claimed or executed yet.
    #[verin(wire = "pending")]
    Pending,
    /// Task is currently claimed and in progress.
    #[verin(wire = "active")]
    Active,
    /// Task has completed and satisfies downstream prerequisites.
    #[verin(wire = "completed")]
    Completed,
    /// Task terminated in error and blocks downstream dependents.
    #[verin(wire = "error")]
    Error,
}

/// Closed subgraph selection filter applied when compiling a `TaskGraph`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PlanFilter {
    /// Include every `PlanTask` regardless of `TaskStatus`.
    #[verin(wire = "all")]
    All,
    /// Include `Active` and `Pending` tasks whose external prerequisites are `Completed`.
    #[verin(wire = "runnable")]
    Runnable,
    /// Include `Pending` tasks whose external prerequisites are `Completed`.
    #[verin(wire = "pending_only")]
    PendingOnly,
}

/// Closed classification of an atomic `Transition` inside a `CompiledPlan`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PlanStepKind {
    /// Synthetic structural fan-out `Transition` splitting `entry` to multiple root tasks.
    #[verin(wire = "plan_fork")]
    PlanFork,
    /// Real `PlanTask` `Transition` dispatched to an external worker.
    #[verin(wire = "task")]
    Task,
    /// Synthetic structural fan-in `Transition` joining multiple leaf tasks into `exit`.
    #[verin(wire = "plan_join")]
    PlanJoin,
}

/// Validated `dag-chart` task definition with bounded execution-planning fields.
///
/// Retains `id`, `title`, `description`, `status`, `depends_on`, `git_branch`,
/// `git_worktree_path`, and `assignee`. Auxiliary `dag-chart` audit metadata
/// (`decision`, `error`, `evidence`, `git_base_revision`, `git_head_revision`,
/// and `git_prerequisites`) is validated during YAML parsing and omitted from
/// compiled execution plans.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct PlanTask {
    id: TaskId,
    title: TaskTitle,
    description: Option<TaskDescription>,
    status: TaskStatus,
    depends_on: Vec<TaskId>,
    git_branch: Option<TaskBranch>,
    git_worktree_path: Option<TaskWorktreePath>,
    assignee: Option<TaskAssignee>,
}

impl PlanTask {
    /// Construct a `PlanTask` with required identity, title, and `TaskStatus`.
    #[inline]
    #[must_use]
    pub const fn new(id: TaskId, title: TaskTitle, status: TaskStatus) -> Self {
        Self {
            id,
            title,
            description: None,
            status,
            depends_on: Vec::new(),
            git_branch: None,
            git_worktree_path: None,
            assignee: None,
        }
    }

    /// Attach a validated [`TaskDescription`] to this `PlanTask`.
    #[inline]
    #[must_use]
    pub fn with_description(mut self, description: TaskDescription) -> Self {
        self.description = Some(description);
        self
    }

    /// Attach ordered `depends_on` prerequisite `TaskId`s to this `PlanTask`.
    #[inline]
    #[must_use]
    pub fn with_depends_on(mut self, depends_on: Vec<TaskId>) -> Self {
        self.depends_on = depends_on;
        self
    }

    /// Attach a validated [`TaskBranch`] to this `PlanTask`.
    #[inline]
    #[must_use]
    pub fn with_git_branch(mut self, git_branch: TaskBranch) -> Self {
        self.git_branch = Some(git_branch);
        self
    }

    /// Attach a validated [`TaskWorktreePath`] to this `PlanTask`.
    #[inline]
    #[must_use]
    pub fn with_git_worktree_path(mut self, git_worktree_path: TaskWorktreePath) -> Self {
        self.git_worktree_path = Some(git_worktree_path);
        self
    }

    /// Attach a validated [`TaskAssignee`] to this `PlanTask`.
    #[inline]
    #[must_use]
    pub fn with_assignee(mut self, assignee: TaskAssignee) -> Self {
        self.assignee = Some(assignee);
        self
    }

    /// Return the unique `TaskId` of this `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn id(&self) -> &TaskId {
        &self.id
    }

    /// Return the validated [`TaskTitle`] of this `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn title(&self) -> &TaskTitle {
        &self.title
    }

    /// Return the optional [`TaskDescription`] of this `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn description(&self) -> Option<&TaskDescription> {
        self.description.as_ref()
    }

    /// Return the [`TaskStatus`] of this `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn status(&self) -> TaskStatus {
        self.status
    }

    /// Return the declared prerequisite `TaskId` slice in original order.
    #[inline]
    #[must_use]
    pub fn depends_on(&self) -> &[TaskId] {
        &self.depends_on
    }

    /// Return the optional [`TaskBranch`] of this `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn git_branch(&self) -> Option<&TaskBranch> {
        self.git_branch.as_ref()
    }

    /// Return the optional [`TaskWorktreePath`] of this `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn git_worktree_path(&self) -> Option<&TaskWorktreePath> {
        self.git_worktree_path.as_ref()
    }

    /// Return the optional [`TaskAssignee`] of this `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn assignee(&self) -> Option<&TaskAssignee> {
        self.assignee.as_ref()
    }
}

verin::verus! {
    impl TaskId {
        /// Return the first ASCII byte of this validated [`TaskId`].
        ///
        /// Verus proves panic-free indexing and allowed-alphabet membership
        /// with zero preconditions.
        #[inline]
        #[must_use]
        pub fn first_byte(&self) -> (out: u8)
            ensures
                out == self@[0],
                1 <= self@.len() && self@.len() <= 128,
                self@ == vstd::utf8::encode_utf8(self.spec_chars()),
                forall|i: vstd::prelude::int| 0 <= i < self@.len() ==> (
                    (b'a' <= #[trigger] self@[i] && self@[i] <= b'z')
                        || (b'A' <= self@[i] && self@[i] <= b'Z')
                        || (b'0' <= self@[i] && self@[i] <= b'9')
                        || self@[i] == b'-'
                        || self@[i] == b'_'
                        || self@[i] == b'.'
                        || self@[i] == b'/'
                ),
                (b'a' <= out && out <= b'z')
                    || (b'A' <= out && out <= b'Z')
                    || (b'0' <= out && out <= b'9')
                    || out == b'-'
                    || out == b'_'
                    || out == b'.'
                    || out == b'/',
        {
            self.as_str().as_bytes()[0]
        }
    }

    impl TaskStatus {
        /// Specification predicate: `true` when this task is `Completed`.
        pub open spec fn spec_is_completed(self) -> bool {
            matches!(self, TaskStatus::Completed)
        }

        /// Specification predicate: `true` when this task is `Pending`.
        pub open spec fn spec_is_pending(self) -> bool {
            matches!(self, TaskStatus::Pending)
        }

        /// Specification predicate: `true` when this task is `Active`.
        pub open spec fn spec_is_active(self) -> bool {
            matches!(self, TaskStatus::Active)
        }

        /// Specification predicate: `true` when this task is `Error`.
        pub open spec fn spec_is_error(self) -> bool {
            matches!(self, TaskStatus::Error)
        }

        /// Return `true` when this task is `Completed`.
        #[inline]
        #[must_use]
        pub const fn is_completed(self) -> (out: bool)
            ensures
                out == self.spec_is_completed(),
        {
            matches!(self, Self::Completed)
        }

        /// Return `true` when this task is `Pending`.
        #[inline]
        #[must_use]
        pub const fn is_pending(self) -> (out: bool)
            ensures
                out == self.spec_is_pending(),
        {
            matches!(self, Self::Pending)
        }

        /// Return `true` when this task is `Active`.
        #[inline]
        #[must_use]
        pub const fn is_active(self) -> (out: bool)
            ensures
                out == self.spec_is_active(),
        {
            matches!(self, Self::Active)
        }

        /// Return `true` when this task is `Error`.
        #[inline]
        #[must_use]
        pub const fn is_error(self) -> (out: bool)
            ensures
                out == self.spec_is_error(),
        {
            matches!(self, Self::Error)
        }
    }

    impl PlanFilter {
        /// Specification predicate: `true` when `filter` permits tasks with `status`.
        pub open spec fn spec_allows_status(self, status: TaskStatus) -> bool {
            match self {
                PlanFilter::All => true,
                PlanFilter::Runnable => status.spec_is_pending() || status.spec_is_active(),
                PlanFilter::PendingOnly => status.spec_is_pending(),
            }
        }

        /// Specification predicate: `true` when an unselected external dependency
        /// with `dep_status` is already satisfied under `self`.
        pub open spec fn spec_external_prerequisite_satisfied(self, dep_status: TaskStatus) -> bool {
            match self {
                PlanFilter::All => true,
                PlanFilter::Runnable | PlanFilter::PendingOnly => dep_status.spec_is_completed(),
            }
        }

        /// Return `true` when `self` allows compiling tasks in `status`.
        #[inline]
        #[must_use]
        pub const fn allows_status(self, status: TaskStatus) -> (out: bool)
            ensures
                out == self.spec_allows_status(status),
        {
            match self {
                Self::All => true,
                Self::Runnable => status.is_pending() || status.is_active(),
                Self::PendingOnly => status.is_pending(),
            }
        }

        /// Return `true` when an external dependency with `dep_status` is satisfied under `self`.
        #[inline]
        #[must_use]
        pub const fn external_prerequisite_satisfied(self, dep_status: TaskStatus) -> (out: bool)
            ensures
                out == self.spec_external_prerequisite_satisfied(dep_status),
        {
            match self {
                Self::All => true,
                Self::Runnable | Self::PendingOnly => dep_status.is_completed(),
            }
        }
    }

    impl PlanStepKind {
        /// Specification predicate: `true` when this transition is synthetic (`PlanFork` or `PlanJoin`).
        pub open spec fn spec_is_synthetic(self) -> bool {
            matches!(self, PlanStepKind::PlanFork | PlanStepKind::PlanJoin)
        }

        /// Return `true` when this transition is synthetic (`PlanFork` or `PlanJoin`).
        #[inline]
        #[must_use]
        pub const fn is_synthetic(self) -> (out: bool)
            ensures
                out == self.spec_is_synthetic(),
        {
            matches!(self, Self::PlanFork | Self::PlanJoin)
        }

        /// Return `true` when this transition represents a real `PlanTask`.
        #[inline]
        #[must_use]
        pub const fn is_task(self) -> (out: bool)
            ensures
                out == !self.spec_is_synthetic(),
        {
            !self.is_synthetic()
        }
    }

    /// Proof that `PlanFilter` admission is monotonic: `PendingOnly` subseteq `Runnable` subseteq `All`,
    /// and neither `Runnable` nor `PendingOnly` ever admits `Completed` or `Error` tasks.
    pub proof fn lemma_plan_filter_monotonicity(status: TaskStatus)
        ensures
            PlanFilter::PendingOnly.spec_allows_status(status)
                ==> PlanFilter::Runnable.spec_allows_status(status),
            PlanFilter::Runnable.spec_allows_status(status)
                ==> PlanFilter::All.spec_allows_status(status),
            status.spec_is_completed() ==> !PlanFilter::Runnable.spec_allows_status(status),
            status.spec_is_error() ==> !PlanFilter::Runnable.spec_allows_status(status),
    {
    }
}

#[cfg(test)]
#[path = "../tests/unit/domain.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/domain.rs"]
mod proptests;
