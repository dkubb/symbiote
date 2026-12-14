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
    use alloc::collections::BTreeMap;
    use alloc::vec;

    use super::{PlaceMap, SpliceError, rewrite_child_outputs};
    use crate::id::{PlaceId, TransitionId};
    use crate::net::MAX_OUTPUT_PLACES;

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
}
