//! Safe immutable `Splice` rewriting a target `Transition`'s outgoing continuation.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::id::{GuardTag, PlaceId, TransitionId};
use crate::net::{MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS, PetriNet, Transition};
use crate::port::InputPort;
use crate::proofs::{
    allocate_fresh_place_ids, allocate_fresh_transition_ids, count_place_occurrences,
};
use crate::workflow::WorkflowNet;

/// Rejection returned when a `WorkflowNet::splice` operation would violate structural bounds or invariants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpliceError {
    /// Target `TransitionId` does not exist in the parent `WorkflowNet`.
    UnknownTargetTransition(TransitionId),
    /// Splicing would exceed `MAX_PLACES`.
    PlaceLimitExceeded {
        /// Resulting place count after splicing.
        total: usize,
        /// Maximum permitted place count.
        max: usize,
    },
    /// Splicing would exceed `MAX_TRANSITIONS`.
    TransitionLimitExceeded {
        /// Resulting transition count after splicing.
        total: usize,
        /// Maximum permitted transition count.
        max: usize,
    },
    /// Rewriting a child transition's outputs onto target outputs would exceed `MAX_OUTPUT_PLACES`.
    OutputPortLimitExceeded {
        /// Child `TransitionId` whose rewritten outputs exceeded the bound.
        transition: TransitionId,
        /// Resulting output count.
        count: usize,
        /// Maximum permitted output count.
        max: usize,
    },
    /// Wiring `child.exit` onto a parent `Terminal` would violate exact in-degree 1.
    TerminalInDegreeExceeded {
        /// Affected parent `Terminal` `PlaceId`.
        place: PlaceId,
        /// Resulting incoming arc count after splicing.
        in_degree: usize,
    },
}

impl fmt::Display for SpliceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTargetTransition(id) => {
                write!(f, "target transition {} is not declared in workflow net", id.as_inner())
            }
            Self::PlaceLimitExceeded { total, max } => {
                write!(f, "spliced place count {total} exceeds maximum {max}")
            }
            Self::TransitionLimitExceeded { total, max } => {
                write!(f, "spliced transition count {total} exceeds maximum {max}")
            }
            Self::OutputPortLimitExceeded { transition, count, max } => write!(
                f,
                "spliced child transition {} output count {count} exceeds maximum {max}",
                transition.as_inner()
            ),
            Self::TerminalInDegreeExceeded { place, in_degree } => write!(
                f,
                "spliced terminal place {} would have in-degree {in_degree} instead of 1",
                place.as_inner()
            ),
        }
    }
}

impl core::error::Error for SpliceError {}

/// Mapping from original child `PlaceId` values to fresh spliced `PlaceId` values.
pub type PlaceMap = BTreeMap<PlaceId, PlaceId>;

/// Mapping from original child `TransitionId` values to fresh spliced `TransitionId` values.
pub type TransitionMap = BTreeMap<TransitionId, TransitionId>;

/// Scope-wide identifier reservations and logical capacity usage supplied when
/// splicing a `WorkflowNet` alongside existing isolated continuations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpliceReservation<'a> {
    reserved_places: &'a [PlaceId],
    reserved_transitions: &'a [TransitionId],
    extra_logical_places: usize,
    extra_transitions: usize,
    extra_terminal_targets: &'a [PlaceId],
}

impl<'a> SpliceReservation<'a> {
    /// Construct an empty reservation with zero reserved IDs or extra capacity usage.
    #[inline]
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            reserved_places: &[],
            reserved_transitions: &[],
            extra_logical_places: 0,
            extra_transitions: 0,
            extra_terminal_targets: &[],
        }
    }

    /// Reserve additional `PlaceId`s that fresh allocation must avoid.
    #[inline]
    #[must_use]
    pub const fn with_reserved_places(mut self, places: &'a [PlaceId]) -> Self {
        self.reserved_places = places;
        self
    }

    /// Reserve additional `TransitionId`s that fresh allocation must avoid.
    #[inline]
    #[must_use]
    pub const fn with_reserved_transitions(mut self, transitions: &'a [TransitionId]) -> Self {
        self.reserved_transitions = transitions;
        self
    }

    /// Account for additional logical places toward `MAX_PLACES`.
    #[inline]
    #[must_use]
    pub const fn with_extra_logical_places(mut self, count: usize) -> Self {
        self.extra_logical_places = count;
        self
    }

    /// Account for additional transitions toward `MAX_TRANSITIONS`.
    #[inline]
    #[must_use]
    pub const fn with_extra_transitions(mut self, count: usize) -> Self {
        self.extra_transitions = count;
        self
    }

    /// Supply ancestor `Terminal` targets reached through the workflow `exit`.
    #[inline]
    #[must_use]
    pub const fn with_extra_terminal_targets(mut self, targets: &'a [PlaceId]) -> Self {
        self.extra_terminal_targets = targets;
        self
    }

    /// Return reserved `PlaceId`s excluded from fresh allocation.
    #[inline]
    #[must_use]
    pub const fn reserved_places(&self) -> &'a [PlaceId] {
        self.reserved_places
    }

    /// Return reserved `TransitionId`s excluded from fresh allocation.
    #[inline]
    #[must_use]
    pub const fn reserved_transitions(&self) -> &'a [TransitionId] {
        self.reserved_transitions
    }

    /// Return additional logical places counted toward `MAX_PLACES`.
    #[inline]
    #[must_use]
    pub const fn extra_logical_places(&self) -> usize {
        self.extra_logical_places
    }

    /// Return additional transitions counted toward `MAX_TRANSITIONS`.
    #[inline]
    #[must_use]
    pub const fn extra_transitions(&self) -> usize {
        self.extra_transitions
    }

    /// Return ancestor `Terminal` targets reached through the workflow `exit`.
    #[inline]
    #[must_use]
    pub const fn extra_terminal_targets(&self) -> &'a [PlaceId] {
        self.extra_terminal_targets
    }
}

/// Output of `WorkflowNet::splice` containing the new `WorkflowNet` and fresh identifier maps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplicedWorkflowNet<A, G = GuardTag> {
    workflow: WorkflowNet<A, G>,
    spliced_entry: PlaceId,
    place_map: PlaceMap,
    transition_map: TransitionMap,
}

impl<A, G> SplicedWorkflowNet<A, G> {
    /// Return the resulting validated `WorkflowNet`.
    #[must_use]
    pub const fn workflow(&self) -> &WorkflowNet<A, G> {
        &self.workflow
    }

    /// Consume this splice result and return the resulting `WorkflowNet`.
    #[must_use]
    pub fn into_workflow(self) -> WorkflowNet<A, G> {
        self.workflow
    }

    /// Return the fresh `PlaceId` assigned to the child `WorkflowNet`'s `entry` place.
    #[must_use]
    pub const fn spliced_entry(&self) -> PlaceId {
        self.spliced_entry
    }

    /// Return the mapping from each non-exit child `PlaceId` to its fresh `PlaceId`.
    #[must_use]
    pub const fn place_map(&self) -> &PlaceMap {
        &self.place_map
    }

    /// Return the mapping from each child `TransitionId` to its fresh `TransitionId`.
    #[must_use]
    pub const fn transition_map(&self) -> &TransitionMap {
        &self.transition_map
    }

    /// Consume this splice result and return `(workflow, spliced_entry, place_map, transition_map)`.
    #[must_use]
    pub fn into_parts(self) -> (WorkflowNet<A, G>, PlaceId, PlaceMap, TransitionMap) {
        (self.workflow, self.spliced_entry, self.place_map, self.transition_map)
    }
}

fn collect_existing_place_raws<A, G>(
    parent: &WorkflowNet<A, G>,
    reservation: &SpliceReservation<'_>,
) -> Vec<u16> {
    let mut set = BTreeSet::new();
    for place in parent.net().places() {
        let _ = set.insert(*place.as_inner());
    }
    for place in reservation.reserved_places() {
        let _ = set.insert(*place.as_inner());
    }
    set.into_iter().collect()
}

fn collect_existing_transition_raws<A, G>(
    parent: &WorkflowNet<A, G>,
    reservation: &SpliceReservation<'_>,
) -> Vec<u16> {
    let mut set = BTreeSet::new();
    for tr in parent.net().transitions() {
        let _ = set.insert(*tr.id().as_inner());
    }
    for tr_id in reservation.reserved_transitions() {
        let _ = set.insert(*tr_id.as_inner());
    }
    set.into_iter().collect()
}

fn validate_splice_preconditions<'a, A, G>(
    parent: &'a WorkflowNet<A, G>,
    target: TransitionId,
    child: &WorkflowNet<A, G>,
    reservation: &SpliceReservation<'_>,
) -> Result<(&'a [PlaceId], Vec<PlaceId>), SpliceError> {
    let Some(target_tr) = parent.net().transition(target) else {
        return Err(SpliceError::UnknownTargetTransition(target));
    };

    let child_non_exit_places: Vec<PlaceId> =
        child.net().places().iter().copied().filter(|&p| p != child.exit()).collect();
    let total_places = parent
        .net()
        .places()
        .len()
        .saturating_add(reservation.extra_logical_places())
        .saturating_add(child_non_exit_places.len());
    if total_places > MAX_PLACES {
        return Err(SpliceError::PlaceLimitExceeded { total: total_places, max: MAX_PLACES });
    }

    let total_transitions = parent
        .net()
        .transitions()
        .len()
        .saturating_add(reservation.extra_transitions())
        .saturating_add(child.net().transitions().len());
    if total_transitions > MAX_TRANSITIONS {
        return Err(SpliceError::TransitionLimitExceeded {
            total: total_transitions,
            max: MAX_TRANSITIONS,
        });
    }

    let target_outputs = target_tr.outputs();
    let child_outputs_raw: Vec<u16> = child
        .net()
        .transitions()
        .iter()
        .flat_map(|tr| tr.outputs().iter().map(|p| *p.as_inner()))
        .collect();
    let child_exit_in_degree =
        count_place_occurrences(&child_outputs_raw, *child.exit().as_inner());

    for &out_place in target_outputs {
        if parent.is_terminal(out_place) && child_exit_in_degree != 1 {
            return Err(SpliceError::TerminalInDegreeExceeded {
                place: out_place,
                in_degree: child_exit_in_degree,
            });
        }
    }
    if target_outputs.contains(&parent.exit())
        && child_exit_in_degree != 1
        && let Some(&ancestor_term) = reservation.extra_terminal_targets().first()
    {
        return Err(SpliceError::TerminalInDegreeExceeded {
            place: ancestor_term,
            in_degree: child_exit_in_degree,
        });
    }

    for child_tr in child.net().transitions() {
        let mut rewritten_len: usize = 0;
        for &out_place in child_tr.outputs() {
            if out_place == child.exit() {
                rewritten_len += target_outputs.len();
            } else {
                rewritten_len += 1;
            }
        }
        if rewritten_len > MAX_OUTPUT_PLACES {
            return Err(SpliceError::OutputPortLimitExceeded {
                transition: child_tr.id(),
                count: rewritten_len,
                max: MAX_OUTPUT_PLACES,
            });
        }
    }

    Ok((target_outputs, child_non_exit_places))
}

impl<A, G> WorkflowNet<A, G> {
    /// Immutably splice `child` into `target`'s outgoing continuation with fresh identifiers.
    ///
    /// Rewrites `target` to feed `child`'s remapped `entry` place, wires every child
    /// output arc targeting `child.exit()` onto `target`'s original output places,
    /// leaves all other existing transitions untouched, and preserves
    /// `ConflictsResolved` and `WorkflowNet` validity.
    ///
    /// # Errors
    ///
    /// Returns [`SpliceError`] when `target` is absent, combined place/transition
    /// or rewritten output counts exceed bounds, or a parent `Terminal` would
    /// receive an in-degree other than 1.
    pub fn splice(
        &self,
        target: TransitionId,
        child: &Self,
    ) -> Result<SplicedWorkflowNet<A, G>, SpliceError>
    where
        A: Clone,
        G: Clone,
    {
        self.splice_with_reservation(target, child, &SpliceReservation::empty())
    }

    /// Immutably splice `child` into `target`'s outgoing continuation while honoring
    /// scope-wide identifier reservations and logical capacity usage in `reservation`.
    ///
    /// # Errors
    ///
    /// Returns [`SpliceError`] when `target` is absent, combined place/transition
    /// or rewritten output counts exceed bounds, fresh identifier space is
    /// exhausted, or a `Terminal` would receive an in-degree other than 1.
    pub fn splice_with_reservation(
        &self,
        target: TransitionId,
        child: &Self,
        reservation: &SpliceReservation<'_>,
    ) -> Result<SplicedWorkflowNet<A, G>, SpliceError>
    where
        A: Clone,
        G: Clone,
    {
        self.splice_impl(target, child, true, reservation)
    }

    /// Immutably splice `child` as an isolated per-firing continuation for `target`.
    ///
    /// Allocates fresh non-colliding `PlaceId`s and `TransitionId`s for `child`,
    /// wires every child output arc targeting `child.exit()` onto `target`'s
    /// declared output places, and leaves `target` (and all other parent transitions)
    /// untouched so sibling firings of `target` never chain into `child`'s
    /// `spliced_entry`. Callers inject the expanding firing's forwarded token
    /// directly into [`SplicedWorkflowNet::spliced_entry`].
    ///
    /// # Errors
    ///
    /// Returns [`SpliceError`] when `target` is absent, combined place/transition
    /// or rewritten output counts exceed bounds, or wiring `child.exit()` onto a
    /// parent `Terminal` would violate `child_exit_in_degree == 1`.
    pub fn splice_isolated(
        &self,
        target: TransitionId,
        child: &Self,
    ) -> Result<SplicedWorkflowNet<A, G>, SpliceError>
    where
        A: Clone,
        G: Clone,
    {
        self.splice_impl(target, child, false, &SpliceReservation::empty())
    }

    fn splice_impl(
        &self,
        target: TransitionId,
        child: &Self,
        rewire_target: bool,
        reservation: &SpliceReservation<'_>,
    ) -> Result<SplicedWorkflowNet<A, G>, SpliceError>
    where
        A: Clone,
        G: Clone,
    {
        let (target_outputs, child_non_exit_places) =
            validate_splice_preconditions(self, target, child, reservation)?;
        let total_transitions = self.net().transitions().len() + child.net().transitions().len();

        let existing_places_raw = collect_existing_place_raws(self, reservation);
        let fresh_places =
            allocate_fresh_place_ids(&existing_places_raw, child_non_exit_places.len());
        if fresh_places.len() != child_non_exit_places.len() {
            return Err(SpliceError::PlaceLimitExceeded {
                total: existing_places_raw.len().saturating_add(child_non_exit_places.len()),
                max: MAX_PLACES,
            });
        }

        let existing_trans_raw = collect_existing_transition_raws(self, reservation);
        let fresh_trans_ids =
            allocate_fresh_transition_ids(&existing_trans_raw, child.net().transitions().len());
        if fresh_trans_ids.len() != child.net().transitions().len() {
            return Err(SpliceError::TransitionLimitExceeded {
                total: existing_trans_raw.len().saturating_add(child.net().transitions().len()),
                max: MAX_TRANSITIONS,
            });
        }

        let mut place_map = PlaceMap::new();
        for (&old_p, &new_p) in child_non_exit_places.iter().zip(fresh_places.iter()) {
            let _ = place_map.insert(old_p, new_p);
        }

        let mut transition_map = TransitionMap::new();
        for (child_tr, &new_t) in child.net().transitions().iter().zip(fresh_trans_ids.iter()) {
            let _ = transition_map.insert(child_tr.id(), new_t);
        }

        let spliced_entry = place_map[&child.entry()];

        let mut new_places = self.net().places().to_vec();
        new_places.extend(fresh_places);

        let mut new_transitions = Vec::with_capacity(total_transitions);
        for parent_tr in self.net().transitions() {
            if rewire_target && parent_tr.id() == target {
                new_transitions.push(Transition::from_spliced_parts(
                    parent_tr.id(),
                    parent_tr.inputs().to_vec(),
                    vec![spliced_entry],
                    parent_tr.body().clone(),
                ));
            } else {
                new_transitions.push(parent_tr.clone());
            }
        }

        for child_tr in child.net().transitions() {
            let mapped_id = transition_map[&child_tr.id()];
            let mapped_inputs: Vec<InputPort<G>> = child_tr
                .inputs()
                .iter()
                .map(|port| {
                    let mapped_place = place_map[&port.place()];
                    InputPort::new(mapped_place, port.kind(), port.guard().cloned())
                })
                .collect();
            let mut mapped_outputs = Vec::new();
            for &out_place in child_tr.outputs() {
                if out_place == child.exit() {
                    mapped_outputs.extend_from_slice(target_outputs);
                } else {
                    mapped_outputs.push(place_map[&out_place]);
                }
            }
            new_transitions.push(Transition::from_spliced_parts(
                mapped_id,
                mapped_inputs,
                mapped_outputs,
                child_tr.body().clone(),
            ));
        }

        let mut new_terminals = self.terminals().to_vec();
        for &child_term in child.terminals() {
            new_terminals.push(place_map[&child_term]);
        }

        let new_net = PetriNet::from_spliced_parts(new_places, new_transitions);
        let workflow = Self::from_spliced_parts(new_net, self.endpoints(), new_terminals);

        Ok(SplicedWorkflowNet { workflow, spliced_entry, place_map, transition_map })
    }
}
