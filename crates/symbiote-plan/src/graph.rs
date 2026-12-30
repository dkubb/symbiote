//! Validated acyclic `TaskGraph` with canonical Kahn topological ordering and subgraph filtering.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

#[cfg(feature = "proptest")]
use proptest::prelude::*;

use crate::domain::{MAX_DEPENDS_PER_TASK, MAX_PLAN_TASKS, PlanFilter, PlanTask, TaskId};
#[cfg(feature = "proptest")]
use crate::domain::{
    TaskAssignee, TaskBranch, TaskDescription, TaskStatus, TaskTitle, TaskWorktreePath,
};
use crate::proofs::{CompiledBudget, PlanTopology, compiled_net_budget, is_topologically_ordered};

struct CycleMembersDisplay<'a>(&'a [TaskId]);

impl fmt::Display for CycleMembersDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (idx, id) in self.0.iter().enumerate() {
            if idx > 0 {
                f.write_str(", ")?;
            }
            f.write_str(id.as_str())?;
        }
        Ok(())
    }
}

/// Rejection returned when a list of `PlanTask`s violates `TaskGraph` invariants.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TaskGraphError {
    /// Input contains more than [`MAX_PLAN_TASKS`] tasks.
    #[error("task plan contains {count} tasks, exceeding maximum {max}")]
    TooManyTasks {
        /// Number of supplied tasks.
        count: usize,
        /// Maximum permitted tasks.
        max: usize,
    },
    /// A `PlanTask` declares more than [`MAX_DEPENDS_PER_TASK`] dependencies.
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
    /// Two `PlanTask` entries share the same [`TaskId`].
    #[error("task plan declares duplicate task identifier `{}`", .0.as_str())]
    DuplicateTaskId(TaskId),
    /// A `PlanTask` lists its own [`TaskId`] in `depends_on`.
    #[error("task `{}` must not depend on itself", .0.as_str())]
    SelfDependency(TaskId),
    /// A `PlanTask` lists the same dependency [`TaskId`] more than once.
    #[error(
        "task `{}` declares duplicate dependency `{}`",
        .task_id.as_str(),
        .dependency.as_str()
    )]
    DuplicateDependency {
        /// Identifier of the task declaring the duplicate dependency.
        task_id: TaskId,
        /// Duplicated dependency identifier.
        dependency: TaskId,
    },
    /// A `PlanTask` references a dependency [`TaskId`] absent from the plan.
    #[error(
        "task `{}` references unknown dependency `{}`",
        .task_id.as_str(),
        .dependency.as_str()
    )]
    UnknownDependency {
        /// Identifier of the task declaring the unknown dependency.
        task_id: TaskId,
        /// Missing dependency identifier.
        dependency: TaskId,
    },
    /// The dependency relation contains at least one cycle.
    #[error(
        "task plan contains tasks participating in dependency cycles: {}",
        CycleMembersDisplay(.cycle_members)
    )]
    CycleDetected {
        /// Sorted identifiers of tasks that participate in at least one dependency cycle.
        cycle_members: Vec<TaskId>,
    },
}

/// Validated, acyclic, canonically topologically ordered collection of `PlanTask`s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskGraph {
    tasks: Vec<PlanTask>,
    index_by_id: BTreeMap<TaskId, usize>,
    /// Index of each task's prerequisites in `tasks`, in declared `depends_on` order.
    prerequisites: Vec<Vec<usize>>,
}

/// How the tasks of a [`TaskGraph`] connect, by task index.
pub(crate) struct Connections {
    /// Number of direct dependents of each task.
    pub(crate) dependents: Vec<usize>,
    /// Tasks without prerequisites.
    pub(crate) roots: Vec<usize>,
    /// Tasks without dependents.
    pub(crate) leaves: Vec<usize>,
    /// Number of dependency edges.
    pub(crate) edges: usize,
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
        let mut prerequisites: Vec<Vec<usize>> = vec![Vec::new(); n];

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
                prerequisites[task_idx].push(dep_idx);
            }
        }

        let ordered_raw_indices = kahn_canonical_indices(&tasks, &mut in_degree, &dependents);
        if ordered_raw_indices.len() < n {
            let mut cycle_members: Vec<TaskId> = cycle_member_indices(&dependents)
                .into_iter()
                .map(|idx| tasks[idx].id().clone())
                .collect();
            cycle_members.sort();
            return Err(TaskGraphError::CycleDetected { cycle_members });
        }

        let rank_of_raw = ranks(&ordered_raw_indices);
        debug_assert!(is_topologically_ordered(&rank_of_raw, &raw_edges));

        Ok(reorder_tasks(tasks, &prerequisites, &ordered_raw_indices))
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

        // Maps the index of each selected task to its index in `retained`.
        let mut selected: BTreeMap<usize, usize> = BTreeMap::new();
        let mut retained: Vec<PlanTask> = Vec::new();
        let mut prerequisites: Vec<Vec<usize>> = Vec::new();

        for (idx, task) in self.tasks.iter().enumerate() {
            if !filter.allows_status(task.status()) {
                continue;
            }
            let prereqs_satisfied = self.prerequisites[idx].iter().all(|dep_idx| {
                selected.contains_key(dep_idx)
                    || filter.external_prerequisite_satisfied(self.tasks[*dep_idx].status())
            });
            if !prereqs_satisfied {
                continue;
            }

            let (in_subgraph_deps, in_subgraph_indices): (Vec<TaskId>, Vec<usize>) = self
                .prerequisites[idx]
                .iter()
                .filter_map(|dep_idx| {
                    selected
                        .get(dep_idx)
                        .map(|&retained_idx| (self.tasks[*dep_idx].id().clone(), retained_idx))
                })
                .unzip();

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

            let _prev = selected.insert(idx, retained.len());
            retained.push(cloned);
            prerequisites.push(in_subgraph_indices);
        }

        // Re-canonicalize topological tie-breaking after pruning satisfied external roots.
        let n = retained.len();
        let mut in_degree: Vec<usize> = prerequisites.iter().map(Vec::len).collect();
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (task_idx, deps) in prerequisites.iter().enumerate() {
            for &dep_idx in deps {
                dependents[dep_idx].push(task_idx);
            }
        }
        let ordered = kahn_canonical_indices(&retained, &mut in_degree, &dependents);
        reorder_tasks(retained, &prerequisites, &ordered)
    }

    /// Compute the Verus-verified [`CompiledBudget`] for compiling this `TaskGraph`,
    /// or `None` when the `TaskGraph` is empty or exceeds `symbiote-petri` bounds.
    #[must_use]
    pub fn compiled_budget(&self) -> Option<CompiledBudget> {
        let (n, edges, roots, leaves, max_in, max_out) = self.degree_counts();
        let topology = PlanTopology::from_validated_dag(n, edges, roots, leaves, max_in, max_out);
        compiled_net_budget(topology)
    }

    /// Return `(tasks, edges, roots, leaves, max_in_degree, max_out_degree)`.
    #[must_use]
    pub(crate) fn degree_counts(&self) -> (usize, usize, usize, usize, usize, usize) {
        let links = self.connections();
        let max_in_degree = self.prerequisites.iter().map(Vec::len).max();
        let max_out_degree = links.dependents.iter().copied().max();
        (
            self.tasks.len(),
            links.edges,
            links.roots.len(),
            links.leaves.len(),
            max_in_degree.unwrap_or_default(),
            max_out_degree.unwrap_or_default(),
        )
    }

    /// Return the index of each task's prerequisites, in declared `depends_on` order.
    pub(crate) fn prerequisites(&self) -> &[Vec<usize>] {
        &self.prerequisites
    }

    /// Count the dependents of each task and collect the roots, leaves and edges.
    pub(crate) fn connections(&self) -> Connections {
        let mut dependents = vec![0usize; self.tasks.len()];
        for &dep_idx in self.prerequisites.iter().flatten() {
            dependents[dep_idx] += 1;
        }
        Connections {
            roots: zero_indices(self.prerequisites.iter().map(Vec::len)),
            leaves: zero_indices(dependents.iter().copied()),
            edges: self.prerequisites.iter().map(Vec::len).sum(),
            dependents,
        }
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

/// Return raw indices of every task participating in a strongly connected
/// component of size at least 2.
///
/// Uses an iterative Tarjan strongly connected components traversal so deep
/// dependency chains cannot overflow the call stack.
fn cycle_member_indices(dependents: &[Vec<usize>]) -> Vec<usize> {
    let n = dependents.len();
    let mut disc: Vec<Option<usize>> = vec![None; n];
    let mut low = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut scc_stack: Vec<usize> = Vec::new();
    let mut call_stack: Vec<(usize, &[usize], usize)> = Vec::new();
    let mut next_disc = 0usize;
    let mut members = Vec::new();

    for start in 0..n {
        if disc[start].is_some() {
            continue;
        }

        let mut pending = Some(start);
        loop {
            if let Some(node) = pending.take() {
                let d = next_disc;
                next_disc += 1;
                disc[node] = Some(d);
                low[node] = d;
                on_stack[node] = true;
                let scc_pos = scc_stack.len();
                scc_stack.push(node);
                call_stack.push((node, dependents[node].as_slice(), scc_pos));
            }

            let Some(&mut (v, ref mut remaining_edges, scc_pos)) = call_stack.last_mut() else {
                break;
            };

            if let Some((&w, rest)) = remaining_edges.split_first() {
                *remaining_edges = rest;
                match disc[w] {
                    None => pending = Some(w),
                    Some(d) => {
                        if on_stack[w] {
                            low[v] = low[v].min(d);
                        }
                    }
                }
            } else {
                call_stack.pop();
                if let Some(&(parent, _, _)) = call_stack.last() {
                    low[parent] = low[parent].min(low[v]);
                }
                if disc[v] == Some(low[v]) {
                    let scc = &scc_stack[scc_pos..];
                    for &member in scc {
                        on_stack[member] = false;
                    }
                    if scc.len() > 1 {
                        members.extend_from_slice(scc);
                    }
                    scc_stack.truncate(scc_pos);
                }
            }
        }
    }

    members
}

/// Positions at which `counts` is zero.
fn zero_indices(counts: impl Iterator<Item = usize>) -> Vec<usize> {
    counts.enumerate().filter(|&(_, count)| count == 0).map(|(idx, _)| idx).collect()
}

/// Invert a permutation: the position at which each raw index appears in `ordered`.
fn ranks(ordered_raw_indices: &[usize]) -> Vec<usize> {
    let mut rank_of_raw = vec![0usize; ordered_raw_indices.len()];
    for (rank, &raw_idx) in ordered_raw_indices.iter().enumerate() {
        rank_of_raw[raw_idx] = rank;
    }
    rank_of_raw
}

fn reorder_tasks(
    tasks: Vec<PlanTask>,
    raw_prerequisites: &[Vec<usize>],
    ordered_raw_indices: &[usize],
) -> TaskGraph {
    let rank_of_raw = ranks(ordered_raw_indices);
    let prerequisites = ordered_raw_indices
        .iter()
        .map(|&raw_idx| raw_prerequisites[raw_idx].iter().map(|&dep| rank_of_raw[dep]).collect())
        .collect();
    let mut slots: Vec<Option<PlanTask>> = tasks.into_iter().map(Some).collect();
    let mut ordered_tasks = Vec::with_capacity(ordered_raw_indices.len());
    let mut index_by_id = BTreeMap::new();

    for (new_idx, task) in
        ordered_raw_indices.iter().filter_map(|&raw_idx| slots[raw_idx].take()).enumerate()
    {
        let _prev = index_by_id.insert(task.id().clone(), new_idx);
        ordered_tasks.push(task);
    }

    TaskGraph { tasks: ordered_tasks, index_by_id, prerequisites }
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
#[cfg(feature = "proptest")]
pub fn arb_task_status() -> impl Strategy<Value = TaskStatus> {
    prop_oneof![
        Just(TaskStatus::Pending),
        Just(TaskStatus::Active),
        Just(TaskStatus::Completed),
        Just(TaskStatus::Error),
    ]
}

/// Reusable `proptest` strategy sampling every closed [`PlanFilter`] variant.
#[cfg(feature = "proptest")]
pub fn arb_plan_filter() -> impl Strategy<Value = PlanFilter> {
    prop_oneof![Just(PlanFilter::All), Just(PlanFilter::Runnable), Just(PlanFilter::PendingOnly),]
}

#[cfg(feature = "proptest")]
const TASK_METADATA_FLAG_COMBINATIONS: u8 = 16;

/// Reusable `proptest` strategy constructing valid acyclic [`TaskGraph`] DAGs
/// with `1..=max_tasks` tasks (clamped to `1..=32`), randomized forward-only
/// dependencies, statuses, and optional metadata fields.
#[cfg(feature = "proptest")]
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

#[cfg(feature = "proptest")]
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
    let mut edges = edge_mask.iter().copied();
    for i in 0..n {
        let mut deps = Vec::new();
        for j in 0..i {
            if edges.next() == Some(true) {
                deps.extend(TaskId::from_str(&format!("T-{j:02}")));
            }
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
