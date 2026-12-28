//! Shared black-box workflow net fixtures for `symbiote-petri` splice tests.

use alloc::vec;
use alloc::vec::Vec;

use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};

pub(super) fn p(raw: u16) -> Option<PlaceId> {
    PlaceId::try_from_u16(raw)
}

pub(super) fn t(raw: u16) -> Option<TransitionId> {
    TransitionId::try_from_u16(raw)
}

pub(super) fn g(raw: u16) -> Option<GuardTag> {
    GuardTag::try_from_u16(raw)
}

pub(super) fn simple_wf(
    p_in: u16,
    p_out: u16,
    tr_id: u16,
    action: u8,
) -> Option<WorkflowNet<u8, GuardTag>> {
    let p1 = p(p_in)?;
    let p2 = p(p_out)?;
    let tr =
        Transition::try_atomic(t(tr_id)?, vec![InputPort::dependency(p1, None)], vec![p2], action)
            .ok()?;
    let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
    WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
}

/// Linear net over places `first..first + places` and transitions `first_tr..`.
pub(super) fn chain_wf(
    first: u16,
    places: u16,
    first_tr: u16,
) -> Option<WorkflowNet<u8, GuardTag>> {
    let ids: Vec<PlaceId> = (first..first + places).map(p).collect::<Option<_>>()?;
    let trs: Vec<Transition<u8, GuardTag>> = ids
        .windows(2)
        .zip(first_tr..)
        .map(|(pair, tr)| {
            Transition::try_atomic(
                t(tr)?,
                vec![InputPort::dependency(pair[0], None)],
                vec![pair[1]],
                3,
            )
            .ok()
        })
        .collect::<Option<_>>()?;
    let (&entry, &exit) = ids.first().zip(ids.last())?;
    WorkflowNet::try_new(PetriNet::try_new(ids, trs).ok()?, entry, exit, Vec::new()).ok()
}

/// Two-place net with `transitions` guarded alternatives between `p3` and `p4`.
pub(super) fn parallel_wf(transitions: u16) -> Option<WorkflowNet<u8, GuardTag>> {
    let (p3, p4) = p(3).zip(p(4))?;
    let trs: Vec<Transition<u8, GuardTag>> = (1..=transitions)
        .map(|raw| {
            Transition::try_atomic(
                t(raw + 1)?,
                vec![InputPort::dependency(p3, Some(g(raw)?))],
                vec![p4],
                4,
            )
            .ok()
        })
        .collect::<Option<_>>()?;
    WorkflowNet::try_new(PetriNet::try_new(vec![p3, p4], trs).ok()?, p3, p4, Vec::new()).ok()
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
            Transition::try_atomic(t(1)?, vec![InputPort::dependency(p1, None)], vec![p2, p4], 10)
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

pub(super) fn multi_mid_target_parent_wf(target_reps: usize) -> Option<WorkflowNet<u8, GuardTag>> {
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
        Transition::try_atomic(t(2)?, vec![InputPort::dependency(p2, None)], vec![p3], 2u8).ok()?;
    let net = PetriNet::try_new(vec![p1, p2, p3], vec![tr1, tr2]).ok()?;
    WorkflowNet::try_new(net, p1, p3, Vec::new()).ok()
}
