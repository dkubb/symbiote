//! Safe immutable `Splice` rewriting a target `Transition`'s outgoing continuation.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::id::{ExitOutputFanout, GuardTag, PlaceId, TransitionId, WorkflowEndpoints};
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
    /// Explicit target output slice for an isolated splice was empty.
    EmptyTargetOutputs,
    /// Explicit target output `PlaceId` is not declared in the parent `WorkflowNet`.
    UnknownTargetOutputPlace(PlaceId),
    /// Explicit target output targets the parent `WorkflowNet`'s unwritten `entry` place.
    TargetOutputTargetsEntry(PlaceId),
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
            Self::EmptyTargetOutputs => {
                f.write_str("isolated splice target outputs must declare at least one place")
            }
            Self::UnknownTargetOutputPlace(place) => write!(
                f,
                "isolated splice target output place {} is not declared in workflow net",
                place.as_inner()
            ),
            Self::TargetOutputTargetsEntry(place) => write!(
                f,
                "isolated splice target output place {} cannot target workflow entry",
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpliceReservation<'a> {
    reserved_places: &'a [PlaceId],
    reserved_transitions: &'a [TransitionId],
    extra_logical_places: usize,
    extra_transitions: usize,
    extra_terminal_targets: &'a [PlaceId],
    exit_output_fanout: ExitOutputFanout,
}

impl Default for SpliceReservation<'_> {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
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
            exit_output_fanout: ExitOutputFanout::ONE,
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

    /// Supply the bounded positive transitive output fan-out represented by one write to the workflow `exit`.
    #[inline]
    #[must_use]
    pub const fn with_exit_output_fanout(mut self, fanout: ExitOutputFanout) -> Self {
        self.exit_output_fanout = fanout;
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

    /// Return the bounded positive transitive output fan-out represented by one write to the workflow `exit`.
    #[inline]
    #[must_use]
    pub const fn exit_output_fanout(&self) -> ExitOutputFanout {
        self.exit_output_fanout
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

/// Output of `WorkflowNet::splice_isolated` containing an independently valid
/// continuation `WorkflowNet`, target continuation output places, and fresh
/// identifier maps.
///
/// The parent `WorkflowNet` remains unmodified so sibling firings of `target`
/// never cross-contaminate continuations, and both the parent `WorkflowNet`
/// and [`Self::workflow`] independently satisfy all [`WorkflowNet::try_new`]
/// invariants and `serde` round-trip guarantees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsolatedSplice<A, G = GuardTag> {
    workflow: WorkflowNet<A, G>,
    target_outputs: Vec<PlaceId>,
    place_map: PlaceMap,
    transition_map: TransitionMap,
}

impl<A, G> IsolatedSplice<A, G> {
    /// Return the independently validated remapped child continuation `WorkflowNet`.
    #[must_use]
    pub const fn workflow(&self) -> &WorkflowNet<A, G> {
        &self.workflow
    }

    /// Consume this isolated splice result and return the continuation `WorkflowNet`.
    #[must_use]
    pub fn into_workflow(self) -> WorkflowNet<A, G> {
        self.workflow
    }

    /// Return the fresh `PlaceId` assigned to the continuation `WorkflowNet`'s `entry` place.
    #[must_use]
    pub const fn spliced_entry(&self) -> PlaceId {
        self.workflow.entry()
    }

    /// Return the fresh `PlaceId` assigned to the continuation `WorkflowNet`'s `exit` place.
    #[must_use]
    pub const fn spliced_exit(&self) -> PlaceId {
        self.workflow.exit()
    }

    /// Return the target `Transition`'s declared output places fed by the continuation `exit`.
    #[must_use]
    pub fn target_outputs(&self) -> &[PlaceId] {
        &self.target_outputs
    }

    /// Return the mapping from every child `PlaceId` (including `entry` and `exit`) to its fresh `PlaceId`.
    #[must_use]
    pub const fn place_map(&self) -> &PlaceMap {
        &self.place_map
    }

    /// Return the mapping from every child `TransitionId` to its fresh `TransitionId`.
    #[must_use]
    pub const fn transition_map(&self) -> &TransitionMap {
        &self.transition_map
    }

    /// Consume this isolated splice result and return `(workflow, target_outputs, place_map, transition_map)`.
    #[must_use]
    pub fn into_parts(self) -> (WorkflowNet<A, G>, Vec<PlaceId>, PlaceMap, TransitionMap) {
        (self.workflow, self.target_outputs, self.place_map, self.transition_map)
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

fn validate_splice_bounds_and_terminals<A, G>(
    parent: &WorkflowNet<A, G>,
    child: &WorkflowNet<A, G>,
    target_outputs: &[PlaceId],
    reservation: &SpliceReservation<'_>,
) -> Result<Vec<PlaceId>, SpliceError> {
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

    let child_outputs_raw: Vec<u16> = child
        .net()
        .transitions()
        .iter()
        .flat_map(|tr| tr.outputs().iter().map(|p| *p.as_inner()))
        .collect();
    let child_exit_in_degree =
        count_place_occurrences(&child_outputs_raw, *child.exit().as_inner());

    let mut terminal_target_counts: BTreeMap<PlaceId, usize> = BTreeMap::new();
    for &out_place in target_outputs {
        if parent.is_terminal(out_place) {
            let count = terminal_target_counts.entry(out_place).or_insert(0);
            *count = count.saturating_add(1);
        }
    }
    for (term_place, occurrences) in terminal_target_counts {
        let effective_in_degree = occurrences.saturating_mul(child_exit_in_degree);
        if effective_in_degree != 1 {
            return Err(SpliceError::TerminalInDegreeExceeded {
                place: term_place,
                in_degree: effective_in_degree,
            });
        }
    }
    let exit_refs = target_outputs.iter().filter(|&&out_place| out_place == parent.exit()).count();
    let effective_ancestor_in_degree = exit_refs.saturating_mul(child_exit_in_degree);
    if exit_refs > 0
        && effective_ancestor_in_degree != 1
        && let Some(&ancestor_term) = reservation.extra_terminal_targets().first()
    {
        return Err(SpliceError::TerminalInDegreeExceeded {
            place: ancestor_term,
            in_degree: effective_ancestor_in_degree,
        });
    }

    let effective_target_outputs_len = target_outputs.iter().fold(0usize, |acc, &out_place| {
        let weight = if out_place == parent.exit() {
            reservation.exit_output_fanout().as_usize()
        } else {
            1
        };
        acc.saturating_add(weight)
    });
    for child_tr in child.net().transitions() {
        let mut rewritten_len: usize = 0;
        for &out_place in child_tr.outputs() {
            let weight = if out_place == child.exit() { effective_target_outputs_len } else { 1 };
            rewritten_len = rewritten_len.saturating_add(weight);
        }
        if rewritten_len > MAX_OUTPUT_PLACES {
            return Err(SpliceError::OutputPortLimitExceeded {
                transition: child_tr.id(),
                count: rewritten_len,
                max: MAX_OUTPUT_PLACES,
            });
        }
    }

    Ok(child_non_exit_places)
}

fn validate_explicit_target_outputs<A, G>(
    parent: &WorkflowNet<A, G>,
    target_outputs: &[PlaceId],
) -> Result<(), SpliceError> {
    if target_outputs.is_empty() {
        return Err(SpliceError::EmptyTargetOutputs);
    }
    for &out_place in target_outputs {
        if !parent.net().has_place(out_place) {
            return Err(SpliceError::UnknownTargetOutputPlace(out_place));
        }
        if out_place == parent.entry() {
            return Err(SpliceError::TargetOutputTargetsEntry(out_place));
        }
    }
    Ok(())
}

fn rewrite_child_outputs(
    child_outputs: &[PlaceId],
    child_exit: PlaceId,
    target_outputs: &[PlaceId],
    place_map: &PlaceMap,
    child_tr_id: TransitionId,
) -> Result<Vec<PlaceId>, SpliceError> {
    let mut mapped_outputs = Vec::new();
    for &out_place in child_outputs {
        if out_place == child_exit {
            mapped_outputs.extend_from_slice(target_outputs);
        } else {
            mapped_outputs.push(place_map[&out_place]);
        }
    }
    if mapped_outputs.len() > MAX_OUTPUT_PLACES {
        return Err(SpliceError::OutputPortLimitExceeded {
            transition: child_tr_id,
            count: mapped_outputs.len(),
            max: MAX_OUTPUT_PLACES,
        });
    }
    Ok(mapped_outputs)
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
    let target_outputs = target_tr.outputs();
    let child_non_exit_places =
        validate_splice_bounds_and_terminals(parent, child, target_outputs, reservation)?;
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
            if parent_tr.id() == target {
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
            let mapped_outputs = rewrite_child_outputs(
                child_tr.outputs(),
                child.exit(),
                target_outputs,
                &place_map,
                child_tr.id(),
            )?;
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

    /// Immutably prepare an isolated per-firing continuation for `target`.
    ///
    /// Allocates fresh non-colliding `PlaceId`s and `TransitionId`s for every
    /// `Place` and `Transition` in `child`, validates capacity bounds and
    /// `Terminal` in-degree against `target`'s declared outputs, and returns an
    /// independently validated continuation `WorkflowNet` inside
    /// [`IsolatedSplice`] while leaving `self` unchanged. Both `self` and
    /// [`IsolatedSplice::workflow`] satisfy all [`WorkflowNet::try_new`]
    /// invariants and `serde` round-trip guarantees.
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
    ) -> Result<IsolatedSplice<A, G>, SpliceError>
    where
        A: Clone,
        G: Clone,
    {
        let Some(target_tr) = self.net().transition(target) else {
            return Err(SpliceError::UnknownTargetTransition(target));
        };
        self.splice_isolated_with_reservation(
            target,
            child,
            target_tr.outputs(),
            &SpliceReservation::empty(),
        )
    }

    /// Immutably prepare an isolated per-firing continuation for `target` with
    /// explicit `target_outputs` and scope-wide `reservation`.
    ///
    /// Useful when `target` in `self` was already structurally spliced once and
    /// subsequent sibling firings must continue targeting `target`'s original
    /// declared outputs without colliding with identifiers used by `self` or
    /// other active continuations.
    ///
    /// # Errors
    ///
    /// Returns [`SpliceError`] when `target` is absent, `target_outputs` is
    /// empty, names an undeclared place, targets `self.entry()`, combined
    /// place/transition or rewritten output counts exceed bounds, fresh
    /// identifier space is exhausted, or a `Terminal` target would violate
    /// exact in-degree 1 (`occurrences * child_exit_in_degree == 1`).
    pub fn splice_isolated_with_reservation(
        &self,
        target: TransitionId,
        child: &Self,
        target_outputs: &[PlaceId],
        reservation: &SpliceReservation<'_>,
    ) -> Result<IsolatedSplice<A, G>, SpliceError>
    where
        A: Clone,
        G: Clone,
    {
        if self.net().transition(target).is_none() {
            return Err(SpliceError::UnknownTargetTransition(target));
        }
        validate_explicit_target_outputs(self, target_outputs)?;
        let _child_non_exit_places =
            validate_splice_bounds_and_terminals(self, child, target_outputs, reservation)?;

        let child_places = child.net().places();
        let existing_places_raw = collect_existing_place_raws(self, reservation);
        let fresh_places = allocate_fresh_place_ids(&existing_places_raw, child_places.len());
        if fresh_places.len() != child_places.len() {
            return Err(SpliceError::PlaceLimitExceeded {
                total: existing_places_raw.len().saturating_add(child_places.len()),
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
        for (&old_p, &new_p) in child_places.iter().zip(fresh_places.iter()) {
            let _ = place_map.insert(old_p, new_p);
        }

        let mut transition_map = TransitionMap::new();
        for (child_tr, &new_t) in child.net().transitions().iter().zip(fresh_trans_ids.iter()) {
            let _ = transition_map.insert(child_tr.id(), new_t);
        }

        let mut remapped_transitions = Vec::with_capacity(child.net().transitions().len());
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
            let mapped_outputs: Vec<PlaceId> =
                child_tr.outputs().iter().map(|out_place| place_map[out_place]).collect();
            remapped_transitions.push(Transition::from_spliced_parts(
                mapped_id,
                mapped_inputs,
                mapped_outputs,
                child_tr.body().clone(),
            ));
        }

        let remapped_entry = place_map[&child.entry()];
        let remapped_exit = place_map[&child.exit()];
        let Ok(endpoints) = WorkflowEndpoints::try_new(remapped_entry, remapped_exit) else {
            return Err(SpliceError::PlaceLimitExceeded {
                total: existing_places_raw.len().saturating_add(child_places.len()),
                max: MAX_PLACES,
            });
        };
        let remapped_terminals: Vec<PlaceId> =
            child.terminals().iter().map(|term| place_map[term]).collect();

        let remapped_net = PetriNet::from_spliced_parts(fresh_places, remapped_transitions);
        let workflow = Self::from_spliced_parts(remapped_net, endpoints, remapped_terminals);

        Ok(IsolatedSplice {
            workflow,
            target_outputs: target_outputs.to_vec(),
            place_map,
            transition_map,
        })
    }
}

#[cfg(test)]
mod tests {
    use alloc::collections::{BTreeMap, BTreeSet};
    use alloc::string::ToString;
    use alloc::vec;
    use alloc::vec::Vec;

    use super::{PlaceMap, SpliceError, SpliceReservation, rewrite_child_outputs};
    use crate::id::{ExitOutputFanout, GuardTag, PlaceId, TransitionId};
    use crate::net::{MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS, PetriNet, Transition};
    use crate::port::InputPort;
    use crate::workflow::WorkflowNet;

    pub(super) fn p(raw: u16) -> Option<PlaceId> {
        PlaceId::try_new(raw).ok()
    }

    pub(super) fn t(raw: u16) -> Option<TransitionId> {
        TransitionId::try_new(raw).ok()
    }

    pub(super) fn g(raw: u16) -> Option<GuardTag> {
        GuardTag::try_new(raw).ok()
    }

    pub(super) fn simple_wf(
        p_in: u16,
        p_out: u16,
        tr_id: u16,
        action: u8,
    ) -> Option<WorkflowNet<u8, GuardTag>> {
        let p1 = p(p_in)?;
        let p2 = p(p_out)?;
        let tr = Transition::try_atomic(
            t(tr_id)?,
            vec![InputPort::dependency(p1, None)],
            vec![p2],
            action,
        )
        .ok()?;
        let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
        WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
    }

    pub(super) fn terminal_parent_wf() -> Option<WorkflowNet<u8, GuardTag>> {
        let p1 = p(1)?;
        let p2 = p(2)?;
        let p3 = p(3)?;
        let net = PetriNet::try_new(
            vec![p1, p2, p3],
            vec![
                Transition::try_atomic(
                    t(1)?,
                    vec![InputPort::dependency(p1, Some(g(1)?))],
                    vec![p2],
                    1,
                )
                .ok()?,
                Transition::try_atomic(
                    t(2)?,
                    vec![InputPort::dependency(p1, Some(g(2)?))],
                    vec![p3],
                    2,
                )
                .ok()?,
            ],
        )
        .ok()?;
        WorkflowNet::try_new(net, p1, p2, vec![p3]).ok()
    }

    pub(super) fn two_writer_child_wf() -> Option<WorkflowNet<u8, GuardTag>> {
        let p1 = p(1)?;
        let p2 = p(2)?;
        let net = PetriNet::try_new(
            vec![p1, p2],
            vec![
                Transition::try_atomic(
                    t(1)?,
                    vec![InputPort::dependency(p1, Some(g(1)?))],
                    vec![p2],
                    10,
                )
                .ok()?,
                Transition::try_atomic(
                    t(2)?,
                    vec![InputPort::dependency(p1, Some(g(2)?))],
                    vec![p2],
                    11,
                )
                .ok()?,
            ],
        )
        .ok()?;
        WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
    }

    pub(super) fn child_with_mid_and_terminal() -> Option<WorkflowNet<u8, GuardTag>> {
        let p1 = p(1)?;
        let p2 = p(2)?;
        let p3 = p(3)?;
        let p4 = p(4)?;
        let net = PetriNet::try_new(
            vec![p1, p2, p3, p4],
            vec![
                Transition::try_atomic(
                    t(1)?,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p4],
                    10,
                )
                .ok()?,
                Transition::try_atomic(t(2)?, vec![InputPort::dependency(p2, None)], vec![p3], 11)
                    .ok()?,
            ],
        )
        .ok()?;
        WorkflowNet::try_new(net, p1, p3, vec![p4]).ok()
    }

    pub(super) fn multi_exit_child_wf(exit_reps: usize) -> Option<WorkflowNet<u8, GuardTag>> {
        let p1 = p(1)?;
        let p2 = p(2)?;
        let tr = Transition::try_atomic(
            t(1)?,
            vec![InputPort::dependency(p1, None)],
            vec![p2; exit_reps],
            2u8,
        )
        .ok()?;
        let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
        WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
    }

    pub(super) fn multi_mid_target_parent_wf(
        target_reps: usize,
    ) -> Option<WorkflowNet<u8, GuardTag>> {
        let p1 = p(1)?;
        let p2 = p(2)?;
        let p3 = p(3)?;
        let tr1 = Transition::try_atomic(
            t(1)?,
            vec![InputPort::dependency(p1, None)],
            vec![p2; target_reps],
            1u8,
        )
        .ok()?;
        let tr2 =
            Transition::try_atomic(t(2)?, vec![InputPort::dependency(p2, None)], vec![p3], 2u8)
                .ok()?;
        let net = PetriNet::try_new(vec![p1, p2, p3], vec![tr1, tr2]).ok()?;
        WorkflowNet::try_new(net, p1, p3, Vec::new()).ok()
    }

    mod splice_error {
        use super::*;

        mod fmt {
            use super::*;

            mod display {
                use super::*;

                mod fmt {
                    use super::*;

                    #[test]
                    fn formats_every_variant_with_diagnostic_details() {
                        let cases = [
                            (
                                SpliceError::UnknownTargetTransition(TransitionId::const_new::<7>()),
                                "7",
                            ),
                            (
                                SpliceError::PlaceLimitExceeded {
                                    total: MAX_PLACES + 1,
                                    max: MAX_PLACES,
                                },
                                "1025",
                            ),
                            (
                                SpliceError::TransitionLimitExceeded {
                                    total: MAX_TRANSITIONS + 2,
                                    max: MAX_TRANSITIONS,
                                },
                                "1026",
                            ),
                            (
                                SpliceError::OutputPortLimitExceeded {
                                    transition: TransitionId::const_new::<3>(),
                                    count: 66,
                                    max: 64,
                                },
                                "66",
                            ),
                            (
                                SpliceError::TerminalInDegreeExceeded {
                                    place: PlaceId::const_new::<5>(),
                                    in_degree: 2,
                                },
                                "in-degree 2",
                            ),
                            (SpliceError::EmptyTargetOutputs, "at least one place"),
                            (SpliceError::UnknownTargetOutputPlace(PlaceId::const_new::<9>()), "9"),
                            (
                                SpliceError::TargetOutputTargetsEntry(PlaceId::const_new::<1>()),
                                "entry",
                            ),
                        ];
                        for (err, needle) in cases {
                            let rendered = err.to_string();
                            assert!(rendered.contains(needle));
                        }
                    }
                }
            }
        }
    }

    mod splice_reservation {
        use super::*;

        mod default {
            use super::*;

            #[test]
            fn equals_empty_reservation() {
                assert_eq!(SpliceReservation::default(), SpliceReservation::empty());
            }
        }

        mod empty {
            use super::*;

            #[test]
            fn initializes_zero_reservations_and_unit_fanout() {
                let res = SpliceReservation::empty();
                assert_eq!(res.reserved_places(), &[]);
                assert_eq!(res.reserved_transitions(), &[]);
                assert_eq!(res.extra_logical_places(), 0);
                assert_eq!(res.extra_transitions(), 0);
                assert_eq!(res.extra_terminal_targets(), &[]);
                assert_eq!(res.exit_output_fanout(), ExitOutputFanout::ONE);
            }
        }

        mod with_reserved_places {
            use super::*;

            #[test]
            fn records_reserved_place_slice() {
                let places = [PlaceId::const_new::<3>(), PlaceId::const_new::<4>()];
                let res = SpliceReservation::empty().with_reserved_places(&places);
                assert_eq!(res.reserved_places(), &places);
            }
        }

        mod with_reserved_transitions {
            use super::*;

            #[test]
            fn records_reserved_transition_slice() {
                let trs = [TransitionId::const_new::<2>(), TransitionId::const_new::<5>()];
                let res = SpliceReservation::empty().with_reserved_transitions(&trs);
                assert_eq!(res.reserved_transitions(), &trs);
            }
        }

        mod with_extra_logical_places {
            use super::*;

            #[test]
            fn records_extra_logical_place_count() {
                let res = SpliceReservation::empty().with_extra_logical_places(17);
                assert_eq!(res.extra_logical_places(), 17);
            }
        }

        mod with_extra_transitions {
            use super::*;

            #[test]
            fn records_extra_transition_count() {
                let res = SpliceReservation::empty().with_extra_transitions(9);
                assert_eq!(res.extra_transitions(), 9);
            }
        }

        mod with_extra_terminal_targets {
            use super::*;

            #[test]
            fn records_ancestor_terminal_targets() {
                let terms = [PlaceId::const_new::<8>()];
                let res = SpliceReservation::empty().with_extra_terminal_targets(&terms);
                assert_eq!(res.extra_terminal_targets(), &terms);
            }
        }

        mod with_exit_output_fanout {
            use super::*;

            #[test]
            fn records_bounded_exit_output_fanout() {
                let fanout = ExitOutputFanout::const_new::<40>();
                let res = SpliceReservation::empty().with_exit_output_fanout(fanout);
                assert_eq!(res.exit_output_fanout(), fanout);
            }
        }

        mod reserved_places {
            use super::*;

            #[test]
            fn returns_configured_reserved_places() {
                let places = [PlaceId::const_new::<10>()];
                assert_eq!(
                    SpliceReservation::empty().with_reserved_places(&places).reserved_places(),
                    &places
                );
            }
        }

        mod reserved_transitions {
            use super::*;

            #[test]
            fn returns_configured_reserved_transitions() {
                let trs = [TransitionId::const_new::<11>()];
                assert_eq!(
                    SpliceReservation::empty()
                        .with_reserved_transitions(&trs)
                        .reserved_transitions(),
                    &trs
                );
            }
        }

        mod extra_logical_places {
            use super::*;

            #[test]
            fn returns_configured_extra_logical_places() {
                assert_eq!(
                    SpliceReservation::empty().with_extra_logical_places(5).extra_logical_places(),
                    5
                );
            }
        }

        mod extra_transitions {
            use super::*;

            #[test]
            fn returns_configured_extra_transitions() {
                assert_eq!(
                    SpliceReservation::empty().with_extra_transitions(6).extra_transitions(),
                    6
                );
            }
        }

        mod extra_terminal_targets {
            use super::*;

            #[test]
            fn returns_configured_extra_terminal_targets() {
                let terms = [PlaceId::const_new::<12>()];
                assert_eq!(
                    SpliceReservation::empty()
                        .with_extra_terminal_targets(&terms)
                        .extra_terminal_targets(),
                    &terms
                );
            }
        }

        mod exit_output_fanout {
            use super::*;

            #[test]
            fn returns_configured_exit_output_fanout() {
                let fanout = ExitOutputFanout::const_new::<15>();
                assert_eq!(
                    SpliceReservation::empty().with_exit_output_fanout(fanout).exit_output_fanout(),
                    fanout
                );
            }
        }
    }

    mod spliced_workflow_net {
        use super::*;

        fn sample_spliced() -> Option<super::super::SplicedWorkflowNet<u8, GuardTag>> {
            let parent = simple_wf(1, 2, 1, 1)?;
            let child = child_with_mid_and_terminal()?;
            parent.splice(TransitionId::const_new::<1>(), &child).ok()
        }

        mod workflow {
            use super::*;

            #[test]
            fn borrows_resulting_workflow_net() {
                let spliced = sample_spliced();
                assert_eq!(spliced.as_ref().map(|s| s.workflow().net().places().len()), Some(5));
            }
        }

        mod into_workflow {
            use super::*;

            #[test]
            fn consumes_result_and_returns_identical_workflow() {
                let checked = sample_spliced().map(|s| {
                    let expected = s.workflow().clone();
                    assert_eq!(s.into_workflow(), expected);
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod spliced_entry {
            use super::*;

            #[test]
            fn matches_mapped_child_entry_place() {
                let checked = sample_spliced().map(|s| {
                    assert_eq!(s.spliced_entry(), s.place_map()[&PlaceId::const_new::<1>()]);
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod place_map {
            use super::*;

            #[test]
            fn maps_every_non_exit_child_place_to_fresh_place() {
                let checked = sample_spliced().map(|s| {
                    assert_eq!(s.place_map().len(), 3);
                    assert!(!s.place_map().contains_key(&PlaceId::const_new::<3>()));
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod transition_map {
            use super::*;

            #[test]
            fn maps_every_child_transition_to_fresh_transition() {
                let checked = sample_spliced().map(|s| {
                    assert_eq!(s.transition_map().len(), 2);
                    assert!(s.transition_map().contains_key(&TransitionId::const_new::<1>()));
                    assert!(s.transition_map().contains_key(&TransitionId::const_new::<2>()));
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod into_parts {
            use super::*;

            #[test]
            fn decomposes_into_matching_components() {
                let checked = sample_spliced().map(|s| {
                    let expected = (
                        s.workflow().clone(),
                        s.spliced_entry(),
                        s.place_map().clone(),
                        s.transition_map().clone(),
                    );
                    assert_eq!(s.into_parts(), expected);
                });
                assert_eq!(checked, Some(()));
            }
        }
    }

    mod isolated_splice {
        use super::*;

        fn sample_isolated() -> Option<super::super::IsolatedSplice<u8, GuardTag>> {
            let parent = simple_wf(1, 2, 1, 1)?;
            let child = child_with_mid_and_terminal()?;
            parent.splice_isolated(TransitionId::const_new::<1>(), &child).ok()
        }

        mod workflow {
            use super::*;

            #[test]
            fn borrows_remapped_continuation_workflow() {
                let iso = sample_isolated();
                assert_eq!(iso.as_ref().map(|s| s.workflow().net().places().len()), Some(4));
            }
        }

        mod into_workflow {
            use super::*;

            #[test]
            fn consumes_result_and_returns_identical_continuation() {
                let checked = sample_isolated().map(|s| {
                    let expected = s.workflow().clone();
                    assert_eq!(s.into_workflow(), expected);
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod spliced_entry {
            use super::*;

            #[test]
            fn equals_continuation_workflow_entry() {
                let checked = sample_isolated().map(|s| {
                    assert_eq!(s.spliced_entry(), s.workflow().entry());
                    assert_eq!(s.spliced_entry(), s.place_map()[&PlaceId::const_new::<1>()]);
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod spliced_exit {
            use super::*;

            #[test]
            fn equals_continuation_workflow_exit() {
                let checked = sample_isolated().map(|s| {
                    assert_eq!(s.spliced_exit(), s.workflow().exit());
                    assert_eq!(s.spliced_exit(), s.place_map()[&PlaceId::const_new::<3>()]);
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod target_outputs {
            use super::*;

            #[test]
            fn returns_declared_target_output_places() {
                let checked = sample_isolated().map(|s| {
                    assert_eq!(s.target_outputs(), &[PlaceId::const_new::<2>()]);
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod place_map {
            use super::*;

            #[test]
            fn maps_all_child_places_including_entry_and_exit() {
                let checked = sample_isolated().map(|s| {
                    assert_eq!(s.place_map().len(), 4);
                    assert!(s.place_map().contains_key(&PlaceId::const_new::<3>()));
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod transition_map {
            use super::*;

            #[test]
            fn maps_all_child_transitions() {
                let checked = sample_isolated().map(|s| {
                    assert_eq!(s.transition_map().len(), 2);
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod into_parts {
            use super::*;

            #[test]
            fn decomposes_into_matching_components() {
                let checked = sample_isolated().map(|s| {
                    let expected = (
                        s.workflow().clone(),
                        s.target_outputs().to_vec(),
                        s.place_map().clone(),
                        s.transition_map().clone(),
                    );
                    assert_eq!(s.into_parts(), expected);
                });
                assert_eq!(checked, Some(()));
            }
        }
    }

    mod workflow_net {
        use super::*;

        mod splice {
            use super::*;

            #[test]
            fn splices_valid_child_and_rejects_unknown_target_and_terminal_violation() {
                let checked = terminal_parent_wf()
                    .zip(child_with_mid_and_terminal())
                    .zip(two_writer_child_wf())
                    .map(|((parent, child), bad_child)| {
                        assert_eq!(
                            parent.splice(TransitionId::const_new::<99>(), &child),
                            Err(SpliceError::UnknownTargetTransition(
                                TransitionId::const_new::<99>()
                            ))
                        );
                        assert_eq!(
                            parent.splice(TransitionId::const_new::<2>(), &bad_child),
                            Err(SpliceError::TerminalInDegreeExceeded {
                                place: PlaceId::const_new::<3>(),
                                in_degree: 2,
                            })
                        );
                        let res = parent.splice(TransitionId::const_new::<2>(), &child);
                        assert!(res.is_ok());
                        if let Ok(spliced) = res {
                            assert_eq!(spliced.workflow().terminals().len(), 2);
                        }
                    });
                assert_eq!(checked, Some(()));
            }
        }

        mod splice_with_reservation {
            use super::*;

            #[test]
            fn rewrite_child_outputs_independently_rejects_physical_arity_overflow() {
                let c_exit = PlaceId::const_new::<2>();
                let p_exit = PlaceId::const_new::<2>();
                let child_outputs = vec![c_exit; 33];
                let target_outputs = [p_exit, p_exit];
                let place_map: PlaceMap = BTreeMap::new();
                assert_eq!(
                    rewrite_child_outputs(
                        &child_outputs,
                        c_exit,
                        &target_outputs,
                        &place_map,
                        TransitionId::const_new::<1>(),
                    ),
                    Err(SpliceError::OutputPortLimitExceeded {
                        transition: TransitionId::const_new::<1>(),
                        count: 66,
                        max: MAX_OUTPUT_PLACES,
                    })
                );
            }

            #[test]
            fn rejects_unknown_target_and_preserves_terminal_and_mid_outputs() {
                let checked = terminal_parent_wf()
                    .zip(two_writer_child_wf())
                    .zip(child_with_mid_and_terminal())
                    .map(|((term_parent, bad_child), mid_child)| {
                        assert_eq!(
                            term_parent.splice_with_reservation(
                                TransitionId::const_new::<99>(),
                                &mid_child,
                                &SpliceReservation::empty(),
                            ),
                            Err(SpliceError::UnknownTargetTransition(
                                TransitionId::const_new::<99>()
                            ))
                        );
                        assert_eq!(
                            term_parent.splice_with_reservation(
                                TransitionId::const_new::<2>(),
                                &bad_child,
                                &SpliceReservation::empty(),
                            ),
                            Err(SpliceError::TerminalInDegreeExceeded {
                                place: PlaceId::const_new::<3>(),
                                in_degree: 2,
                            })
                        );
                        let term_ok = term_parent.splice_with_reservation(
                            TransitionId::const_new::<2>(),
                            &mid_child,
                            &SpliceReservation::empty(),
                        );
                        assert!(term_ok.is_ok());
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn enforces_reserved_ids_budgets_ancestor_terminals_and_fanout() {
                let t1 = TransitionId::const_new::<1>();
                let checked = simple_wf(1, 2, 1, 1)
                    .zip(simple_wf(1, 2, 1, 2))
                    .zip(two_writer_child_wf())
                    .zip(multi_exit_child_wf(2))
                    .map(|(((parent, child), bad_child), double_child)| {
                        let res_p = [PlaceId::const_new::<3>()];
                        let res_t = [TransitionId::const_new::<2>()];
                        let res = SpliceReservation::empty()
                            .with_reserved_places(&res_p)
                            .with_reserved_transitions(&res_t);
                        let ok = parent.splice_with_reservation(t1, &child, &res);
                        assert!(ok.is_ok());
                        if let Ok(spliced) = ok {
                            assert_ne!(spliced.spliced_entry(), PlaceId::const_new::<3>());
                            assert_ne!(
                                spliced.transition_map()[&t1],
                                TransitionId::const_new::<2>()
                            );
                        }
                        let place_res =
                            SpliceReservation::empty().with_extra_logical_places(MAX_PLACES - 2);
                        assert_eq!(
                            parent.splice_with_reservation(t1, &child, &place_res),
                            Err(SpliceError::PlaceLimitExceeded {
                                total: MAX_PLACES + 1,
                                max: MAX_PLACES
                            })
                        );
                        let tr_res =
                            SpliceReservation::empty().with_extra_transitions(MAX_TRANSITIONS - 1);
                        assert_eq!(
                            parent.splice_with_reservation(t1, &child, &tr_res),
                            Err(SpliceError::TransitionLimitExceeded {
                                total: MAX_TRANSITIONS + 1,
                                max: MAX_TRANSITIONS,
                            })
                        );
                        let ancestor = [PlaceId::const_new::<77>()];
                        let anc_res =
                            SpliceReservation::empty().with_extra_terminal_targets(&ancestor);
                        assert_eq!(
                            parent.splice_with_reservation(t1, &bad_child, &anc_res),
                            Err(SpliceError::TerminalInDegreeExceeded {
                                place: PlaceId::const_new::<77>(),
                                in_degree: 2,
                            })
                        );
                        let ok_fanout = SpliceReservation::empty()
                            .with_exit_output_fanout(ExitOutputFanout::const_new::<32>());
                        assert!(
                            parent.splice_with_reservation(t1, &double_child, &ok_fanout).is_ok()
                        );
                        let over_fanout = SpliceReservation::empty()
                            .with_exit_output_fanout(ExitOutputFanout::const_new::<33>());
                        assert_eq!(
                            parent.splice_with_reservation(t1, &double_child, &over_fanout),
                            Err(SpliceError::OutputPortLimitExceeded {
                                transition: t1,
                                count: 66,
                                max: MAX_OUTPUT_PLACES,
                            })
                        );
                        let all_p: Vec<PlaceId> = (1u16..=4096).filter_map(p).collect();
                        let place_exhaust_res =
                            SpliceReservation::empty().with_reserved_places(&all_p);
                        assert_eq!(
                            parent.splice_with_reservation(t1, &child, &place_exhaust_res),
                            Err(SpliceError::PlaceLimitExceeded { total: 4097, max: MAX_PLACES })
                        );
                        let all_t: Vec<TransitionId> = (1u16..=4096).filter_map(t).collect();
                        let transition_exhaust_res =
                            SpliceReservation::empty().with_reserved_transitions(&all_t);
                        assert_eq!(
                            parent.splice_with_reservation(t1, &child, &transition_exhaust_res),
                            Err(SpliceError::TransitionLimitExceeded {
                                total: 4097,
                                max: MAX_TRANSITIONS,
                            })
                        );
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn enforces_multi_target_unit_fanout_physical_output_limit() {
                let t1 = TransitionId::const_new::<1>();
                for use_exit_place in [false, true] {
                    let ok_parent = if use_exit_place {
                        multi_exit_child_wf(2)
                    } else {
                        multi_mid_target_parent_wf(2)
                    };
                    let ok_checked =
                        ok_parent.zip(multi_exit_child_wf(32)).map(|(parent, child)| {
                            let res = parent.splice_with_reservation(
                                t1,
                                &child,
                                &SpliceReservation::empty(),
                            );
                            assert!(res.is_ok());
                            if let Ok(spliced) = res {
                                let output_len = spliced
                                    .transition_map()
                                    .get(&t1)
                                    .copied()
                                    .and_then(|id| spliced.workflow().net().transition(id))
                                    .map(|tr| tr.outputs().len());
                                assert_eq!(output_len, Some(64));
                            }
                        });
                    assert_eq!(ok_checked, Some(()));

                    for (target_reps, child_exit_reps, expected_count) in [(5, 13, 65), (2, 33, 66)]
                    {
                        let err_parent = if use_exit_place {
                            multi_exit_child_wf(target_reps)
                        } else {
                            multi_mid_target_parent_wf(target_reps)
                        };
                        let err_checked = err_parent.zip(multi_exit_child_wf(child_exit_reps)).map(
                            |(parent, child)| {
                                assert_eq!(
                                    parent.splice_with_reservation(
                                        t1,
                                        &child,
                                        &SpliceReservation::empty(),
                                    ),
                                    Err(SpliceError::OutputPortLimitExceeded {
                                        transition: t1,
                                        count: expected_count,
                                        max: MAX_OUTPUT_PLACES,
                                    })
                                );
                            },
                        );
                        assert_eq!(err_checked, Some(()));
                    }
                }
            }
        }

        mod splice_isolated {
            use super::*;

            #[test]
            fn isolates_child_leaving_parent_unchanged_and_rejects_unknown_target() {
                let checked =
                    terminal_parent_wf().zip(simple_wf(1, 2, 1, 9)).map(|(parent, child)| {
                        assert_eq!(
                            parent.splice_isolated(TransitionId::const_new::<99>(), &child),
                            Err(SpliceError::UnknownTargetTransition(
                                TransitionId::const_new::<99>()
                            ))
                        );
                        let res = parent.splice_isolated(TransitionId::const_new::<2>(), &child);
                        assert!(res.is_ok());
                        if let Ok(iso) = res {
                            assert_eq!(iso.target_outputs(), &[PlaceId::const_new::<3>()]);
                            let parent_places: BTreeSet<PlaceId> =
                                parent.net().places().iter().copied().collect();
                            for &fp in iso.workflow().net().places() {
                                assert!(!parent_places.contains(&fp));
                            }
                        }
                    });
                assert_eq!(checked, Some(()));
            }
        }

        mod splice_isolated_with_reservation {
            use super::*;

            #[test]
            fn validates_explicit_target_outputs_and_reservations() {
                let checked =
                    terminal_parent_wf().zip(simple_wf(1, 2, 1, 9)).map(|(parent, child)| {
                        assert_eq!(
                            parent.splice_isolated_with_reservation(
                                TransitionId::const_new::<99>(),
                                &child,
                                &[PlaceId::const_new::<3>()],
                                &SpliceReservation::empty(),
                            ),
                            Err(SpliceError::UnknownTargetTransition(
                                TransitionId::const_new::<99>()
                            ))
                        );
                        assert_eq!(
                            parent.splice_isolated_with_reservation(
                                TransitionId::const_new::<2>(),
                                &child,
                                &[],
                                &SpliceReservation::empty(),
                            ),
                            Err(SpliceError::EmptyTargetOutputs)
                        );
                        assert_eq!(
                            parent.splice_isolated_with_reservation(
                                TransitionId::const_new::<2>(),
                                &child,
                                &[PlaceId::const_new::<99>()],
                                &SpliceReservation::empty(),
                            ),
                            Err(SpliceError::UnknownTargetOutputPlace(PlaceId::const_new::<99>()))
                        );
                        assert_eq!(
                            parent.splice_isolated_with_reservation(
                                TransitionId::const_new::<2>(),
                                &child,
                                &[PlaceId::const_new::<1>()],
                                &SpliceReservation::empty(),
                            ),
                            Err(SpliceError::TargetOutputTargetsEntry(PlaceId::const_new::<1>()))
                        );
                        assert_eq!(
                            parent.splice_isolated_with_reservation(
                                TransitionId::const_new::<2>(),
                                &child,
                                &[PlaceId::const_new::<3>(), PlaceId::const_new::<3>()],
                                &SpliceReservation::empty(),
                            ),
                            Err(SpliceError::TerminalInDegreeExceeded {
                                place: PlaceId::const_new::<3>(),
                                in_degree: 2,
                            })
                        );
                        let all_p: Vec<PlaceId> = (1u16..=4096).filter_map(p).collect();
                        assert_eq!(
                            parent.splice_isolated_with_reservation(
                                TransitionId::const_new::<2>(),
                                &child,
                                &[PlaceId::const_new::<3>()],
                                &SpliceReservation::empty().with_reserved_places(&all_p),
                            ),
                            Err(SpliceError::PlaceLimitExceeded { total: 4098, max: MAX_PLACES })
                        );
                        let all_t: Vec<TransitionId> = (1u16..=4096).filter_map(t).collect();
                        assert_eq!(
                            parent.splice_isolated_with_reservation(
                                TransitionId::const_new::<2>(),
                                &child,
                                &[PlaceId::const_new::<3>()],
                                &SpliceReservation::empty().with_reserved_transitions(&all_t),
                            ),
                            Err(SpliceError::TransitionLimitExceeded {
                                total: 4097,
                                max: MAX_TRANSITIONS,
                            })
                        );
                        let ok = parent.splice_isolated_with_reservation(
                            TransitionId::const_new::<2>(),
                            &child,
                            &[PlaceId::const_new::<3>()],
                            &SpliceReservation::empty(),
                        );
                        assert!(ok.is_ok());
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn enforces_budgets_ancestor_terminals_non_unit_fanout_and_terminals() {
                let t1 = TransitionId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let checked = simple_wf(1, 2, 1, 1)
                    .zip(simple_wf(1, 2, 1, 2))
                    .zip(two_writer_child_wf())
                    .zip(child_with_mid_and_terminal())
                    .zip(multi_exit_child_wf(2))
                    .map(|((((parent, child), bad_child), mid_child), double_child)| {
                        let place_res =
                            SpliceReservation::empty().with_extra_logical_places(MAX_PLACES - 2);
                        assert_eq!(
                            parent.splice_isolated_with_reservation(t1, &child, &[p2], &place_res),
                            Err(SpliceError::PlaceLimitExceeded {
                                total: MAX_PLACES + 1,
                                max: MAX_PLACES,
                            })
                        );
                        let tr_res =
                            SpliceReservation::empty().with_extra_transitions(MAX_TRANSITIONS - 1);
                        assert_eq!(
                            parent.splice_isolated_with_reservation(t1, &child, &[p2], &tr_res),
                            Err(SpliceError::TransitionLimitExceeded {
                                total: MAX_TRANSITIONS + 1,
                                max: MAX_TRANSITIONS,
                            })
                        );
                        let ancestor = [PlaceId::const_new::<77>()];
                        let anc_res =
                            SpliceReservation::empty().with_extra_terminal_targets(&ancestor);
                        assert_eq!(
                            parent.splice_isolated_with_reservation(
                                t1,
                                &bad_child,
                                &[p2],
                                &anc_res
                            ),
                            Err(SpliceError::TerminalInDegreeExceeded {
                                place: PlaceId::const_new::<77>(),
                                in_degree: 2,
                            })
                        );
                        let ok_fanout = SpliceReservation::empty()
                            .with_exit_output_fanout(ExitOutputFanout::const_new::<32>());
                        assert!(
                            parent
                                .splice_isolated_with_reservation(
                                    t1,
                                    &double_child,
                                    &[p2],
                                    &ok_fanout,
                                )
                                .is_ok()
                        );
                        let over_fanout = SpliceReservation::empty()
                            .with_exit_output_fanout(ExitOutputFanout::const_new::<33>());
                        assert_eq!(
                            parent.splice_isolated_with_reservation(
                                t1,
                                &double_child,
                                &[p2],
                                &over_fanout,
                            ),
                            Err(SpliceError::OutputPortLimitExceeded {
                                transition: t1,
                                count: 66,
                                max: MAX_OUTPUT_PLACES,
                            })
                        );
                        let mid_ok = parent.splice_isolated_with_reservation(
                            t1,
                            &mid_child,
                            &[p2],
                            &SpliceReservation::empty(),
                        );
                        assert!(mid_ok.is_ok());
                        if let Ok(iso) = mid_ok {
                            assert_eq!(iso.workflow().terminals().len(), 1);
                        }
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn enforces_multi_target_unit_fanout_physical_output_limit() {
                let t1 = TransitionId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                for target_place in [p2, p3] {
                    let ok_checked = multi_mid_target_parent_wf(1)
                        .zip(multi_exit_child_wf(32))
                        .map(|(parent, child)| {
                            let target_outputs = [target_place, target_place];
                            let res = parent.splice_isolated_with_reservation(
                                t1,
                                &child,
                                &target_outputs,
                                &SpliceReservation::empty(),
                            );
                            assert!(res.is_ok());
                            if let Ok(iso) = res {
                                assert_eq!(iso.target_outputs(), target_outputs.as_slice());
                            }
                        });
                    assert_eq!(ok_checked, Some(()));

                    for (target_reps, child_exit_reps, expected_count) in [(5, 13, 65), (2, 33, 66)]
                    {
                        let err_checked = multi_mid_target_parent_wf(1)
                            .zip(multi_exit_child_wf(child_exit_reps))
                            .map(|(parent, child)| {
                                let target_outputs = vec![target_place; target_reps];
                                assert_eq!(
                                    parent.splice_isolated_with_reservation(
                                        t1,
                                        &child,
                                        &target_outputs,
                                        &SpliceReservation::empty(),
                                    ),
                                    Err(SpliceError::OutputPortLimitExceeded {
                                        transition: t1,
                                        count: expected_count,
                                        max: MAX_OUTPUT_PLACES,
                                    })
                                );
                            });
                        assert_eq!(err_checked, Some(()));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use alloc::collections::BTreeMap;
    use alloc::string::ToString;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::num::NonZeroU8;

    use proptest::prelude::*;

    use super::tests::{
        child_with_mid_and_terminal, g, multi_exit_child_wf, multi_mid_target_parent_wf, p,
        simple_wf, t, terminal_parent_wf, two_writer_child_wf,
    };
    use super::{PlaceMap, SpliceError, SpliceReservation, rewrite_child_outputs};
    use crate::id::{ExitOutputFanout, GuardTag, PlaceId, TransitionId};
    use crate::net::{MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS, PetriNet, Transition};
    use crate::port::InputPort;
    use crate::workflow::WorkflowNet;

    mod splice_error {
        use super::*;

        mod fmt {
            use super::*;

            mod display {
                use super::*;

                mod fmt {
                    use super::*;

                    proptest! {
                        #[test]
                        fn renders_non_empty_messages_with_numeric_ids(
                            id_raw in 1u16..=4096u16,
                            count in 2usize..=512usize,
                        ) {
                            if let (Some(place), Some(tr)) = (p(id_raw), t(id_raw)) {
                                let variants = [
                                    SpliceError::UnknownTargetTransition(tr),
                                    SpliceError::PlaceLimitExceeded {
                                        total: count,
                                        max: MAX_PLACES,
                                    },
                                    SpliceError::TransitionLimitExceeded {
                                        total: count,
                                        max: MAX_TRANSITIONS,
                                    },
                                    SpliceError::OutputPortLimitExceeded {
                                        transition: tr,
                                        count,
                                        max: MAX_OUTPUT_PLACES,
                                    },
                                    SpliceError::TerminalInDegreeExceeded {
                                        place,
                                        in_degree: count,
                                    },
                                    SpliceError::EmptyTargetOutputs,
                                    SpliceError::UnknownTargetOutputPlace(place),
                                    SpliceError::TargetOutputTargetsEntry(place),
                                ];
                                for err in variants {
                                    prop_assert!(!err.to_string().is_empty());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    mod splice_reservation {
        use super::*;

        mod default {
            use super::*;

            proptest! {
                #[test]
                fn default_matches_empty_invariant(_dummy in 0u8..=4u8) {
                    prop_assert_eq!(SpliceReservation::default(), SpliceReservation::empty());
                }
            }
        }

        mod empty {
            use super::*;

            proptest! {
                #[test]
                fn always_starts_with_unit_fanout_and_zero_budgets(_dummy in 0u8..=4u8) {
                    let res = SpliceReservation::empty();
                    prop_assert_eq!(res.exit_output_fanout(), ExitOutputFanout::ONE);
                    prop_assert_eq!(res.extra_logical_places(), 0);
                    prop_assert_eq!(res.extra_transitions(), 0);
                }
            }
        }

        mod with_reserved_places {
            use super::*;

            proptest! {
                #[test]
                fn preserves_supplied_place_slice(raws in prop::collection::vec(1u16..=512, 0..=8)) {
                    let places: Vec<PlaceId> = raws.into_iter().filter_map(p).collect();
                    let res = SpliceReservation::empty().with_reserved_places(&places);
                    prop_assert_eq!(res.reserved_places(), places.as_slice());
                }
            }
        }

        mod with_reserved_transitions {
            use super::*;

            proptest! {
                #[test]
                fn preserves_supplied_transition_slice(raws in prop::collection::vec(1u16..=512, 0..=8)) {
                    let trs: Vec<TransitionId> = raws.into_iter().filter_map(t).collect();
                    let res = SpliceReservation::empty().with_reserved_transitions(&trs);
                    prop_assert_eq!(res.reserved_transitions(), trs.as_slice());
                }
            }
        }

        mod with_extra_logical_places {
            use super::*;

            proptest! {
                #[test]
                fn preserves_supplied_count(count in 0usize..=512usize) {
                    let res = SpliceReservation::empty().with_extra_logical_places(count);
                    prop_assert_eq!(res.extra_logical_places(), count);
                }
            }
        }

        mod with_extra_transitions {
            use super::*;

            proptest! {
                #[test]
                fn preserves_supplied_count(count in 0usize..=512usize) {
                    let res = SpliceReservation::empty().with_extra_transitions(count);
                    prop_assert_eq!(res.extra_transitions(), count);
                }
            }
        }

        mod with_extra_terminal_targets {
            use super::*;

            proptest! {
                #[test]
                fn preserves_supplied_terminal_slice(raws in prop::collection::vec(1u16..=512, 0..=8)) {
                    let terms: Vec<PlaceId> = raws.into_iter().filter_map(p).collect();
                    let res = SpliceReservation::empty().with_extra_terminal_targets(&terms);
                    prop_assert_eq!(res.extra_terminal_targets(), terms.as_slice());
                }
            }
        }

        mod with_exit_output_fanout {
            use super::*;

            proptest! {
                #[test]
                fn preserves_supplied_bounded_fanout(raw in 1u8..=64u8) {
                    if let Some(nz) = NonZeroU8::new(raw)
                        && let Ok(fanout) = ExitOutputFanout::try_new(nz)
                    {
                        let res = SpliceReservation::empty().with_exit_output_fanout(fanout);
                        prop_assert_eq!(res.exit_output_fanout(), fanout);
                    }
                }
            }
        }

        mod reserved_places {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_reserved_places(raws in prop::collection::vec(1u16..=512, 0..=8)) {
                    let places: Vec<PlaceId> = raws.into_iter().filter_map(p).collect();
                    let res = SpliceReservation::empty().with_reserved_places(&places);
                    prop_assert_eq!(res.reserved_places(), places.as_slice());
                }
            }
        }

        mod reserved_transitions {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_reserved_transitions(raws in prop::collection::vec(1u16..=512, 0..=8)) {
                    let trs: Vec<TransitionId> = raws.into_iter().filter_map(t).collect();
                    let res = SpliceReservation::empty().with_reserved_transitions(&trs);
                    prop_assert_eq!(res.reserved_transitions(), trs.as_slice());
                }
            }
        }

        mod extra_logical_places {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_extra_logical_places(count in 0usize..=512usize) {
                    prop_assert_eq!(
                        SpliceReservation::empty()
                            .with_extra_logical_places(count)
                            .extra_logical_places(),
                        count
                    );
                }
            }
        }

        mod extra_transitions {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_extra_transitions(count in 0usize..=512usize) {
                    prop_assert_eq!(
                        SpliceReservation::empty().with_extra_transitions(count).extra_transitions(),
                        count
                    );
                }
            }
        }

        mod extra_terminal_targets {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_extra_terminal_targets(raws in prop::collection::vec(1u16..=512, 0..=8)) {
                    let terms: Vec<PlaceId> = raws.into_iter().filter_map(p).collect();
                    prop_assert_eq!(
                        SpliceReservation::empty()
                            .with_extra_terminal_targets(&terms)
                            .extra_terminal_targets(),
                        terms.as_slice()
                    );
                }
            }
        }

        mod exit_output_fanout {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_exit_output_fanout(raw in 1u8..=64u8) {
                    if let Some(nz) = NonZeroU8::new(raw)
                        && let Ok(fanout) = ExitOutputFanout::try_new(nz)
                    {
                        prop_assert_eq!(
                            SpliceReservation::empty()
                                .with_exit_output_fanout(fanout)
                                .exit_output_fanout(),
                            fanout
                        );
                    }
                }
            }
        }
    }

    mod spliced_workflow_net {
        use super::*;

        mod workflow {
            use super::*;

            proptest! {
                #[test]
                fn preserves_parent_endpoints(p_base in 1u16..=500u16, c_base in 1u16..=500u16) {
                    if let (Some(parent), Some(child)) = (
                        simple_wf(p_base, p_base + 1, p_base, 1),
                        simple_wf(c_base, c_base + 1, c_base, 2),
                    ) && let Some(tid) = t(p_base)
                        && let Ok(spliced) = parent.splice(tid, &child)
                    {
                        prop_assert_eq!(spliced.workflow().endpoints(), parent.endpoints());
                    }
                }
            }
        }

        mod into_workflow {
            use super::*;

            proptest! {
                #[test]
                fn equals_borrowed_workflow(p_base in 1u16..=500u16, c_base in 1u16..=500u16) {
                    if let (Some(parent), Some(child)) = (
                        simple_wf(p_base, p_base + 1, p_base, 1),
                        simple_wf(c_base, c_base + 1, c_base, 2),
                    ) && let Some(tid) = t(p_base)
                        && let Ok(spliced) = parent.splice(tid, &child)
                    {
                        let expected = spliced.workflow().clone();
                        prop_assert_eq!(spliced.into_workflow(), expected);
                    }
                }
            }
        }

        mod spliced_entry {
            use super::*;

            proptest! {
                #[test]
                fn is_fresh_and_disjoint_from_parent(p_base in 1u16..=500u16, c_base in 1u16..=500u16) {
                    if let (Some(parent), Some(child)) = (
                        simple_wf(p_base, p_base + 1, p_base, 1),
                        simple_wf(c_base, c_base + 1, c_base, 2),
                    ) && let Some(tid) = t(p_base)
                        && let Ok(spliced) = parent.splice(tid, &child)
                    {
                        prop_assert!(!parent.net().has_place(spliced.spliced_entry()));
                        prop_assert!(spliced.workflow().net().has_place(spliced.spliced_entry()));
                    }
                }
            }
        }

        mod place_map {
            use super::*;

            proptest! {
                #[test]
                fn excludes_child_exit_and_avoids_parent_places(
                    p_base in 1u16..=500u16,
                    c_base in 1u16..=500u16,
                ) {
                    if let (Some(parent), Some(child)) = (
                        simple_wf(p_base, p_base + 1, p_base, 1),
                        simple_wf(c_base, c_base + 1, c_base, 2),
                    ) && let Some(tid) = t(p_base)
                        && let Ok(spliced) = parent.splice(tid, &child)
                    {
                        prop_assert!(!spliced.place_map().contains_key(&child.exit()));
                        for &mapped in spliced.place_map().values() {
                            prop_assert!(!parent.net().has_place(mapped));
                        }
                    }
                }
            }
        }

        mod transition_map {
            use super::*;

            proptest! {
                #[test]
                fn maps_child_transitions_disjoint_from_parent(
                    p_base in 1u16..=500u16,
                    c_base in 1u16..=500u16,
                ) {
                    if let (Some(parent), Some(child)) = (
                        simple_wf(p_base, p_base + 1, p_base, 1),
                        simple_wf(c_base, c_base + 1, c_base, 2),
                    ) && let Some(tid) = t(p_base)
                        && let Ok(spliced) = parent.splice(tid, &child)
                    {
                        for &mapped in spliced.transition_map().values() {
                            prop_assert!(parent.net().transition(mapped).is_none());
                        }
                    }
                }
            }
        }

        mod into_parts {
            use super::*;

            proptest! {
                #[test]
                fn preserves_all_four_fields(p_base in 1u16..=500u16, c_base in 1u16..=500u16) {
                    if let (Some(parent), Some(child)) = (
                        simple_wf(p_base, p_base + 1, p_base, 1),
                        simple_wf(c_base, c_base + 1, c_base, 2),
                    ) && let Some(tid) = t(p_base)
                        && let Ok(spliced) = parent.splice(tid, &child)
                    {
                        let expected = (
                            spliced.workflow().clone(),
                            spliced.spliced_entry(),
                            spliced.place_map().clone(),
                            spliced.transition_map().clone(),
                        );
                        prop_assert_eq!(spliced.into_parts(), expected);
                    }
                }
            }
        }
    }

    mod isolated_splice {
        use super::*;

        mod workflow {
            use super::*;

            proptest! {
                #[test]
                fn produces_independently_valid_continuation(
                    p_base in 1u16..=500u16,
                    c_base in 1u16..=500u16,
                ) {
                    if let (Some(parent), Some(child)) = (
                        simple_wf(p_base, p_base + 1, p_base, 1),
                        simple_wf(c_base, c_base + 1, c_base, 2),
                    ) && let Some(tid) = t(p_base)
                        && let Ok(iso) = parent.splice_isolated(tid, &child)
                    {
                        let wf = iso.workflow();
                        let re_net = PetriNet::try_new(
                            wf.net().places().to_vec(),
                            wf.net().transitions().to_vec(),
                        );
                        prop_assert!(re_net.is_ok());
                        if let Ok(net) = re_net {
                            prop_assert_eq!(
                                WorkflowNet::try_new(net, wf.entry(), wf.exit(), wf.terminals().to_vec()),
                                Ok(wf.clone())
                            );
                        }
                    }
                }
            }
        }

        mod into_workflow {
            use super::*;

            proptest! {
                #[test]
                fn equals_borrowed_continuation_workflow(
                    p_base in 1u16..=500u16,
                    c_base in 1u16..=500u16,
                ) {
                    if let (Some(parent), Some(child)) = (
                        simple_wf(p_base, p_base + 1, p_base, 1),
                        simple_wf(c_base, c_base + 1, c_base, 2),
                    ) && let Some(tid) = t(p_base)
                        && let Ok(iso) = parent.splice_isolated(tid, &child)
                    {
                        let expected = iso.workflow().clone();
                        prop_assert_eq!(iso.into_workflow(), expected);
                    }
                }
            }
        }

        mod spliced_entry {
            use super::*;

            proptest! {
                #[test]
                fn equals_remapped_child_entry(p_base in 1u16..=500u16, c_base in 1u16..=500u16) {
                    if let (Some(parent), Some(child)) = (
                        simple_wf(p_base, p_base + 1, p_base, 1),
                        simple_wf(c_base, c_base + 1, c_base, 2),
                    ) && let Some(tid) = t(p_base)
                        && let Ok(iso) = parent.splice_isolated(tid, &child)
                    {
                        prop_assert_eq!(iso.spliced_entry(), iso.place_map()[&child.entry()]);
                        prop_assert!(!parent.net().has_place(iso.spliced_entry()));
                    }
                }
            }
        }

        mod spliced_exit {
            use super::*;

            proptest! {
                #[test]
                fn equals_remapped_child_exit(p_base in 1u16..=500u16, c_base in 1u16..=500u16) {
                    if let (Some(parent), Some(child)) = (
                        simple_wf(p_base, p_base + 1, p_base, 1),
                        simple_wf(c_base, c_base + 1, c_base, 2),
                    ) && let Some(tid) = t(p_base)
                        && let Ok(iso) = parent.splice_isolated(tid, &child)
                    {
                        prop_assert_eq!(iso.spliced_exit(), iso.place_map()[&child.exit()]);
                        prop_assert!(!parent.net().has_place(iso.spliced_exit()));
                    }
                }
            }
        }

        mod target_outputs {
            use super::*;

            proptest! {
                #[test]
                fn equals_parent_target_outputs(p_base in 1u16..=500u16, c_base in 1u16..=500u16) {
                    if let (Some(parent), Some(child)) = (
                        simple_wf(p_base, p_base + 1, p_base, 1),
                        simple_wf(c_base, c_base + 1, c_base, 2),
                    ) && let Some(tid) = t(p_base)
                        && let Ok(iso) = parent.splice_isolated(tid, &child)
                    {
                        prop_assert_eq!(iso.target_outputs(), &[parent.exit()]);
                    }
                }
            }
        }

        mod place_map {
            use super::*;

            proptest! {
                #[test]
                fn covers_every_child_place_disjoint_from_parent(
                    p_base in 1u16..=500u16,
                    c_base in 1u16..=500u16,
                ) {
                    if let (Some(parent), Some(child)) = (
                        simple_wf(p_base, p_base + 1, p_base, 1),
                        simple_wf(c_base, c_base + 1, c_base, 2),
                    ) && let Some(tid) = t(p_base)
                        && let Ok(iso) = parent.splice_isolated(tid, &child)
                    {
                        prop_assert_eq!(iso.place_map().len(), child.net().places().len());
                        for &mapped in iso.place_map().values() {
                            prop_assert!(!parent.net().has_place(mapped));
                        }
                    }
                }
            }
        }

        mod transition_map {
            use super::*;

            proptest! {
                #[test]
                fn covers_every_child_transition_disjoint_from_parent(
                    p_base in 1u16..=500u16,
                    c_base in 1u16..=500u16,
                ) {
                    if let (Some(parent), Some(child)) = (
                        simple_wf(p_base, p_base + 1, p_base, 1),
                        simple_wf(c_base, c_base + 1, c_base, 2),
                    ) && let Some(tid) = t(p_base)
                        && let Ok(iso) = parent.splice_isolated(tid, &child)
                    {
                        prop_assert_eq!(
                            iso.transition_map().len(),
                            child.net().transitions().len()
                        );
                        for &mapped in iso.transition_map().values() {
                            prop_assert!(parent.net().transition(mapped).is_none());
                        }
                    }
                }
            }
        }

        mod into_parts {
            use super::*;

            proptest! {
                #[test]
                fn preserves_all_four_fields(p_base in 1u16..=500u16, c_base in 1u16..=500u16) {
                    if let (Some(parent), Some(child)) = (
                        simple_wf(p_base, p_base + 1, p_base, 1),
                        simple_wf(c_base, c_base + 1, c_base, 2),
                    ) && let Some(tid) = t(p_base)
                        && let Ok(iso) = parent.splice_isolated(tid, &child)
                    {
                        let expected = (
                            iso.workflow().clone(),
                            iso.target_outputs().to_vec(),
                            iso.place_map().clone(),
                            iso.transition_map().clone(),
                        );
                        prop_assert_eq!(iso.into_parts(), expected);
                    }
                }
            }
        }
    }

    mod workflow_net {
        use super::*;

        fn multi_target_unit_fanout_case() -> impl Strategy<Value = (usize, usize)> {
            prop_oneof![
                Just((2usize, 32usize)),
                Just((5usize, 13usize)),
                Just((2usize, 33usize)),
                (2usize..=8usize, 1usize..=34usize),
            ]
        }

        mod splice {
            use super::*;

            proptest! {
                #[test]
                fn enforces_output_arity_product_across_exit_multiplicities(
                    parent_exit_reps in 1usize..=8usize,
                    child_exit_reps in 1usize..=16usize,
                ) {
                    if let (Some(p1), Some(p2), Some(t1)) = (p(1), p(2), t(1))
                        && let Ok(pt) = Transition::try_atomic(
                            t1,
                            vec![InputPort::<GuardTag>::dependency(p1, None)],
                            vec![p2; parent_exit_reps],
                            1u8,
                        )
                        && let Ok(pnet) = PetriNet::try_new(vec![p1, p2], vec![pt])
                        && let Ok(pwf) = WorkflowNet::try_new(pnet, p1, p2, Vec::new())
                        && let Ok(ct) = Transition::try_atomic(
                            t1,
                            vec![InputPort::<GuardTag>::dependency(p1, None)],
                            vec![p2; child_exit_reps],
                            2u8,
                        )
                        && let Ok(cnet) = PetriNet::try_new(vec![p1, p2], vec![ct])
                        && let Ok(cwf) = WorkflowNet::try_new(cnet, p1, p2, Vec::new())
                    {
                        let product = parent_exit_reps * child_exit_reps;
                        let res = pwf.splice(t1, &cwf);
                        prop_assert_eq!(res.is_ok(), product <= MAX_OUTPUT_PLACES);
                    }
                }
            }
        }

        mod splice_with_reservation {
            use super::*;

            proptest! {
                #[test]
                fn enforces_transitive_fanout_product_across_all_bounded_fanouts(
                    fanout_raw in 1u8..=64u8,
                    child_exit_reps in 1usize..=8usize,
                ) {
                    let nz = NonZeroU8::new(fanout_raw);
                    let parent = simple_wf(1, 2, 1, 1);
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let t1 = TransitionId::const_new::<1>();
                    let fanout = nz.and_then(|raw| ExitOutputFanout::try_new(raw).ok());
                    let cwf = Transition::try_atomic(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2; child_exit_reps],
                        2u8,
                    )
                    .ok()
                    .and_then(|ct| PetriNet::try_new(vec![p1, p2], vec![ct]).ok())
                    .and_then(|cnet| WorkflowNet::try_new(cnet, p1, p2, Vec::new()).ok());
                    prop_assert!(parent.is_some());
                    prop_assert!(fanout.is_some());
                    prop_assert!(cwf.is_some());
                    if let (Some(parent), Some(fanout), Some(cwf)) = (parent, fanout, cwf) {
                        let reservation =
                            SpliceReservation::empty().with_exit_output_fanout(fanout);
                        let product = usize::from(fanout_raw) * child_exit_reps;
                        let res = parent.splice_with_reservation(t1, &cwf, &reservation);
                        prop_assert_eq!(res.is_ok(), product <= MAX_OUTPUT_PLACES);
                    }
                }

                #[test]
                fn rewrite_child_outputs_enforces_physical_output_bound(
                    target_reps in 2usize..=8usize,
                    exit_reps in 1usize..=16usize,
                    non_exit_reps in 0usize..=4usize,
                ) {
                    let c_mid = PlaceId::const_new::<1>();
                    let c_exit = PlaceId::const_new::<2>();
                    let mapped_mid = PlaceId::const_new::<10>();
                    let p_exit = PlaceId::const_new::<20>();
                    let t1 = TransitionId::const_new::<1>();
                    let mut child_outputs = vec![c_mid; non_exit_reps];
                    child_outputs.extend(core::iter::repeat_n(c_exit, exit_reps));
                    let target_outputs = vec![p_exit; target_reps];
                    let mut place_map: PlaceMap = BTreeMap::new();
                    let _ = place_map.insert(c_mid, mapped_mid);
                    let total = non_exit_reps + exit_reps * target_reps;
                    let res = rewrite_child_outputs(
                        &child_outputs,
                        c_exit,
                        &target_outputs,
                        &place_map,
                        t1,
                    );
                    if total > MAX_OUTPUT_PLACES {
                        prop_assert_eq!(
                            res,
                            Err(SpliceError::OutputPortLimitExceeded {
                                transition: t1,
                                count: total,
                                max: MAX_OUTPUT_PLACES,
                            })
                        );
                    } else {
                        let mut expected = vec![mapped_mid; non_exit_reps];
                        expected.extend(core::iter::repeat_n(p_exit, exit_reps * target_reps));
                        prop_assert_eq!(res, Ok(expected));
                    }
                }

                #[test]
                fn enforces_exhaustion_unknown_target_budgets_and_terminals(
                    scenario in 0u8..=7u8,
                    extra in 0usize..=3usize,
                    use_bad_child in any::<bool>(),
                    fanout_raw in 2u8..=64u8,
                ) {
                    let fixtures = simple_wf(1, 2, 1, 1)
                        .zip(simple_wf(1, 2, 1, 2))
                        .zip(two_writer_child_wf())
                        .zip(terminal_parent_wf())
                        .zip(child_with_mid_and_terminal());
                    prop_assert!(fixtures.is_some());
                    if let Some(((((parent, child), bad_child), term_parent), mid_child)) = fixtures
                    {
                        let t1 = TransitionId::const_new::<1>();
                        let t2 = TransitionId::const_new::<2>();
                        match scenario {
                            0 => {
                                let missing = TransitionId::const_new::<99>();
                                prop_assert_eq!(
                                    parent.splice_with_reservation(
                                        missing,
                                        &child,
                                        &SpliceReservation::empty(),
                                    ),
                                    Err(SpliceError::UnknownTargetTransition(missing))
                                );
                            }
                            1 => {
                                let extra_places = (MAX_PLACES - 4) + extra;
                                let total = 2 + extra_places + 1;
                                let res = parent.splice_with_reservation(
                                    t1,
                                    &child,
                                    &SpliceReservation::empty()
                                        .with_extra_logical_places(extra_places),
                                );
                                prop_assert_eq!(res.is_ok(), total <= MAX_PLACES);
                            }
                            2 => {
                                let extra_trs = (MAX_TRANSITIONS - 3) + extra;
                                let total = 1 + extra_trs + 1;
                                let res = parent.splice_with_reservation(
                                    t1,
                                    &child,
                                    &SpliceReservation::empty().with_extra_transitions(extra_trs),
                                );
                                prop_assert_eq!(res.is_ok(), total <= MAX_TRANSITIONS);
                            }
                            3 => {
                                let chosen = if use_bad_child { &bad_child } else { &mid_child };
                                let res = term_parent.splice_with_reservation(
                                    t2,
                                    chosen,
                                    &SpliceReservation::empty(),
                                );
                                prop_assert_eq!(res.is_ok(), !use_bad_child);
                            }
                            4 => {
                                let ancestor = [PlaceId::const_new::<77>()];
                                let chosen = if use_bad_child { &bad_child } else { &child };
                                let res = parent.splice_with_reservation(
                                    t1,
                                    chosen,
                                    &SpliceReservation::empty()
                                        .with_extra_terminal_targets(&ancestor),
                                );
                                prop_assert_eq!(res.is_ok(), !use_bad_child);
                            }
                            5 => {
                                let all_p: Vec<PlaceId> = (1u16..=4096).filter_map(p).collect();
                                prop_assert_eq!(
                                    parent.splice_with_reservation(
                                        t1,
                                        &child,
                                        &SpliceReservation::empty().with_reserved_places(&all_p),
                                    ),
                                    Err(SpliceError::PlaceLimitExceeded {
                                        total: 4097,
                                        max: MAX_PLACES,
                                    })
                                );
                            }
                            6 => {
                                let all_t: Vec<TransitionId> =
                                    (1u16..=4096).filter_map(t).collect();
                                prop_assert_eq!(
                                    parent.splice_with_reservation(
                                        t1,
                                        &child,
                                        &SpliceReservation::empty()
                                            .with_reserved_transitions(&all_t),
                                    ),
                                    Err(SpliceError::TransitionLimitExceeded {
                                        total: 4097,
                                        max: MAX_TRANSITIONS,
                                    })
                                );
                            }
                            _ => {
                                let res_p = [PlaceId::const_new::<3>()];
                                let res_t = [TransitionId::const_new::<2>()];
                                let fanout = NonZeroU8::new(fanout_raw)
                                    .and_then(|nz| ExitOutputFanout::try_new(nz).ok());
                                let p1 = PlaceId::const_new::<1>();
                                let p2 = PlaceId::const_new::<2>();
                                let double_child = Transition::try_atomic(
                                    t1,
                                    vec![InputPort::dependency(p1, None)],
                                    vec![p2, p2],
                                    2u8,
                                )
                                .ok()
                                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                                .and_then(|net| {
                                    WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
                                });
                                prop_assert!(fanout.is_some());
                                prop_assert!(double_child.is_some());
                                if let (Some(fanout), Some(double_child)) = (fanout, double_child) {
                                    let reservation = SpliceReservation::empty()
                                        .with_reserved_places(&res_p)
                                        .with_reserved_transitions(&res_t)
                                        .with_exit_output_fanout(fanout);
                                    let res = parent.splice_with_reservation(
                                        t1,
                                        &double_child,
                                        &reservation,
                                    );
                                    let within_bound =
                                        usize::from(fanout_raw) * 2 <= MAX_OUTPUT_PLACES;
                                    prop_assert_eq!(res.is_ok(), within_bound);
                                    if let Ok(spliced) = res {
                                        prop_assert_ne!(
                                            spliced.spliced_entry(),
                                            PlaceId::const_new::<3>()
                                        );
                                        prop_assert_ne!(
                                            spliced.transition_map()[&t1],
                                            TransitionId::const_new::<2>()
                                        );
                                    }
                                }
                            }
                        }
                    }
                }

                #[test]
                fn enforces_multi_target_unit_fanout_physical_output_bound(
                    (target_reps, child_exit_reps) in multi_target_unit_fanout_case(),
                    use_exit_place in any::<bool>(),
                ) {
                    let parent = if use_exit_place {
                        multi_exit_child_wf(target_reps)
                    } else {
                        multi_mid_target_parent_wf(target_reps)
                    };
                    let fixtures = parent.zip(multi_exit_child_wf(child_exit_reps));
                    prop_assert!(fixtures.is_some());
                    if let Some((parent, child)) = fixtures {
                        let t1 = TransitionId::const_new::<1>();
                        let product = target_reps * child_exit_reps;
                        let res =
                            parent.splice_with_reservation(t1, &child, &SpliceReservation::empty());
                        if product > MAX_OUTPUT_PLACES {
                            prop_assert_eq!(
                                res,
                                Err(SpliceError::OutputPortLimitExceeded {
                                    transition: t1,
                                    count: product,
                                    max: MAX_OUTPUT_PLACES,
                                })
                            );
                        } else {
                            prop_assert!(res.is_ok());
                            if let Ok(spliced) = res {
                                let output_len = spliced
                                    .transition_map()
                                    .get(&t1)
                                    .copied()
                                    .and_then(|id| spliced.workflow().net().transition(id))
                                    .map(|tr| tr.outputs().len());
                                prop_assert_eq!(output_len, Some(product));
                            }
                        }
                    }
                }
            }
        }

        mod splice_isolated {
            use super::*;

            proptest! {
                #[test]
                fn accepts_single_writer_and_rejects_multi_writer_on_terminal_target(
                    extra_writer in any::<bool>(),
                ) {
                    if let (Some(parent), Some(p1), Some(p2), Some(t1), Some(t2), Some(g1), Some(g2)) =
                        (terminal_parent_wf(), p(1), p(2), t(1), t(2), g(1), g(2))
                    {
                        let mut trs = Vec::new();
                        if let Ok(tr1) = Transition::try_atomic(
                            t1,
                            vec![InputPort::dependency(p1, Some(g1))],
                            vec![p2],
                            10u8,
                        ) {
                            trs.push(tr1);
                        }
                        if extra_writer
                            && let Ok(tr2) = Transition::try_atomic(
                                t2,
                                vec![InputPort::dependency(p1, Some(g2))],
                                vec![p2],
                                11u8,
                            )
                        {
                            trs.push(tr2);
                        }
                        if let Ok(cnet) = PetriNet::try_new(vec![p1, p2], trs)
                            && let Ok(cwf) = WorkflowNet::try_new(cnet, p1, p2, Vec::new())
                        {
                            let res = parent.splice_isolated(t2, &cwf);
                            prop_assert_eq!(res.is_ok(), !extra_writer);
                        }
                    }
                }
            }
        }

        mod splice_isolated_with_reservation {
            use super::*;

            proptest! {
                #[test]
                fn rejects_invalid_explicit_target_output_counts_and_places(
                    term_reps in 0usize..=4usize,
                    include_entry in any::<bool>(),
                    include_unknown in any::<bool>(),
                ) {
                    let fixtures = terminal_parent_wf().zip(simple_wf(1, 2, 1, 9));
                    prop_assert!(fixtures.is_some());
                    if let Some((parent, child)) = fixtures {
                        let t2 = TransitionId::const_new::<2>();
                        let p1 = PlaceId::const_new::<1>();
                        let p3 = PlaceId::const_new::<3>();
                        let p99 = PlaceId::const_new::<99>();
                        let mut outs = vec![p3; term_reps];
                        if include_entry {
                            outs.push(p1);
                        }
                        if include_unknown {
                            outs.push(p99);
                        }
                        let res = parent.splice_isolated_with_reservation(
                            t2,
                            &child,
                            &outs,
                            &SpliceReservation::empty(),
                        );
                        let expected_ok = term_reps == 1 && !include_entry && !include_unknown;
                        prop_assert_eq!(res.is_ok(), expected_ok);
                    }
                }

                #[test]
                fn enforces_unknown_target_exhaustion_budgets_and_fanout(
                    scenario in 0u8..=6u8,
                    extra in 0usize..=3usize,
                    use_bad_child in any::<bool>(),
                    fanout_raw in 1u8..=64u8,
                    child_exit_reps in 1usize..=8usize,
                ) {
                    let fixtures = simple_wf(1, 2, 1, 1)
                        .zip(simple_wf(1, 2, 1, 2))
                        .zip(two_writer_child_wf())
                        .zip(child_with_mid_and_terminal())
                        .zip(multi_exit_child_wf(child_exit_reps));
                    prop_assert!(fixtures.is_some());
                    if let Some(((((parent, child), bad_child), mid_child), multi_child)) = fixtures
                    {
                        let t1 = TransitionId::const_new::<1>();
                        let p2 = PlaceId::const_new::<2>();
                        match scenario {
                            0 => {
                                let missing = TransitionId::const_new::<99>();
                                prop_assert_eq!(
                                    parent.splice_isolated_with_reservation(
                                        missing,
                                        &child,
                                        &[p2],
                                        &SpliceReservation::empty(),
                                    ),
                                    Err(SpliceError::UnknownTargetTransition(missing))
                                );
                            }
                            1 => {
                                let extra_places = (MAX_PLACES - 4) + extra;
                                let total = 2 + extra_places + 1;
                                let res = parent.splice_isolated_with_reservation(
                                    t1,
                                    &child,
                                    &[p2],
                                    &SpliceReservation::empty()
                                        .with_extra_logical_places(extra_places),
                                );
                                prop_assert_eq!(res.is_ok(), total <= MAX_PLACES);
                            }
                            2 => {
                                let extra_trs = (MAX_TRANSITIONS - 3) + extra;
                                let total = 1 + extra_trs + 1;
                                let res = parent.splice_isolated_with_reservation(
                                    t1,
                                    &child,
                                    &[p2],
                                    &SpliceReservation::empty().with_extra_transitions(extra_trs),
                                );
                                prop_assert_eq!(res.is_ok(), total <= MAX_TRANSITIONS);
                            }
                            3 => {
                                let ancestor = [PlaceId::const_new::<77>()];
                                let chosen = if use_bad_child { &bad_child } else { &mid_child };
                                let res = parent.splice_isolated_with_reservation(
                                    t1,
                                    chosen,
                                    &[p2],
                                    &SpliceReservation::empty()
                                        .with_extra_terminal_targets(&ancestor),
                                );
                                prop_assert_eq!(res.is_ok(), !use_bad_child);
                            }
                            4 => {
                                let all_p: Vec<PlaceId> = (1u16..=4096).filter_map(p).collect();
                                prop_assert_eq!(
                                    parent.splice_isolated_with_reservation(
                                        t1,
                                        &child,
                                        &[p2],
                                        &SpliceReservation::empty().with_reserved_places(&all_p),
                                    ),
                                    Err(SpliceError::PlaceLimitExceeded {
                                        total: 4098,
                                        max: MAX_PLACES,
                                    })
                                );
                            }
                            5 => {
                                let all_t: Vec<TransitionId> =
                                    (1u16..=4096).filter_map(t).collect();
                                prop_assert_eq!(
                                    parent.splice_isolated_with_reservation(
                                        t1,
                                        &child,
                                        &[p2],
                                        &SpliceReservation::empty()
                                            .with_reserved_transitions(&all_t),
                                    ),
                                    Err(SpliceError::TransitionLimitExceeded {
                                        total: 4097,
                                        max: MAX_TRANSITIONS,
                                    })
                                );
                            }
                            _ => {
                                let res_p = [PlaceId::const_new::<3>()];
                                let res_t = [TransitionId::const_new::<2>()];
                                let fanout = NonZeroU8::new(fanout_raw)
                                    .and_then(|nz| ExitOutputFanout::try_new(nz).ok());
                                prop_assert!(fanout.is_some());
                                if let Some(fanout) = fanout {
                                    let reservation = SpliceReservation::empty()
                                        .with_reserved_places(&res_p)
                                        .with_reserved_transitions(&res_t)
                                        .with_exit_output_fanout(fanout);
                                    let product = usize::from(fanout_raw) * child_exit_reps;
                                    let res = parent.splice_isolated_with_reservation(
                                        t1,
                                        &multi_child,
                                        &[p2],
                                        &reservation,
                                    );
                                    prop_assert_eq!(res.is_ok(), product <= MAX_OUTPUT_PLACES);
                                    if let Ok(iso) = res {
                                        prop_assert!(
                                            !iso.workflow()
                                                .net()
                                                .has_place(PlaceId::const_new::<3>())
                                        );
                                        prop_assert!(
                                            iso.workflow()
                                                .net()
                                                .transition(TransitionId::const_new::<2>())
                                                .is_none()
                                        );
                                    }
                                }
                            }
                        }
                    }
                }

                #[test]
                fn enforces_multi_target_unit_fanout_physical_output_bound(
                    (target_reps, child_exit_reps) in multi_target_unit_fanout_case(),
                    use_exit_place in any::<bool>(),
                ) {
                    let fixtures =
                        multi_mid_target_parent_wf(1).zip(multi_exit_child_wf(child_exit_reps));
                    prop_assert!(fixtures.is_some());
                    if let Some((parent, child)) = fixtures {
                        let t1 = TransitionId::const_new::<1>();
                        let target_place = if use_exit_place {
                            PlaceId::const_new::<3>()
                        } else {
                            PlaceId::const_new::<2>()
                        };
                        let target_outputs = vec![target_place; target_reps];
                        let product = target_reps * child_exit_reps;
                        let res = parent.splice_isolated_with_reservation(
                            t1,
                            &child,
                            &target_outputs,
                            &SpliceReservation::empty(),
                        );
                        if product > MAX_OUTPUT_PLACES {
                            prop_assert_eq!(
                                res,
                                Err(SpliceError::OutputPortLimitExceeded {
                                    transition: t1,
                                    count: product,
                                    max: MAX_OUTPUT_PLACES,
                                })
                            );
                        } else {
                            prop_assert!(res.is_ok());
                            if let Ok(iso) = res {
                                prop_assert_eq!(iso.target_outputs(), target_outputs.as_slice());
                            }
                        }
                    }
                }
            }
        }
    }
}
