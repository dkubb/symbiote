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
mod tests {
    use alloc::string::ToString;
    use alloc::vec;
    use alloc::vec::Vec;

    use core::str::FromStr;

    use symbiote_petri::{
        ColoredToken, GuardTag, MAX_PLACES, MAX_TRANSITIONS, PetriNetError, PlaceId, PortKind,
        TransitionBody, TransitionError, TransitionId, WorkflowNetError,
    };
    use verin::ClosedSet;

    use super::{
        CombinatorError, JoinerMode, MAX_FAN_OUT_BRANCHES, composite_step, fan_out_join,
        fan_out_join_place_count, guarded_branch, guarded_branch_place_count, sequence,
        sequence_place_count, with_terminal_branch,
    };

    mod joiner_mode {
        use super::*;

        #[test]
        fn enforces_closed_set_wire_values_and_index_round_trips() {
            assert_eq!(JoinerMode::members(), &[JoinerMode::DirectExit, JoinerMode::MergedJoiner]);
            for (idx, &mode) in JoinerMode::members().iter().enumerate() {
                assert_eq!(mode.index(), idx);
                assert_eq!(*mode.refined_index().as_inner(), idx);
                assert_eq!(JoinerMode::verus_from_index(idx), Some(mode));
                assert_eq!(JoinerMode::parse(mode.as_str()), Ok(mode));
                assert_eq!(JoinerMode::from_str(mode.as_str()), Ok(mode));
                assert_eq!(JoinerMode::verus_parse_bytes(mode.as_str().as_bytes()), Some(mode));
                assert_eq!(mode.to_string(), mode.as_str());
            }
            assert_eq!(JoinerMode::verus_from_index(2), None);
            assert_eq!(JoinerMode::verus_parse_bytes(b"other"), None);
            assert!(JoinerMode::parse("other").is_err());
            assert!(JoinerMode::from_str("other").is_err());
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_unknown_wire_values() {
            for &mode in JoinerMode::members() {
                let encoded = serde_json::to_string(&mode);
                assert!(encoded.is_ok());
                if let Ok(json) = encoded {
                    assert_eq!(serde_json::from_str::<JoinerMode>(&json).ok(), Some(mode));
                }
            }
            assert!(serde_json::from_str::<JoinerMode>("\"unknown\"").is_err());
        }

        #[cfg(feature = "schemars")]
        #[test]
        fn exports_json_schema() {
            assert!(schemars::schema_for!(JoinerMode).as_object().is_some());
        }
    }

    mod combinator_error {
        use super::*;

        #[test]
        fn formats_every_variant_clearly() {
            let p1 = PlaceId::const_new::<1>();
            let g1 = GuardTag::const_new::<3>();
            assert!(CombinatorError::EmptySteps.to_string().contains("at least one"));
            assert!(CombinatorError::EmptyBranches.to_string().contains("at least one branch"));
            assert!(
                CombinatorError::PlaceLimitExceeded { required: MAX_PLACES + 1, max: MAX_PLACES }
                    .to_string()
                    .contains("1025")
            );
            assert!(
                CombinatorError::BranchLimitExceeded { count: 65, max: MAX_FAN_OUT_BRANCHES }
                    .to_string()
                    .contains("65")
            );
            assert!(CombinatorError::DuplicateGuard(g1).to_string().contains('3'));
            assert!(
                CombinatorError::Transition(TransitionError::EmptyInputs)
                    .to_string()
                    .contains("transition validation failed")
            );
            assert!(
                CombinatorError::PetriNet(PetriNetError::EmptyPlaces)
                    .to_string()
                    .contains("petri net validation failed")
            );
            assert!(
                CombinatorError::WorkflowNet(WorkflowNetError::SameEntryAndExit(p1))
                    .to_string()
                    .contains("workflow net validation failed")
            );
        }
    }

    mod sequence_place_count {
        use super::*;

        #[test]
        fn accepts_valid_counts_and_rejects_zero_or_overflow() {
            assert_eq!(sequence_place_count(0), None);
            assert_eq!(sequence_place_count(1), Some(2));
            assert_eq!(sequence_place_count(MAX_PLACES - 1), Some(MAX_PLACES));
            assert_eq!(sequence_place_count(MAX_PLACES), None);
            assert_eq!(sequence_place_count(usize::MAX), None);
        }
    }

    mod sequence {
        use super::*;

        #[test]
        fn builds_linear_chain_and_fires_from_entry_to_exit() {
            let checked = sequence(vec!["plan", "code", "verify"]).map(|wf| {
                assert_eq!(wf.entry(), PlaceId::const_new::<1>());
                assert_eq!(wf.exit(), PlaceId::const_new::<4>());
                assert_eq!(wf.terminals(), []);
                assert_eq!(wf.net().places().len(), 4);
                assert_eq!(wf.net().transitions().len(), 3);

                for (idx, tr) in wf.net().transitions().iter().enumerate() {
                    assert_eq!(tr.inputs().len(), 1);
                    assert_eq!(tr.inputs()[0].kind(), PortKind::Dependency);
                    assert_eq!(tr.inputs()[0].guard(), None);
                    assert_eq!(tr.outputs().len(), 1);
                    assert_eq!(tr.body(), &TransitionBody::Atomic(["plan", "code", "verify"][idx]));
                }

                let tok = ColoredToken::new(1u64, 10u64, GuardTag::const_new::<1>());
                let m0 = wf.initial_marking(tok);
                let o1 = wf.fire(&m0, TransitionId::const_new::<1>(), &[0], &tok);
                let o2 = o1
                    .and_then(|r| wf.fire(r.marking(), TransitionId::const_new::<2>(), &[0], &tok));
                let o3 = o2
                    .and_then(|r| wf.fire(r.marking(), TransitionId::const_new::<3>(), &[0], &tok));
                assert_eq!(o3.map(|r| r.marking().count_at(wf.exit())), Ok(1));
            });
            assert_eq!(checked, Ok(()));
        }

        #[test]
        fn accepts_maximum_capacity_and_rejects_empty_or_oversized() {
            assert_eq!(sequence::<&str>(Vec::new()), Err(CombinatorError::EmptySteps));

            let max_steps: Vec<usize> = (0..(MAX_PLACES - 1)).collect();
            let max_wf = sequence(max_steps);
            assert_eq!(max_wf.as_ref().map(|wf| wf.net().places().len()), Ok(MAX_PLACES));
            assert_eq!(max_wf.as_ref().map(|wf| wf.net().transitions().len()), Ok(MAX_PLACES - 1));

            let too_many: Vec<usize> = (0..MAX_PLACES).collect();
            assert_eq!(
                sequence(too_many),
                Err(CombinatorError::PlaceLimitExceeded {
                    required: MAX_PLACES + 1,
                    max: MAX_PLACES
                })
            );
        }
    }

    mod fan_out_join_place_count {
        use super::*;

        #[test]
        fn accepts_valid_branch_counts_and_rejects_zero_or_overflow() {
            assert_eq!(fan_out_join_place_count(0), None);
            assert_eq!(fan_out_join_place_count(1), Some(4));
            assert_eq!(fan_out_join_place_count(3), Some(8));
            assert_eq!(
                fan_out_join_place_count(MAX_FAN_OUT_BRANCHES),
                Some(2 * MAX_FAN_OUT_BRANCHES + 2)
            );
            assert_eq!(fan_out_join_place_count(MAX_FAN_OUT_BRANCHES + 1), None);
            assert_eq!(fan_out_join_place_count(usize::MAX), None);
        }
    }

    mod fan_out_join {
        use super::*;

        #[test]
        fn forks_and_rejoins_in_declared_branch_order() {
            let checked =
                fan_out_join("split", vec!["left", "middle", "right"], "merge").map(|wf| {
                    assert_eq!(wf.net().places().len(), 8);
                    assert_eq!(wf.net().transitions().len(), 5);
                    assert_eq!(wf.entry(), PlaceId::const_new::<1>());
                    assert_eq!(wf.exit(), PlaceId::const_new::<8>());
                    assert_eq!(wf.terminals(), []);

                    let join_checked =
                        wf.net().transition(TransitionId::const_new::<5>()).map(|join_tr| {
                            let input_places: Vec<PlaceId> = join_tr
                                .inputs()
                                .iter()
                                .map(symbiote_petri::InputPort::place)
                                .collect();
                            assert_eq!(
                                input_places,
                                vec![
                                    PlaceId::const_new::<3>(),
                                    PlaceId::const_new::<5>(),
                                    PlaceId::const_new::<7>(),
                                ]
                            );
                            assert!(
                                join_tr
                                    .inputs()
                                    .iter()
                                    .all(|port| port.kind() == PortKind::Dependency)
                            );
                        });
                    assert_eq!(join_checked, Some(()));

                    // Fire starter, then fire branches in reverse order, then join.
                    // Joiner consumed tokens must still follow declared branch order [left, middle, right].
                    let g = GuardTag::const_new::<1>();
                    let start_tok = ColoredToken::new(1u64, 1u64, g);
                    let left_tok = ColoredToken::new(2u64, 10u64, g);
                    let mid_tok = ColoredToken::new(3u64, 20u64, g);
                    let right_tok = ColoredToken::new(4u64, 30u64, g);
                    let joined_tok = ColoredToken::new(5u64, 40u64, g);

                    let m0 = wf.initial_marking(start_tok);
                    let fired = wf
                        .fire(&m0, TransitionId::const_new::<1>(), &[0], &start_tok)
                        .and_then(|r| {
                            wf.fire(r.marking(), TransitionId::const_new::<4>(), &[0], &right_tok)
                        })
                        .and_then(|r| {
                            wf.fire(r.marking(), TransitionId::const_new::<3>(), &[0], &mid_tok)
                        })
                        .and_then(|r| {
                            wf.fire(r.marking(), TransitionId::const_new::<2>(), &[0], &left_tok)
                        })
                        .and_then(|r| {
                            wf.fire(
                                r.marking(),
                                TransitionId::const_new::<5>(),
                                &[0, 0, 0],
                                &joined_tok,
                            )
                        });
                    assert_eq!(
                        fired.map(|r| (r.consumed().to_vec(), r.marking().count_at(wf.exit()))),
                        Ok((vec![left_tok, mid_tok, right_tok], 1))
                    );
                });
            assert_eq!(checked, Ok(()));
        }

        #[test]
        fn accepts_maximum_branches_and_rejects_empty_or_oversized() {
            assert_eq!(
                fan_out_join("start", Vec::<&str>::new(), "join"),
                Err(CombinatorError::EmptyBranches)
            );

            let max_branches: Vec<usize> = (0..MAX_FAN_OUT_BRANCHES).collect();
            let max_wf = fan_out_join(0usize, max_branches, 999usize);
            assert_eq!(
                max_wf.as_ref().map(|wf| (wf.net().places().len(), wf.net().transitions().len())),
                Ok((2 * MAX_FAN_OUT_BRANCHES + 2, MAX_FAN_OUT_BRANCHES + 2))
            );

            let too_many: Vec<usize> = (0..=MAX_FAN_OUT_BRANCHES).collect();
            assert_eq!(
                fan_out_join(0usize, too_many, 999usize),
                Err(CombinatorError::BranchLimitExceeded {
                    count: MAX_FAN_OUT_BRANCHES + 1,
                    max: MAX_FAN_OUT_BRANCHES,
                })
            );
        }
    }

    mod guarded_branch_place_count {
        use super::*;

        #[test]
        fn computes_places_with_and_without_joiner() {
            assert_eq!(guarded_branch_place_count(0, JoinerMode::DirectExit), None);
            assert_eq!(guarded_branch_place_count(0, JoinerMode::MergedJoiner), None);
            assert_eq!(guarded_branch_place_count(2, JoinerMode::DirectExit), Some(3));
            assert_eq!(guarded_branch_place_count(2, JoinerMode::MergedJoiner), Some(4));
            assert_eq!(
                guarded_branch_place_count(MAX_TRANSITIONS - 1, JoinerMode::DirectExit),
                Some(3)
            );
            assert_eq!(guarded_branch_place_count(MAX_TRANSITIONS, JoinerMode::DirectExit), None);
            assert_eq!(
                guarded_branch_place_count(MAX_TRANSITIONS - 2, JoinerMode::MergedJoiner),
                Some(4)
            );
            assert_eq!(
                guarded_branch_place_count(MAX_TRANSITIONS - 1, JoinerMode::MergedJoiner),
                None
            );
        }
    }

    mod guarded_branch {
        use super::*;

        #[test]
        fn routes_directly_to_exit_when_joiner_is_none() {
            let g_ok = GuardTag::const_new::<1>();
            let g_retry = GuardTag::const_new::<2>();
            let checked = guarded_branch(
                "classify",
                vec![(g_ok, "finish"), (g_retry, "rework")],
                None,
            )
            .map(|wf| {
                assert_eq!(wf.net().places().len(), 3);
                assert_eq!(wf.net().transitions().len(), 3);
                assert_eq!(wf.entry(), PlaceId::const_new::<1>());
                assert_eq!(wf.exit(), PlaceId::const_new::<3>());
                assert_eq!(wf.terminals(), []);

                let entry_tok = ColoredToken::new(1u64, 1u64, g_ok);
                let decision_tok = ColoredToken::new(2u64, 2u64, g_retry);
                let done_tok = ColoredToken::new(3u64, 3u64, g_retry);

                let m0 = wf.initial_marking(entry_tok);
                let routed = wf.fire(&m0, TransitionId::const_new::<1>(), &[0], &decision_tok);
                let after_route = routed.map(|r| {
                    assert!(!wf.is_enabled(r.marking(), TransitionId::const_new::<2>(), &[0]));
                    assert!(wf.is_enabled(r.marking(), TransitionId::const_new::<3>(), &[0]));
                    wf.fire(r.marking(), TransitionId::const_new::<3>(), &[0], &done_tok)
                        .map(|fin| fin.marking().count_at(wf.exit()))
                });
                assert_eq!(after_route, Ok(Ok(1)));
            });
            assert_eq!(checked, Ok(()));
        }

        #[test]
        fn routes_through_merge_and_joiner_when_joiner_is_some() {
            let g_a = GuardTag::const_new::<10>();
            let g_b = GuardTag::const_new::<20>();
            let checked = guarded_branch(
                "route",
                vec![(g_a, "branch_a"), (g_b, "branch_b")],
                Some("summarize"),
            )
            .map(|wf| {
                assert_eq!(wf.net().places().len(), 4);
                assert_eq!(wf.net().transitions().len(), 4);
                assert_eq!(wf.entry(), PlaceId::const_new::<1>());
                assert_eq!(wf.exit(), PlaceId::const_new::<4>());

                let tok_a = ColoredToken::new(1u64, 10u64, g_a);
                let m0 = wf.initial_marking(tok_a);
                let res = wf
                    .fire(&m0, TransitionId::const_new::<1>(), &[0], &tok_a)
                    .and_then(|r| {
                        wf.fire(r.marking(), TransitionId::const_new::<2>(), &[0], &tok_a)
                    })
                    .and_then(|r| {
                        wf.fire(r.marking(), TransitionId::const_new::<4>(), &[0], &tok_a)
                    });
                assert_eq!(res.map(|r| r.marking().count_at(wf.exit())), Ok(1));
            });
            assert_eq!(checked, Ok(()));
        }

        #[test]
        fn rejects_empty_duplicate_guard_and_oversized_branches() {
            let g1 = GuardTag::const_new::<1>();
            assert_eq!(
                guarded_branch("router", Vec::<(GuardTag, &str)>::new(), None),
                Err(CombinatorError::EmptyBranches)
            );
            assert_eq!(
                guarded_branch("router", vec![(g1, "a"), (g1, "b")], None),
                Err(CombinatorError::DuplicateGuard(g1))
            );
            assert_eq!(
                guarded_branch(0usize, vec![(g1, 1usize), (g1, 2usize)], None),
                Err(CombinatorError::DuplicateGuard(g1))
            );

            let too_many_no_join: Vec<(GuardTag, usize)> = (1..=MAX_TRANSITIONS)
                .filter_map(|n| u16::try_from(n).ok().and_then(|v| GuardTag::try_new(v).ok()))
                .enumerate()
                .map(|(idx, tag)| (tag, idx))
                .collect();
            assert_eq!(
                guarded_branch(0usize, too_many_no_join, None),
                Err(CombinatorError::BranchLimitExceeded {
                    count: MAX_TRANSITIONS,
                    max: MAX_TRANSITIONS - 1,
                })
            );

            let too_many_with_join: Vec<(GuardTag, usize)> = (1..MAX_TRANSITIONS)
                .filter_map(|n| u16::try_from(n).ok().and_then(|v| GuardTag::try_new(v).ok()))
                .enumerate()
                .map(|(idx, tag)| (tag, idx))
                .collect();
            assert_eq!(
                guarded_branch(0usize, too_many_with_join, Some(999usize)),
                Err(CombinatorError::BranchLimitExceeded {
                    count: MAX_TRANSITIONS - 1,
                    max: MAX_TRANSITIONS - 2,
                })
            );
        }

        #[test]
        fn accepts_max_minus_three_and_max_minus_two_branches_with_joiner_and_rejects_overflow() {
            let make_branches = |count: usize| -> Vec<(GuardTag, usize)> {
                (1..=count)
                    .filter_map(|n| u16::try_from(n).ok().and_then(|v| GuardTag::try_new(v).ok()))
                    .enumerate()
                    .map(|(idx, tag)| (tag, idx))
                    .collect()
            };

            let wf_near_max =
                guarded_branch(0usize, make_branches(MAX_TRANSITIONS - 3), Some(999usize));
            assert_eq!(
                wf_near_max.map(|wf| (wf.net().places().len(), wf.net().transitions().len())),
                Ok((4, MAX_TRANSITIONS - 1))
            );

            let wf_at_max =
                guarded_branch(0usize, make_branches(MAX_TRANSITIONS - 2), Some(999usize));
            assert_eq!(
                wf_at_max.as_ref().map(|wf| (
                    wf.net().places().len(),
                    wf.net().transitions().len(),
                    wf.net().transitions().last().map(|t| *t.id().as_inner()),
                )),
                Ok((4, MAX_TRANSITIONS, u16::try_from(MAX_TRANSITIONS).ok()))
            );

            assert_eq!(
                guarded_branch(0usize, make_branches(MAX_TRANSITIONS - 1), Some(999usize)),
                Err(CombinatorError::BranchLimitExceeded {
                    count: MAX_TRANSITIONS - 1,
                    max: MAX_TRANSITIONS - 2,
                })
            );

            let wf_direct_max = guarded_branch(0usize, make_branches(MAX_TRANSITIONS - 1), None);
            assert_eq!(
                wf_direct_max.map(|wf| (wf.net().places().len(), wf.net().transitions().len())),
                Ok((3, MAX_TRANSITIONS))
            );
        }
    }

    mod composite_step {
        use super::*;

        #[test]
        fn wraps_child_workflow_in_composite_transition() {
            let checked = sequence(vec!["inner_a", "inner_b"]).and_then(|child| {
                composite_step(child.clone()).map(|outer| {
                    assert_eq!(outer.entry(), PlaceId::const_new::<1>());
                    assert_eq!(outer.exit(), PlaceId::const_new::<2>());
                    assert_eq!(outer.terminals(), []);
                    assert_eq!(outer.net().places().len(), 2);
                    assert_eq!(outer.net().transitions().len(), 1);
                    let tr = &outer.net().transitions()[0];
                    assert!(tr.is_composite());
                    assert_eq!(tr.inputs().len(), 1);
                    assert_eq!(tr.inputs()[0].kind(), PortKind::Dependency);
                    assert_eq!(tr.outputs(), &[PlaceId::const_new::<2>()]);
                    assert_eq!(
                        tr.body(),
                        &TransitionBody::Composite(alloc::boxed::Box::new(child))
                    );
                })
            });
            assert_eq!(checked, Ok(()));
        }
    }

    mod with_terminal_branch {
        use super::*;

        #[test]
        fn forks_non_returning_terminal_branch_alongside_main_exit() {
            let checked = with_terminal_branch("deliver", "audit_log").map(|wf| {
                assert_eq!(wf.entry(), PlaceId::const_new::<1>());
                assert_eq!(wf.exit(), PlaceId::const_new::<3>());
                assert_eq!(wf.terminals(), &[PlaceId::const_new::<4>()]);
                assert!(wf.is_terminal(PlaceId::const_new::<4>()));
                assert_eq!(wf.net().places().len(), 4);
                assert_eq!(wf.net().transitions().len(), 2);

                let g = GuardTag::const_new::<1>();
                let tok = ColoredToken::new(1u64, 10u64, g);
                let side_tok = ColoredToken::new(2u64, 20u64, g);

                // Firing main_step delivers to exit immediately without waiting on side_step.
                let after_main =
                    wf.fire(&wf.initial_marking(tok), TransitionId::const_new::<1>(), &[0], &tok);
                let after_both = after_main.and_then(|r| {
                    assert_eq!(r.marking().count_at(wf.exit()), 1);
                    assert_eq!(r.marking().count_at(PlaceId::const_new::<4>()), 0);
                    wf.fire(r.marking(), TransitionId::const_new::<2>(), &[0], &side_tok)
                });
                assert_eq!(
                    after_both.map(|r| (
                        r.marking().count_at(wf.exit()),
                        r.marking().count_at(PlaceId::const_new::<4>())
                    )),
                    Ok((1, 1))
                );
            });
            assert_eq!(checked, Ok(()));
        }
    }
}

#[cfg(test)]
mod proptests {
    use alloc::vec::Vec;

    use proptest::prelude::*;
    use symbiote_petri::{GuardTag, MAX_PLACES, MAX_TRANSITIONS, PortKind, TransitionBody};
    use verin::ClosedSet;

    use super::{
        CombinatorError, JoinerMode, MAX_FAN_OUT_BRANCHES, composite_step, fan_out_join,
        fan_out_join_place_count, guarded_branch, guarded_branch_place_count, sequence,
        sequence_place_count, with_terminal_branch,
    };

    mod joiner_mode {
        use super::*;

        proptest! {
            #[test]
            fn index_and_wire_representation_round_trip(idx in 0usize..2) {
                let mode = JoinerMode::members()[idx];
                prop_assert_eq!(mode.index(), idx);
                prop_assert_eq!(JoinerMode::verus_from_index(idx), Some(mode));
                prop_assert_eq!(JoinerMode::parse(mode.as_str()), Ok(mode));
                prop_assert_eq!(JoinerMode::verus_parse_bytes(mode.as_str().as_bytes()), Some(mode));
            }
        }
    }

    mod sequence_place_count {
        use super::*;

        proptest! {
            #[test]
            fn matches_exact_capacity_bounds(
                count in prop_oneof![0usize..=32, (MAX_PLACES - 8)..=(MAX_PLACES + 16)]
            ) {
                let expected = (1..MAX_PLACES).contains(&count).then_some(count + 1);
                prop_assert_eq!(sequence_place_count(count), expected);
            }
        }
    }

    mod sequence {
        use super::*;

        proptest! {
            #[test]
            fn preserves_step_order_and_place_transition_counts(
                len in prop_oneof![
                    Just(0usize),
                    1usize..=32,
                    Just(MAX_PLACES - 1),
                    MAX_PLACES..=(MAX_PLACES + 14)
                ]
            ) {
                let steps: Vec<usize> = (0..len).collect();
                let result = sequence(steps);
                if len == 0 {
                    prop_assert_eq!(result, Err(CombinatorError::EmptySteps));
                } else if len >= MAX_PLACES {
                    prop_assert_eq!(
                        result,
                        Err(CombinatorError::PlaceLimitExceeded {
                            required: len + 1,
                            max: MAX_PLACES,
                        })
                    );
                } else {
                    let counts = result.map(|wf| {
                        (wf.net().places().len(), wf.net().transitions().len(), wf.terminals().len())
                    });
                    prop_assert_eq!(counts, Ok((len + 1, len, 0)));
                }
            }
        }
    }

    mod fan_out_join_place_count {
        use super::*;

        proptest! {
            #[test]
            fn matches_exact_branch_bounds(count in 0usize..=90) {
                let expected = (1..=MAX_FAN_OUT_BRANCHES)
                    .contains(&count)
                    .then_some(2 * count + 2);
                prop_assert_eq!(fan_out_join_place_count(count), expected);
            }
        }
    }

    mod fan_out_join {
        use super::*;

        proptest! {
            #[test]
            fn preserves_branch_count_and_dependency_join_order(
                len in prop_oneof![
                    Just(0usize),
                    1usize..=MAX_FAN_OUT_BRANCHES,
                    (MAX_FAN_OUT_BRANCHES + 1)..=80usize
                ]
            ) {
                let branches: Vec<usize> = (1..=len).collect();
                let result = fan_out_join(0usize, branches, usize::MAX);
                if len == 0 {
                    prop_assert_eq!(result, Err(CombinatorError::EmptyBranches));
                } else if len > MAX_FAN_OUT_BRANCHES {
                    prop_assert_eq!(
                        result,
                        Err(CombinatorError::BranchLimitExceeded {
                            count: len,
                            max: MAX_FAN_OUT_BRANCHES,
                        })
                    );
                } else {
                    let summary = result.map(|wf| {
                        let join_tr = &wf.net().transitions()[len + 1];
                        let all_dep = join_tr.inputs().iter().all(|p| p.kind() == PortKind::Dependency);
                        let places_strictly_increasing = join_tr
                            .inputs()
                            .windows(2)
                            .all(|w| w[0].place() < w[1].place());
                        (
                            wf.net().places().len(),
                            wf.net().transitions().len(),
                            join_tr.inputs().len(),
                            all_dep,
                            places_strictly_increasing,
                        )
                    });
                    prop_assert_eq!(summary, Ok((2 * len + 2, len + 2, len, true, true)));
                }
            }
        }
    }

    mod guarded_branch_place_count {
        use super::*;

        proptest! {
            #[test]
            fn matches_exact_transition_limits(
                count in prop_oneof![0usize..=32, (MAX_TRANSITIONS - 8)..=(MAX_TRANSITIONS + 16)],
                mode_idx in 0usize..2,
            ) {
                let joiner_mode = JoinerMode::members()[mode_idx];
                let (expected_places, max) = match joiner_mode {
                    JoinerMode::DirectExit => (3, MAX_TRANSITIONS - 1),
                    JoinerMode::MergedJoiner => (4, MAX_TRANSITIONS - 2),
                };
                let expected = (1..=max).contains(&count).then_some(expected_places);
                prop_assert_eq!(guarded_branch_place_count(count, joiner_mode), expected);
            }
        }
    }

    mod guarded_branch {
        use super::*;

        proptest! {
            #[test]
            fn accepts_distinct_guards_and_rejects_empty_or_overflow(
                len in prop_oneof![
                    Just(0usize),
                    1usize..=20usize,
                    Just(MAX_TRANSITIONS - 3),
                    Just(MAX_TRANSITIONS - 2),
                    Just(MAX_TRANSITIONS - 1),
                    MAX_TRANSITIONS..=(MAX_TRANSITIONS + 4),
                ],
                has_joiner in any::<bool>(),
            ) {
                let branches: Vec<(GuardTag, usize)> = (1..=len)
                    .filter_map(|n| {
                        u16::try_from(((n - 1) % 1024) + 1)
                            .ok()
                            .and_then(|v| GuardTag::try_new(v).ok())
                    })
                    .enumerate()
                    .map(|(idx, tag)| (tag, idx))
                    .collect();
                let joiner = has_joiner.then_some(usize::MAX);
                let result = guarded_branch(0usize, branches, joiner);
                let max = if has_joiner { MAX_TRANSITIONS - 2 } else { MAX_TRANSITIONS - 1 };
                if len == 0 {
                    prop_assert_eq!(result, Err(CombinatorError::EmptyBranches));
                } else if len > max {
                    prop_assert_eq!(result, Err(CombinatorError::BranchLimitExceeded { count: len, max }));
                } else {
                    let expected_places = if has_joiner { 4 } else { 3 };
                    let expected_transitions = if has_joiner { len + 2 } else { len + 1 };
                    let summary =
                        result.map(|wf| (wf.net().places().len(), wf.net().transitions().len()));
                    prop_assert_eq!(summary, Ok((expected_places, expected_transitions)));
                }
            }

            #[test]
            fn rejects_duplicate_guard_tags_with_or_without_joiner(
                raw_tag in 1u16..=1024,
                has_joiner in any::<bool>(),
            ) {
                if let Ok(tag) = GuardTag::try_new(raw_tag) {
                    let joiner = has_joiner.then_some(usize::MAX);
                    let result = guarded_branch(0usize, alloc::vec![(tag, 1usize), (tag, 2usize)], joiner);
                    prop_assert_eq!(result, Err(CombinatorError::DuplicateGuard(tag)));
                }
            }
        }
    }

    mod composite_step {
        use super::*;

        proptest! {
            #[test]
            fn wraps_any_valid_sequence_without_losing_child(len in 1usize..=16usize) {
                let child = sequence((0..len).collect());
                let wrapped = child.and_then(|inner| {
                    let expected_body = TransitionBody::Composite(alloc::boxed::Box::new(inner.clone()));
                    composite_step(inner).map(|outer| {
                        (
                            outer.net().places().len(),
                            outer.net().transitions().len(),
                            outer.net().transitions()[0].body() == &expected_body,
                        )
                    })
                });
                prop_assert_eq!(wrapped, Ok((2, 1, true)));
            }
        }
    }

    mod with_terminal_branch {
        use super::*;

        proptest! {
            #[test]
            fn always_produces_valid_workflow_with_one_terminal(
                main_id in any::<u32>(),
                side_id in any::<u32>(),
            ) {
                let summary = with_terminal_branch(main_id, side_id).map(|wf| {
                    (
                        wf.net().places().len(),
                        wf.net().transitions().len(),
                        wf.terminals().len(),
                        wf.net().transitions()[0].body() == &TransitionBody::Atomic(main_id),
                        wf.net().transitions()[1].body() == &TransitionBody::Atomic(side_id),
                    )
                });
                prop_assert_eq!(summary, Ok((4, 2, 1, true, true)));
            }
        }
    }
}
