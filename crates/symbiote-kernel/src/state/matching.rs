//! Petri input-port token matching, consumption, and causal cause deduplication.

use std::collections::{BTreeMap, BTreeSet};

use symbiote_context::ContextId;
use symbiote_event_log::EventId;
use symbiote_petri::{
    FireError, GuardTag, InputPort, Marking, PetriNet, PlaceId, PortKind, Transition, TransitionId,
};

use crate::domain::{CapabilityId, KernelToken, SessionId};
use crate::proofs::assign_place_ports_greedy;
use crate::protocol::KernelError;

pub(super) fn dedup_causes(ids: &[EventId]) -> Vec<EventId> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        if seen.insert(id) {
            out.push(id);
        }
    }
    out
}

pub(super) type ConsumedInputs<'a> =
    (&'a Transition<CapabilityId, GuardTag>, Marking<KernelToken>, Vec<(PortKind, KernelToken)>);

pub(super) fn consume_enabled_inputs<'a>(
    net: &'a PetriNet<CapabilityId, GuardTag>,
    marking: &Marking<KernelToken>,
    transition_id: TransitionId,
    selected_indices: &[usize],
) -> Result<ConsumedInputs<'a>, KernelError> {
    let Some(transition) = net.transition(transition_id) else {
        return Err(KernelError::Petri(FireError::UnknownTransition(transition_id)));
    };
    let inputs = transition.inputs();
    if selected_indices.len() != inputs.len() {
        return Err(KernelError::Petri(FireError::InputArityMismatch {
            expected: inputs.len(),
            actual: selected_indices.len(),
        }));
    }

    let mut seen = BTreeSet::new();
    let mut consumed = Vec::with_capacity(inputs.len());
    let mut removals: BTreeMap<PlaceId, Vec<usize>> = BTreeMap::new();
    for (port_index, (port, &token_index)) in inputs.iter().zip(selected_indices.iter()).enumerate()
    {
        let place = port.place();
        let tokens = marking.tokens_at(place);
        let Some(&token) = tokens.get(token_index) else {
            return Err(KernelError::Petri(FireError::TokenIndexOutOfBounds {
                place,
                index: token_index,
                available: tokens.len(),
            }));
        };
        if !seen.insert((place, token_index)) {
            return Err(KernelError::Petri(FireError::DuplicateTokenSelection {
                place,
                index: token_index,
            }));
        }
        if let Some(guard) = port.guard()
            && !token.matches_guard(guard)
        {
            return Err(KernelError::Petri(FireError::GuardMismatch { place, port_index }));
        }
        consumed.push((port.kind(), token));
        removals.entry(place).or_default().push(token_index);
    }

    let mut next_marking = marking.clone();
    for (place, mut indices) in removals {
        indices.sort_unstable();
        for idx in indices.into_iter().rev() {
            let _ = next_marking.remove_at(place, idx);
        }
    }

    Ok((transition, next_marking, consumed))
}

#[cfg(test)]
pub(super) fn find_matching_indices(
    inputs: &[InputPort<GuardTag>],
    marking: &Marking<KernelToken>,
) -> Option<Vec<usize>> {
    let mut ports_by_place: BTreeMap<PlaceId, Vec<(usize, Option<u16>)>> = BTreeMap::new();
    for (port_idx, port) in inputs.iter().enumerate() {
        ports_by_place
            .entry(port.place())
            .or_default()
            .push((port_idx, port.guard().map(|tag| tag.as_u16())));
    }

    let mut chosen = vec![0; inputs.len()];
    for (place, ports) in ports_by_place {
        let tokens = marking.tokens_at(place);
        let place_guards: Vec<Option<u16>> = ports.iter().map(|&(_, guard)| guard).collect();
        let token_tags: Vec<u16> = tokens.iter().map(|token| token.tag().as_u16()).collect();
        let assigned = assign_place_ports_greedy(&place_guards, &token_tags)?;
        for ((port_idx, _), token_idx) in ports.into_iter().zip(assigned) {
            chosen[port_idx] = token_idx;
        }
    }

    Some(chosen)
}

pub(super) fn find_matching_indices_for_session(
    inputs: &[InputPort<GuardTag>],
    marking: &Marking<KernelToken>,
    context_to_session: &BTreeMap<ContextId, SessionId>,
    session_id: SessionId,
) -> Option<Vec<usize>> {
    let mut ports_by_place: BTreeMap<PlaceId, Vec<(usize, Option<u16>)>> = BTreeMap::new();
    for (port_idx, port) in inputs.iter().enumerate() {
        ports_by_place
            .entry(port.place())
            .or_default()
            .push((port_idx, port.guard().map(|tag| tag.as_u16())));
    }

    let mut chosen = vec![0; inputs.len()];
    for (place, ports) in ports_by_place {
        let tokens = marking.tokens_at(place);
        let mut original_indices = Vec::new();
        let mut token_tags = Vec::new();
        for (idx, token) in tokens.iter().enumerate() {
            if context_to_session.get(token.data()) == Some(&session_id) {
                original_indices.push(idx);
                token_tags.push(token.tag().as_u16());
            }
        }
        let place_guards: Vec<Option<u16>> = ports.iter().map(|&(_, guard)| guard).collect();
        let assigned = assign_place_ports_greedy(&place_guards, &token_tags)?;
        for ((port_idx, _), local_idx) in ports.into_iter().zip(assigned) {
            chosen[port_idx] = original_indices[local_idx];
        }
    }

    Some(chosen)
}
