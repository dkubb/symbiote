use symbiote_context::ContextId;
use symbiote_event_log::{EventId, Proposal};
use symbiote_kernel::{
    CapabilityId, Command, ExecutionState, JobId, ROOT_SCOPE_ID, ScopeInstanceId, SessionId,
};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};

pub(super) fn apply_all(commands: Vec<Command>) -> Option<ExecutionState> {
    commands.into_iter().enumerate().try_fold(ExecutionState::new(), |mut state, (idx, cmd)| {
        EventId::try_new(1, (idx as u64) + 1)
            .ok()
            .and_then(|eid| state.apply(Proposal::new(eid, cmd)).ok())
            .map(|_| state)
    })
}

pub(super) fn single_atomic_workflow(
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

pub(super) fn single_composite_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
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

pub(super) fn parallel_workflow(
    branch_count: usize,
) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let entry = PlaceId::const_new::<1>();
    let exit = PlaceId::const_new::<2>();
    let mut places = vec![entry, exit];
    let mut branch_in = Vec::with_capacity(branch_count);
    let mut branch_out = Vec::with_capacity(branch_count);
    for idx in 0..branch_count {
        let pin_raw = u16::try_from(idx * 2 + 3).ok();
        let pout_raw = u16::try_from(idx * 2 + 4).ok();
        let pair = pin_raw
            .and_then(|v| PlaceId::try_new(v).ok())
            .zip(pout_raw.and_then(|v| PlaceId::try_new(v).ok()));
        let (pin, pout) = pair.unwrap_or((entry, exit));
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
                .and_then(|v| TransitionId::try_new(v).ok())
                .zip(
                    u16::try_from(branch_count + 1 - idx)
                        .ok()
                        .and_then(|v| CapabilityId::try_new(v).ok()),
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
    let join = u16::try_from(branch_count + 2)
        .ok()
        .and_then(|v| TransitionId::try_new(v).ok())
        .and_then(|tid| {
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

pub(super) fn build_parallel_state(branches: usize, submit_count: usize) -> Option<ExecutionState> {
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
            let pair = JobId::try_new((idx as u64) + 2)
                .ok()
                .zip(u16::try_from(idx + 2).ok().and_then(|v| TransitionId::try_new(v).ok()));
            let (job, transition) =
                pair.unwrap_or((JobId::const_new::<2>(), TransitionId::const_new::<2>()));
            cmds.push(Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job,
                transition,
                selected_indices: vec![0],
            });
        }
        for idx in 0..submit_count.min(branches) {
            let job = JobId::try_new((idx as u64) + 2).unwrap_or(JobId::const_new::<2>());
            cmds.push(Command::SubmitJob {
                job,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
            });
        }
        apply_all(cmds)
    })
}

pub(super) fn guarded_with_sibling(
    sibling_is_composite: bool,
) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let t_fork = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p3],
        CapabilityId::const_new::<1>(),
    )
    .ok();
    let t_guarded = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, Some(GuardTag::const_new::<99>()))],
        vec![p4],
        CapabilityId::const_new::<2>(),
    )
    .ok();
    let t_sibling = if sibling_is_composite {
        single_atomic_workflow(CapabilityId::const_new::<7>(), None).and_then(|child| {
            Transition::try_composite(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p5],
                child,
            )
            .ok()
        })
    } else {
        Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p3, None)],
            vec![p5],
            CapabilityId::const_new::<3>(),
        )
        .ok()
    };
    let t_join = Transition::try_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
        vec![p6],
        CapabilityId::const_new::<4>(),
    )
    .ok();
    t_fork
        .zip(t_guarded)
        .zip(t_sibling.zip(t_join))
        .and_then(|((f, g), (s, j))| {
            PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![f, g, s, j]).ok()
        })
        .and_then(|net| WorkflowNet::try_new(net, p1, p6, Vec::new()).ok())
}

pub(super) fn build_ready_work_state(mode: u8) -> Option<ExecutionState> {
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

fn enlarged_generator_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p_loop = PlaceId::const_new::<2>();
    let p2 = PlaceId::const_new::<3>();
    let p3 = PlaceId::const_new::<4>();
    let mut gen_outputs = Vec::with_capacity(64);
    gen_outputs.push(p_loop);
    gen_outputs.resize(64, p2);
    let t_start = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p_loop],
        CapabilityId::const_new::<1>(),
    )
    .ok();
    let t_gen = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p_loop, None)],
        gen_outputs,
        CapabilityId::const_new::<2>(),
    )
    .ok();
    let t_work = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p2, None)],
        vec![p3],
        CapabilityId::const_new::<3>(),
    )
    .ok();
    t_start
        .zip(t_gen)
        .zip(t_work)
        .and_then(|((s, g), w)| PetriNet::try_new(vec![p1, p_loop, p2, p3], vec![s, g, w]).ok())
        .and_then(|net| WorkflowNet::try_new(net, p1, p3, Vec::new()).ok())
}

pub(super) fn build_enlarged_created_state(work_jobs: usize) -> Option<ExecutionState> {
    let workflow = enlarged_generator_workflow()?;
    let ctx = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let mut state = ExecutionState::with_max_events(work_jobs.saturating_add(16_384));
    let mut seq: u64 = 0;
    let mut apply_cmd = |cmd: Command| -> Option<()> {
        seq += 1;
        let eid = EventId::try_new(1, seq).ok()?;
        drop(state.apply(Proposal::new(eid, cmd)).ok()?);
        Some(())
    };

    apply_cmd(Command::StartSession {
        session: SessionId::const_new::<1>(),
        workflow,
        initial_context_id: ctx,
        entry_outcome: tag,
        run_salt: None,
    })?;

    let mut next_job_id: u64 = 1;
    let start_job = JobId::const_new::<1>();
    for cmd in [
        Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: start_job,
            transition: TransitionId::const_new::<1>(),
            selected_indices: vec![0],
        },
        Command::SubmitJob {
            job: start_job,
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
        },
        Command::MarkRunning { job: start_job },
        Command::ReportSuccess {
            job: start_job,
            outcome: tag,
            output_context_id: ctx,
            proposed_expansion: None,
        },
    ] {
        apply_cmd(cmd)?;
    }

    let mut created_work: usize = 0;
    let mut first_work_job: Option<JobId> = None;
    while created_work < work_jobs {
        next_job_id += 1;
        let gen_job = JobId::try_new(next_job_id).ok()?;
        for cmd in [
            Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job: gen_job,
                transition: TransitionId::const_new::<2>(),
                selected_indices: vec![0],
            },
            Command::SubmitJob {
                job: gen_job,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
            },
            Command::MarkRunning { job: gen_job },
            Command::ReportSuccess {
                job: gen_job,
                outcome: tag,
                output_context_id: ctx,
                proposed_expansion: None,
            },
        ] {
            apply_cmd(cmd)?;
        }

        let batch = (work_jobs - created_work).min(63);
        for remaining_in_batch in (0..batch).rev() {
            next_job_id += 1;
            let work_job = JobId::try_new(next_job_id).ok()?;
            if first_work_job.is_none() {
                first_work_job = Some(work_job);
            }
            apply_cmd(Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job: work_job,
                transition: TransitionId::const_new::<3>(),
                selected_indices: vec![remaining_in_batch],
            })?;
            created_work += 1;
        }
    }
    apply_cmd(Command::SubmitJob {
        job: first_work_job?,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    Some(state)
}
