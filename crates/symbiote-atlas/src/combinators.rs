//! Pure `WorkflowNet` combinators with Verus-verified capacity bounds.

use alloc::collections::BTreeSet;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use symbiote_petri::{
    GuardTag, InputPort, MAX_INPUT_PORTS, MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS, PetriNet,
    PetriNetError, PlaceId, Transition, TransitionError, TransitionId, WorkflowNet,
    WorkflowNetError,
};

const _: () = assert!(PETRI_MAX_PLACES == MAX_PLACES);
const _: () = assert!(PETRI_MAX_TRANSITIONS == MAX_TRANSITIONS);
const _: () = assert!(PETRI_MAX_INPUT_PORTS == MAX_INPUT_PORTS);
const _: () = assert!(PETRI_MAX_OUTPUT_PLACES == MAX_OUTPUT_PLACES);

/// Closed set selecting whether [`guarded_branch`] routes branches directly to
/// `exit` or through a shared merge `Place` and joiner `Transition`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JoinerMode {
    /// Every guarded branch writes directly to the workflow `exit` `Place`.
    #[verin(wire = "direct_exit")]
    DirectExit,
    /// Every guarded branch writes to a shared merge `Place` read by a joiner `Transition`.
    #[verin(wire = "merged_joiner")]
    MergedJoiner,
}

verin::verus! {
    /// Local mirror of `symbiote_petri::MAX_PLACES` verified against it at compile time.
    pub const PETRI_MAX_PLACES: usize = 1024;

    /// Local mirror of `symbiote_petri::MAX_TRANSITIONS` verified against it at compile time.
    pub const PETRI_MAX_TRANSITIONS: usize = 1024;

    /// Local mirror of `symbiote_petri::MAX_INPUT_PORTS` verified against it at compile time.
    pub const PETRI_MAX_INPUT_PORTS: usize = 64;

    /// Local mirror of `symbiote_petri::MAX_OUTPUT_PLACES` verified against it at compile time.
    pub const PETRI_MAX_OUTPUT_PLACES: usize = 64;

    /// Maximum number of parallel branches permitted in [`fan_out_join`].
    pub const MAX_FAN_OUT_BRANCHES: usize = 64;

    /// Compute the exact `Place` count needed for `sequence(steps)`, or `None` when
    /// `step_count` is zero or exceeds `PetriNet` place or transition capacity.
    #[inline]
    #[must_use]
    pub fn sequence_place_count(step_count: usize) -> (out: Option<usize>)
        ensures
            out matches Some(places) ==> (
                step_count >= 1
                && places == step_count + 1
                && places <= PETRI_MAX_PLACES
                && step_count <= PETRI_MAX_TRANSITIONS
            ),
            out.is_none() ==> (
                step_count == 0
                || step_count + 1 > PETRI_MAX_PLACES
                || step_count > PETRI_MAX_TRANSITIONS
            ),
    {
        if step_count == 0 || step_count > PETRI_MAX_PLACES - 1 {
            return None;
        }
        Some(step_count + 1)
    }

    /// Compute the exact `Place` count needed for [`fan_out_join`], or `None` when
    /// `branch_count` is zero or exceeds port, place, or transition bounds.
    #[inline]
    #[must_use]
    pub fn fan_out_join_place_count(branch_count: usize) -> (out: Option<usize>)
        ensures
            out matches Some(places) ==> (
                branch_count >= 1
                && branch_count <= PETRI_MAX_INPUT_PORTS
                && branch_count <= PETRI_MAX_OUTPUT_PLACES
                && places == 2 * branch_count + 2
                && places <= PETRI_MAX_PLACES
                && branch_count + 2 <= PETRI_MAX_TRANSITIONS
            ),
            out.is_none() ==> (
                branch_count == 0
                || branch_count > PETRI_MAX_INPUT_PORTS
                || branch_count > PETRI_MAX_OUTPUT_PLACES
                || 2 * branch_count + 2 > PETRI_MAX_PLACES
                || branch_count + 2 > PETRI_MAX_TRANSITIONS
            ),
    {
        if branch_count == 0 || branch_count > MAX_FAN_OUT_BRANCHES {
            return None;
        }
        Some(2 * branch_count + 2)
    }

    /// Compute the exact `Place` count needed for [`guarded_branch`], or `None` when
    /// `branch_count` is zero or exceeds `PetriNet` transition capacity.
    #[inline]
    #[must_use]
    pub fn guarded_branch_place_count(
        branch_count: usize,
        joiner_mode: JoinerMode,
    ) -> (out: Option<usize>)
        ensures
            out matches Some(places) ==> (
                branch_count >= 1
                && places == match joiner_mode {
                    JoinerMode::MergedJoiner => 4usize,
                    JoinerMode::DirectExit => 3usize,
                }
                && places <= PETRI_MAX_PLACES
                && match joiner_mode {
                    JoinerMode::MergedJoiner => branch_count + 2,
                    JoinerMode::DirectExit => branch_count + 1,
                } <= PETRI_MAX_TRANSITIONS
            ),
            out.is_none() ==> (
                branch_count == 0
                || match joiner_mode {
                    JoinerMode::MergedJoiner => branch_count + 2,
                    JoinerMode::DirectExit => branch_count + 1,
                } > PETRI_MAX_TRANSITIONS
            ),
    {
        let (places, max_branches): (usize, usize) = match joiner_mode {
            JoinerMode::MergedJoiner => (4, PETRI_MAX_TRANSITIONS - 2),
            JoinerMode::DirectExit => (3, PETRI_MAX_TRANSITIONS - 1),
        };
        if branch_count == 0 || branch_count > max_branches {
            return None;
        }
        Some(places)
    }
}

/// Rejection returned when a pure `WorkflowNet` combinator receives invalid input or exceeds bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CombinatorError {
    /// `sequence` received an empty action list.
    EmptySteps,
    /// `fan_out_join` or `guarded_branch` received an empty branch list.
    EmptyBranches,
    /// Combinator requires more than `MAX_PLACES` places.
    PlaceLimitExceeded {
        /// Required `Place` count.
        required: usize,
        /// Maximum permitted `Place` count.
        max: usize,
    },
    /// Combinator branch count exceeds the maximum permitted by port or transition bounds.
    BranchLimitExceeded {
        /// Supplied branch count.
        count: usize,
        /// Maximum permitted branch count.
        max: usize,
    },
    /// `guarded_branch` received duplicate `GuardTag` values across branches.
    DuplicateGuard(GuardTag),
    /// Underlying `Transition` construction rejected a generated transition.
    Transition(TransitionError),
    /// Underlying `PetriNet` construction rejected the generated net.
    PetriNet(PetriNetError),
    /// Underlying `WorkflowNet` construction rejected the generated workflow.
    WorkflowNet(WorkflowNetError),
}

impl fmt::Display for CombinatorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySteps => f.write_str("sequence combinator requires at least one action"),
            Self::EmptyBranches => f.write_str("branching combinator requires at least one branch"),
            Self::PlaceLimitExceeded { required, max } => {
                write!(f, "combinator requires {required} places, exceeding maximum {max}")
            }
            Self::BranchLimitExceeded { count, max } => {
                write!(f, "combinator branch count {count} exceeds maximum {max}")
            }
            Self::DuplicateGuard(guard) => {
                write!(f, "guarded_branch received duplicate guard tag {}", guard.as_inner())
            }
            Self::Transition(err) => write!(f, "transition validation failed: {err}"),
            Self::PetriNet(err) => write!(f, "petri net validation failed: {err}"),
            Self::WorkflowNet(err) => write!(f, "workflow net validation failed: {err}"),
        }
    }
}

impl core::error::Error for CombinatorError {}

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

fn build_workflow<A>(
    places: Vec<PlaceId>,
    transitions: Vec<Transition<A>>,
    entry: PlaceId,
    exit: PlaceId,
    terminals: Vec<PlaceId>,
) -> Result<WorkflowNet<A>, CombinatorError> {
    PetriNet::try_new(places, transitions).map_err(CombinatorError::PetriNet).and_then(|net| {
        WorkflowNet::try_new(net, entry, exit, terminals).map_err(CombinatorError::WorkflowNet)
    })
}

/// Construct a linear `WorkflowNet` chaining `entry -> t1 -> p -> t2 -> ... -> exit`.
///
/// Every `Transition` reads its predecessor `Place` via an unguarded
/// `PortKind::Dependency` input port and writes the next `Place`.
///
/// # Errors
///
/// Returns [`CombinatorError::EmptySteps`] when `steps` is empty, or
/// [`CombinatorError::PlaceLimitExceeded`] when `steps.len() + 1 > MAX_PLACES`.
pub fn sequence<A>(steps: Vec<A>) -> Result<WorkflowNet<A>, CombinatorError> {
    if steps.is_empty() {
        return Err(CombinatorError::EmptySteps);
    }
    let Some(place_count) = sequence_place_count(steps.len()) else {
        return Err(CombinatorError::PlaceLimitExceeded {
            required: steps.len().saturating_add(1),
            max: MAX_PLACES,
        });
    };

    let places: Vec<PlaceId> = (1..=place_count).map(place_id).collect();
    let transitions_res: Result<Vec<Transition<A>>, TransitionError> = steps
        .into_iter()
        .enumerate()
        .map(|(idx, action)| {
            Transition::try_atomic(
                transition_id(idx + 1),
                vec![InputPort::dependency(place_id(idx + 1), None)],
                vec![place_id(idx + 2)],
                action,
            )
        })
        .collect();

    transitions_res.map_err(CombinatorError::Transition).and_then(|transitions| {
        build_workflow(places, transitions, place_id(1), place_id(place_count), Vec::new())
    })
}

/// Construct a fork-join `WorkflowNet` fanning out from `starter` into parallel `branches`
/// and rejoining into `joiner -> exit` in declared branch order.
///
/// Every input port uses `PortKind::Dependency` with no guard.
///
/// # Errors
///
/// Returns [`CombinatorError::EmptyBranches`] when `branches` is empty, or
/// [`CombinatorError::BranchLimitExceeded`] when `branches.len() > MAX_FAN_OUT_BRANCHES`.
pub fn fan_out_join<A>(
    starter: A,
    branches: Vec<A>,
    joiner: A,
) -> Result<WorkflowNet<A>, CombinatorError> {
    if branches.is_empty() {
        return Err(CombinatorError::EmptyBranches);
    }
    let branch_count = branches.len();
    let Some(place_count) = fan_out_join_place_count(branch_count) else {
        return Err(CombinatorError::BranchLimitExceeded {
            count: branch_count,
            max: MAX_FAN_OUT_BRANCHES,
        });
    };

    let places: Vec<PlaceId> = (1..=place_count).map(place_id).collect();
    let entry = place_id(1);
    let exit = place_id(place_count);
    let starter_outputs: Vec<PlaceId> =
        (0..branch_count).map(|idx| place_id(2 + 2 * idx)).collect();
    let join_inputs: Vec<InputPort> =
        (0..branch_count).map(|idx| InputPort::dependency(place_id(3 + 2 * idx), None)).collect();

    let starter_res = Transition::try_atomic(
        transition_id(1),
        vec![InputPort::dependency(entry, None)],
        starter_outputs,
        starter,
    );
    let branch_res: Result<Vec<Transition<A>>, TransitionError> = branches
        .into_iter()
        .enumerate()
        .map(|(idx, action)| {
            Transition::try_atomic(
                transition_id(2 + idx),
                vec![InputPort::dependency(place_id(2 + 2 * idx), None)],
                vec![place_id(3 + 2 * idx)],
                action,
            )
        })
        .collect();
    let joiner_res =
        Transition::try_atomic(transition_id(2 + branch_count), join_inputs, vec![exit], joiner);

    starter_res
        .and_then(|start_tr| {
            branch_res.and_then(|branch_trs| {
                joiner_res.map(|join_tr| {
                    let mut transitions = Vec::with_capacity(branch_count + 2);
                    transitions.push(start_tr);
                    transitions.extend(branch_trs);
                    transitions.push(join_tr);
                    transitions
                })
            })
        })
        .map_err(CombinatorError::Transition)
        .and_then(|transitions| build_workflow(places, transitions, entry, exit, Vec::new()))
}

/// Construct a conflict-resolved guarded decision `WorkflowNet`.
///
/// `router` emits to a shared decision `Place` read by `branches` under
/// pairwise distinct `GuardTag`s (guaranteeing `ConflictsResolved`). When
/// `joiner` is `Some`, every branch writes to a shared merge `Place` read by
/// `joiner -> exit`; when `joiner` is `None`, every branch writes directly to
/// `exit`.
///
/// # Errors
///
/// Returns [`CombinatorError::EmptyBranches`] when `branches` is empty,
/// [`CombinatorError::BranchLimitExceeded`] when the total transitions exceed
/// `MAX_TRANSITIONS`, or [`CombinatorError::DuplicateGuard`] when two branches
/// share a `GuardTag`.
pub fn guarded_branch<A>(
    router: A,
    branches: Vec<(GuardTag, A)>,
    joiner: Option<A>,
) -> Result<WorkflowNet<A>, CombinatorError> {
    if branches.is_empty() {
        return Err(CombinatorError::EmptyBranches);
    }
    let joiner_mode =
        if joiner.is_some() { JoinerMode::MergedJoiner } else { JoinerMode::DirectExit };
    let branch_count = branches.len();
    let Some(place_count) = guarded_branch_place_count(branch_count, joiner_mode) else {
        let max = match joiner_mode {
            JoinerMode::MergedJoiner => MAX_TRANSITIONS - 2,
            JoinerMode::DirectExit => MAX_TRANSITIONS - 1,
        };
        return Err(CombinatorError::BranchLimitExceeded { count: branch_count, max });
    };

    let mut seen_guards = BTreeSet::new();
    for &(guard, _) in &branches {
        if !seen_guards.insert(guard) {
            return Err(CombinatorError::DuplicateGuard(guard));
        }
    }

    let places: Vec<PlaceId> = (1..=place_count).map(place_id).collect();
    let entry = place_id(1);
    let decision = place_id(2);
    let branch_target = place_id(3);
    let exit = place_id(place_count);

    let router_res = Transition::try_atomic(
        transition_id(1),
        vec![InputPort::dependency(entry, None)],
        vec![decision],
        router,
    );
    let branch_res: Result<Vec<Transition<A>>, TransitionError> = branches
        .into_iter()
        .enumerate()
        .map(|(idx, (guard, action))| {
            Transition::try_atomic(
                transition_id(2 + idx),
                vec![InputPort::dependency(decision, Some(guard))],
                vec![branch_target],
                action,
            )
        })
        .collect();
    let joiner_res: Result<Option<Transition<A>>, TransitionError> = match joiner {
        Some(action) => Transition::try_atomic(
            transition_id(2 + branch_count),
            vec![InputPort::dependency(branch_target, None)],
            vec![exit],
            action,
        )
        .map(Some),
        None => Ok(None),
    };

    router_res
        .and_then(|router_tr| {
            branch_res.and_then(|branch_trs| {
                joiner_res.map(|join_opt| {
                    let mut transitions = Vec::with_capacity(branch_count + 2);
                    transitions.push(router_tr);
                    transitions.extend(branch_trs);
                    if let Some(join_tr) = join_opt {
                        transitions.push(join_tr);
                    }
                    transitions
                })
            })
        })
        .map_err(CombinatorError::Transition)
        .and_then(|transitions| build_workflow(places, transitions, entry, exit, Vec::new()))
}

/// Wrap a validated child `WorkflowNet` as a hierarchical `TransitionBody::Composite`
/// inside an enclosing `entry -> composite -> exit` `WorkflowNet`.
///
/// # Errors
///
/// Returns [`CombinatorError`] if underlying `Transition`, `PetriNet`, or
/// `WorkflowNet` validation fails.
pub fn composite_step<A>(inner: WorkflowNet<A>) -> Result<WorkflowNet<A>, CombinatorError> {
    let entry = PlaceId::const_new::<1>();
    let exit = PlaceId::const_new::<2>();
    Transition::try_composite(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(entry, None)],
        vec![exit],
        inner,
    )
    .map_err(CombinatorError::Transition)
    .and_then(|tr| build_workflow(vec![entry, exit], vec![tr], entry, exit, Vec::new()))
}

/// Construct a `WorkflowNet` that runs `main_step -> exit` while forking a non-returning
/// `Terminal` side-branch executing `side_step -> terminal`.
///
/// The `Terminal` place has exact in-degree 1 and does not gate `exit`.
///
/// # Errors
///
/// Returns [`CombinatorError`] if underlying `Transition`, `PetriNet`, or
/// `WorkflowNet` validation fails.
pub fn with_terminal_branch<A>(
    main_step: A,
    side_step: A,
) -> Result<WorkflowNet<A>, CombinatorError> {
    let entry = PlaceId::const_new::<1>();
    let side_in = PlaceId::const_new::<2>();
    let exit = PlaceId::const_new::<3>();
    let terminal = PlaceId::const_new::<4>();

    let main_res = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(entry, None)],
        vec![exit, side_in],
        main_step,
    );
    let side_res = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(side_in, None)],
        vec![terminal],
        side_step,
    );

    main_res
        .and_then(|main_tr| side_res.map(|side_tr| vec![main_tr, side_tr]))
        .map_err(CombinatorError::Transition)
        .and_then(|transitions| {
            build_workflow(
                vec![entry, side_in, exit, terminal],
                transitions,
                entry,
                exit,
                vec![terminal],
            )
        })
}

#[cfg(test)]
#[path = "../tests/unit/combinators.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/combinators.rs"]
mod proptests;
