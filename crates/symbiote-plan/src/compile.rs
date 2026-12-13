//! Deterministic `TaskGraph` to validated `WorkflowNet` compiler and `TaskBinding` catalog.

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use symbiote_kernel::CapabilityId;
use symbiote_petri::{
    GuardTag, InputPort, MAX_INPUT_PORTS, MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS, PetriNet,
    PetriNetError, PlaceId, Transition, TransitionError, TransitionId, WorkflowNet,
    WorkflowNetError,
};

use crate::domain::{
    CAP_PLAN_FORK, CAP_PLAN_JOIN, PlanFilter, PlanStepKind, TaskAssignee, TaskBranch,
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

/// Deterministic binding between one compiled `Transition`'s `CapabilityId` and its plan role.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct TaskBinding {
    capability_id: CapabilityId,
    transition_id: TransitionId,
    kind: PlanStepKind,
    task_id: Option<TaskId>,
    title: Option<TaskTitle>,
    description: Option<TaskDescription>,
    status: Option<TaskStatus>,
    depends_on: Vec<TaskId>,
    git_branch: Option<TaskBranch>,
    git_worktree_path: Option<TaskWorktreePath>,
    assignee: Option<TaskAssignee>,
}

impl TaskBinding {
    /// Return the deterministic [`CapabilityId`] bound to this `Transition`.
    #[inline]
    #[must_use]
    pub const fn capability_id(&self) -> CapabilityId {
        self.capability_id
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
        self.kind
    }

    /// Return the bound [`TaskId`] for `PlanStepKind::Task`, or `None` for synthetic steps.
    #[inline]
    #[must_use]
    pub const fn task_id(&self) -> Option<&TaskId> {
        self.task_id.as_ref()
    }

    /// Return the [`TaskTitle`] for `PlanStepKind::Task`, or `None` for synthetic steps.
    #[inline]
    #[must_use]
    pub const fn title(&self) -> Option<&TaskTitle> {
        self.title.as_ref()
    }

    /// Return the optional [`TaskDescription`] of the bound `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn description(&self) -> Option<&TaskDescription> {
        self.description.as_ref()
    }

    /// Return the [`TaskStatus`] of the bound `PlanTask`, or `None` for synthetic steps.
    #[inline]
    #[must_use]
    pub const fn status(&self) -> Option<TaskStatus> {
        self.status
    }

    /// Return the in-subgraph prerequisite [`TaskId`] slice in declared port order.
    #[inline]
    #[must_use]
    pub fn depends_on(&self) -> &[TaskId] {
        &self.depends_on
    }

    /// Return the optional [`TaskBranch`] of the bound `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn git_branch(&self) -> Option<&TaskBranch> {
        self.git_branch.as_ref()
    }

    /// Return the optional [`TaskWorktreePath`] of the bound `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn git_worktree_path(&self) -> Option<&TaskWorktreePath> {
        self.git_worktree_path.as_ref()
    }

    /// Return the optional [`TaskAssignee`] of the bound `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn assignee(&self) -> Option<&TaskAssignee> {
        self.assignee.as_ref()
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

fn synthetic_binding(
    capability_id: CapabilityId,
    transition_id: TransitionId,
    kind: PlanStepKind,
    depends_on: Vec<TaskId>,
) -> TaskBinding {
    TaskBinding {
        capability_id,
        transition_id,
        kind,
        task_id: None,
        title: None,
        description: None,
        status: None,
        depends_on,
        git_branch: None,
        git_worktree_path: None,
        assignee: None,
    }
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
        let _prev = bindings.insert(
            CAP_PLAN_FORK,
            synthetic_binding(CAP_PLAN_FORK, tr_id, PlanStepKind::PlanFork, Vec::new()),
        );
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
                    sub.index_of(dep)
                        .and_then(|u_idx| alloc_places.edge_places.get(&(u_idx, idx)).copied())
                        .map(|p| InputPort::dependency(p, None))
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
            TaskBinding {
                capability_id: cap_id,
                transition_id: tr_id,
                kind: PlanStepKind::Task,
                task_id: Some(task.id().clone()),
                title: Some(task.title().clone()),
                description: task.description().cloned(),
                status: Some(task.status()),
                depends_on: task.depends_on().to_vec(),
                git_branch: task.git_branch().cloned(),
                git_worktree_path: task.git_worktree_path().cloned(),
                assignee: task.assignee().cloned(),
            },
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
            synthetic_binding(CAP_PLAN_JOIN, tr_id, PlanStepKind::PlanJoin, joined_leaves),
        );
    }

    Ok(BuiltTransitions { transitions, bindings, task_order })
}

impl TaskGraph {
    /// Filter this `TaskGraph` with `filter` and compile it into a validated [`CompiledPlan`].
    ///
    /// Every internal dependency edge `(u, v)` owns one dedicated `Place` with
    /// in-degree 1 and out-degree 1, guaranteeing `ConflictsResolved` by
    /// construction. Each task's `PortKind::Dependency` input ports follow its
    /// declared `depends_on` order. Synthetic `PlanFork` (`CAP_PLAN_FORK`) and
    /// `PlanJoin` (`CAP_PLAN_JOIN`) transitions are inserted only when the
    /// filtered subgraph has more than one root or more than one leaf.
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
    }
}

#[cfg(test)]
mod proptests {
    use alloc::format;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::str::FromStr;

    use proptest::prelude::*;
    use symbiote_petri::{ColoredToken, GuardTag, TransitionBody};

    use crate::domain::{PlanFilter, PlanTask, TaskId, TaskStatus, TaskTitle};
    use crate::graph::TaskGraph;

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
                }
            }
        }
    }
}
