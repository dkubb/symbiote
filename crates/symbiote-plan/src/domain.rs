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

/// Last `CapabilityId` value assignable to compiled `PlanTask` transitions (`1256`).
pub const LAST_TASK_CAPABILITY_ID: u16 = 1256;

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
mod tests {
    use alloc::borrow::ToOwned;
    use alloc::string::{String, ToString};
    use alloc::vec;
    use core::str::FromStr;

    use verin::ClosedSet;

    use super::{
        CAP_PLAN_FORK, CAP_PLAN_JOIN, FIRST_TASK_CAPABILITY_ID, LAST_TASK_CAPABILITY_ID,
        MAX_DEPENDS_PER_TASK, MAX_PLAN_TASKS, MAX_PLAN_YAML_BYTES, PlanFilter, PlanStepKind,
        PlanTask, PlanYaml, TaskAssignee, TaskBranch, TaskDescription, TaskId, TaskStatus,
        TaskTitle, TaskWorktreePath,
    };

    mod constants {
        use super::*;

        #[test]
        fn capability_constants_are_disjoint_and_bounded() {
            assert_eq!(CAP_PLAN_FORK.as_u16(), 1);
            assert_eq!(CAP_PLAN_JOIN.as_u16(), 2);
            assert_eq!(FIRST_TASK_CAPABILITY_ID, 1001);
            assert_eq!(LAST_TASK_CAPABILITY_ID, 1256);
            assert_eq!(MAX_PLAN_YAML_BYTES, 1_048_576);
            assert_eq!(MAX_PLAN_TASKS, 1024);
            assert_eq!(MAX_DEPENDS_PER_TASK, 64);
        }
    }

    mod plan_yaml {
        use super::*;

        #[test]
        fn preserves_indentation_and_enforces_byte_bounds() {
            let raw = "  tasks:\n  - id: T-1\n".to_owned();
            let parsed = PlanYaml::try_new(raw.clone());
            assert_eq!(parsed.as_ref().map(PlanYaml::as_str), Ok(raw.as_str()));
            assert_eq!(
                PlanYaml::from_str("tasks: []").as_ref().map(PlanYaml::as_str),
                Ok("tasks: []")
            );
            assert!(PlanYaml::try_new(String::new()).is_err());
            assert!(PlanYaml::try_new("a".repeat(MAX_PLAN_YAML_BYTES + 1)).is_err());
        }
    }

    mod task_id {
        use super::*;

        #[test]
        fn normalizes_and_validates_bounds_and_alphabet() {
            let trimmed = TaskId::try_new("  T-PLAN_1.0/a  ".to_owned());
            assert_eq!(trimmed.as_ref().map(TaskId::as_str), Ok("T-PLAN_1.0/a"));
            assert_eq!(trimmed.as_ref().map(TaskId::first_byte), Ok(b'T'));
            assert_eq!(TaskId::from_str("T-2").as_ref().map(TaskId::as_str), Ok("T-2"));

            let max_raw = "A".repeat(128);
            assert_eq!(
                TaskId::try_new(max_raw.clone()).as_ref().map(TaskId::as_str),
                Ok(max_raw.as_str())
            );

            assert!(TaskId::try_new(String::new()).is_err());
            assert!(TaskId::try_new("   \t\n ".to_owned()).is_err());
            assert!(TaskId::try_new("A".repeat(129)).is_err());
            assert!(TaskId::try_new("bad space".to_owned()).is_err());
            assert!(TaskId::try_new("bad:colon".to_owned()).is_err());
            assert!(TaskId::try_new("caf\u{00e9}".to_owned()).is_err());
        }
    }

    mod string_domains {
        use super::*;

        #[test]
        fn validates_title_description_branch_worktree_and_assignee() {
            assert_eq!(
                TaskTitle::try_new("  Build plan compiler  ".to_owned())
                    .as_ref()
                    .map(TaskTitle::as_str),
                Ok("Build plan compiler")
            );
            assert!(TaskTitle::try_new(String::new()).is_err());
            assert!(TaskTitle::try_new("line1\nline2".to_owned()).is_err());
            assert!(TaskTitle::try_new("x".repeat(257)).is_err());

            assert_eq!(
                TaskDescription::try_new("  Line 1\nLine 2  ".to_owned())
                    .as_ref()
                    .map(TaskDescription::as_str),
                Ok("Line 1\nLine 2")
            );
            assert!(TaskDescription::try_new("   ".to_owned()).is_err());
            assert!(TaskDescription::try_new("x".repeat(16_385)).is_err());

            assert_eq!(
                TaskBranch::try_new("  dkubb/add/plan-to-petri ".to_owned())
                    .as_ref()
                    .map(TaskBranch::as_str),
                Ok("dkubb/add/plan-to-petri")
            );
            assert!(TaskBranch::try_new(String::new()).is_err());
            assert!(TaskBranch::try_new("bad\nbranch".to_owned()).is_err());
            assert!(TaskBranch::try_new("b".repeat(257)).is_err());

            assert_eq!(
                TaskWorktreePath::try_new("  worktrees/plan-to-petri  ".to_owned())
                    .as_ref()
                    .map(TaskWorktreePath::as_str),
                Ok("worktrees/plan-to-petri")
            );
            assert!(TaskWorktreePath::try_new(String::new()).is_err());
            assert!(TaskWorktreePath::try_new("bad\tpath".to_owned()).is_err());
            assert!(TaskWorktreePath::try_new("p".repeat(1025)).is_err());

            assert_eq!(
                TaskAssignee::try_new("  worker-plan ".to_owned())
                    .as_ref()
                    .map(TaskAssignee::as_str),
                Ok("worker-plan")
            );
            assert!(TaskAssignee::try_new(String::new()).is_err());
            assert!(TaskAssignee::try_new("bad\nassignee".to_owned()).is_err());
            assert!(TaskAssignee::try_new("a".repeat(257)).is_err());
        }
    }

    mod task_status {
        use super::*;

        #[test]
        fn enforces_closed_set_and_partition_predicates() {
            assert_eq!(
                TaskStatus::members(),
                &[
                    TaskStatus::Pending,
                    TaskStatus::Active,
                    TaskStatus::Completed,
                    TaskStatus::Error
                ]
            );
            for (idx, &status) in TaskStatus::members().iter().enumerate() {
                assert_eq!(status.index(), idx);
                assert_eq!(*status.refined_index().as_inner(), idx);
                assert_eq!(TaskStatus::verus_from_index(idx), Some(status));
                assert_eq!(TaskStatus::parse(status.as_str()), Ok(status));
                assert_eq!(TaskStatus::from_str(status.as_str()), Ok(status));
                assert_eq!(TaskStatus::verus_parse_bytes(status.as_str().as_bytes()), Some(status));
                assert_eq!(status.to_string(), status.as_str());

                let true_count = usize::from(status.is_pending())
                    + usize::from(status.is_active())
                    + usize::from(status.is_completed())
                    + usize::from(status.is_error());
                assert_eq!(true_count, 1);
            }
            assert_eq!(TaskStatus::verus_from_index(4), None);
            assert_eq!(TaskStatus::verus_parse_bytes(b"unknown"), None);
            assert!(TaskStatus::parse("unknown").is_err());
            assert!(TaskStatus::from_str("unknown").is_err());
        }
    }

    mod plan_filter {
        use super::*;

        #[test]
        fn enforces_closed_set_and_monotonic_predicates() {
            assert_eq!(
                PlanFilter::members(),
                &[PlanFilter::All, PlanFilter::Runnable, PlanFilter::PendingOnly]
            );
            for (idx, &filter) in PlanFilter::members().iter().enumerate() {
                assert_eq!(filter.index(), idx);
                assert_eq!(*filter.refined_index().as_inner(), idx);
                assert_eq!(PlanFilter::verus_from_index(idx), Some(filter));
                assert_eq!(PlanFilter::parse(filter.as_str()), Ok(filter));
                assert_eq!(PlanFilter::from_str(filter.as_str()), Ok(filter));
                assert_eq!(PlanFilter::verus_parse_bytes(filter.as_str().as_bytes()), Some(filter));
                assert_eq!(filter.to_string(), filter.as_str());
            }
            assert_eq!(PlanFilter::verus_from_index(3), None);
            assert_eq!(PlanFilter::verus_parse_bytes(b"other"), None);
            assert!(PlanFilter::parse("other").is_err());
            assert!(PlanFilter::from_str("other").is_err());

            for &status in TaskStatus::members() {
                assert!(PlanFilter::All.allows_status(status));
                assert!(PlanFilter::All.external_prerequisite_satisfied(status));
                assert_eq!(
                    PlanFilter::Runnable.allows_status(status),
                    status.is_pending() || status.is_active()
                );
                assert_eq!(
                    PlanFilter::Runnable.external_prerequisite_satisfied(status),
                    status.is_completed()
                );
                assert_eq!(PlanFilter::PendingOnly.allows_status(status), status.is_pending());
                assert_eq!(
                    PlanFilter::PendingOnly.external_prerequisite_satisfied(status),
                    status.is_completed()
                );
            }
        }
    }

    mod plan_step_kind {
        use super::*;

        #[test]
        fn enforces_closed_set_and_synthetic_predicates() {
            assert_eq!(
                PlanStepKind::members(),
                &[PlanStepKind::PlanFork, PlanStepKind::Task, PlanStepKind::PlanJoin]
            );
            for (idx, &kind) in PlanStepKind::members().iter().enumerate() {
                assert_eq!(kind.index(), idx);
                assert_eq!(*kind.refined_index().as_inner(), idx);
                assert_eq!(PlanStepKind::verus_from_index(idx), Some(kind));
                assert_eq!(PlanStepKind::parse(kind.as_str()), Ok(kind));
                assert_eq!(PlanStepKind::from_str(kind.as_str()), Ok(kind));
                assert_eq!(PlanStepKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
                assert_eq!(kind.to_string(), kind.as_str());
                assert_eq!(kind.is_task(), !kind.is_synthetic());
            }
            assert!(PlanStepKind::PlanFork.is_synthetic());
            assert!(PlanStepKind::Task.is_task());
            assert!(PlanStepKind::PlanJoin.is_synthetic());
            assert_eq!(PlanStepKind::verus_from_index(3), None);
            assert_eq!(PlanStepKind::verus_parse_bytes(b"other"), None);
            assert!(PlanStepKind::parse("other").is_err());
            assert!(PlanStepKind::from_str("other").is_err());
        }
    }

    mod plan_task {
        use super::*;

        #[test]
        fn builder_populates_and_exposes_all_fields() {
            let id = TaskId::from_str("T-1");
            let dep = TaskId::from_str("T-0");
            let title = TaskTitle::from_str("Compile plan");
            let desc = TaskDescription::from_str("Translate plan into WorkflowNet.");
            let branch = TaskBranch::from_str("dkubb/add/plan");
            let wt = TaskWorktreePath::from_str("worktrees/plan");
            let assignee = TaskAssignee::from_str("worker-plan");

            let built = id
                .ok()
                .zip(dep.ok())
                .zip(title.ok())
                .zip(desc.ok())
                .zip(branch.ok())
                .zip(wt.ok())
                .zip(assignee.ok())
                .map(|((((((id, dep), title), desc), branch), wt), assignee)| {
                    let task = PlanTask::new(id.clone(), title.clone(), TaskStatus::Active)
                        .with_description(desc.clone())
                        .with_depends_on(vec![dep.clone()])
                        .with_git_branch(branch.clone())
                        .with_git_worktree_path(wt.clone())
                        .with_assignee(assignee.clone());

                    assert_eq!(task.id(), &id);
                    assert_eq!(task.title(), &title);
                    assert_eq!(task.description(), Some(&desc));
                    assert_eq!(task.status(), TaskStatus::Active);
                    assert_eq!(task.depends_on(), &[dep]);
                    assert_eq!(task.git_branch(), Some(&branch));
                    assert_eq!(task.git_worktree_path(), Some(&wt));
                    assert_eq!(task.assignee(), Some(&assignee));

                    #[cfg(feature = "serde")]
                    {
                        let encoded = serde_json::to_string(&task);
                        assert!(encoded.is_ok());
                        if let Ok(json) = encoded {
                            assert_eq!(serde_json::from_str::<PlanTask>(&json).ok(), Some(task));
                        }
                    }
                });
            assert_eq!(built, Some(()));
        }
    }
}

#[cfg(test)]
mod proptests {
    use alloc::borrow::ToOwned;

    use proptest::prelude::*;

    use super::{PlanFilter, TaskId, TaskStatus};

    mod task_id {
        use super::*;

        fn is_allowed(byte: u8) -> bool {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/')
        }

        proptest! {
            #[test]
            fn try_new_matches_trimmed_alphabet_and_bounds(raw in "[a-zA-Z0-9_./: \\t-]{0,140}") {
                let trimmed = raw.trim_ascii().to_owned();
                let expected = !trimmed.is_empty()
                    && trimmed.len() <= 128
                    && trimmed.bytes().all(is_allowed);
                let parsed = TaskId::try_new(raw);
                prop_assert_eq!(parsed.is_ok(), expected);
                if let Ok(id) = parsed {
                    prop_assert_eq!(id.as_str(), trimmed.as_str());
                    prop_assert_eq!(id.first_byte(), trimmed.as_bytes()[0]);
                }
            }
        }
    }

    mod plan_filter {
        use super::*;

        proptest! {
            #[test]
            fn admission_is_monotonic_across_filters(idx in 0usize..4) {
                let status = [
                    TaskStatus::Pending,
                    TaskStatus::Active,
                    TaskStatus::Completed,
                    TaskStatus::Error,
                ][idx];
                if PlanFilter::PendingOnly.allows_status(status) {
                    prop_assert!(PlanFilter::Runnable.allows_status(status));
                }
                if PlanFilter::Runnable.allows_status(status) {
                    prop_assert!(PlanFilter::All.allows_status(status));
                }
            }
        }
    }
}
