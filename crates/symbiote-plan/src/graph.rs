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
                deps.push(TaskId::from_str(&format!("T-{j:02}")).ok()?);
            }
            bit_idx += 1;
        }
        let tid = TaskId::from_str(&format!("T-{i:02}")).ok()?;
        let title = TaskTitle::from_str(&format!("Task {i}")).ok()?;
        let mut task = PlanTask::new(tid, title, statuses[i]).with_depends_on(deps);
        let flags = meta_flags[i];
        if flags & 1 != 0
            && let Ok(desc) = TaskDescription::from_str(&format!("Description for task {i}"))
        {
            task = task.with_description(desc);
        }
        if flags & 2 != 0
            && let Ok(branch) = TaskBranch::from_str(&format!("dkubb/add/task-{i:02}"))
        {
            task = task.with_git_branch(branch);
        }
        if flags & 4 != 0
            && let Ok(wt) = TaskWorktreePath::from_str(&format!("worktrees/task-{i:02}"))
        {
            task = task.with_git_worktree_path(wt);
        }
        if flags & 8 != 0
            && let Ok(assignee) = TaskAssignee::from_str(&format!("agent-{i}"))
        {
            task = task.with_assignee(assignee);
        }
        tasks.push(task);
    }
    if reverse_input {
        tasks.reverse();
    }
    TaskGraph::try_new(tasks).ok()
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

    use crate::domain::{
        MAX_DEPENDS_PER_TASK, MAX_PLAN_TASKS, PlanFilter, PlanTask, TaskAssignee, TaskBranch,
        TaskDescription, TaskId, TaskStatus, TaskTitle, TaskWorktreePath,
    };

    use super::{TaskGraph, TaskGraphError};

    type TestResult = Result<(), Box<dyn Error>>;

    fn id(raw: &str) -> Result<TaskId, Box<dyn Error>> {
        Ok(TaskId::from_str(raw)?)
    }

    fn make_task(
        raw_id: &str,
        status: TaskStatus,
        deps: &[&str],
    ) -> Result<PlanTask, Box<dyn Error>> {
        let tid = id(raw_id)?;
        let title = TaskTitle::try_new(format!("Title {raw_id}"))?;
        let mut dep_ids = Vec::with_capacity(deps.len());
        for d in deps {
            dep_ids.push(id(d)?);
        }
        Ok(PlanTask::new(tid, title, status).with_depends_on(dep_ids))
    }

    mod task_graph_error {
        use super::*;

        #[test]
        fn formats_every_variant_clearly() -> TestResult {
            let t1 = id("T-1")?;
            let t2 = id("T-2")?;
            assert!(
                TaskGraphError::TooManyTasks { count: 1025, max: MAX_PLAN_TASKS }
                    .to_string()
                    .contains("1025")
            );
            assert!(
                TaskGraphError::TooManyDependencies {
                    task_id: t1.clone(),
                    count: 65,
                    max: MAX_DEPENDS_PER_TASK,
                }
                .to_string()
                .contains("T-1")
            );
            assert!(TaskGraphError::DuplicateTaskId(t1.clone()).to_string().contains("duplicate"));
            assert!(TaskGraphError::SelfDependency(t1.clone()).to_string().contains("itself"));
            assert!(
                TaskGraphError::DuplicateDependency { task_id: t1.clone(), dependency: t2.clone() }
                    .to_string()
                    .contains("T-2")
            );
            assert!(
                TaskGraphError::UnknownDependency { task_id: t1.clone(), dependency: t2.clone() }
                    .to_string()
                    .contains("unknown")
            );
            assert!(
                TaskGraphError::CycleDetected { cycle_members: vec![t1, t2] }
                    .to_string()
                    .contains("T-1, T-2")
            );
            Ok(())
        }
    }

    mod validation {
        use super::*;

        #[test]
        fn accepts_empty_and_sorts_diamond_in_canonical_order() -> TestResult {
            let empty = TaskGraph::try_new(Vec::new())?;
            assert!(empty.is_empty());
            assert_eq!(empty.len(), 0);
            assert_eq!(empty.compiled_budget(), None);

            // Supply in reverse order to prove canonical Kahn-lexicographic output order.
            let g = TaskGraph::try_new(vec![
                make_task("T-D", TaskStatus::Pending, &["T-C", "T-B"])?,
                make_task("T-C", TaskStatus::Pending, &["T-A"])?,
                make_task("T-B", TaskStatus::Pending, &["T-A"])?,
                make_task("T-A", TaskStatus::Completed, &[])?,
            ])?;
            let ids: Vec<&str> = g.tasks().iter().map(|t| t.id().as_str()).collect();
            assert_eq!(ids, vec!["T-A", "T-B", "T-C", "T-D"]);
            assert_eq!(g.len(), 4);
            assert!(!g.is_empty());
            assert_eq!(g.get(&id("T-D")?).map(|t| t.depends_on().len()), Some(2));
            assert_eq!(g.get(&id("T-NOPE")?), None);
            assert_eq!(g.index_of(&id("T-A")?), Some(0));
            let tb = id("T-B")?;
            let tc = id("T-C")?;
            assert_eq!(g.dependents(&id("T-A")?), vec![&tb, &tc]);
            assert_eq!(g.degree_counts(), (4, 4, 1, 1, 2, 2));
            assert_eq!(g.compiled_budget().map(|b| (*b.places(), *b.transitions())), Some((6, 4)));

            #[cfg(feature = "serde")]
            {
                let encoded = serde_json::to_string(&g)?;
                assert_eq!(serde_json::from_str::<TaskGraph>(&encoded)?, g);
            }
            Ok(())
        }

        #[test]
        fn rejects_duplicates_self_deps_unknown_deps_cycles_and_overflows() -> TestResult {
            assert_eq!(
                TaskGraph::try_new(vec![
                    make_task("T-1", TaskStatus::Pending, &[])?,
                    make_task("T-1", TaskStatus::Pending, &[])?,
                ]),
                Err(TaskGraphError::DuplicateTaskId(id("T-1")?))
            );

            assert_eq!(
                TaskGraph::try_new(vec![make_task("T-1", TaskStatus::Pending, &["T-1"])?]),
                Err(TaskGraphError::SelfDependency(id("T-1")?))
            );

            assert_eq!(
                TaskGraph::try_new(vec![
                    make_task("T-1", TaskStatus::Pending, &[])?,
                    make_task("T-2", TaskStatus::Pending, &["T-1", "T-1"])?,
                ]),
                Err(TaskGraphError::DuplicateDependency {
                    task_id: id("T-2")?,
                    dependency: id("T-1")?,
                })
            );

            assert_eq!(
                TaskGraph::try_new(vec![make_task("T-2", TaskStatus::Pending, &["T-MISSING"])?]),
                Err(TaskGraphError::UnknownDependency {
                    task_id: id("T-2")?,
                    dependency: id("T-MISSING")?,
                })
            );

            assert_eq!(
                TaskGraph::try_new(vec![
                    make_task("T-B", TaskStatus::Pending, &["T-A"])?,
                    make_task("T-A", TaskStatus::Pending, &["T-B"])?,
                ]),
                Err(TaskGraphError::CycleDetected { cycle_members: vec![id("T-A")?, id("T-B")?] })
            );

            let mut too_many = Vec::with_capacity(MAX_PLAN_TASKS + 1);
            for i in 0..=MAX_PLAN_TASKS {
                too_many.push(make_task(&format!("T-{i}"), TaskStatus::Pending, &[])?);
            }
            assert_eq!(
                TaskGraph::try_new(too_many),
                Err(TaskGraphError::TooManyTasks {
                    count: MAX_PLAN_TASKS + 1,
                    max: MAX_PLAN_TASKS,
                })
            );

            let mut dep_tasks = Vec::with_capacity(MAX_DEPENDS_PER_TASK + 2);
            for i in 0..=MAX_DEPENDS_PER_TASK {
                dep_tasks.push(make_task(&format!("D-{i}"), TaskStatus::Completed, &[])?);
            }
            let many_dep_ids: Vec<TaskId> = dep_tasks.iter().map(|t| t.id().clone()).collect();
            let heavy =
                PlanTask::new(id("T-HEAVY")?, TaskTitle::from_str("Heavy")?, TaskStatus::Pending)
                    .with_depends_on(many_dep_ids);
            dep_tasks.push(heavy);
            assert_eq!(
                TaskGraph::try_new(dep_tasks),
                Err(TaskGraphError::TooManyDependencies {
                    task_id: id("T-HEAVY")?,
                    count: MAX_DEPENDS_PER_TASK + 1,
                    max: MAX_DEPENDS_PER_TASK,
                })
            );
            Ok(())
        }
    }

    mod filtering {
        use super::*;

        #[test]
        fn extracts_all_runnable_and_pending_only_subgraphs_with_metadata() -> TestResult {
            let rich_pending = PlanTask::new(
                id("T-PEND-OK")?,
                TaskTitle::from_str("Pending ready")?,
                TaskStatus::Pending,
            )
            .with_depends_on(vec![id("T-DONE")?])
            .with_description(TaskDescription::from_str("Ready work")?)
            .with_git_branch(TaskBranch::from_str("dkubb/add/ready")?)
            .with_git_worktree_path(TaskWorktreePath::from_str("worktrees/ready")?)
            .with_assignee(TaskAssignee::from_str("worker-1")?);

            let g = TaskGraph::try_new(vec![
                make_task("T-DONE", TaskStatus::Completed, &[])?,
                make_task("T-ACT", TaskStatus::Active, &["T-DONE"])?,
                make_task("T-PEND-AFTER-ACT", TaskStatus::Pending, &["T-ACT"])?,
                rich_pending,
                make_task("T-ERR", TaskStatus::Error, &["T-DONE"])?,
                make_task("T-BLOCKED-BY-ERR", TaskStatus::Pending, &["T-ERR"])?,
            ])?;

            let all = g.filter(PlanFilter::All);
            assert_eq!(all, g);

            let runnable = g.filter(PlanFilter::Runnable);
            let run_ids: Vec<&str> = runnable.tasks().iter().map(|t| t.id().as_str()).collect();
            assert_eq!(run_ids, vec!["T-ACT", "T-PEND-AFTER-ACT", "T-PEND-OK"]);
            assert_eq!(runnable.get(&id("T-ACT")?).map(PlanTask::depends_on), Some(&[][..]));
            let t_act = id("T-ACT")?;
            assert_eq!(
                runnable.get(&id("T-PEND-AFTER-ACT")?).map(PlanTask::depends_on),
                Some(&[t_act][..])
            );
            let kept = runnable.get(&id("T-PEND-OK")?);
            assert_eq!(
                kept.and_then(|t| t.description().map(TaskDescription::as_str)),
                Some("Ready work")
            );
            assert_eq!(
                kept.and_then(|t| t.git_branch().map(TaskBranch::as_str)),
                Some("dkubb/add/ready")
            );
            assert_eq!(
                kept.and_then(|t| t.git_worktree_path().map(TaskWorktreePath::as_str)),
                Some("worktrees/ready")
            );
            assert_eq!(kept.and_then(|t| t.assignee().map(TaskAssignee::as_str)), Some("worker-1"));

            let pending = g.filter(PlanFilter::PendingOnly);
            let pend_ids: Vec<&str> = pending.tasks().iter().map(|t| t.id().as_str()).collect();
            assert_eq!(pend_ids, vec!["T-PEND-OK"]);
            Ok(())
        }
    }

    mod arb_task_graph {
        use alloc::collections::BTreeSet;
        use proptest::strategy::{Strategy as _, ValueTree as _};
        use proptest::test_runner::TestRunner;

        use super::*;

        fn metadata_mask(task: &PlanTask) -> u8 {
            u8::from(task.description().is_some())
                | (u8::from(task.git_branch().is_some()) << 1)
                | (u8::from(task.git_worktree_path().is_some()) << 2)
                | (u8::from(task.assignee().is_some()) << 3)
        }

        #[test]
        fn reaches_all_sixteen_legal_one_task_metadata_combinations() -> TestResult {
            let mut legal = BTreeSet::new();
            for flag in 0..16u8 {
                let mut task =
                    PlanTask::new(id("T-00")?, TaskTitle::from_str("Test")?, TaskStatus::Pending);
                if flag & 1 != 0 {
                    task = task.with_description(TaskDescription::from_str("desc")?);
                }
                if flag & 2 != 0 {
                    task = task.with_git_branch(TaskBranch::from_str("branch")?);
                }
                if flag & 4 != 0 {
                    task = task.with_git_worktree_path(TaskWorktreePath::from_str("path")?);
                }
                if flag & 8 != 0 {
                    task = task.with_assignee(TaskAssignee::from_str("worker")?);
                }
                let graph = TaskGraph::try_new(vec![task])?;
                legal.insert(metadata_mask(&graph.tasks()[0]));
            }
            assert_eq!(legal.len(), 16);

            let mut supported = BTreeSet::new();
            for flag in 0..super::super::TASK_METADATA_FLAG_COMBINATIONS {
                for reversed in [false, true] {
                    let graph = super::super::build_proptest_task_graph(
                        &[TaskStatus::Pending],
                        &[],
                        &[flag],
                        reversed,
                    )
                    .ok_or("one-task generator must produce a valid TaskGraph")?;
                    supported.insert(metadata_mask(&graph.tasks()[0]));
                }
            }
            assert_eq!(supported, legal);

            let strategy = super::super::arb_task_graph(1);
            let mut runner = TestRunner::deterministic();
            let mut sampled = BTreeSet::new();
            for _ in 0..512 {
                let graph = strategy
                    .new_tree(&mut runner)
                    .map_err(|reason| format!("failed to sample arb_task_graph: {reason}"))?
                    .current();
                sampled.insert(metadata_mask(&graph.tasks()[0]));
                if sampled.len() == 16 {
                    break;
                }
            }
            assert_eq!(sampled, legal);
            Ok(())
        }
    }
}

#[cfg(test)]
mod proptests {
    use alloc::format;
    use alloc::vec::Vec;
    use core::str::FromStr;

    use proptest::prelude::*;

    use crate::domain::{PlanFilter, PlanTask, TaskId, TaskStatus, TaskTitle};

    use super::TaskGraph;

    proptest! {
        #[test]
        fn random_acyclic_dag_produces_permutation_invariant_canonical_order(
            n in 1usize..12,
            edge_mask in prop::collection::vec(any::<bool>(), 0..66),
            statuses in prop::collection::vec(0usize..4, 1..12),
        ) {
            let status_table = [
                TaskStatus::Pending,
                TaskStatus::Active,
                TaskStatus::Completed,
                TaskStatus::Error,
            ];
            let mut forward_tasks = Vec::with_capacity(n);
            let mut bit_idx = 0usize;
            for i in 0..n {
                let mut deps = Vec::new();
                for j in 0..i {
                    if bit_idx < edge_mask.len()
                        && edge_mask[bit_idx]
                        && let Ok(dep_id) = TaskId::from_str(&format!("T-{j:02}"))
                    {
                        deps.push(dep_id);
                    }
                    bit_idx += 1;
                }
                if let (Ok(tid), Ok(title)) = (
                    TaskId::from_str(&format!("T-{i:02}")),
                    TaskTitle::from_str(&format!("Task {i}")),
                ) {
                    let st = status_table[statuses[i % statuses.len()]];
                    forward_tasks.push(PlanTask::new(tid, title, st).with_depends_on(deps));
                }
            }
            let mut reversed_tasks = forward_tasks.clone();
            reversed_tasks.reverse();

            let g_fwd = TaskGraph::try_new(forward_tasks);
            let g_rev = TaskGraph::try_new(reversed_tasks);
            prop_assert_eq!(&g_fwd, &g_rev);

            if let Ok(g) = g_fwd {
                let pending = g.filter(PlanFilter::PendingOnly);
                let runnable = g.filter(PlanFilter::Runnable);
                prop_assert!(pending.len() <= runnable.len());
                prop_assert!(runnable.len() <= g.len());
                for task in pending.tasks() {
                    prop_assert!(runnable.get(task.id()).is_some());
                }
            }
        }

        #[test]
        fn arb_task_graph_always_satisfies_filter_monotonicity_and_topological_order(
            graph in super::arb_task_graph(12),
            filter in super::arb_plan_filter(),
        ) {
            prop_assert!(!graph.is_empty());
            let filtered = graph.filter(filter);
            prop_assert!(filtered.len() <= graph.len());
            for (idx, task) in filtered.tasks().iter().enumerate() {
                for dep in task.depends_on() {
                    let dep_idx = filtered.index_of(dep);
                    prop_assert!(dep_idx.is_some_and(|d| d < idx));
                }
            }
        }
    }
}
