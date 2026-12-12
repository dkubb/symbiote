//! Pure `WorkflowNet` combinators with Verus-verified capacity bounds.

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use symbiote_petri::{
    InputPort, MAX_PLACES, MAX_TRANSITIONS, PetriNet, PetriNetError, PlaceId, Transition,
    TransitionError, TransitionId, WorkflowNet, WorkflowNetError,
};

const _: () = assert!(PETRI_MAX_PLACES == MAX_PLACES);
const _: () = assert!(PETRI_MAX_TRANSITIONS == MAX_TRANSITIONS);

verin::verus! {
    /// Local mirror of `symbiote_petri::MAX_PLACES` verified against it at compile time.
    pub const PETRI_MAX_PLACES: usize = 256;

    /// Local mirror of `symbiote_petri::MAX_TRANSITIONS` verified against it at compile time.
    pub const PETRI_MAX_TRANSITIONS: usize = 256;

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
}

/// Rejection returned when a pure `WorkflowNet` combinator receives invalid input or exceeds bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CombinatorError {
    /// `sequence` received an empty action list.
    EmptySteps,
    /// Combinator requires more than `MAX_PLACES` places.
    PlaceLimitExceeded {
        /// Required `Place` count.
        required: usize,
        /// Maximum permitted `Place` count.
        max: usize,
    },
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
            Self::PlaceLimitExceeded { required, max } => {
                write!(f, "combinator requires {required} places, exceeding maximum {max}")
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

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use alloc::vec;
    use alloc::vec::Vec;

    use symbiote_petri::{
        ColoredToken, GuardTag, MAX_PLACES, PetriNetError, PlaceId, PortKind, TransitionBody,
        TransitionError, TransitionId, WorkflowNetError,
    };

    use super::{CombinatorError, sequence, sequence_place_count};

    mod combinator_error {
        use super::*;

        #[test]
        fn formats_every_variant_clearly() {
            let p1 = PlaceId::const_new::<1>();
            assert!(CombinatorError::EmptySteps.to_string().contains("at least one"));
            assert!(
                CombinatorError::PlaceLimitExceeded { required: 257, max: MAX_PLACES }
                    .to_string()
                    .contains("257")
            );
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
}

#[cfg(test)]
mod proptests {
    use alloc::vec::Vec;

    use proptest::prelude::*;
    use symbiote_petri::MAX_PLACES;

    use super::{CombinatorError, sequence, sequence_place_count};

    mod sequence_place_count {
        use super::*;

        proptest! {
            #[test]
            fn matches_exact_capacity_bounds(count in 0usize..=300) {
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
                len in prop_oneof![Just(0usize), 1usize..MAX_PLACES, MAX_PLACES..=270usize]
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
}
