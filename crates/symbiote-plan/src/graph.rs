//! Validated acyclic `TaskGraph` with canonical Kahn topological ordering and subgraph filtering.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

#[cfg(any(test, feature = "proptest"))]
use proptest::prelude::*;

use crate::domain::{MAX_DEPENDS_PER_TASK, MAX_PLAN_TASKS, PlanFilter, PlanTask, TaskId};
#[cfg(any(test, feature = "proptest"))]
use crate::domain::{
    TaskAssignee, TaskBranch, TaskDescription, TaskStatus, TaskTitle, TaskWorktreePath,
};
use crate::proofs::{CompiledBudget, PlanTopology, compiled_net_budget, is_topologically_ordered};

/// Rejection returned when a list of `PlanTask`s violates `TaskGraph` invariants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskGraphError {
    /// Input contains more than [`MAX_PLAN_TASKS`] tasks.
    TooManyTasks {
        /// Number of supplied tasks.
        count: usize,
        /// Maximum permitted tasks.
        max: usize,
    },
    /// A `PlanTask` declares more than [`MAX_DEPENDS_PER_TASK`] dependencies.
    TooManyDependencies {
        /// Identifier of the violating task.
        task_id: TaskId,
        /// Number of supplied dependencies.
        count: usize,
        /// Maximum permitted dependencies per task.
        max: usize,
    },
    /// Two `PlanTask` entries share the same [`TaskId`].
    DuplicateTaskId(TaskId),
    /// A `PlanTask` lists its own [`TaskId`] in `depends_on`.
    SelfDependency(TaskId),
    /// A `PlanTask` lists the same dependency [`TaskId`] more than once.
    DuplicateDependency {
        /// Identifier of the task declaring the duplicate dependency.
        task_id: TaskId,
        /// Duplicated dependency identifier.
        dependency: TaskId,
    },
    /// A `PlanTask` references a dependency [`TaskId`] absent from the plan.
    UnknownDependency {
        /// Identifier of the task declaring the unknown dependency.
        task_id: TaskId,
        /// Missing dependency identifier.
        dependency: TaskId,
    },
    /// The dependency relation contains at least one cycle.
    CycleDetected {
        /// Sorted identifiers of tasks participating in or blocked by the cycle.
        cycle_members: Vec<TaskId>,
    },
}

impl fmt::Display for TaskGraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyTasks { count, max } => {
                write!(f, "task plan contains {count} tasks, exceeding maximum {max}")
            }
            Self::TooManyDependencies { task_id, count, max } => write!(
                f,
                "task `{}` declares {count} dependencies, exceeding maximum {max}",
                task_id.as_str()
            ),
            Self::DuplicateTaskId(id) => {
                write!(f, "task plan declares duplicate task identifier `{}`", id.as_str())
            }
            Self::SelfDependency(id) => {
                write!(f, "task `{}` must not depend on itself", id.as_str())
            }
            Self::DuplicateDependency { task_id, dependency } => write!(
                f,
                "task `{}` declares duplicate dependency `{}`",
                task_id.as_str(),
                dependency.as_str()
            ),
            Self::UnknownDependency { task_id, dependency } => write!(
                f,
                "task `{}` references unknown dependency `{}`",
                task_id.as_str(),
                dependency.as_str()
            ),
            Self::CycleDetected { cycle_members } => {
                let ids: Vec<&str> = cycle_members.iter().map(TaskId::as_str).collect();
                write!(f, "task plan contains a dependency cycle involving: {}", ids.join(", "))
            }
        }
    }
}

impl core::error::Error for TaskGraphError {}

/// Validated, acyclic, canonically topologically ordered collection of `PlanTask`s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskGraph {
    tasks: Vec<PlanTask>,
    index_by_id: BTreeMap<TaskId, usize>,
}

impl TaskGraph {
    /// Validate `tasks` and build a canonically topologically ordered [`TaskGraph`].
    ///
    /// Enforces task and dependency count bounds, unique `TaskId`s, no
    /// self-dependencies, no duplicate dependencies within a task, all
    /// referenced dependencies present, and strict acyclicity via Kahn's
    /// algorithm with lexicographic `TaskId` tie-breaking.
    ///
    /// # Errors
    ///
    /// Returns [`TaskGraphError`] when any bound, reference, or acyclicity check fails.
    pub fn try_new(tasks: Vec<PlanTask>) -> Result<Self, TaskGraphError> {
        if tasks.len() > MAX_PLAN_TASKS {
            return Err(TaskGraphError::TooManyTasks { count: tasks.len(), max: MAX_PLAN_TASKS });
        }

        let mut raw_index_by_id: BTreeMap<TaskId, usize> = BTreeMap::new();
        for (idx, task) in tasks.iter().enumerate() {
            if task.depends_on().len() > MAX_DEPENDS_PER_TASK {
                return Err(TaskGraphError::TooManyDependencies {
                    task_id: task.id().clone(),
                    count: task.depends_on().len(),
                    max: MAX_DEPENDS_PER_TASK,
                });
            }
            if raw_index_by_id.insert(task.id().clone(), idx).is_some() {
                return Err(TaskGraphError::DuplicateTaskId(task.id().clone()));
            }
        }

        let n = tasks.len();
        let mut in_degree = vec![0usize; n];
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut raw_edges: Vec<(usize, usize)> = Vec::new();

        for (task_idx, task) in tasks.iter().enumerate() {
            let mut seen_deps: BTreeSet<&TaskId> = BTreeSet::new();
            for dep in task.depends_on() {
                if dep == task.id() {
                    return Err(TaskGraphError::SelfDependency(task.id().clone()));
                }
                if !seen_deps.insert(dep) {
                    return Err(TaskGraphError::DuplicateDependency {
                        task_id: task.id().clone(),
                        dependency: dep.clone(),
                    });
                }
                let Some(&dep_idx) = raw_index_by_id.get(dep) else {
                    return Err(TaskGraphError::UnknownDependency {
                        task_id: task.id().clone(),
                        dependency: dep.clone(),
                    });
                };
                in_degree[task_idx] += 1;
                dependents[dep_idx].push(task_idx);
                raw_edges.push((dep_idx, task_idx));
            }
        }

        let ordered_raw_indices = kahn_canonical_indices(&tasks, &mut in_degree, &dependents);
        if ordered_raw_indices.len() < n {
            let mut cycle_members: Vec<TaskId> = in_degree
                .iter()
                .enumerate()
                .filter(|&(_, &deg)| deg > 0)
                .map(|(idx, _)| tasks[idx].id().clone())
                .collect();
            cycle_members.sort();
            return Err(TaskGraphError::CycleDetected { cycle_members });
        }

        let mut rank_of_raw = vec![0usize; n];
        for (rank, &raw_idx) in ordered_raw_indices.iter().enumerate() {
            rank_of_raw[raw_idx] = rank;
        }
        debug_assert!(is_topologically_ordered(&rank_of_raw, &raw_edges));

        Ok(reorder_tasks(tasks, &ordered_raw_indices))
    }

    /// Return all `PlanTask`s in canonical deterministic topological order.
    #[inline]
    #[must_use]
    pub fn tasks(&self) -> &[PlanTask] {
        &self.tasks
    }

    /// Return the number of `PlanTask`s in this `TaskGraph`.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.tasks.len()
    }

    /// Return `true` when this `TaskGraph` contains zero `PlanTask`s.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    /// Look up a `PlanTask` by its [`TaskId`].
    #[inline]
    #[must_use]
    pub fn get(&self, id: &TaskId) -> Option<&PlanTask> {
        self.index_by_id.get(id).map(|&idx| &self.tasks[idx])
    }

    /// Return the canonical ordered list of `TaskId`s that directly depend on `id`.
    #[must_use]
    pub fn dependents(&self, id: &TaskId) -> Vec<&TaskId> {
        self.tasks
            .iter()
            .filter(|task| task.depends_on().iter().any(|dep| dep == id))
            .map(PlanTask::id)
            .collect()
    }

    /// Extract the inductive filtered subgraph selected by `filter`.
    ///
    /// - [`PlanFilter::All`] returns an identical clone of `self`.
    /// - [`PlanFilter::Runnable`] retains `Active` and `Pending` tasks whose
    ///   prerequisites are either `Completed` or themselves `Runnable`.
    /// - [`PlanFilter::PendingOnly`] retains `Pending` tasks whose
    ///   prerequisites are either `Completed` or themselves `PendingOnly`.
    ///
    /// Satisfied external prerequisites are pruned from each retained task's
    /// `depends_on` list while preserving declared order for all remaining
    /// in-subgraph dependencies, and the resulting subgraph is re-sorted into
    /// canonical topological order.
    #[must_use]
    pub fn filter(&self, filter: PlanFilter) -> Self {
        if filter == PlanFilter::All {
            return self.clone();
        }

        let mut selected: BTreeSet<&TaskId> = BTreeSet::new();
        let mut retained: Vec<PlanTask> = Vec::new();

        for task in &self.tasks {
            if !filter.allows_status(task.status()) {
                continue;
            }
            let prereqs_satisfied = task.depends_on().iter().all(|dep| {
                selected.contains(dep)
                    || self.get(dep).is_some_and(|dep_task| {
                        filter.external_prerequisite_satisfied(dep_task.status())
                    })
            });
            if !prereqs_satisfied {
                continue;
            }

            let in_subgraph_deps: Vec<TaskId> =
                task.depends_on().iter().filter(|dep| selected.contains(dep)).cloned().collect();

            let mut cloned = PlanTask::new(task.id().clone(), task.title().clone(), task.status())
                .with_depends_on(in_subgraph_deps);
            if let Some(desc) = task.description() {
                cloned = cloned.with_description(desc.clone());
            }
            if let Some(branch) = task.git_branch() {
                cloned = cloned.with_git_branch(branch.clone());
            }
            if let Some(wt) = task.git_worktree_path() {
                cloned = cloned.with_git_worktree_path(wt.clone());
            }
            if let Some(assignee) = task.assignee() {
                cloned = cloned.with_assignee(assignee.clone());
            }

            let _inserted = selected.insert(task.id());
            retained.push(cloned);
        }

        // Re-canonicalize topological tie-breaking after pruning satisfied external roots.
        let n = retained.len();
        let mut raw_index: BTreeMap<TaskId, usize> = BTreeMap::new();
        for (idx, task) in retained.iter().enumerate() {
            let _prev = raw_index.insert(task.id().clone(), idx);
        }
        let mut in_degree = vec![0usize; n];
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (task_idx, task) in retained.iter().enumerate() {
            for dep_idx in task.depends_on().iter().filter_map(|dep| raw_index.get(dep).copied()) {
                in_degree[task_idx] += 1;
                dependents[dep_idx].push(task_idx);
            }
        }
        let ordered = kahn_canonical_indices(&retained, &mut in_degree, &dependents);
        reorder_tasks(retained, &ordered)
    }

    /// Compute the Verus-verified [`CompiledBudget`] for compiling this `TaskGraph`,
    /// or `None` when the `TaskGraph` is empty or exceeds `symbiote-petri` bounds.
    #[must_use]
    pub fn compiled_budget(&self) -> Option<CompiledBudget> {
        let (n, edges, roots, leaves, max_in, max_out) = self.degree_counts();
        PlanTopology::try_new(n, edges, roots, leaves, max_in, max_out)
            .ok()
            .and_then(compiled_net_budget)
    }

    /// Return `(tasks, edges, roots, leaves, max_in_degree, max_out_degree)`.
    #[must_use]
    pub(crate) fn degree_counts(&self) -> (usize, usize, usize, usize, usize, usize) {
        let n = self.tasks.len();
        let mut out_degree = vec![0usize; n];
        let mut edges = 0usize;
        let mut roots = 0usize;
        let mut max_in_degree = 0usize;

        for task in &self.tasks {
            let in_deg = task.depends_on().len();
            edges += in_deg;
            if in_deg == 0 {
                roots += 1;
            }
            if in_deg > max_in_degree {
                max_in_degree = in_deg;
            }
            for dep_idx in
                task.depends_on().iter().filter_map(|dep| self.index_by_id.get(dep).copied())
            {
                out_degree[dep_idx] += 1;
            }
        }

        let mut leaves = 0usize;
        let mut max_out_degree = 0usize;
        for &out_deg in &out_degree {
            if out_deg == 0 {
                leaves += 1;
            }
            if out_deg > max_out_degree {
                max_out_degree = out_deg;
            }
        }

        (n, edges, roots, leaves, max_in_degree, max_out_degree)
    }

    /// Return the canonical topological index of `id` in [`Self::tasks`], when present.
    #[inline]
    #[must_use]
    pub fn index_of(&self, id: &TaskId) -> Option<usize> {
        self.index_by_id.get(id).copied()
    }
}

fn kahn_canonical_indices(
    tasks: &[PlanTask],
    in_degree: &mut [usize],
    dependents: &[Vec<usize>],
) -> Vec<usize> {
    let mut ready: BTreeSet<(TaskId, usize)> = BTreeSet::new();
    for (idx, &deg) in in_degree.iter().enumerate() {
        if deg == 0 {
            let _inserted = ready.insert((tasks[idx].id().clone(), idx));
        }
    }

    let mut ordered = Vec::with_capacity(tasks.len());
    while let Some((_, current)) = ready.pop_first() {
        ordered.push(current);
        for &dep_of_current in &dependents[current] {
            in_degree[dep_of_current] -= 1;
            if in_degree[dep_of_current] == 0 {
                let _inserted = ready.insert((tasks[dep_of_current].id().clone(), dep_of_current));
            }
        }
    }
    ordered
}

fn reorder_tasks(tasks: Vec<PlanTask>, ordered_raw_indices: &[usize]) -> TaskGraph {
    let mut slots: Vec<Option<PlanTask>> = tasks.into_iter().map(Some).collect();
    let mut ordered_tasks = Vec::with_capacity(ordered_raw_indices.len());
    let mut index_by_id = BTreeMap::new();

    for (new_idx, task) in
        ordered_raw_indices.iter().filter_map(|&raw_idx| slots[raw_idx].take()).enumerate()
    {
        let _prev = index_by_id.insert(task.id().clone(), new_idx);
        ordered_tasks.push(task);
    }

    TaskGraph { tasks: ordered_tasks, index_by_id }
}

#[cfg(feature = "serde")]
impl serde::Serialize for TaskGraph {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.tasks.serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for TaskGraph {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = Vec::<PlanTask>::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

/// Reusable `proptest` strategy sampling every closed [`TaskStatus`] variant.
#[cfg(any(test, feature = "proptest"))]
pub fn arb_task_status() -> impl Strategy<Value = TaskStatus> {
    prop_oneof![
        Just(TaskStatus::Pending),
        Just(TaskStatus::Active),
        Just(TaskStatus::Completed),
        Just(TaskStatus::Error),
    ]
}

/// Reusable `proptest` strategy sampling every closed [`PlanFilter`] variant.
#[cfg(any(test, feature = "proptest"))]
pub fn arb_plan_filter() -> impl Strategy<Value = PlanFilter> {
    prop_oneof![Just(PlanFilter::All), Just(PlanFilter::Runnable), Just(PlanFilter::PendingOnly),]
}

#[cfg(any(test, feature = "proptest"))]
const TASK_METADATA_FLAG_COMBINATIONS: u8 = 16;

/// Reusable `proptest` strategy constructing valid acyclic [`TaskGraph`] DAGs
/// with `1..=max_tasks` tasks (clamped to `1..=32`), randomized forward-only
/// dependencies, statuses, and optional metadata fields.
#[cfg(any(test, feature = "proptest"))]
pub fn arb_task_graph(max_tasks: usize) -> impl Strategy<Value = TaskGraph> {
    let upper = max_tasks.clamp(1, 32);
    (1usize..=upper).prop_flat_map(|n| {
        let edge_slots = n.saturating_mul(n.saturating_sub(1)) / 2;
        (
            prop::collection::vec(arb_task_status(), n),
            prop::collection::vec(any::<bool>(), edge_slots),
            prop::collection::vec(0u8..TASK_METADATA_FLAG_COMBINATIONS, n),
            any::<bool>(),
        )
            .prop_filter_map(
                "valid acyclic TaskGraph",
                move |(statuses, edge_mask, meta_flags, reverse_input)| {
                    build_proptest_task_graph(&statuses, &edge_mask, &meta_flags, reverse_input)
                },
            )
    })
}

#[cfg(any(test, feature = "proptest"))]
fn build_proptest_task_graph(
    statuses: &[TaskStatus],
    edge_mask: &[bool],
    meta_flags: &[u8],
    reverse_input: bool,
) -> Option<TaskGraph> {
    use alloc::format;
    use core::str::FromStr;

    let n = statuses.len();
    let mut tasks = Vec::with_capacity(n);
    let mut bit_idx = 0usize;
    for i in 0..n {
        let mut deps = Vec::new();
        for j in 0..i {
            if bit_idx < edge_mask.len() && edge_mask[bit_idx] {
                deps.extend(TaskId::from_str(&format!("T-{j:02}")));
            }
            bit_idx += 1;
        }
        let pair = TaskId::from_str(&format!("T-{i:02}"))
            .ok()
            .zip(TaskTitle::from_str(&format!("Task {i}")).ok());
        tasks.extend(pair.map(|(tid, title)| {
            let mut task = PlanTask::new(tid, title, statuses[i]).with_depends_on(deps);
            let flags = meta_flags[i];
            if flags & 1 != 0 {
                task = TaskDescription::from_str(&format!("Description for task {i}"))
                    .into_iter()
                    .fold(task, PlanTask::with_description);
            }
            if flags & 2 != 0 {
                task = TaskBranch::from_str(&format!("dkubb/add/task-{i:02}"))
                    .into_iter()
                    .fold(task, PlanTask::with_git_branch);
            }
            if flags & 4 != 0 {
                task = TaskWorktreePath::from_str(&format!("worktrees/task-{i:02}"))
                    .into_iter()
                    .fold(task, PlanTask::with_git_worktree_path);
            }
            if flags & 8 != 0 {
                task = TaskAssignee::from_str(&format!("agent-{i}"))
                    .into_iter()
                    .fold(task, PlanTask::with_assignee);
            }
            task
        }));
    }
    if reverse_input {
        tasks.reverse();
    }
    TaskGraph::try_new(tasks).ok()
}

#[cfg(test)]
#[path = "../tests/unit/graph.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/graph.rs"]
mod proptests;
