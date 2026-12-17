//! Colored `Token` enablement and non-FIFO `Transition` firing.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::fmt;

use crate::id::{PlaceId, TransitionId};
use crate::marking::Marking;
use crate::net::{PetriNet, Transition};
use crate::token::GuardedToken;
use crate::workflow::WorkflowNet;

/// Rejection returned when a `Transition` cannot fire against a `Marking`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FireError {
    /// Target `TransitionId` is not declared in this `PetriNet`.
    UnknownTransition(TransitionId),
    /// Number of selected indices does not match the `Transition`'s input port count.
    InputArityMismatch {
        /// Declared input port count.
        expected: usize,
        /// Supplied index count.
        actual: usize,
    },
    /// Selected token index is out of bounds for its `Place`.
    TokenIndexOutOfBounds {
        /// Input `PlaceId`.
        place: PlaceId,
        /// Requested token index.
        index: usize,
        /// Number of tokens currently available at `place`.
        available: usize,
    },
    /// Two input ports selected the same token slot `(place, index)`.
    DuplicateTokenSelection {
        /// Shared `PlaceId`.
        place: PlaceId,
        /// Duplicate token index.
        index: usize,
    },
    /// Selected `Token` does not satisfy the input port's guard.
    GuardMismatch {
        /// Input `PlaceId`.
        place: PlaceId,
        /// Zero-based index of the input port whose guard failed.
        port_index: usize,
    },
}

impl fmt::Display for FireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTransition(id) => {
                write!(f, "transition {} is not declared in petri net", id.as_inner())
            }
            Self::InputArityMismatch { expected, actual } => {
                write!(f, "expected {expected} selected token indices, got {actual}")
            }
            Self::TokenIndexOutOfBounds { place, index, available } => write!(
                f,
                "token index {index} is out of bounds for place {} (available {available})",
                place.as_inner()
            ),
            Self::DuplicateTokenSelection { place, index } => {
                write!(f, "token index {index} at place {} was selected twice", place.as_inner())
            }
            Self::GuardMismatch { place, port_index } => write!(
                f,
                "token at place {} failed guard on input port {port_index}",
                place.as_inner()
            ),
        }
    }
}

impl core::error::Error for FireError {}

/// Result of firing one `Transition`: the post-firing `Marking` and consumed `Token`s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FireOutcome<T> {
    marking: Marking<T>,
    consumed: Vec<T>,
}

impl<T> FireOutcome<T> {
    /// Return the resulting `Marking` after consumption and emission.
    #[must_use]
    pub const fn marking(&self) -> &Marking<T> {
        &self.marking
    }

    /// Return the consumed `Token`s in declared input-port order.
    #[must_use]
    pub fn consumed(&self) -> &[T] {
        &self.consumed
    }

    /// Consume this outcome and return `(marking, consumed)`.
    #[must_use]
    pub fn into_parts(self) -> (Marking<T>, Vec<T>) {
        (self.marking, self.consumed)
    }
}

impl<A, G: Eq> PetriNet<A, G> {
    fn validate_fire_selection<T: GuardedToken<G>>(
        &self,
        marking: &Marking<T>,
        transition_id: TransitionId,
        selected_indices: &[usize],
    ) -> Result<&Transition<A, G>, FireError> {
        let Some(transition) = self.transition(transition_id) else {
            return Err(FireError::UnknownTransition(transition_id));
        };

        let inputs = transition.inputs();
        if selected_indices.len() != inputs.len() {
            return Err(FireError::InputArityMismatch {
                expected: inputs.len(),
                actual: selected_indices.len(),
            });
        }

        let mut seen = BTreeSet::new();
        for (port_index, (port, &token_index)) in
            inputs.iter().zip(selected_indices.iter()).enumerate()
        {
            let place = port.place();
            let tokens = marking.tokens_at(place);
            let Some(token) = tokens.get(token_index) else {
                return Err(FireError::TokenIndexOutOfBounds {
                    place,
                    index: token_index,
                    available: tokens.len(),
                });
            };
            if !seen.insert((place, token_index)) {
                return Err(FireError::DuplicateTokenSelection { place, index: token_index });
            }
            if let Some(guard) = port.guard()
                && token.guard_tag() != guard
            {
                return Err(FireError::GuardMismatch { place, port_index });
            }
        }

        Ok(transition)
    }

    /// Return `true` when `transition_id` can fire using the non-FIFO `selected_indices`.
    #[must_use]
    pub fn is_enabled<T: GuardedToken<G>>(
        &self,
        marking: &Marking<T>,
        transition_id: TransitionId,
        selected_indices: &[usize],
    ) -> bool {
        self.validate_fire_selection(marking, transition_id, selected_indices).is_ok()
    }

    /// Fire `transition_id`, consuming selected tokens non-FIFO and emitting `produced_token`.
    ///
    /// Consumed tokens are returned in declared input-port order. `produced_token`
    /// is inserted into every declared output `Place` in canonical ascending order.
    ///
    /// Two enabled transitions `A` and `B` commute with fixed saved `selected_indices`
    /// on canonical `Marking`s when neither reads a `Place` written or read by the
    /// other (`(inputs(A) U outputs(A)) ∩ inputs(B) = ∅` and
    /// `(inputs(B) U outputs(B)) ∩ inputs(A) = ∅`). When one writes into an input
    /// `Place` of the other, canonical insertion can shift saved indices; re-selecting
    /// the target tokens by value commutes for all input-disjoint transitions, and
    /// multiset token counts commute in both cases.
    ///
    /// # Errors
    ///
    /// Returns [`FireError`] when the transition is unknown, selection arity
    /// mismatches, an index is out of bounds, a token slot is selected twice,
    /// or an input-arc guard fails.
    pub fn fire<T: GuardedToken<G> + Clone + Ord>(
        &self,
        marking: &Marking<T>,
        transition_id: TransitionId,
        selected_indices: &[usize],
        produced_token: &T,
    ) -> Result<FireOutcome<T>, FireError> {
        let transition = self.validate_fire_selection(marking, transition_id, selected_indices)?;
        let inputs = transition.inputs();

        // Snapshot consumed tokens in declared input-port order before removal.
        let mut consumed = Vec::with_capacity(inputs.len());
        let mut removals: BTreeMap<PlaceId, Vec<usize>> = BTreeMap::new();
        for (port, &token_index) in inputs.iter().zip(selected_indices.iter()) {
            let place = port.place();
            consumed.push(marking.tokens_at(place)[token_index].clone());
            removals.entry(place).or_default().push(token_index);
        }

        let mut next = marking.clone();
        for (place, mut indices) in removals {
            indices.sort_unstable();
            for index in indices.into_iter().rev() {
                drop(next.remove_at(place, index));
            }
        }

        for &out_place in transition.outputs() {
            next.push(out_place, produced_token.clone());
        }

        Ok(FireOutcome { marking: next, consumed })
    }
}

impl<A, G: Eq> WorkflowNet<A, G> {
    /// Return `true` when `transition_id` can fire in this `WorkflowNet` with `selected_indices`.
    #[must_use]
    pub fn is_enabled<T: GuardedToken<G>>(
        &self,
        marking: &Marking<T>,
        transition_id: TransitionId,
        selected_indices: &[usize],
    ) -> bool {
        self.net().is_enabled(marking, transition_id, selected_indices)
    }

    /// Fire `transition_id` in this `WorkflowNet`, returning the new `Marking` and consumed tokens.
    ///
    /// Fixed-index commutation holds for transitions without input or cross-write/input
    /// overlap; value-selected firing commutes for all input-disjoint transitions.
    ///
    /// # Errors
    ///
    /// Returns [`FireError`] when firing preconditions are not met.
    pub fn fire<T: GuardedToken<G> + Clone + Ord>(
        &self,
        marking: &Marking<T>,
        transition_id: TransitionId,
        selected_indices: &[usize],
        produced_token: &T,
    ) -> Result<FireOutcome<T>, FireError> {
        self.net().fire(marking, transition_id, selected_indices, produced_token)
    }
}
