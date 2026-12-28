use core::hash::Hash;

use symbiote_context::{ContextId, ContextItemBytes, ContextStore};
use symbiote_event_log::{EventId, Proposal};
use symbiote_kernel::{
    CapabilityId, Command, ExecutionState, JobId, ROOT_SCOPE_ID, RevisionId, SessionId,
};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};

fn build_two_branch_join_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p_entry = PlaceId::const_new::<1>();
    let p_left = PlaceId::const_new::<2>();
    let p_right = PlaceId::const_new::<3>();
    let p_left_done = PlaceId::const_new::<4>();
    let p_right_done = PlaceId::const_new::<5>();
    let p_exit = PlaceId::const_new::<6>();
    WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p_entry, p_left, p_right, p_left_done, p_right_done, p_exit],
            vec![
                Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p_entry, None)],
                    vec![p_left, p_right],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?,
                Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p_left, None)],
                    vec![p_left_done],
                    CapabilityId::const_new::<2>(),
                )
                .ok()?,
                Transition::try_atomic(
                    TransitionId::const_new::<3>(),
                    vec![InputPort::dependency(p_right, None)],
                    vec![p_right_done],
                    CapabilityId::const_new::<3>(),
                )
                .ok()?,
                Transition::try_atomic(
                    TransitionId::const_new::<4>(),
                    vec![
                        InputPort::dependency(p_left_done, None),
                        InputPort::dependency(p_right_done, None),
                    ],
                    vec![p_exit],
                    CapabilityId::const_new::<4>(),
                )
                .ok()?,
            ],
        )
        .ok()?,
        p_entry,
        p_exit,
        Vec::new(),
    )
    .ok()
}

pub(super) fn build_two_branch_join_state<Item: Clone + Eq + Hash + ContextItemBytes>(
    store: &ContextStore<Item>,
    c1: ContextId,
    c2: ContextId,
) -> Option<ExecutionState> {
    let tag = GuardTag::const_new::<1>();
    let wf = build_two_branch_join_workflow()?;

    let mut state = ExecutionState::new();
    let cmds = [
        Command::StartSession {
            session: SessionId::const_new::<1>(),
            workflow: wf,
            initial_context_id: c1,
            entry_outcome: tag,
            run_salt: None,
        },
        Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: JobId::const_new::<1>(),
            transition: TransitionId::const_new::<1>(),
            selected_indices: vec![0],
        },
        Command::SubmitJob {
            job: JobId::const_new::<1>(),
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
        },
        Command::MarkRunning { job: JobId::const_new::<1>() },
        Command::ReportSuccess {
            job: JobId::const_new::<1>(),
            outcome: tag,
            output_context_id: c1,
            proposed_expansion: None,
        },
        Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: JobId::const_new::<2>(),
            transition: TransitionId::const_new::<2>(),
            selected_indices: vec![0],
        },
        Command::SubmitJob {
            job: JobId::const_new::<2>(),
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
        },
        Command::MarkRunning { job: JobId::const_new::<2>() },
        Command::ReportSuccess {
            job: JobId::const_new::<2>(),
            outcome: tag,
            output_context_id: c2,
            proposed_expansion: None,
        },
        Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: JobId::const_new::<3>(),
            transition: TransitionId::const_new::<3>(),
            selected_indices: vec![0],
        },
        Command::SubmitJob {
            job: JobId::const_new::<3>(),
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
        },
        Command::MarkRunning { job: JobId::const_new::<3>() },
        Command::ReportSuccess {
            job: JobId::const_new::<3>(),
            outcome: tag,
            output_context_id: c2,
            proposed_expansion: None,
        },
        Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: JobId::const_new::<4>(),
            transition: TransitionId::const_new::<4>(),
            selected_indices: vec![0, 0],
        },
        Command::SubmitJob {
            job: JobId::const_new::<4>(),
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
        },
        Command::MarkRunning { job: JobId::const_new::<4>() },
    ];
    for (seq, cmd) in (1u64..).zip(cmds) {
        drop(
            state
                .apply_with_contexts(Proposal::new(EventId::try_new(1, seq).ok()?, cmd), store)
                .ok()?,
        );
    }
    Some(state)
}

fn build_sibling_root_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let net = PetriNet::try_new(
        vec![p1, p2, p3, p4, p5],
        vec![
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3],
                CapabilityId::const_new::<1>(),
            )
            .ok()?,
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p4],
                CapabilityId::const_new::<2>(),
            )
            .ok()?,
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p4],
                CapabilityId::const_new::<3>(),
            )
            .ok()?,
            Transition::try_atomic(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p4, None)],
                vec![p5],
                CapabilityId::const_new::<4>(),
            )
            .ok()?,
        ],
    )
    .ok()?;
    WorkflowNet::try_new(net, p1, p5, Vec::new()).ok()
}

fn build_single_cap_child(cap: CapabilityId) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let tr = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2],
        cap,
    )
    .ok()?;
    let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
    WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
}

pub(super) fn seed_sibling_continuation_state(
    first_cap: CapabilityId,
    second_cap: CapabilityId,
    ctx_b: ContextId,
    tag_b: GuardTag,
) -> Option<(ExecutionState, EventId)> {
    let root_wf = build_sibling_root_workflow()?;
    let first_child = build_single_cap_child(first_cap)?;
    let second_child = build_single_cap_child(second_cap)?;
    let g1 = GuardTag::const_new::<1>();
    let ctx1 = ContextId::const_new::<1>();
    let mut state = ExecutionState::new();
    let mut seq = 1u64;
    let mut step = |cmd: Command| -> Option<EventId> {
        let eid = EventId::try_new(1, seq).ok()?;
        seq += 1;
        state.apply(Proposal::new(eid, cmd)).ok().map(|acc| acc.id())
    };
    let _ = step(Command::StartSession {
        session: SessionId::const_new::<1>(),
        workflow: root_wf,
        initial_context_id: ctx1,
        entry_outcome: g1,
        run_salt: None,
    })?;
    for (job, tr, ctx) in [
        (JobId::const_new::<1>(), TransitionId::const_new::<1>(), ctx1),
        (JobId::const_new::<2>(), TransitionId::const_new::<2>(), ContextId::const_new::<2>()),
        (JobId::const_new::<3>(), TransitionId::const_new::<3>(), ContextId::const_new::<3>()),
    ] {
        let _ = step(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job,
            transition: tr,
            selected_indices: vec![0],
        })?;
        let _ = step(Command::SubmitJob {
            job,
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
        })?;
        let _ = step(Command::MarkRunning { job })?;
        let _ = step(Command::ReportSuccess {
            job,
            outcome: g1,
            output_context_id: ctx,
            proposed_expansion: None,
        })?;
    }
    let first_job = JobId::const_new::<4>();
    let second_job = JobId::const_new::<5>();
    for job in [first_job, second_job] {
        let _ = step(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job,
            transition: TransitionId::const_new::<4>(),
            selected_indices: vec![0],
        })?;
        let _ = step(Command::SubmitJob {
            job,
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
        })?;
        let _ = step(Command::MarkRunning { job })?;
    }
    let first_res = step(Command::ReportSuccess {
        job: first_job,
        outcome: g1,
        output_context_id: ContextId::const_new::<10>(),
        proposed_expansion: Some(first_child),
    })?;
    let second_res = step(Command::ReportSuccess {
        job: second_job,
        outcome: tag_b,
        output_context_id: ctx_b,
        proposed_expansion: Some(second_child),
    })?;
    let _ = step(Command::AdmitSplice {
        scope: ROOT_SCOPE_ID,
        source_result_event: first_res,
        new_revision: RevisionId::const_new::<2>(),
    })?;
    let _ = step(Command::AdmitSplice {
        scope: ROOT_SCOPE_ID,
        source_result_event: second_res,
        new_revision: RevisionId::const_new::<3>(),
    })?;
    Some((state, second_res))
}
