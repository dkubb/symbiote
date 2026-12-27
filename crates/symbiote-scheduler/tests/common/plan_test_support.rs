//! Shared execution-state builders used by both `symbiote-scheduler` unit and property tests.

use symbiote_context::ContextId;
use symbiote_event_log::{EventId, Proposal};
use symbiote_kernel::{
    CapabilityId, Command, ExecutionState, JobId, ROOT_SCOPE_ID, ScopeInstanceId, SessionId,
};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};

pub(crate) fn apply_all(commands: Vec<Command>) -> Option<ExecutionState> {
    commands.into_iter().enumerate().try_fold(ExecutionState::new(), |mut state, (idx, cmd)| {
        EventId::try_new(1, (idx as u64) + 1)
            .ok()
            .and_then(|eid| state.apply(Proposal::new(eid, cmd)).ok())
            .map(|_| state)
    })
}

pub(crate) fn single_atomic_workflow(
    cap: CapabilityId,
    guard: Option<GuardTag>,
) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let t1 = TransitionId::const_new::<1>();
    Transition::try_atomic(t1, vec![InputPort::dependency(p1, guard)], vec![p2], cap)
        .ok()
        .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
        .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
}

fn single_composite_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    single_atomic_workflow(CapabilityId::const_new::<2>(), None)
        .and_then(|child| {
            Transition::try_composite(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                child,
            )
            .ok()
        })
        .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
        .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
}

fn parallel_workflow(branch_count: usize) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let entry = PlaceId::const_new::<1>();
    let exit = PlaceId::const_new::<2>();
    let mut places = vec![entry, exit];
    let mut branch_in = Vec::with_capacity(branch_count);
    let mut branch_out = Vec::with_capacity(branch_count);
    for idx in 0..branch_count {
        let pin_raw = u16::try_from(idx * 2 + 3).ok();
        let pout_raw = u16::try_from(idx * 2 + 4).ok();
        let pair =
            pin_raw.and_then(PlaceId::try_from_u16).zip(pout_raw.and_then(PlaceId::try_from_u16));
        let (pin, pout) = pair?;
        places.push(pin);
        places.push(pout);
        branch_in.push(pin);
        branch_out.push(pout);
    }

    let fork = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(entry, None)],
        branch_in.clone(),
        CapabilityId::const_new::<1>(),
    )
    .ok();
    let branches: Option<Vec<_>> = branch_in
        .iter()
        .zip(branch_out.iter())
        .enumerate()
        .map(|(idx, (&pin, &pout))| {
            u16::try_from(idx + 2)
                .ok()
                .and_then(TransitionId::try_from_u16)
                .zip(
                    u16::try_from(branch_count + 1 - idx).ok().and_then(CapabilityId::try_from_u16),
                )
                .and_then(|(tid, cap)| {
                    Transition::try_atomic(
                        tid,
                        vec![InputPort::dependency(pin, None)],
                        vec![pout],
                        cap,
                    )
                    .ok()
                })
        })
        .collect();
    let join =
        u16::try_from(branch_count + 2).ok().and_then(TransitionId::try_from_u16).and_then(|tid| {
            let inputs = branch_out.into_iter().map(|p| InputPort::dependency(p, None)).collect();
            Transition::try_atomic(tid, inputs, vec![exit], CapabilityId::const_new::<2>()).ok()
        });

    fork.zip(branches)
        .zip(join)
        .and_then(|((f, mut bs), j)| {
            let mut transitions = Vec::with_capacity(bs.len() + 2);
            transitions.push(f);
            transitions.append(&mut bs);
            transitions.push(j);
            PetriNet::try_new(places, transitions).ok()
        })
        .and_then(|net| WorkflowNet::try_new(net, entry, exit, Vec::new()).ok())
}

pub(crate) fn build_parallel_state(branches: usize, submit_count: usize) -> Option<ExecutionState> {
    let ctx = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    parallel_workflow(branches).and_then(|wf| {
        let mut cmds = vec![
            Command::StartSession {
                session: SessionId::const_new::<1>(),
                workflow: wf,
                initial_context_id: ctx,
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
                output_context_id: ctx,
                proposed_expansion: None,
            },
        ];
        for idx in 0..branches {
            let job = JobId::try_from_u64((idx as u64) + 2)?;
            let transition = u16::try_from(idx + 2).ok().and_then(TransitionId::try_from_u16)?;
            cmds.push(Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job,
                transition,
                selected_indices: vec![0],
            });
        }
        for idx in 0..submit_count.min(branches) {
            let job = JobId::try_from_u64((idx as u64) + 2)?;
            cmds.push(Command::SubmitJob {
                job,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
            });
        }
        apply_all(cmds)
    })
}

pub(crate) fn build_ready_work_state(mode: u8) -> Option<ExecutionState> {
    let ctx = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let start = |workflow| Command::StartSession {
        session: SessionId::const_new::<1>(),
        workflow,
        initial_context_id: ctx,
        entry_outcome: tag,
        run_salt: None,
    };
    match mode {
        0 => Some(ExecutionState::new()),
        1 => {
            single_atomic_workflow(CapabilityId::const_new::<1>(), Some(GuardTag::const_new::<2>()))
                .and_then(|workflow| apply_all(vec![start(workflow)]))
        }
        2 => single_atomic_workflow(CapabilityId::const_new::<1>(), None)
            .and_then(|workflow| apply_all(vec![start(workflow)])),
        3 => single_composite_workflow().and_then(|workflow| apply_all(vec![start(workflow)])),
        4 => single_composite_workflow().and_then(|workflow| {
            let child_scope = ScopeInstanceId::const_new::<2>();
            apply_all(vec![
                start(workflow),
                Command::EnterComposite {
                    parent_scope: ROOT_SCOPE_ID,
                    child_scope,
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                    entry_context_id: ctx,
                },
                Command::CreateJob {
                    scope: child_scope,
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
                    output_context_id: ctx,
                    proposed_expansion: None,
                },
            ])
        }),
        _ => single_atomic_workflow(CapabilityId::const_new::<1>(), None)
            .zip(single_atomic_workflow(CapabilityId::const_new::<2>(), None))
            .and_then(|(workflow, exp)| {
                apply_all(vec![
                    start(workflow),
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
                        output_context_id: ctx,
                        proposed_expansion: Some(exp),
                    },
                ])
            }),
    }
}
