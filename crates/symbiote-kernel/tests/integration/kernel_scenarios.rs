//! Behavioral integration tests bound 1:1 to `spec/features/kernel.feature`.

#![forbid(unsafe_code)]

use std::error::Error;

use symbiote_context::{Context, ContextError, ContextId, ContextStore, MAX_CONTEXT_ITEMS};
use symbiote_event_log::{
    Accepted, CausalDepth, CausalRecord, DiagnosticTimestamp, EventId, EventLog, Proposal, Refusal,
};
use symbiote_kernel::{
    CapabilityId, Command, CompositeEntryRejectionReason, ExecutionState, Fact, FailureKind,
    INITIAL_REVISION_ID, JobId, JobPhase, JobRecord, KernelError, KernelToken, ROOT_SCOPE_ID,
    RetrySafetyEvidence, RetryWitnessId, RevisionId, ScopeDrainState, ScopeInstanceId,
    ScopeOutputState, SessionId, SpliceAdmissibility, SpliceRejectionReason,
};
use symbiote_petri::{
    FireError, GuardTag, InputPort, PetriNet, PlaceId, PortKind, SpliceError, Transition,
    TransitionId, WorkflowNet,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

struct Driver {
    state: ExecutionState,
    next_seq: u64,
}

impl Driver {
    fn new() -> Self {
        Self { state: ExecutionState::new(), next_seq: 1 }
    }

    fn next_id(&mut self) -> TestResult<EventId> {
        let id = EventId::try_new(1, self.next_seq)?;
        self.next_seq += 1;
        Ok(id)
    }

    fn ok(&mut self, command: Command) -> TestResult<Accepted<Fact>> {
        let id = self.next_id()?;
        Ok(self.state.apply(Proposal::new(id, command))?)
    }

    fn reject(&mut self, command: Command) -> TestResult<Refusal<KernelError>> {
        let id = self.next_id()?;
        match self.state.apply(Proposal::new(id, command)) {
            Ok(_) => Err("expected refusal".into()),
            Err(refusal) => Ok(refusal),
        }
    }

    fn start(
        &mut self,
        session: u64,
        workflow: WorkflowNet<CapabilityId, GuardTag>,
        ctx: ContextId,
        outcome: GuardTag,
    ) -> TestResult<Accepted<Fact>> {
        self.ok(Command::StartSession {
            session: SessionId::try_from_u64(session).ok_or("invalid SessionId")?,
            workflow,
            initial_context_id: ctx,
            entry_outcome: outcome,
            run_salt: None,
        })
    }

    fn run_atomic(
        &mut self,
        scope: ScopeInstanceId,
        job: JobId,
        transition: TransitionId,
        selected_indices: Vec<usize>,
        outcome: GuardTag,
        output_context_id: ContextId,
    ) -> TestResult<Accepted<Fact>> {
        self.ok(Command::CreateJob { scope, job, transition, selected_indices })?;
        self.ok(Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None })?;
        self.ok(Command::MarkRunning { job })?;
        self.ok(Command::ReportSuccess {
            job,
            outcome,
            output_context_id,
            proposed_expansion: None,
        })
    }
}

fn ev(producer: u16, seq: u64) -> TestResult<EventId> {
    Ok(EventId::try_new(producer, seq)?)
}

fn single_atomic_workflow(
    cap: CapabilityId,
    guard: Option<GuardTag>,
) -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let t1 = TransitionId::const_new::<1>();
    let tr = Transition::try_atomic(t1, vec![InputPort::dependency(p1, guard)], vec![p2], cap)?;
    let net = PetriNet::try_new(vec![p1, p2], vec![tr])?;
    Ok(WorkflowNet::try_new(net, p1, p2, Vec::new())?)
}

fn parallel_two_branch_workflow() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let tr0 = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p3],
        CapabilityId::const_new::<1>(),
    )?;
    let tr1 = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, None)],
        vec![p4],
        CapabilityId::const_new::<2>(),
    )?;
    let tr2 = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p3, None)],
        vec![p5],
        CapabilityId::const_new::<3>(),
    )?;
    let tr3 = Transition::try_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
        vec![p6],
        CapabilityId::const_new::<4>(),
    )?;
    let net = PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![tr0, tr1, tr2, tr3])?;
    Ok(WorkflowNet::try_new(net, p1, p6, Vec::new())?)
}

fn three_branch_join_workflow() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let p7 = PlaceId::const_new::<7>();
    let p8 = PlaceId::const_new::<8>();
    let cap_a = CapabilityId::const_new::<1>();
    let cap_b = CapabilityId::const_new::<2>();
    let tr_fan = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p3, p4],
        cap_a,
    )?;
    let tr_l = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, None)],
        vec![p5],
        cap_a,
    )?;
    let tr_r = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p3, None)],
        vec![p6],
        cap_a,
    )?;
    let tr_c = Transition::try_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(p4, None)],
        vec![p7],
        cap_a,
    )?;
    let tr_join = Transition::try_atomic(
        TransitionId::const_new::<5>(),
        vec![
            InputPort::dependency(p5, None),
            InputPort::dependency(p6, None),
            InputPort::control(p7, None),
        ],
        vec![p8],
        cap_b,
    )?;
    let net = PetriNet::try_new(
        vec![p1, p2, p3, p4, p5, p6, p7, p8],
        vec![tr_fan, tr_l, tr_r, tr_c, tr_join],
    )?;
    Ok(WorkflowNet::try_new(net, p1, p8, Vec::new())?)
}

fn composite_parent_workflow() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let child_wf = single_atomic_workflow(CapabilityId::const_new::<50>(), None)?;
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let dup = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p2],
        CapabilityId::const_new::<1>(),
    )?;
    let comp = Transition::try_composite(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, None)],
        vec![p3],
        child_wf,
    )?;
    let join = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p3, None), InputPort::dependency(p3, None)],
        vec![p4],
        CapabilityId::const_new::<2>(),
    )?;
    let net = PetriNet::try_new(vec![p1, p2, p3, p4], vec![dup, comp, join])?;
    Ok(WorkflowNet::try_new(net, p1, p4, Vec::new())?)
}

fn full_scenario_workflow() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let child_wf = single_atomic_workflow(CapabilityId::const_new::<20>(), None)?;
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let p7 = PlaceId::const_new::<7>();
    let p8 = PlaceId::const_new::<8>();
    let tr1 = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p3, p4],
        CapabilityId::const_new::<1>(),
    )?;
    let tr2 = Transition::try_composite(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, None)],
        vec![p5],
        child_wf,
    )?;
    let tr3 = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p3, None)],
        vec![p6],
        CapabilityId::const_new::<3>(),
    )?;
    let tr4 = Transition::try_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(p4, None)],
        vec![p7],
        CapabilityId::const_new::<4>(),
    )?;
    let tr5 = Transition::try_atomic(
        TransitionId::const_new::<5>(),
        vec![InputPort::dependency(p5, None), InputPort::dependency(p6, None)],
        vec![p8],
        CapabilityId::const_new::<5>(),
    )?;
    let net =
        PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6, p7, p8], vec![tr1, tr2, tr3, tr4, tr5])?;
    Ok(WorkflowNet::try_new(net, p1, p8, vec![p7])?)
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-01`).
#[test]
fn kernel_01_start_session_and_lowered_atomic_lifecycle() -> TestResult {
    let wf = single_atomic_workflow(CapabilityId::const_new::<10>(), None)?;
    let mut state = ExecutionState::new();
    let ctx1 = ContextId::const_new::<1>();
    let ctx2 = ContextId::const_new::<2>();
    let ok_tag = GuardTag::const_new::<1>();
    let job1 = JobId::const_new::<1>();
    let t1 = TransitionId::const_new::<1>();

    state.apply(Proposal::with_diagnostic(
        ev(1, 1)?,
        Command::StartSession {
            session: SessionId::const_new::<7>(),
            workflow: wf,
            initial_context_id: ctx1,
            entry_outcome: ok_tag,
            run_salt: None,
        },
        DiagnosticTimestamp::new(12_345),
    ))?;
    assert_eq!(state.view().session_id(), Some(SessionId::const_new::<7>()));
    assert_eq!(state.view().admission_count(), 0);
    assert!(!state.view().is_root_exited());
    assert_eq!(state.view().ready_atomic_transitions().len(), 1);
    assert_eq!(state.view().ready_atomic_transitions()[0].selected_indices, vec![0]);

    let created = state.apply(Proposal::new(
        ev(1, 2)?,
        Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: job1,
            transition: t1,
            selected_indices: vec![0],
        },
    ))?;
    assert_eq!(created.depth(), CausalDepth::const_new::<1>());
    assert!(matches!(
        created.payload(),
        Fact::JobCreated {
            scope,
            revision,
            job,
            transition,
            input_tokens,
            ..
        } if *scope == ROOT_SCOPE_ID
            && *revision == INITIAL_REVISION_ID
            && *job == job1
            && *transition == t1
            && input_tokens.len() == 1
            && input_tokens[0].0 == PortKind::Dependency
    ));
    assert_eq!(state.view().created_jobs().len(), 1);

    state.apply(Proposal::new(
        ev(1, 3)?,
        Command::SubmitJob { job: job1, deadline_epoch_ms: None, producer_descriptor_id: None },
    ))?;
    assert_eq!(state.view().admission_count(), 1);
    assert_eq!(state.view().created_jobs().len(), 0);

    state.apply(Proposal::new(ev(1, 4)?, Command::MarkRunning { job: job1 }))?;
    assert_eq!(state.view().admission_count(), 1);

    state.apply(Proposal::new(
        ev(1, 5)?,
        Command::ReportSuccess {
            job: job1,
            outcome: ok_tag,
            output_context_id: ctx2,
            proposed_expansion: None,
        },
    ))?;
    assert_eq!(state.view().admission_count(), 0);
    assert!(state.view().is_root_exited());
    assert_eq!(state.view().root_exit_tokens().len(), 1);
    assert_eq!(*state.view().root_exit_tokens()[0].data(), ctx2);
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-02`).
#[test]
fn kernel_02_refusals_leave_state_unchanged_and_consume_event_ids() -> TestResult {
    let wf =
        single_atomic_workflow(CapabilityId::const_new::<1>(), Some(GuardTag::const_new::<1>()))?;
    let mut state = ExecutionState::new();
    let t1 = TransitionId::const_new::<1>();
    let job1 = JobId::const_new::<1>();

    assert_eq!(
        state.apply(Proposal::new(
            ev(1, 1)?,
            Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job: job1,
                transition: t1,
                selected_indices: vec![0],
            },
        )),
        Err(Refusal::DomainRejected(KernelError::SessionNotStarted))
    );
    assert!(state.event_log().contains_rejected(ev(1, 1)?));
    assert_eq!(
        state.apply(Proposal::new(
            ev(1, 1)?,
            Command::StartSession {
                session: SessionId::const_new::<1>(),
                workflow: wf.clone(),
                initial_context_id: ContextId::const_new::<1>(),
                entry_outcome: GuardTag::const_new::<1>(),
                run_salt: None,
            },
        )),
        Err(Refusal::RepeatedRejectedId(ev(1, 1)?))
    );

    state.apply(Proposal::new(
        ev(1, 2)?,
        Command::StartSession {
            session: SessionId::const_new::<1>(),
            workflow: wf.clone(),
            initial_context_id: ContextId::const_new::<1>(),
            entry_outcome: GuardTag::const_new::<2>(),
            run_salt: None,
        },
    ))?;
    assert_eq!(
        state.apply(Proposal::new(
            ev(1, 2)?,
            Command::SubmitJob { job: job1, deadline_epoch_ms: None, producer_descriptor_id: None }
        )),
        Err(Refusal::RepeatedAcceptedId(ev(1, 2)?))
    );
    assert!(!state.event_log().contains_rejected(ev(1, 2)?));
    let start = |sid, cid, workflow| Command::StartSession {
        session: sid,
        workflow,
        initial_context_id: cid,
        entry_outcome: GuardTag::const_new::<1>(),
        run_salt: None,
    };
    assert_eq!(
        state.apply(Proposal::new(
            ev(1, 3)?,
            start(SessionId::const_new::<1>(), ContextId::const_new::<2>(), wf.clone())
        )),
        Err(Refusal::DomainRejected(KernelError::SessionAlreadyStarted))
    );
    assert_eq!(
        state.apply(Proposal::new(
            ev(1, 4)?,
            start(SessionId::const_new::<2>(), ContextId::const_new::<1>(), wf.clone())
        )),
        Err(Refusal::DomainRejected(KernelError::ContextOwnedByAnotherSession {
            context_id: ContextId::const_new::<1>(),
            owner: SessionId::const_new::<1>(),
            requester: SessionId::const_new::<2>(),
        }))
    );

    let mut bounded =
        ExecutionState::with_max_events(symbiote_event_log::EventCapacity::const_new::<1>());
    bounded.apply(Proposal::new(
        ev(1, 1)?,
        start(SessionId::const_new::<1>(), ContextId::const_new::<1>(), wf),
    ))?;
    assert_eq!(
        bounded.apply(Proposal::new(
            ev(1, 2)?,
            Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job: job1,
                transition: t1,
                selected_indices: vec![0],
            },
        )),
        Err(Refusal::CapacityExceeded)
    );
    Ok(())
}

#[test]
fn kernel_02_petri_and_scope_boundary_rejections() -> TestResult {
    let wf =
        single_atomic_workflow(CapabilityId::const_new::<1>(), Some(GuardTag::const_new::<1>()))?;
    let mut d = Driver::new();
    let t1 = TransitionId::const_new::<1>();
    let job1 = JobId::const_new::<1>();
    d.start(1, wf, ContextId::const_new::<1>(), GuardTag::const_new::<2>())?;

    assert_eq!(
        d.reject(Command::CreateJob {
            scope: ScopeInstanceId::const_new::<99>(),
            job: job1,
            transition: t1,
            selected_indices: vec![0],
        })?,
        Refusal::DomainRejected(KernelError::UnknownScope(ScopeInstanceId::const_new::<99>()))
    );
    assert_eq!(
        d.reject(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: job1,
            transition: TransitionId::const_new::<9>(),
            selected_indices: vec![0],
        })?,
        Refusal::DomainRejected(KernelError::Petri(FireError::UnknownTransition(
            TransitionId::const_new::<9>()
        )))
    );
    assert_eq!(
        d.reject(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: job1,
            transition: t1,
            selected_indices: vec![],
        })?,
        Refusal::DomainRejected(KernelError::Petri(FireError::InputArityMismatch {
            expected: 1,
            actual: 0,
        }))
    );
    assert_eq!(
        d.reject(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: job1,
            transition: t1,
            selected_indices: vec![5],
        })?,
        Refusal::DomainRejected(KernelError::Petri(FireError::TokenIndexOutOfBounds {
            place: PlaceId::const_new::<1>(),
            index: 5,
            available: 1,
        }))
    );
    assert_eq!(
        d.reject(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: job1,
            transition: t1,
            selected_indices: vec![0],
        })?,
        Refusal::DomainRejected(KernelError::Petri(FireError::GuardMismatch {
            place: PlaceId::const_new::<1>(),
            port_index: 0,
        }))
    );
    assert_eq!(
        d.reject(Command::ExitComposite { child_scope: ROOT_SCOPE_ID, exit_token_index: 0 })?,
        Refusal::DomainRejected(KernelError::CannotExitRootScope)
    );
    Ok(())
}

fn build_join_state(
    wf: &WorkflowNet<CapabilityId, GuardTag>,
    ctx_shared: ContextId,
    ctx_left: ContextId,
    ctx_right: ContextId,
    ctrl_ctx: ContextId,
    join_job_id: JobId,
) -> TestResult<ExecutionState> {
    let g1 = GuardTag::const_new::<1>();
    let mut d = Driver::new();
    d.start(1, wf.clone(), ctx_shared, g1)?;
    for (tr_id, jid, out_ctx) in [
        (TransitionId::const_new::<1>(), JobId::const_new::<1>(), ctx_shared),
        (TransitionId::const_new::<2>(), JobId::const_new::<2>(), ctx_left),
        (TransitionId::const_new::<3>(), JobId::const_new::<3>(), ctx_right),
        (TransitionId::const_new::<4>(), JobId::const_new::<4>(), ctrl_ctx),
    ] {
        d.run_atomic(ROOT_SCOPE_ID, jid, tr_id, vec![0], g1, out_ctx)?;
    }
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: join_job_id,
        transition: TransitionId::const_new::<5>(),
        selected_indices: vec![0, 0, 0],
    })?;
    Ok(d.state)
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-03`).
#[test]
fn kernel_03_effective_input_joins_dependency_ports_only() -> TestResult {
    let join_wf = three_branch_join_workflow()?;
    let mut store: ContextStore<u64> = ContextStore::new();
    let ctx_shared = store.intern(Context::try_new(vec![10, 20])?)?;
    let ctx_left = store.intern(Context::try_new(vec![10, 20, 31])?)?;
    let ctx_right = store.intern(Context::try_new(vec![10, 20, 42])?)?;
    let ctx_ctrl_a = store.intern(Context::try_new(vec![999])?)?;
    let ctx_ctrl_b = store.intern(Context::try_new(vec![888, 777])?)?;

    let s1 = build_join_state(
        &join_wf,
        ctx_shared,
        ctx_left,
        ctx_right,
        ctx_ctrl_a,
        JobId::const_new::<100>(),
    )?;
    let s2 = build_join_state(
        &join_wf,
        ctx_shared,
        ctx_left,
        ctx_right,
        ctx_ctrl_b,
        JobId::const_new::<200>(),
    )?;

    let eff1 = s1.derive_effective_input(JobId::const_new::<100>(), &store)?;
    let eff2 = s2.derive_effective_input(JobId::const_new::<200>(), &store)?;
    assert_eq!(eff1, eff2);
    assert_eq!(*eff1.capability(), CapabilityId::const_new::<2>());
    assert_eq!(eff1.context().items(), &[10, 20, 31, 42]);

    assert_eq!(
        s1.derive_effective_input(JobId::const_new::<999>(), &store),
        Err(KernelError::UnknownJob(JobId::const_new::<999>()))
    );

    let empty_store: ContextStore<u64> = ContextStore::new();
    assert_eq!(
        s1.derive_effective_input(JobId::const_new::<100>(), &empty_store),
        Err(KernelError::MissingContext(ctx_left))
    );

    let mut big_store: ContextStore<u64> = ContextStore::new();
    let big_a = big_store.intern(Context::try_new(vec![1u64; MAX_CONTEXT_ITEMS])?)?;
    let big_b = big_store.intern(Context::try_new(vec![2u64; 10])?)?;
    let big_state =
        build_join_state(&join_wf, big_a, big_a, big_b, big_a, JobId::const_new::<5>())?;
    assert_eq!(
        big_state.derive_effective_input(JobId::const_new::<5>(), &big_store),
        Err(KernelError::Context(ContextError::LimitExceeded))
    );
    Ok(())
}

#[test]
fn kernel_03_control_only_effective_input_and_duplicate_token_rejection() -> TestResult {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let g1 = GuardTag::const_new::<1>();
    let g2 = GuardTag::const_new::<2>();
    let tr_ctrl = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::control(p1, Some(g1))],
        vec![p2],
        CapabilityId::const_new::<3>(),
    )?;
    let tr_dup = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p1, Some(g2)), InputPort::dependency(p1, Some(g2))],
        vec![p2],
        CapabilityId::const_new::<4>(),
    )?;
    let wf = WorkflowNet::try_new(
        PetriNet::try_new(vec![p1, p2], vec![tr_ctrl, tr_dup])?,
        p1,
        p2,
        Vec::new(),
    )?;

    let store: ContextStore<u64> = ContextStore::new();
    let mut ctrl = Driver::new();
    ctrl.start(1, wf.clone(), ContextId::const_new::<1>(), g1)?;
    ctrl.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: JobId::const_new::<1>(),
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    assert!(
        ctrl.state.derive_effective_input(JobId::const_new::<1>(), &store)?.context().is_empty()
    );

    let mut dup = Driver::new();
    dup.start(1, wf, ContextId::const_new::<1>(), g2)?;
    assert_eq!(
        dup.reject(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: JobId::const_new::<1>(),
            transition: TransitionId::const_new::<2>(),
            selected_indices: vec![0, 0],
        })?,
        Refusal::DomainRejected(KernelError::Petri(FireError::DuplicateTokenSelection {
            place: p1,
            index: 0,
        }))
    );
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-04`).
#[test]
fn kernel_04_composite_enter_exit_and_concurrent_scope_isolation() -> TestResult {
    let mut d = Driver::new();
    let tag = GuardTag::const_new::<1>();
    let ctx1 = ContextId::const_new::<1>();
    let ctx2 = ContextId::const_new::<2>();
    let ctx3 = ContextId::const_new::<3>();
    let scope2 = ScopeInstanceId::const_new::<2>();
    let scope3 = ScopeInstanceId::const_new::<3>();
    let t1 = TransitionId::const_new::<1>();
    let t2 = TransitionId::const_new::<2>();
    let t3 = TransitionId::const_new::<3>();

    d.start(1, composite_parent_workflow()?, ctx1, tag)?;
    d.run_atomic(ROOT_SCOPE_ID, JobId::const_new::<1>(), t1, vec![0], tag, ctx1)?;
    assert_eq!(d.state.view().ready_composite_entries().len(), 1);

    d.ok(Command::EnterComposite {
        parent_scope: ROOT_SCOPE_ID,
        child_scope: scope2,
        transition: t2,
        selected_indices: vec![0],
        entry_context_id: ctx1,
    })?;
    d.ok(Command::EnterComposite {
        parent_scope: ROOT_SCOPE_ID,
        child_scope: scope3,
        transition: t2,
        selected_indices: vec![0],
        entry_context_id: ctx1,
    })?;

    d.run_atomic(scope2, JobId::const_new::<2>(), t1, vec![0], tag, ctx2)?;
    d.run_atomic(scope3, JobId::const_new::<3>(), t1, vec![0], tag, ctx3)?;
    assert_eq!(d.state.view().ready_composite_exits(), vec![(scope2, 0), (scope3, 0)]);

    d.ok(Command::ExitComposite { child_scope: scope2, exit_token_index: 0 })?;
    d.ok(Command::ExitComposite { child_scope: scope3, exit_token_index: 0 })?;

    let rollup = d.state.view().scope_rollup();
    assert_eq!(rollup.len(), 3);
    assert_eq!(rollup[0].output_state, ScopeOutputState::Pending);
    assert_eq!(rollup[0].drain_state, ScopeDrainState::Active);
    assert_eq!(rollup[1].output_state, ScopeOutputState::Returned);
    assert_eq!(rollup[1].drain_state, ScopeDrainState::Drained);
    assert_eq!(rollup[2].output_state, ScopeOutputState::Returned);
    assert_eq!(rollup[2].drain_state, ScopeDrainState::Drained);
    assert_eq!(d.state.view().scope_output_state(ROOT_SCOPE_ID), Some(ScopeOutputState::Pending));
    assert_eq!(d.state.view().scope_output_state(scope2), Some(ScopeOutputState::Returned));
    assert_eq!(d.state.view().scope_output_state(scope3), Some(ScopeOutputState::Returned));
    // Child scopes that already returned output are skipped by ready_composite_exits, while root join stays ready.
    assert_eq!(d.state.view().ready_atomic_transitions().len(), 1);
    assert_eq!(d.state.view().ready_composite_exits(), Vec::new());

    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: JobId::const_new::<4>(),
        transition: t3,
        selected_indices: vec![0, 1],
    })?;
    assert_eq!(d.state.view().scope_rollup()[0].open_jobs, 1);
    d.ok(Command::SubmitJob {
        job: JobId::const_new::<4>(),
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    d.ok(Command::MarkRunning { job: JobId::const_new::<4>() })?;
    d.ok(Command::ReportSuccess {
        job: JobId::const_new::<4>(),
        outcome: tag,
        output_context_id: ctx3,
        proposed_expansion: None,
    })?;
    assert!(d.state.view().is_root_exited());
    assert_eq!(d.state.view().scope_output_state(ROOT_SCOPE_ID), Some(ScopeOutputState::Returned));
    assert_eq!(d.state.view().scope_rollup()[0].output_state, ScopeOutputState::Returned);
    assert_eq!(d.state.view().scope_rollup()[0].drain_state, ScopeDrainState::Drained);
    Ok(())
}

#[test]
fn kernel_04_composite_enter_rejections() -> TestResult {
    let mut d = Driver::new();
    let tag = GuardTag::const_new::<1>();
    let ctx1 = ContextId::const_new::<1>();
    let scope2 = ScopeInstanceId::const_new::<2>();
    let t1 = TransitionId::const_new::<1>();
    let t2 = TransitionId::const_new::<2>();

    d.start(1, composite_parent_workflow()?, ctx1, tag)?;
    assert_eq!(
        d.reject(Command::EnterComposite {
            parent_scope: ROOT_SCOPE_ID,
            child_scope: scope2,
            transition: t1,
            selected_indices: vec![0],
            entry_context_id: ctx1,
        })?,
        Refusal::DomainRejected(KernelError::ExpectedCompositeTransition(t1))
    );

    d.run_atomic(ROOT_SCOPE_ID, JobId::const_new::<1>(), t1, vec![0], tag, ctx1)?;
    assert_eq!(
        d.reject(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: JobId::const_new::<2>(),
            transition: t2,
            selected_indices: vec![0],
        })?,
        Refusal::DomainRejected(KernelError::ExpectedAtomicTransition(t2))
    );

    d.ok(Command::EnterComposite {
        parent_scope: ROOT_SCOPE_ID,
        child_scope: scope2,
        transition: t2,
        selected_indices: vec![0],
        entry_context_id: ctx1,
    })?;
    assert_eq!(d.state.view().ready_composite_exits(), Vec::new());
    assert_eq!(
        d.reject(Command::EnterComposite {
            parent_scope: ScopeInstanceId::const_new::<99>(),
            child_scope: ScopeInstanceId::const_new::<3>(),
            transition: t2,
            selected_indices: vec![0],
            entry_context_id: ctx1,
        })?,
        Refusal::DomainRejected(KernelError::UnknownScope(ScopeInstanceId::const_new::<99>()))
    );
    assert_eq!(
        d.reject(Command::EnterComposite {
            parent_scope: ROOT_SCOPE_ID,
            child_scope: ScopeInstanceId::const_new::<3>(),
            transition: t2,
            selected_indices: vec![9],
            entry_context_id: ctx1,
        })?,
        Refusal::DomainRejected(KernelError::Petri(FireError::TokenIndexOutOfBounds {
            place: PlaceId::const_new::<2>(),
            index: 9,
            available: 1,
        }))
    );
    assert_eq!(
        d.reject(Command::EnterComposite {
            parent_scope: ROOT_SCOPE_ID,
            child_scope: scope2,
            transition: t2,
            selected_indices: vec![0],
            entry_context_id: ctx1,
        })?,
        Refusal::DomainRejected(KernelError::ScopeAlreadyExists(scope2))
    );
    Ok(())
}

#[test]
fn kernel_04_composite_exit_rejections() -> TestResult {
    let mut d = Driver::new();
    let tag = GuardTag::const_new::<1>();
    let ctx1 = ContextId::const_new::<1>();
    let scope2 = ScopeInstanceId::const_new::<2>();
    let t1 = TransitionId::const_new::<1>();
    let t2 = TransitionId::const_new::<2>();

    d.start(1, composite_parent_workflow()?, ctx1, tag)?;
    d.run_atomic(ROOT_SCOPE_ID, JobId::const_new::<1>(), t1, vec![0], tag, ctx1)?;
    d.ok(Command::EnterComposite {
        parent_scope: ROOT_SCOPE_ID,
        child_scope: scope2,
        transition: t2,
        selected_indices: vec![0],
        entry_context_id: ctx1,
    })?;
    assert_eq!(
        d.reject(Command::ExitComposite { child_scope: scope2, exit_token_index: 0 })?,
        Refusal::DomainRejected(KernelError::MissingExitToken {
            scope: scope2,
            index: 0,
            available: 0,
        })
    );
    assert_eq!(
        d.reject(Command::ExitComposite {
            child_scope: ScopeInstanceId::const_new::<99>(),
            exit_token_index: 0,
        })?,
        Refusal::DomainRejected(KernelError::UnknownScope(ScopeInstanceId::const_new::<99>()))
    );

    d.run_atomic(scope2, JobId::const_new::<2>(), t1, vec![0], tag, ctx1)?;
    d.ok(Command::ExitComposite { child_scope: scope2, exit_token_index: 0 })?;
    assert_eq!(
        d.reject(Command::ExitComposite { child_scope: scope2, exit_token_index: 0 })?,
        Refusal::DomainRejected(KernelError::MissingExitToken {
            scope: scope2,
            index: 0,
            available: 0,
        })
    );
    assert_eq!(
        d.reject(Command::CreateJob {
            scope: scope2,
            job: JobId::const_new::<9>(),
            transition: t1,
            selected_indices: vec![0],
        })?,
        Refusal::DomainRejected(KernelError::Petri(FireError::TokenIndexOutOfBounds {
            place: PlaceId::const_new::<1>(),
            index: 0,
            available: 0,
        }))
    );
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-05`).
#[test]
fn kernel_05_dynamic_splice_with_open_job_transport() -> TestResult {
    let mut d = Driver::new();
    let child_wf = single_atomic_workflow(CapabilityId::const_new::<77>(), None)?;
    let ctx1 = ContextId::const_new::<1>();
    let ctx2 = ContextId::const_new::<2>();
    let tag = GuardTag::const_new::<1>();

    d.start(1, parallel_two_branch_workflow()?, ctx1, tag)?;
    d.run_atomic(
        ROOT_SCOPE_ID,
        JobId::const_new::<1>(),
        TransitionId::const_new::<1>(),
        vec![0],
        tag,
        ctx1,
    )?;

    let j1 = JobId::const_new::<2>();
    let j2 = JobId::const_new::<3>();
    let j1_created = d
        .ok(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: j1,
            transition: TransitionId::const_new::<2>(),
            selected_indices: vec![0],
        })?
        .id();
    let j2_created = d
        .ok(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: j2,
            transition: TransitionId::const_new::<3>(),
            selected_indices: vec![0],
        })?
        .id();
    d.ok(Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    d.ok(Command::MarkRunning { job: j1 })?;
    d.ok(Command::SubmitJob { job: j2, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    d.ok(Command::MarkRunning { job: j2 })?;

    let result_ev = d
        .ok(Command::ReportSuccess {
            job: j1,
            outcome: tag,
            output_context_id: ctx2,
            proposed_expansion: Some(child_wf),
        })?
        .id();
    assert_eq!(d.state.view().pending_expansions(), vec![(ROOT_SCOPE_ID, result_ev)]);
    assert_eq!(
        d.state.view().scope_marking(ROOT_SCOPE_ID).map(|m| m.count_at(PlaceId::const_new::<4>())),
        Some(0)
    );
    assert_eq!(
        d.reject(Command::AdmitSplice {
            scope: ROOT_SCOPE_ID,
            source_result_event: ev(1, 1)?,
            new_revision: RevisionId::const_new::<2>(),
        })?,
        Refusal::DomainRejected(KernelError::PendingExpansionNotFound {
            scope: ROOT_SCOPE_ID,
            source_result_event: ev(1, 1)?,
        })
    );
    assert_eq!(
        d.reject(Command::AdmitSplice {
            scope: ROOT_SCOPE_ID,
            source_result_event: result_ev,
            new_revision: INITIAL_REVISION_ID,
        })?,
        Refusal::DomainRejected(KernelError::RevisionNotStrictlyIncreasing {
            current: INITIAL_REVISION_ID,
            proposed: INITIAL_REVISION_ID,
        })
    );

    let spliced = d.ok(Command::AdmitSplice {
        scope: ROOT_SCOPE_ID,
        source_result_event: result_ev,
        new_revision: RevisionId::const_new::<2>(),
    })?;
    assert!(spliced.payload().causes().contains(&result_ev));
    assert!(spliced.payload().causes().contains(&j1_created));
    assert!(spliced.payload().causes().contains(&j2_created));
    assert_eq!(d.state.view().pending_expansions(), Vec::new());
    assert_eq!(d.state.view().scope_revision(ROOT_SCOPE_ID), Some(RevisionId::const_new::<2>()));

    let ready = d.state.view().ready_atomic_transitions();
    assert_eq!(ready.len(), 1);
    d.run_atomic(ROOT_SCOPE_ID, JobId::const_new::<4>(), ready[0].transition, vec![0], tag, ctx2)?;
    d.ok(Command::ReportSuccess {
        job: j2,
        outcome: tag,
        output_context_id: ctx1,
        proposed_expansion: None,
    })?;
    d.run_atomic(
        ROOT_SCOPE_ID,
        JobId::const_new::<5>(),
        TransitionId::const_new::<4>(),
        vec![0, 0],
        tag,
        ctx2,
    )?;
    assert!(d.state.view().is_root_exited());
    Ok(())
}

#[test]
fn kernel_05_splice_rejects_terminal_in_degree_and_scope_mismatch() -> TestResult {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let g1 = GuardTag::const_new::<1>();
    let g2 = GuardTag::const_new::<2>();
    let ctx1 = ContextId::const_new::<1>();
    let j0 = JobId::const_new::<1>();

    let t_exit = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, Some(g1))],
        vec![p2],
        CapabilityId::const_new::<1>(),
    )?;
    let t_term = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p1, Some(g2))],
        vec![p3],
        CapabilityId::const_new::<2>(),
    )?;
    let term_parent = WorkflowNet::try_new(
        PetriNet::try_new(vec![p1, p2, p3], vec![t_exit, t_term])?,
        p1,
        p2,
        vec![p3],
    )?;

    let c_t1 = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, Some(g1))],
        vec![p2],
        CapabilityId::const_new::<3>(),
    )?;
    let c_t2 = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p1, Some(g2))],
        vec![p2],
        CapabilityId::const_new::<4>(),
    )?;
    let two_writer_child = WorkflowNet::try_new(
        PetriNet::try_new(vec![p1, p2], vec![c_t1, c_t2])?,
        p1,
        p2,
        Vec::new(),
    )?;

    let mut td = Driver::new();
    td.start(2, term_parent, ctx1, g2)?;
    td.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j0,
        transition: TransitionId::const_new::<2>(),
        selected_indices: vec![0],
    })?;
    td.ok(Command::SubmitJob { job: j0, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    td.ok(Command::MarkRunning { job: j0 })?;
    let res_ev = td
        .ok(Command::ReportSuccess {
            job: j0,
            outcome: g2,
            output_context_id: ctx1,
            proposed_expansion: Some(two_writer_child),
        })?
        .id();
    assert_eq!(
        td.reject(Command::AdmitSplice {
            scope: ROOT_SCOPE_ID,
            source_result_event: res_ev,
            new_revision: RevisionId::const_new::<2>(),
        })?,
        Refusal::DomainRejected(KernelError::SpliceRejected(
            SpliceError::TerminalInDegreeExceeded { place: p3, in_degree: 2 }
        ))
    );
    Ok(())
}

#[test]
fn kernel_05_splice_rejects_wrong_scope_pending_expansion() -> TestResult {
    let g1 = GuardTag::const_new::<1>();
    let ctx1 = ContextId::const_new::<1>();
    let j0 = JobId::const_new::<1>();
    let child_s = single_atomic_workflow(CapabilityId::const_new::<88>(), None)?;
    let mut md = Driver::new();
    md.start(3, full_scenario_workflow()?, ctx1, g1)?;
    md.run_atomic(ROOT_SCOPE_ID, j0, TransitionId::const_new::<1>(), vec![0], g1, ctx1)?;
    let sc2 = ScopeInstanceId::const_new::<2>();
    md.ok(Command::EnterComposite {
        parent_scope: ROOT_SCOPE_ID,
        child_scope: sc2,
        transition: TransitionId::const_new::<2>(),
        selected_indices: vec![0],
        entry_context_id: ctx1,
    })?;
    let j1 = JobId::const_new::<2>();
    md.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j1,
        transition: TransitionId::const_new::<3>(),
        selected_indices: vec![0],
    })?;
    md.ok(Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    md.ok(Command::MarkRunning { job: j1 })?;
    let exp_ev = md
        .ok(Command::ReportSuccess {
            job: j1,
            outcome: g1,
            output_context_id: ctx1,
            proposed_expansion: Some(child_s),
        })?
        .id();
    assert_eq!(
        md.reject(Command::AdmitSplice {
            scope: ScopeInstanceId::const_new::<99>(),
            source_result_event: exp_ev,
            new_revision: RevisionId::const_new::<2>(),
        })?,
        Refusal::DomainRejected(KernelError::UnknownScope(ScopeInstanceId::const_new::<99>()))
    );
    assert_eq!(
        md.reject(Command::AdmitSplice {
            scope: sc2,
            source_result_event: exp_ev,
            new_revision: RevisionId::const_new::<2>(),
        })?,
        Refusal::DomainRejected(KernelError::PendingExpansionNotFound {
            scope: sc2,
            source_result_event: exp_ev,
        })
    );
    Ok(())
}

#[test]
fn kernel_05_cross_scope_splice_cites_prior_splice_revision_event() -> TestResult {
    let g1 = GuardTag::const_new::<1>();
    let ctx1 = ContextId::const_new::<1>();
    let child_exp = single_atomic_workflow(CapabilityId::const_new::<88>(), None)?;
    let root_exp = single_atomic_workflow(CapabilityId::const_new::<89>(), None)?;
    let mut md = Driver::new();
    md.start(4, full_scenario_workflow()?, ctx1, g1)?;
    md.run_atomic(
        ROOT_SCOPE_ID,
        JobId::const_new::<1>(),
        TransitionId::const_new::<1>(),
        vec![0],
        g1,
        ctx1,
    )?;

    let sc2 = ScopeInstanceId::const_new::<2>();
    let enter_sc2_ev = md
        .ok(Command::EnterComposite {
            parent_scope: ROOT_SCOPE_ID,
            child_scope: sc2,
            transition: TransitionId::const_new::<2>(),
            selected_indices: vec![0],
            entry_context_id: ctx1,
        })?
        .id();

    // Splice 1 inside child scope sc2 advances session highest_revision to 2.
    let j_child = JobId::const_new::<2>();
    let j_child_created = md
        .ok(Command::CreateJob {
            scope: sc2,
            job: j_child,
            transition: TransitionId::const_new::<1>(),
            selected_indices: vec![0],
        })?
        .id();
    md.ok(Command::SubmitJob {
        job: j_child,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    md.ok(Command::MarkRunning { job: j_child })?;
    let child_res_ev = md
        .ok(Command::ReportSuccess {
            job: j_child,
            outcome: g1,
            output_context_id: ctx1,
            proposed_expansion: Some(child_exp),
        })?
        .id();
    let child_splice = md.ok(Command::AdmitSplice {
        scope: sc2,
        source_result_event: child_res_ev,
        new_revision: RevisionId::const_new::<2>(),
    })?;
    let child_splice_ev = child_splice.id();
    assert!(child_splice.payload().causes().contains(&j_child_created));

    // The root scope did not change, so its ready transitions keep the first revision.
    let root_ready = md.state.view().ready_atomic_transitions();
    let mut root_revisions =
        root_ready.iter().filter(|r| r.scope == ROOT_SCOPE_ID).map(|r| r.revision).peekable();
    assert!(root_revisions.peek().is_some());
    assert!(root_revisions.all(|revision| revision == RevisionId::const_new::<1>()));

    // Splice 2 inside root scope advances session highest_revision to 3 and must cite
    // child_splice_ev as well as root's pre-splice CompositeEntered and JobCreated readers.
    let j_root = JobId::const_new::<3>();
    let j_root_created = md
        .ok(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: j_root,
            transition: TransitionId::const_new::<3>(),
            selected_indices: vec![0],
        })?
        .id();
    md.ok(Command::SubmitJob {
        job: j_root,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    md.ok(Command::MarkRunning { job: j_root })?;
    let root_res_ev = md
        .ok(Command::ReportSuccess {
            job: j_root,
            outcome: g1,
            output_context_id: ctx1,
            proposed_expansion: Some(root_exp),
        })?
        .id();
    let root_splice = md.ok(Command::AdmitSplice {
        scope: ROOT_SCOPE_ID,
        source_result_event: root_res_ev,
        new_revision: RevisionId::const_new::<3>(),
    })?;
    assert!(root_splice.payload().causes().contains(&child_splice_ev));
    assert!(root_splice.payload().causes().contains(&enter_sc2_ev));
    assert!(root_splice.payload().causes().contains(&j_root_created));
    assert_eq!(md.state.view().scope_revision(sc2), Some(RevisionId::const_new::<2>()));
    assert_eq!(md.state.view().scope_revision(ROOT_SCOPE_ID), Some(RevisionId::const_new::<3>()));
    assert_eq!(ExecutionState::replay(md.state.event_log().accepted()), Ok(md.state));
    Ok(())
}

#[test]
fn kernel_05_splice_clears_prior_revision_structural_readers_after_advance() -> TestResult {
    let g1 = GuardTag::const_new::<1>();
    let ctx1 = ContextId::const_new::<1>();
    let exp_1 = single_atomic_workflow(CapabilityId::const_new::<89>(), None)?;
    let exp_2 = single_atomic_workflow(CapabilityId::const_new::<90>(), None)?;
    let mut md = Driver::new();
    md.start(5, full_scenario_workflow()?, ctx1, g1)?;
    md.run_atomic(
        ROOT_SCOPE_ID,
        JobId::const_new::<1>(),
        TransitionId::const_new::<1>(),
        vec![0],
        g1,
        ctx1,
    )?;

    let enter_ev = md
        .ok(Command::EnterComposite {
            parent_scope: ROOT_SCOPE_ID,
            child_scope: ScopeInstanceId::const_new::<2>(),
            transition: TransitionId::const_new::<2>(),
            selected_indices: vec![0],
            entry_context_id: ctx1,
        })?
        .id();
    let j_rev1 = JobId::const_new::<2>();
    let j_rev1_created = md
        .ok(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: j_rev1,
            transition: TransitionId::const_new::<3>(),
            selected_indices: vec![0],
        })?
        .id();
    md.ok(Command::SubmitJob {
        job: j_rev1,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    md.ok(Command::MarkRunning { job: j_rev1 })?;
    let res_1 = md
        .ok(Command::ReportSuccess {
            job: j_rev1,
            outcome: g1,
            output_context_id: ctx1,
            proposed_expansion: Some(exp_1),
        })?
        .id();
    let splice_1 = md.ok(Command::AdmitSplice {
        scope: ROOT_SCOPE_ID,
        source_result_event: res_1,
        new_revision: RevisionId::const_new::<2>(),
    })?;
    assert!(splice_1.payload().causes().contains(&enter_ev));
    assert!(splice_1.payload().causes().contains(&j_rev1_created));

    let root_ready = md
        .state
        .view()
        .ready_atomic_transitions()
        .into_iter()
        .find(|r| r.scope == ROOT_SCOPE_ID)
        .ok_or("expected ready spliced atomic transition in root scope")?;
    let j_rev2 = JobId::const_new::<3>();
    let j_rev2_created = md
        .ok(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: j_rev2,
            transition: root_ready.transition,
            selected_indices: root_ready.selected_indices,
        })?
        .id();
    md.ok(Command::SubmitJob {
        job: j_rev2,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    md.ok(Command::MarkRunning { job: j_rev2 })?;
    let res_2 = md
        .ok(Command::ReportSuccess {
            job: j_rev2,
            outcome: g1,
            output_context_id: ctx1,
            proposed_expansion: Some(exp_2),
        })?
        .id();
    let splice_2 = md.ok(Command::AdmitSplice {
        scope: ROOT_SCOPE_ID,
        source_result_event: res_2,
        new_revision: RevisionId::const_new::<3>(),
    })?;
    assert!(splice_2.payload().causes().contains(&splice_1.id()));
    assert!(splice_2.payload().causes().contains(&j_rev2_created));
    assert!(!splice_2.payload().causes().contains(&enter_ev));
    assert!(!splice_2.payload().causes().contains(&j_rev1_created));
    assert_eq!(ExecutionState::replay(md.state.event_log().accepted()), Ok(md.state));
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-06`).
#[test]
fn kernel_06_cooperative_cancel_race_and_observed_no_success() -> TestResult {
    let mut d = Driver::new();
    let ctx1 = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let j0 = JobId::const_new::<1>();
    let j1 = JobId::const_new::<2>();
    let j2 = JobId::const_new::<3>();

    d.start(1, parallel_two_branch_workflow()?, ctx1, tag)?;
    d.run_atomic(ROOT_SCOPE_ID, j0, TransitionId::const_new::<1>(), vec![0], tag, ctx1)?;
    for (jid, tid) in [(j1, TransitionId::const_new::<2>()), (j2, TransitionId::const_new::<3>())] {
        d.ok(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: jid,
            transition: tid,
            selected_indices: vec![0],
        })?;
        d.ok(Command::SubmitJob {
            job: jid,
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
        })?;
        d.ok(Command::MarkRunning { job: jid })?;
    }
    assert_eq!(
        d.reject(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: j2,
            transition: TransitionId::const_new::<3>(),
            selected_indices: vec![0],
        })?,
        Refusal::DomainRejected(KernelError::DuplicateJob(j2))
    );

    assert_eq!(
        d.reject(Command::AcknowledgeCancel { job: j1, cancel_event: ev(1, 900)? })?,
        Refusal::DomainRejected(KernelError::CancelNotRequested(j1))
    );
    let cancel_req_j1 = d.ok(Command::RequestCancel { job: j1 })?.id();
    assert_eq!(
        d.reject(Command::RequestCancel { job: j1 })?,
        Refusal::DomainRejected(KernelError::CancelAlreadyRequested(j1))
    );
    let cancel_req_j2 = d.ok(Command::RequestCancel { job: j2 })?.id();

    let succeeded_j1 = d.ok(Command::ReportSuccess {
        job: j1,
        outcome: tag,
        output_context_id: ctx1,
        proposed_expansion: None,
    })?;
    assert_eq!(succeeded_j1.payload().causes(), &[cancel_req_j1]);
    assert_eq!(d.state.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
    assert_eq!(d.state.view().admission_count(), 1);

    let ack_ev = d.ok(Command::AcknowledgeCancel { job: j2, cancel_event: cancel_req_j2 })?;
    assert_eq!(ack_ev.payload().causes(), &[cancel_req_j2]);
    let ack_ev = ack_ev.id();
    assert_eq!(d.state.view().job(j2).map(JobRecord::phase), Some(JobPhase::CancelObserved));
    assert_eq!(d.state.view().admission_count(), 1);

    assert_eq!(
        d.reject(Command::ReportSuccess {
            job: j2,
            outcome: tag,
            output_context_id: ctx1,
            proposed_expansion: None,
        })?,
        Refusal::DomainRejected(KernelError::ObservedCancellationForbidsSuccess(j2))
    );
    assert_eq!(
        d.reject(Command::ReportFailure { job: j2, reason: FailureKind::CapabilityError })?,
        Refusal::DomainRejected(KernelError::InvalidObservedCancelFailure {
            job: j2,
            reason: FailureKind::CapabilityError,
        })
    );

    let cancelled = d.ok(Command::ReportFailure { job: j2, reason: FailureKind::Cancelled })?;
    assert_eq!(cancelled.payload().causes(), &[ack_ev]);
    assert_eq!(d.state.view().job(j2).map(JobRecord::phase), Some(JobPhase::Cancelled));
    assert_eq!(d.state.view().admission_count(), 0);
    assert_eq!(
        d.reject(Command::ReportFailure { job: j2, reason: FailureKind::TimedOut })?,
        Refusal::DomainRejected(KernelError::InvalidPhaseTransition {
            job: j2,
            phase: JobPhase::Cancelled,
        })
    );

    // Verify causal ordering rejects placing JobSucceeded before CancelRequested.
    let mut swapped: Vec<EventId> =
        d.state.event_log().accepted().iter().map(Accepted::id).collect();
    if let (Some(req_pos), Some(succ_pos)) = (
        swapped.iter().position(|&id| id == cancel_req_j1),
        swapped.iter().position(|&id| id == succeeded_j1.id()),
    ) {
        swapped.swap(req_pos, succ_pos);
    }
    assert!(!d.state.event_log().is_valid_causal_order(&swapped));
    let replayed = ExecutionState::replay(d.state.event_log().accepted())?;
    assert_eq!(replayed.view().job(j1), d.state.view().job(j1));
    assert_eq!(replayed.view().job(j2), d.state.view().job(j2));
    assert_eq!(replayed.view().admission_count(), 0);
    Ok(())
}

#[test]
fn kernel_06_submitted_cancel_links_job_running_for_causal_replay() -> TestResult {
    let mut d = Driver::new();
    let wf = single_atomic_workflow(CapabilityId::const_new::<1>(), None)?;
    let ctx1 = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let j1 = JobId::const_new::<1>();

    d.start(1, wf, ctx1, tag)?;
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j1,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    let sub_ev = d
        .ok(Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None })?
        .id();
    let cancel_req = d.ok(Command::RequestCancel { job: j1 })?;
    assert_eq!(cancel_req.payload().causes(), &[sub_ev]);

    let running = d.ok(Command::MarkRunning { job: j1 })?;
    assert_eq!(running.payload().causes(), &[cancel_req.id()]);

    let ack = d.ok(Command::AcknowledgeCancel { job: j1, cancel_event: cancel_req.id() })?;
    assert_eq!(ack.payload().causes(), &[cancel_req.id(), running.id()]);
    d.ok(Command::ReportFailure { job: j1, reason: FailureKind::Cancelled })?;

    // Reordering MarkRunning ahead of Submitted-phase CancelRequested must be causally invalid.
    let mut swapped: Vec<EventId> =
        d.state.event_log().accepted().iter().map(Accepted::id).collect();
    if let (Some(req_pos), Some(run_pos)) = (
        swapped.iter().position(|&id| id == cancel_req.id()),
        swapped.iter().position(|&id| id == running.id()),
    ) {
        swapped.swap(req_pos, run_pos);
    }
    assert!(!d.state.event_log().is_valid_causal_order(&swapped));
    assert_eq!(ExecutionState::replay(d.state.event_log().accepted()), Ok(d.state));
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-07`).
#[test]
fn kernel_07_in_doubt_reconcile_retry_evidence_and_late_notifications() -> TestResult {
    let mut d = Driver::new();
    let ctx1 = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let j0 = JobId::const_new::<1>();
    let j1 = JobId::const_new::<2>();
    let j2 = JobId::const_new::<3>();
    let j3 = JobId::const_new::<4>();

    d.start(1, parallel_two_branch_workflow()?, ctx1, tag)?;
    d.run_atomic(ROOT_SCOPE_ID, j0, TransitionId::const_new::<1>(), vec![0], tag, ctx1)?;
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j1,
        transition: TransitionId::const_new::<2>(),
        selected_indices: vec![0],
    })?;
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j2,
        transition: TransitionId::const_new::<3>(),
        selected_indices: vec![0],
    })?;

    d.ok(Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    d.ok(Command::SubmitJob { job: j2, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    d.ok(Command::MarkInDoubt { job: j1 })?;
    let in_doubt_j2 = d.ok(Command::MarkInDoubt { job: j2 })?.id();
    assert_eq!(d.state.view().admission_count(), 2);

    assert_eq!(
        d.reject(Command::ReportSuccess {
            job: j1,
            outcome: tag,
            output_context_id: ctx1,
            proposed_expansion: None,
        })?,
        Refusal::DomainRejected(KernelError::InvalidPhaseTransition {
            job: j1,
            phase: JobPhase::InDoubt,
        })
    );
    let evidence_j1 = d
        .ok(Command::RecordRetryEvidence {
            job: j1,
            evidence: RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<7>()),
        })?
        .id();
    let reconciled_j1 = d.ok(Command::ReconcileRunning { job: j1 })?;
    assert_eq!(reconciled_j1.payload().causes(), &[evidence_j1]);
    d.ok(Command::ReportSuccess {
        job: j1,
        outcome: tag,
        output_context_id: ctx1,
        proposed_expansion: None,
    })?;
    assert_eq!(d.state.view().admission_count(), 1);

    // Swapping RetryEvidenceRecorded after ReconcileRunning must violate causal order.
    let mut swapped_j1: Vec<EventId> =
        d.state.event_log().accepted().iter().map(Accepted::id).collect();
    if let (Some(ev_pos), Some(rec_pos)) = (
        swapped_j1.iter().position(|&id| id == evidence_j1),
        swapped_j1.iter().position(|&id| id == reconciled_j1.id()),
    ) {
        swapped_j1.swap(ev_pos, rec_pos);
    }
    assert!(!d.state.event_log().is_valid_causal_order(&swapped_j1));

    assert_eq!(
        d.reject(Command::RetryJob { superseded: j2, replacement: j3, evidence_event: ev(1, 1)? })?,
        Refusal::DomainRejected(KernelError::RetryEvidenceNotFound {
            job: j2,
            evidence_event: ev(1, 1)?,
        })
    );
    assert_eq!(
        d.reject(Command::RetryJob { superseded: j2, replacement: j1, evidence_event: ev(1, 1)? })?,
        Refusal::DomainRejected(KernelError::DuplicateJob(j1))
    );

    let evidence_ev = d
        .ok(Command::RecordRetryEvidence {
            job: j2,
            evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<42>()),
        })?
        .id();
    let retried =
        d.ok(Command::RetryJob { superseded: j2, replacement: j3, evidence_event: evidence_ev })?;
    assert!(retried.payload().causes().contains(&evidence_ev));
    assert!(retried.payload().causes().contains(&in_doubt_j2));
    assert_eq!(d.state.view().job(j2).map(JobRecord::phase), Some(JobPhase::Retried));
    assert_eq!(d.state.view().job(j3).map(JobRecord::phase), Some(JobPhase::Created));
    assert_eq!(d.state.view().admission_count(), 0);

    let before = d.state.view().scope_marking(ROOT_SCOPE_ID).cloned();
    let late_ev =
        d.ok(Command::RecordLateNotification { job: j2, detail: "resurfaced".to_owned() })?.id();
    assert_eq!(d.state.view().scope_marking(ROOT_SCOPE_ID).cloned(), before);
    assert_eq!(d.state.view().late_notifications(j2), &[late_ev]);

    d.ok(Command::SubmitJob { job: j3, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    d.ok(Command::RequestCancel { job: j3 })?;
    d.ok(Command::ReportFailure { job: j3, reason: FailureKind::Cancelled })?;
    assert_eq!(d.state.view().job(j3).map(JobRecord::phase), Some(JobPhase::Cancelled));
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-07`).
#[test]
fn kernel_07_running_mark_in_doubt_and_cancel_observed_forbids_in_doubt() -> TestResult {
    let wf = single_atomic_workflow(CapabilityId::const_new::<1>(), None)?;
    let ctx1 = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let j1 = JobId::const_new::<1>();

    let mut d = Driver::new();
    d.start(1, wf.clone(), ctx1, tag)?;
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j1,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    d.ok(Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    let running_ev = d.ok(Command::MarkRunning { job: j1 })?.id();
    let in_doubt_ev = d.ok(Command::MarkInDoubt { job: j1 })?;
    assert_eq!(in_doubt_ev.payload().causes(), &[running_ev]);
    assert_eq!(d.state.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
    assert_eq!(d.state.view().admission_count(), 1);

    let reconciled = d.ok(Command::ReconcileRunning { job: j1 })?;
    assert_eq!(reconciled.payload().causes(), &[in_doubt_ev.id()]);
    d.ok(Command::ReportSuccess {
        job: j1,
        outcome: tag,
        output_context_id: ctx1,
        proposed_expansion: None,
    })?;
    assert_eq!(d.state.view().admission_count(), 0);
    assert!(d.state.view().is_root_exited());
    assert_eq!(ExecutionState::replay(d.state.event_log().accepted()), Ok(d.state));

    // CancelObserved must forbid MarkInDoubt so ObservedCancellationForbidsSuccess holds.
    let mut cancel_driver = Driver::new();
    cancel_driver.start(2, wf, ctx1, tag)?;
    cancel_driver.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j1,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    cancel_driver.ok(Command::SubmitJob {
        job: j1,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    cancel_driver.ok(Command::MarkRunning { job: j1 })?;
    let cancel_ev = cancel_driver.ok(Command::RequestCancel { job: j1 })?.id();
    cancel_driver.ok(Command::AcknowledgeCancel { job: j1, cancel_event: cancel_ev })?;
    assert_eq!(
        cancel_driver.reject(Command::MarkInDoubt { job: j1 })?,
        Refusal::DomainRejected(KernelError::InvalidPhaseTransition {
            job: j1,
            phase: JobPhase::CancelObserved,
        })
    );
    Ok(())
}

#[test]
fn kernel_07_unknown_job_and_phase_rejections() -> TestResult {
    let wf = single_atomic_workflow(CapabilityId::const_new::<1>(), None)?;
    let ctx1 = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let unknown = JobId::const_new::<999>();
    let j0 = JobId::const_new::<1>();

    let mut d = Driver::new();
    d.start(1, wf.clone(), ctx1, tag)?;
    for cmd in [
        Command::SubmitJob { job: unknown, deadline_epoch_ms: None, producer_descriptor_id: None },
        Command::RecordRetryEvidence {
            job: unknown,
            evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
        },
        Command::RetryJob { superseded: unknown, replacement: j0, evidence_event: ev(1, 1)? },
        Command::RequestCancel { job: unknown },
        Command::AcknowledgeCancel { job: unknown, cancel_event: ev(1, 1)? },
        Command::ReportSuccess {
            job: unknown,
            outcome: tag,
            output_context_id: ctx1,
            proposed_expansion: None,
        },
        Command::ReportFailure { job: unknown, reason: FailureKind::TimedOut },
        Command::RecordLateNotification { job: unknown, detail: "none".to_owned() },
    ] {
        assert_eq!(d.reject(cmd)?, Refusal::DomainRejected(KernelError::UnknownJob(unknown)));
    }

    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j0,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    assert_eq!(
        d.reject(Command::MarkRunning { job: j0 })?,
        Refusal::DomainRejected(KernelError::InvalidPhaseTransition {
            job: j0,
            phase: JobPhase::Created,
        })
    );
    assert_eq!(
        d.reject(Command::RequestCancel { job: j0 })?,
        Refusal::DomainRejected(KernelError::InvalidPhaseTransition {
            job: j0,
            phase: JobPhase::Created,
        })
    );
    assert_eq!(
        d.reject(Command::AcknowledgeCancel { job: j0, cancel_event: ev(1, 1)? })?,
        Refusal::DomainRejected(KernelError::InvalidPhaseTransition {
            job: j0,
            phase: JobPhase::Created,
        })
    );
    assert_eq!(
        d.reject(Command::RecordRetryEvidence {
            job: j0,
            evidence: RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<1>()),
        })?,
        Refusal::DomainRejected(KernelError::InvalidPhaseTransition {
            job: j0,
            phase: JobPhase::Created,
        })
    );
    assert_eq!(
        d.reject(Command::RetryJob {
            superseded: j0,
            replacement: JobId::const_new::<2>(),
            evidence_event: ev(1, 1)?,
        })?,
        Refusal::DomainRejected(KernelError::InvalidPhaseTransition {
            job: j0,
            phase: JobPhase::Created,
        })
    );
    assert_eq!(
        d.reject(Command::RecordLateNotification { job: j0, detail: "early".to_owned() })?,
        Refusal::DomainRejected(KernelError::LateNotificationRequiresTerminalPredecessor {
            job: j0,
            phase: JobPhase::Created,
        })
    );
    d.ok(Command::ReportFailure { job: j0, reason: FailureKind::Cancelled })?;
    assert_eq!(d.state.view().job(j0).map(JobRecord::phase), Some(JobPhase::Cancelled));

    let mut d2 = Driver::new();
    d2.start(2, wf, ctx1, tag)?;
    d2.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j0,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    d2.ok(Command::ReportFailure { job: j0, reason: FailureKind::ValidationRejected })?;
    assert_eq!(d2.state.view().job(j0).map(JobRecord::phase), Some(JobPhase::Failed));
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-08`).
#[test]
fn kernel_08_unmatched_guarded_tokens_detects_stuck_tokens_only() -> TestResult {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let g1 = GuardTag::const_new::<1>();
    let g2 = GuardTag::const_new::<2>();
    let g3 = GuardTag::const_new::<3>();
    let t1 = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, Some(g1))],
        vec![p2],
        CapabilityId::const_new::<1>(),
    )?;
    let t2 = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p1, Some(g2))],
        vec![p3],
        CapabilityId::const_new::<2>(),
    )?;
    let wf =
        WorkflowNet::try_new(PetriNet::try_new(vec![p1, p2, p3], vec![t1, t2])?, p1, p2, vec![p3])?;

    let mut stuck = Driver::new();
    stuck.start(1, wf.clone(), ContextId::const_new::<1>(), g3)?;
    let unmatched = stuck.state.view().unmatched_guarded_tokens();
    assert_eq!(unmatched.len(), 1);
    assert_eq!(unmatched[0].scope, ROOT_SCOPE_ID);
    assert_eq!(unmatched[0].place, p1);
    assert_eq!(unmatched[0].token_index, 0);
    assert_eq!(*unmatched[0].token.tag(), g3);

    let mut ok = Driver::new();
    ok.start(1, wf, ContextId::const_new::<1>(), g2)?;
    assert_eq!(ok.state.view().unmatched_guarded_tokens(), Vec::new());
    ok.run_atomic(
        ROOT_SCOPE_ID,
        JobId::const_new::<1>(),
        TransitionId::const_new::<2>(),
        vec![0],
        g3,
        ContextId::const_new::<1>(),
    )?;
    assert_eq!(ok.state.view().unmatched_guarded_tokens(), Vec::new());

    let mut unguarded = Driver::new();
    unguarded.start(
        1,
        single_atomic_workflow(CapabilityId::const_new::<1>(), None)?,
        ContextId::const_new::<1>(),
        g3,
    )?;
    assert_eq!(unguarded.state.view().unmatched_guarded_tokens(), Vec::new());
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-09`).
#[test]
fn kernel_09_full_replay_equivalence() -> TestResult {
    let splice_wf = single_atomic_workflow(CapabilityId::const_new::<30>(), None)?;
    let mut d = Driver::new();
    let ctx = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();

    d.start(1, full_scenario_workflow()?, ctx, tag)?;
    d.run_atomic(
        ROOT_SCOPE_ID,
        JobId::const_new::<1>(),
        TransitionId::const_new::<1>(),
        vec![0],
        tag,
        ctx,
    )?;

    let sc2 = ScopeInstanceId::const_new::<2>();
    d.ok(Command::EnterComposite {
        parent_scope: ROOT_SCOPE_ID,
        child_scope: sc2,
        transition: TransitionId::const_new::<2>(),
        selected_indices: vec![0],
        entry_context_id: ctx,
    })?;
    d.run_atomic(sc2, JobId::const_new::<2>(), TransitionId::const_new::<1>(), vec![0], tag, ctx)?;
    d.ok(Command::ExitComposite { child_scope: sc2, exit_token_index: 0 })?;

    let j_splice = JobId::const_new::<3>();
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j_splice,
        transition: TransitionId::const_new::<3>(),
        selected_indices: vec![0],
    })?;
    d.ok(Command::SubmitJob {
        job: j_splice,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    d.ok(Command::MarkRunning { job: j_splice })?;
    let res_ev = d
        .ok(Command::ReportSuccess {
            job: j_splice,
            outcome: tag,
            output_context_id: ctx,
            proposed_expansion: Some(splice_wf),
        })?
        .id();
    d.ok(Command::AdmitSplice {
        scope: ROOT_SCOPE_ID,
        source_result_event: res_ev,
        new_revision: RevisionId::const_new::<2>(),
    })?;

    let j4 = JobId::const_new::<4>();
    let j5 = JobId::const_new::<5>();
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j4,
        transition: TransitionId::const_new::<4>(),
        selected_indices: vec![0],
    })?;
    d.ok(Command::SubmitJob { job: j4, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    d.ok(Command::MarkInDoubt { job: j4 })?;
    let ev_retry = d
        .ok(Command::RecordRetryEvidence {
            job: j4,
            evidence: RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<9>()),
        })?
        .id();
    d.ok(Command::RetryJob { superseded: j4, replacement: j5, evidence_event: ev_retry })?;
    d.ok(Command::RecordLateNotification { job: j4, detail: "late".to_owned() })?;
    d.ok(Command::SubmitJob { job: j5, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    d.ok(Command::MarkInDoubt { job: j5 })?;
    d.ok(Command::ReconcileRunning { job: j5 })?;
    let cancel_j5 = d.ok(Command::RequestCancel { job: j5 })?.id();
    d.ok(Command::AcknowledgeCancel { job: j5, cancel_event: cancel_j5 })?;
    d.ok(Command::ReportFailure { job: j5, reason: FailureKind::TimedOut })?;

    let replayed = ExecutionState::replay(d.state.event_log().accepted())?;
    assert_eq!(replayed, d.state);
    assert_eq!(replayed.view().scope_rollup(), d.state.view().scope_rollup());
    assert_eq!(replayed.view().admission_count(), d.state.view().admission_count());
    assert_eq!(replayed.view().unmatched_guarded_tokens(), Vec::new());
    Ok(())
}

fn admit_forged(start: &Accepted<Fact>, fact: Fact) -> TestResult<Accepted<Fact>> {
    let mut log: EventLog<Fact> = EventLog::new();
    log.restore_accepted(start.id(), start.payload().clone())?;
    log.admit(Proposal::new(ev(1, 2)?, fact), |_, _| Ok::<(), ()>(()))
        .map_err(|e| format!("{e:?}").into())
}

#[test]
fn kernel_09_replay_handles_cancel_and_rejects_tampered_facts() -> TestResult {
    let wf = single_atomic_workflow(CapabilityId::const_new::<1>(), None)?;
    let ctx = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let j1 = JobId::const_new::<1>();

    let mut cancel_d = Driver::new();
    cancel_d.start(1, wf.clone(), ctx, tag)?;
    cancel_d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j1,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    cancel_d.ok(Command::ReportFailure { job: j1, reason: FailureKind::Cancelled })?;
    assert_eq!(ExecutionState::replay(cancel_d.state.event_log().accepted()), Ok(cancel_d.state));

    let mut raw_log: EventLog<Fact> = EventLog::new();
    let bad_run = raw_log
        .admit(
            Proposal::new(
                ev(1, 1)?,
                Fact::JobRunning { job: JobId::const_new::<77>(), causes: vec![] },
            ),
            |_, _| Ok::<(), ()>(()),
        )
        .map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        ExecutionState::replay(&[bad_run]),
        Err(KernelError::UnknownJob(JobId::const_new::<77>()))
    );

    let mut base_log: EventLog<Fact> = EventLog::new();
    let start = base_log
        .admit(
            Proposal::new(
                ev(1, 1)?,
                Fact::SessionStarted {
                    session: SessionId::const_new::<1>(),
                    workflow: wf.clone(),
                    initial_context_id: ctx,
                    entry_outcome: tag,
                    run_salt: None,
                    causes: vec![],
                },
            ),
            |_, _| Ok::<(), ()>(()),
        )
        .map_err(|e| format!("{e:?}"))?;
    let tok1 = KernelToken::new(ev(1, 1)?, ctx, tag);

    let wrong_port = admit_forged(
        &start,
        Fact::JobCreated {
            scope: ROOT_SCOPE_ID,
            revision: INITIAL_REVISION_ID,
            job: j1,
            transition: TransitionId::const_new::<1>(),
            input_tokens: vec![(PortKind::Control, tok1)],
            causes: vec![ev(1, 1)?],
        },
    )?;
    assert_eq!(
        ExecutionState::replay(&[start.clone(), wrong_port]),
        Err(KernelError::ReplayLogMismatch(ev(1, 2)?))
    );

    let wrong_arity = admit_forged(
        &start,
        Fact::JobCreated {
            scope: ROOT_SCOPE_ID,
            revision: INITIAL_REVISION_ID,
            job: j1,
            transition: TransitionId::const_new::<1>(),
            input_tokens: vec![],
            causes: vec![ev(1, 1)?],
        },
    )?;
    assert_eq!(
        ExecutionState::replay(&[start.clone(), wrong_arity]),
        Err(KernelError::ReplayLogMismatch(ev(1, 2)?))
    );
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-09`).
#[test]
fn kernel_09_replay_rejects_tampered_causal_depth() -> TestResult {
    let wf = single_atomic_workflow(CapabilityId::const_new::<1>(), None)?;
    let ctx = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let j1 = JobId::const_new::<1>();

    // Substitute an otherwise identical JobSubmitted Accepted<Fact> whose recorded
    // CausalDepth is inflated by an extra ancestor chain in another EventLog.
    let mut valid_d = Driver::new();
    valid_d.start(1, wf, ctx, tag)?;
    valid_d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j1,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    valid_d.ok(Command::SubmitJob {
        job: j1,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    let valid_events = valid_d.state.event_log().accepted();
    assert_eq!(valid_events.len(), 3);

    let mut alt_log: EventLog<Fact> = EventLog::new();
    let alt_root = alt_log
        .admit(Proposal::new(ev(1, 1)?, valid_events[0].payload().clone()), |_, _| Ok::<(), ()>(()))
        .map_err(|e| format!("{e:?}"))?;
    let alt_bridge = alt_log
        .admit(
            Proposal::new(
                ev(2, 1)?,
                Fact::LateNotificationRecorded {
                    job: j1,
                    detail: "bridge".to_owned(),
                    causes: vec![alt_root.id()],
                },
            ),
            |_, _| Ok::<(), ()>(()),
        )
        .map_err(|e| format!("{e:?}"))?;
    let _alt_create = alt_log
        .admit(
            Proposal::new(
                ev(1, 2)?,
                Fact::LateNotificationRecorded {
                    job: j1,
                    detail: "deep-create".to_owned(),
                    causes: vec![alt_bridge.id()],
                },
            ),
            |_, _| Ok::<(), ()>(()),
        )
        .map_err(|e| format!("{e:?}"))?;
    let tampered_submit = alt_log
        .admit(Proposal::new(ev(1, 3)?, valid_events[2].payload().clone()), |_, _| Ok::<(), ()>(()))
        .map_err(|e| format!("{e:?}"))?;
    assert_eq!(tampered_submit.id(), valid_events[2].id());
    assert_eq!(tampered_submit.payload(), valid_events[2].payload());
    assert_ne!(tampered_submit.depth(), valid_events[2].depth());

    let tampered_history = [valid_events[0].clone(), valid_events[1].clone(), tampered_submit];
    assert_eq!(
        ExecutionState::replay(&tampered_history),
        Err(KernelError::ReplayLogMismatch(ev(1, 3)?))
    );

    // Custom max_events preserves capacity on replay and rejects logs exceeding the bound.
    let cap3 = symbiote_event_log::EventCapacity::const_new::<3>();
    let cap2 = symbiote_event_log::EventCapacity::const_new::<2>();
    let replayed_exact = ExecutionState::replay_with_max_events(valid_events, cap3)?;
    assert_eq!(replayed_exact.event_log().max_events(), cap3);
    assert_eq!(
        ExecutionState::replay_with_max_events(valid_events, cap2),
        Err(KernelError::ReplayLogMismatch(ev(1, 3)?))
    );
    let max_cap = symbiote_event_log::EventCapacity::MAX;
    let replayed_max = ExecutionState::replay_with_max_events(valid_events, max_cap)?;
    assert_eq!(replayed_max.event_log().max_events(), max_cap);
    Ok(())
}

fn forged_start_event(
    wf: &WorkflowNet<CapabilityId, GuardTag>,
    ctx: ContextId,
    tag: GuardTag,
) -> Result<Accepted<Fact>, Box<dyn std::error::Error>> {
    let mut base_log: EventLog<Fact> = EventLog::new();
    base_log
        .admit(
            Proposal::new(
                ev(1, 1)?,
                Fact::SessionStarted {
                    session: SessionId::const_new::<1>(),
                    workflow: wf.clone(),
                    initial_context_id: ctx,
                    entry_outcome: tag,
                    run_salt: None,
                    causes: vec![],
                },
            ),
            |_, _| Ok::<(), ()>(()),
        )
        .map_err(|e| format!("{e:?}").into())
}

#[test]
fn kernel_09_replay_rejects_missing_tokens_and_unknown_refs() -> TestResult {
    let wf = single_atomic_workflow(CapabilityId::const_new::<1>(), None)?;
    let ctx = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let j1 = JobId::const_new::<1>();
    let start = forged_start_event(&wf, ctx, tag)?;
    let tok1 = KernelToken::new(ev(1, 1)?, ctx, tag);

    let missing_tok = admit_forged(
        &start,
        Fact::JobCreated {
            scope: ROOT_SCOPE_ID,
            revision: INITIAL_REVISION_ID,
            job: j1,
            transition: TransitionId::const_new::<1>(),
            input_tokens: vec![(
                PortKind::Dependency,
                KernelToken::new(ev(1, 1)?, ContextId::const_new::<99>(), tag),
            )],
            causes: vec![ev(1, 1)?],
        },
    )?;
    assert_eq!(
        ExecutionState::replay(&[start.clone(), missing_tok]),
        Err(KernelError::ReplayLogMismatch(ev(1, 2)?))
    );

    let unknown_tr = admit_forged(
        &start,
        Fact::JobCreated {
            scope: ROOT_SCOPE_ID,
            revision: INITIAL_REVISION_ID,
            job: j1,
            transition: TransitionId::const_new::<99>(),
            input_tokens: vec![(PortKind::Dependency, tok1)],
            causes: vec![ev(1, 1)?],
        },
    )?;
    assert_eq!(
        ExecutionState::replay(&[start.clone(), unknown_tr]),
        Err(KernelError::Petri(FireError::UnknownTransition(TransitionId::const_new::<99>())))
    );

    let unknown_exit = admit_forged(
        &start,
        Fact::CompositeExited {
            parent_scope: ROOT_SCOPE_ID,
            child_scope: ScopeInstanceId::const_new::<88>(),
            exit_token: tok1,
            causes: vec![ev(1, 1)?],
        },
    )?;
    assert_eq!(
        ExecutionState::replay(&[start.clone(), unknown_exit]),
        Err(KernelError::UnknownScope(ScopeInstanceId::const_new::<88>()))
    );

    let unknown_job_submit = admit_forged(
        &start,
        Fact::JobSubmitted {
            job: JobId::const_new::<77>(),
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
            consumed_guidance_count: None,
            causes: vec![ev(1, 1)?],
        },
    )?;
    assert_eq!(
        ExecutionState::replay(&[start, unknown_job_submit]),
        Err(KernelError::UnknownJob(JobId::const_new::<77>()))
    );
    Ok(())
}

#[test]
fn kernel_09_replay_rejects_unknown_scope_bad_composite_and_duplicate_ids() -> TestResult {
    let wf = single_atomic_workflow(CapabilityId::const_new::<1>(), None)?;
    let ctx = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let j1 = JobId::const_new::<1>();
    let start = forged_start_event(&wf, ctx, tag)?;
    let tok1 = KernelToken::new(ev(1, 1)?, ctx, tag);

    let unknown_scope_create = admit_forged(
        &start,
        Fact::JobCreated {
            scope: ScopeInstanceId::const_new::<88>(),
            revision: INITIAL_REVISION_ID,
            job: j1,
            transition: TransitionId::const_new::<1>(),
            input_tokens: vec![(PortKind::Dependency, tok1)],
            causes: vec![ev(1, 1)?],
        },
    )?;
    assert_eq!(
        ExecutionState::replay(&[start.clone(), unknown_scope_create]),
        Err(KernelError::UnknownScope(ScopeInstanceId::const_new::<88>()))
    );

    let bad_comp_enter = admit_forged(
        &start,
        Fact::CompositeEntered {
            parent_scope: ROOT_SCOPE_ID,
            child_scope: ScopeInstanceId::const_new::<2>(),
            parent_revision: INITIAL_REVISION_ID,
            transition: TransitionId::const_new::<1>(),
            consumed_tokens: vec![KernelToken::new(ev(1, 1)?, ContextId::const_new::<99>(), tag)],
            entry_context_id: ctx,
            entry_outcome: tag,
            causes: vec![ev(1, 1)?],
        },
    )?;
    assert_eq!(
        ExecutionState::replay(&[start, bad_comp_enter]),
        Err(KernelError::ReplayLogMismatch(ev(1, 2)?))
    );

    let mut late_d = Driver::new();
    late_d.start(1, wf, ctx, tag)?;
    late_d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j1,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    late_d.ok(Command::ReportFailure { job: j1, reason: FailureKind::TimedOut })?;
    let late_acc =
        late_d.ok(Command::RecordLateNotification { job: j1, detail: "dup".to_owned() })?;
    let mut dup_events = late_d.state.event_log().accepted().to_vec();
    dup_events.push(late_acc);
    assert_eq!(ExecutionState::replay(&dup_events), Err(KernelError::ReplayLogMismatch(ev(1, 4)?)));
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-10`).
#[test]
fn kernel_10_restore_rejected_enforces_idempotency_and_event_id_conflict() -> TestResult {
    let wf = single_atomic_workflow(CapabilityId::const_new::<1>(), None)?;
    let mut d = Driver::new();
    let accepted_id = d.start(1, wf, ContextId::const_new::<1>(), GuardTag::const_new::<1>())?.id();

    let mut replayed = ExecutionState::replay(d.state.event_log().accepted())?;
    let rejected_id = ev(1, 2)?;
    assert_eq!(replayed.restore_rejected(rejected_id), Ok(()));
    assert_eq!(replayed.restore_rejected(rejected_id), Ok(()));
    assert!(replayed.event_log().contains_rejected(rejected_id));
    assert_eq!(
        replayed.apply(Proposal::new(
            rejected_id,
            Command::SubmitJob {
                job: JobId::const_new::<1>(),
                deadline_epoch_ms: None,
                producer_descriptor_id: None
            },
        )),
        Err(Refusal::RepeatedRejectedId(rejected_id))
    );

    assert_eq!(
        replayed.restore_rejected(accepted_id),
        Err(KernelError::EventIdConflict(accepted_id))
    );
    assert!(!replayed.event_log().contains_rejected(accepted_id));
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-11`).
#[test]
fn kernel_11_scope_workflow_exposes_active_root_child_and_spliced_nets() -> TestResult {
    let g1 = GuardTag::const_new::<1>();
    let ctx1 = ContextId::const_new::<1>();
    let root_wf = full_scenario_workflow()?;
    let splice_wf = single_atomic_workflow(CapabilityId::const_new::<88>(), None)?;
    let mut d = Driver::new();
    assert_eq!(d.state.view().scope_workflow(ROOT_SCOPE_ID), None);

    d.start(1, root_wf.clone(), ctx1, g1)?;
    assert_eq!(d.state.view().scope_workflow(ROOT_SCOPE_ID), Some(&root_wf));
    assert_eq!(d.state.view().scope_workflow(ScopeInstanceId::const_new::<99>()), None);

    d.run_atomic(
        ROOT_SCOPE_ID,
        JobId::const_new::<1>(),
        TransitionId::const_new::<1>(),
        vec![0],
        g1,
        ctx1,
    )?;
    let child_scope = ScopeInstanceId::const_new::<2>();
    d.ok(Command::EnterComposite {
        parent_scope: ROOT_SCOPE_ID,
        child_scope,
        transition: TransitionId::const_new::<2>(),
        selected_indices: vec![0],
        entry_context_id: ctx1,
    })?;
    let expected_child = single_atomic_workflow(CapabilityId::const_new::<20>(), None)?;
    assert_eq!(d.state.view().scope_workflow(child_scope), Some(&expected_child));

    let j_splice = JobId::const_new::<2>();
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j_splice,
        transition: TransitionId::const_new::<3>(),
        selected_indices: vec![0],
    })?;
    d.ok(Command::SubmitJob {
        job: j_splice,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    d.ok(Command::MarkRunning { job: j_splice })?;
    let res_ev = d
        .ok(Command::ReportSuccess {
            job: j_splice,
            outcome: g1,
            output_context_id: ctx1,
            proposed_expansion: Some(splice_wf),
        })?
        .id();
    let pre_splice_transitions =
        d.state.view().scope_workflow(ROOT_SCOPE_ID).map(|wf| wf.net().transitions().len());
    d.ok(Command::AdmitSplice {
        scope: ROOT_SCOPE_ID,
        source_result_event: res_ev,
        new_revision: RevisionId::const_new::<2>(),
    })?;
    let post_splice_transitions =
        d.state.view().scope_workflow(ROOT_SCOPE_ID).map(|wf| wf.net().transitions().len());
    assert!(post_splice_transitions > pre_splice_transitions);
    assert_eq!(d.state.view().scope_workflow(child_scope), Some(&expected_child));
    Ok(())
}

fn nested_multi_branch_workflow(
    g_unmatched: GuardTag,
) -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let p7 = PlaceId::const_new::<7>();
    let p8 = PlaceId::const_new::<8>();

    let grandchild_wf = single_atomic_workflow(CapabilityId::const_new::<50>(), None)?;
    let t_fork = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p3, p4, p5],
        CapabilityId::const_new::<10>(),
    )?;
    let t_side_atomic = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p3, None)],
        vec![p6],
        CapabilityId::const_new::<11>(),
    )?;
    let t_side_comp = Transition::try_composite(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p4, None)],
        vec![p7],
        grandchild_wf,
    )?;
    let t_side_guarded = Transition::try_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(p5, Some(g_unmatched))],
        vec![p8],
        CapabilityId::const_new::<12>(),
    )?;
    let child_wf = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p1, p2, p3, p4, p5, p6, p7, p8],
            vec![t_fork, t_side_atomic, t_side_comp, t_side_guarded],
        )?,
        p1,
        p2,
        vec![p6, p7, p8],
    )?;

    let root_p1 = PlaceId::const_new::<1>();
    let root_p2 = PlaceId::const_new::<2>();
    let root_comp = Transition::try_composite(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(root_p1, None)],
        vec![root_p2],
        child_wf,
    )?;
    Ok(WorkflowNet::try_new(
        PetriNet::try_new(vec![root_p1, root_p2], vec![root_comp])?,
        root_p1,
        root_p2,
        Vec::new(),
    )?)
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-12`).
fn assert_replay_matches_driver(d: &Driver) -> TestResult {
    let mut replayed = ExecutionState::replay(d.state.event_log().accepted())?;
    for &rejected_id in d.state.event_log().rejected() {
        replayed.restore_rejected(rejected_id)?;
    }
    assert_eq!(replayed, d.state);
    Ok(())
}

#[test]
fn kernel_12_child_scope_continues_remaining_work_after_output_return() -> TestResult {
    let g1 = GuardTag::const_new::<1>();
    let g_unmatched = GuardTag::const_new::<9>();
    let ctx1 = ContextId::const_new::<1>();
    let child_scope = ScopeInstanceId::const_new::<2>();
    let grandchild_scope = ScopeInstanceId::const_new::<3>();
    let root_wf = nested_multi_branch_workflow(g_unmatched)?;
    let splice_wf = single_atomic_workflow(CapabilityId::const_new::<60>(), None)?;

    let mut d = Driver::new();
    d.start(1, root_wf, ctx1, g1)?;
    d.ok(Command::EnterComposite {
        parent_scope: ROOT_SCOPE_ID,
        child_scope,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
        entry_context_id: ctx1,
    })?;
    d.run_atomic(
        child_scope,
        JobId::const_new::<1>(),
        TransitionId::const_new::<1>(),
        vec![0],
        g1,
        ctx1,
    )?;

    d.ok(Command::ExitComposite { child_scope, exit_token_index: 0 })?;
    assert!(d.state.view().is_root_exited());
    assert_eq!(d.state.view().ready_composite_exits(), Vec::new());
    assert_eq!(
        d.reject(Command::ExitComposite { child_scope, exit_token_index: 0 })?,
        Refusal::DomainRejected(KernelError::MissingExitToken {
            scope: child_scope,
            index: 0,
            available: 0,
        })
    );

    let rollup_after_exit = d.state.view().scope_rollup();
    assert_eq!(rollup_after_exit[0].output_state, ScopeOutputState::Returned);
    assert_eq!(rollup_after_exit[0].drain_state, ScopeDrainState::Active);
    assert_eq!(rollup_after_exit[1].output_state, ScopeOutputState::Returned);
    assert_eq!(rollup_after_exit[1].drain_state, ScopeDrainState::Active);
    assert_eq!(d.state.view().ready_atomic_transitions().len(), 1);
    assert_eq!(d.state.view().ready_composite_entries().len(), 1);
    assert_eq!(d.state.view().unmatched_guarded_tokens().len(), 1);

    let j_side = JobId::const_new::<2>();
    d.ok(Command::CreateJob {
        scope: child_scope,
        job: j_side,
        transition: TransitionId::const_new::<2>(),
        selected_indices: vec![0],
    })?;
    d.ok(Command::SubmitJob {
        job: j_side,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    d.ok(Command::MarkRunning { job: j_side })?;
    let splice_ev = d
        .ok(Command::ReportSuccess {
            job: j_side,
            outcome: g1,
            output_context_id: ctx1,
            proposed_expansion: Some(splice_wf),
        })?
        .id();
    assert_eq!(d.state.view().scope_rollup()[1].drain_state, ScopeDrainState::Active);
    d.ok(Command::AdmitSplice {
        scope: child_scope,
        source_result_event: splice_ev,
        new_revision: RevisionId::const_new::<2>(),
    })?;
    let spliced_tid = d.state.view().ready_atomic_transitions()[0].transition;
    d.run_atomic(child_scope, JobId::const_new::<3>(), spliced_tid, vec![0], g1, ctx1)?;

    d.ok(Command::EnterComposite {
        parent_scope: child_scope,
        child_scope: grandchild_scope,
        transition: TransitionId::const_new::<3>(),
        selected_indices: vec![0],
        entry_context_id: ctx1,
    })?;
    d.run_atomic(
        grandchild_scope,
        JobId::const_new::<4>(),
        TransitionId::const_new::<1>(),
        vec![0],
        g1,
        ctx1,
    )?;
    assert_eq!(d.state.view().ready_composite_exits(), vec![(grandchild_scope, 0)]);
    let gc_rollup = &d.state.view().scope_rollup()[2];
    assert_eq!(gc_rollup.output_state, ScopeOutputState::Pending);
    assert_eq!(gc_rollup.drain_state, ScopeDrainState::Active);

    d.ok(Command::ExitComposite { child_scope: grandchild_scope, exit_token_index: 0 })?;
    let rollup_final = d.state.view().scope_rollup();
    assert_eq!(rollup_final[2].output_state, ScopeOutputState::Returned);
    assert_eq!(rollup_final[2].drain_state, ScopeDrainState::Drained);
    assert_eq!(rollup_final[1].drain_state, ScopeDrainState::Active);
    assert_eq!(rollup_final[0].drain_state, ScopeDrainState::Active);

    assert_replay_matches_driver(&d)
}

fn linear_chain_workflow(
    steps: usize,
    cap: CapabilityId,
) -> Result<WorkflowNet<CapabilityId, GuardTag>, Box<dyn core::error::Error>> {
    let mut places = Vec::with_capacity(steps + 1);
    for idx in 1..=(steps + 1) {
        places.push(PlaceId::try_from_u16(u16::try_from(idx)?).ok_or("invalid PlaceId")?);
    }
    let mut transitions = Vec::with_capacity(steps);
    for idx in 0..steps {
        let tid =
            TransitionId::try_from_u16(u16::try_from(idx + 1)?).ok_or("invalid TransitionId")?;
        transitions.push(Transition::try_atomic(
            tid,
            vec![InputPort::dependency(places[idx], None)],
            vec![places[idx + 1]],
            cap,
        )?);
    }
    let net = PetriNet::try_new(places.clone(), transitions)?;
    Ok(WorkflowNet::try_new(net, places[0], places[steps], Vec::new())?)
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-13`).
#[test]
fn kernel_13_reject_splice_clears_inadmissible_expansion_and_enforces_at_most_once() -> TestResult {
    let ctx1 = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();

    // 1. Oversized inline expansion exceeding MAX_PLACES (2 + (MAX_PLACES - 1) > MAX_PLACES).
    let root_wf = linear_chain_workflow(1, CapabilityId::const_new::<1>())?;
    let oversized_wf =
        linear_chain_workflow(symbiote_petri::MAX_PLACES - 1, CapabilityId::const_new::<2>())?;
    let mut d = Driver::new();
    let start_ev = d.start(1, root_wf.clone(), ctx1, tag)?.id();
    let j1 = JobId::const_new::<1>();
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j1,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    d.ok(Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    d.ok(Command::MarkRunning { job: j1 })?;
    let res_ev = d
        .ok(Command::ReportSuccess {
            job: j1,
            outcome: tag,
            output_context_id: ctx1,
            proposed_expansion: Some(oversized_wf),
        })?
        .id();
    assert_eq!(d.state.view().pending_expansions(), vec![(ROOT_SCOPE_ID, res_ev)]);
    assert_eq!(
        d.state.view().pending_splice_admissibility(ROOT_SCOPE_ID, res_ev),
        Some(SpliceAdmissibility::Inadmissible)
    );
    assert_eq!(d.state.view().scope_rollup()[0].drain_state, ScopeDrainState::Active);

    // Wrong scope or unknown scope rejects cleanly before removing the pending expansion.
    assert_eq!(
        d.reject(Command::RejectSplice {
            scope: ScopeInstanceId::const_new::<99>(),
            source_result_event: res_ev,
        })?,
        Refusal::DomainRejected(KernelError::UnknownScope(ScopeInstanceId::const_new::<99>()))
    );

    // RejectSplice resolves the inadmissible pending expansion atomically with zero data tokens.
    let rejected =
        d.ok(Command::RejectSplice { scope: ROOT_SCOPE_ID, source_result_event: res_ev })?;
    assert_eq!(
        rejected.payload(),
        &Fact::SpliceRejected {
            scope: ROOT_SCOPE_ID,
            source_result_event: res_ev,
            reason: SpliceRejectionReason::PlaceLimitExceeded,
            causes: vec![res_ev, start_ev],
        }
    );
    assert_eq!(d.state.view().pending_expansions(), Vec::new());
    assert_eq!(d.state.view().scope_revision(ROOT_SCOPE_ID), Some(INITIAL_REVISION_ID));
    assert_eq!(d.state.view().scope_workflow(ROOT_SCOPE_ID), Some(&root_wf));
    assert!(!d.state.view().is_root_exited());
    assert_eq!(d.state.view().scope_rollup()[0].drain_state, ScopeDrainState::Drained);

    // At-most-once resolution: re-rejecting or admitting fails with PendingExpansionNotFound.
    assert_eq!(
        d.reject(Command::RejectSplice { scope: ROOT_SCOPE_ID, source_result_event: res_ev })?,
        Refusal::DomainRejected(KernelError::PendingExpansionNotFound {
            scope: ROOT_SCOPE_ID,
            source_result_event: res_ev,
        })
    );
    assert_eq!(
        d.reject(Command::AdmitSplice {
            scope: ROOT_SCOPE_ID,
            source_result_event: res_ev,
            new_revision: RevisionId::const_new::<2>(),
        })?,
        Refusal::DomainRejected(KernelError::PendingExpansionNotFound {
            scope: ROOT_SCOPE_ID,
            source_result_event: res_ev,
        })
    );

    let mut replayed = ExecutionState::replay(d.state.event_log().accepted())?;
    for &rej in d.state.event_log().rejected() {
        replayed.restore_rejected(rej)?;
    }
    assert_eq!(replayed, d.state);
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-13`).
#[test]
fn kernel_13_reject_splice_forbids_admissible_and_handles_concurrent_overflow() -> TestResult {
    let ctx1 = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();

    // Parallel fork/join with two half-capacity-plus expansions: each fits alone,
    // but admitting the first makes the second overflow MAX_PLACES.
    let wf = parallel_two_branch_workflow()?;
    let half_plus = (symbiote_petri::MAX_PLACES / 2) + 2;
    let exp_a = linear_chain_workflow(half_plus, CapabilityId::const_new::<20>())?;
    let exp_b = linear_chain_workflow(half_plus, CapabilityId::const_new::<21>())?;
    let mut d = Driver::new();
    d.start(2, wf, ctx1, tag)?;
    d.run_atomic(
        ROOT_SCOPE_ID,
        JobId::const_new::<1>(),
        TransitionId::const_new::<1>(),
        vec![0],
        tag,
        ctx1,
    )?;

    let j_a = JobId::const_new::<2>();
    let j_b = JobId::const_new::<3>();
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j_a,
        transition: TransitionId::const_new::<2>(),
        selected_indices: vec![0],
    })?;
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j_b,
        transition: TransitionId::const_new::<3>(),
        selected_indices: vec![0],
    })?;
    d.ok(Command::SubmitJob { job: j_a, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    d.ok(Command::MarkRunning { job: j_a })?;
    d.ok(Command::SubmitJob { job: j_b, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    d.ok(Command::MarkRunning { job: j_b })?;

    let ev_a = d
        .ok(Command::ReportSuccess {
            job: j_a,
            outcome: tag,
            output_context_id: ctx1,
            proposed_expansion: Some(exp_a),
        })?
        .id();
    let ev_b = d
        .ok(Command::ReportSuccess {
            job: j_b,
            outcome: tag,
            output_context_id: ctx1,
            proposed_expansion: Some(exp_b),
        })?
        .id();

    // Both expansions are admissible before the first splice lands: RejectSplice must fail closed.
    assert_eq!(
        d.state.view().pending_splice_admissibility(ROOT_SCOPE_ID, ev_a),
        Some(SpliceAdmissibility::Admissible)
    );
    assert_eq!(
        d.state.view().pending_splice_admissibility(ROOT_SCOPE_ID, ev_b),
        Some(SpliceAdmissibility::Admissible)
    );
    assert_eq!(
        d.reject(Command::RejectSplice { scope: ROOT_SCOPE_ID, source_result_event: ev_b })?,
        Refusal::DomainRejected(KernelError::SpliceStillAdmissible {
            scope: ROOT_SCOPE_ID,
            source_result_event: ev_b,
        })
    );

    // Admit expansion A at RevisionId 2; expansion B now exceeds MAX_PLACES.
    let admit_a = d
        .ok(Command::AdmitSplice {
            scope: ROOT_SCOPE_ID,
            source_result_event: ev_a,
            new_revision: RevisionId::const_new::<2>(),
        })?
        .id();
    assert_eq!(
        d.state.view().pending_splice_admissibility(ROOT_SCOPE_ID, ev_b),
        Some(SpliceAdmissibility::Inadmissible)
    );

    let reject_b =
        d.ok(Command::RejectSplice { scope: ROOT_SCOPE_ID, source_result_event: ev_b })?;
    assert_eq!(
        reject_b.payload(),
        &Fact::SpliceRejected {
            scope: ROOT_SCOPE_ID,
            source_result_event: ev_b,
            reason: SpliceRejectionReason::PlaceLimitExceeded,
            causes: vec![ev_b, admit_a],
        }
    );
    assert_eq!(d.state.view().pending_expansions(), Vec::new());

    let mut replayed = ExecutionState::replay(d.state.event_log().accepted())?;
    for &rej in d.state.event_log().rejected() {
        replayed.restore_rejected(rej)?;
    }
    assert_eq!(replayed, d.state);
    Ok(())
}

fn composite_with_terminal_branch_workflow() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let child_net = PetriNet::try_new(
        vec![p1, p2, p3, p4, p5],
        vec![
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3],
                CapabilityId::const_new::<1>(),
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p4],
                CapabilityId::const_new::<2>(),
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p5],
                CapabilityId::const_new::<3>(),
            )?,
        ],
    )?;
    let child_wf = WorkflowNet::try_new(child_net, p1, p4, vec![p5])?;
    Ok(WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p1, p2],
            vec![Transition::try_composite(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                child_wf,
            )?],
        )?,
        p1,
        p2,
        Vec::new(),
    )?)
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-13`).
#[test]
fn kernel_13_reject_splice_checks_wrong_scope_and_drains_returned_child_scope() -> TestResult {
    let ctx1 = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let parent_wf = composite_with_terminal_branch_workflow()?;
    let oversized_wf =
        linear_chain_workflow(symbiote_petri::MAX_PLACES - 1, CapabilityId::const_new::<9>())?;

    let mut d = Driver::new();
    d.start(3, parent_wf, ctx1, tag)?;
    let child_scope = ScopeInstanceId::const_new::<2>();
    d.ok(Command::EnterComposite {
        parent_scope: ROOT_SCOPE_ID,
        child_scope,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
        entry_context_id: ctx1,
    })?;
    d.run_atomic(
        child_scope,
        JobId::const_new::<1>(),
        TransitionId::const_new::<1>(),
        vec![0],
        tag,
        ctx1,
    )?;
    d.run_atomic(
        child_scope,
        JobId::const_new::<2>(),
        TransitionId::const_new::<2>(),
        vec![0],
        tag,
        ctx1,
    )?;
    // Return child exit output first so child scope is ScopeOutputState::Returned.
    d.ok(Command::ExitComposite { child_scope, exit_token_index: 0 })?;

    let j_side = JobId::const_new::<3>();
    d.ok(Command::CreateJob {
        scope: child_scope,
        job: j_side,
        transition: TransitionId::const_new::<3>(),
        selected_indices: vec![0],
    })?;
    d.ok(Command::SubmitJob {
        job: j_side,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    d.ok(Command::MarkRunning { job: j_side })?;
    let side_ev = d
        .ok(Command::ReportSuccess {
            job: j_side,
            outcome: tag,
            output_context_id: ctx1,
            proposed_expansion: Some(oversized_wf),
        })?
        .id();

    // Wrong scope returns None from pending_splice_admissibility and rejects with PendingExpansionNotFound.
    assert_eq!(d.state.view().pending_splice_admissibility(ROOT_SCOPE_ID, side_ev), None);
    assert_eq!(
        d.reject(Command::RejectSplice { scope: ROOT_SCOPE_ID, source_result_event: side_ev })?,
        Refusal::DomainRejected(KernelError::PendingExpansionNotFound {
            scope: ROOT_SCOPE_ID,
            source_result_event: side_ev,
        })
    );
    assert_eq!(d.state.view().scope_rollup()[1].output_state, ScopeOutputState::Returned);
    assert_eq!(d.state.view().scope_rollup()[1].drain_state, ScopeDrainState::Active);

    // RejectSplice succeeds after ExitComposite and drains both child and root scopes.
    d.ok(Command::RejectSplice { scope: child_scope, source_result_event: side_ev })?;
    let rollup = d.state.view().scope_rollup();
    assert_eq!(rollup[1].output_state, ScopeOutputState::Returned);
    assert_eq!(rollup[1].drain_state, ScopeDrainState::Drained);
    assert_eq!(rollup[0].output_state, ScopeOutputState::Returned);
    assert_eq!(rollup[0].drain_state, ScopeDrainState::Drained);

    let mut replayed = ExecutionState::replay(d.state.event_log().accepted())?;
    for &rej in d.state.event_log().rejected() {
        replayed.restore_rejected(rej)?;
    }
    assert_eq!(replayed, d.state);
    Ok(())
}

fn cross_scope_splice_workflow() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let child_wf = single_atomic_workflow(CapabilityId::const_new::<2>(), None)?;
    let net = PetriNet::try_new(
        vec![p1, p2, p3, p4, p5, p6],
        vec![
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3],
                CapabilityId::const_new::<1>(),
            )?,
            Transition::try_composite(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p4],
                child_wf,
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p5],
                CapabilityId::const_new::<3>(),
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                vec![p6],
                CapabilityId::const_new::<4>(),
            )?,
        ],
    )?;
    Ok(WorkflowNet::try_new(net, p1, p6, Vec::new())?)
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-13`).
#[test]
fn kernel_13_reject_splice_resolves_revision_space_exhaustion_across_scopes() -> TestResult {
    let ctx = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let parent_wf = cross_scope_splice_workflow()?;
    let small_expansion = single_atomic_workflow(CapabilityId::const_new::<9>(), None)?;

    let mut d = Driver::new();
    d.start(4, parent_wf, ctx, tag)?;
    // Fork in ROOT_SCOPE_ID so composite child_scope (Scope A) and ROOT_SCOPE_ID (Scope B)
    // run distinct pending expansions concurrently.
    d.run_atomic(
        ROOT_SCOPE_ID,
        JobId::const_new::<1>(),
        TransitionId::const_new::<1>(),
        vec![0],
        tag,
        ctx,
    )?;

    let child_scope = ScopeInstanceId::const_new::<2>();
    d.ok(Command::EnterComposite {
        parent_scope: ROOT_SCOPE_ID,
        child_scope,
        transition: TransitionId::const_new::<2>(),
        selected_indices: vec![0],
        entry_context_id: ctx,
    })?;

    let mut propose_splice = |scope: ScopeInstanceId,
                              job: JobId,
                              transition: TransitionId|
     -> TestResult<EventId> {
        d.ok(Command::CreateJob { scope, job, transition, selected_indices: vec![0] })?;
        d.ok(Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None })?;
        d.ok(Command::MarkRunning { job })?;
        Ok(d.ok(Command::ReportSuccess {
            job,
            outcome: tag,
            output_context_id: ctx,
            proposed_expansion: Some(small_expansion.clone()),
        })?
        .id())
    };
    let ev_a =
        propose_splice(child_scope, JobId::const_new::<2>(), TransitionId::const_new::<1>())?;
    let ev_b =
        propose_splice(ROOT_SCOPE_ID, JobId::const_new::<3>(), TransitionId::const_new::<3>())?;

    // Before RevisionId::MAX, both pending expansions in distinct scopes are admissible.
    assert_eq!(
        d.state.view().pending_splice_admissibility(child_scope, ev_a),
        Some(SpliceAdmissibility::Admissible)
    );
    assert_eq!(
        d.state.view().pending_splice_admissibility(ROOT_SCOPE_ID, ev_b),
        Some(SpliceAdmissibility::Admissible)
    );

    // Admit ev_a in child_scope (Scope A) at RevisionId::MAX, exhausting revision space globally.
    let admit_max_ev = d
        .ok(Command::AdmitSplice {
            scope: child_scope,
            source_result_event: ev_a,
            new_revision: RevisionId::MAX,
        })?
        .id();

    // Structurally valid ev_b in distinct ROOT_SCOPE_ID (Scope B) must report Inadmissible
    // and cite admit_max_ev from Scope A via self.latest_revision_event.
    assert_eq!(
        d.state.view().pending_splice_admissibility(ROOT_SCOPE_ID, ev_b),
        Some(SpliceAdmissibility::Inadmissible)
    );
    let rej_fact =
        d.ok(Command::RejectSplice { scope: ROOT_SCOPE_ID, source_result_event: ev_b })?;
    assert!(matches!(
        rej_fact.payload(),
        Fact::SpliceRejected {
            scope,
            source_result_event,
            reason: SpliceRejectionReason::RevisionSpaceExhausted,
            causes,
        } if *scope == ROOT_SCOPE_ID
            && *source_result_event == ev_b
            && causes.contains(&admit_max_ev)
    ));
    assert_eq!(d.state.view().pending_expansions(), Vec::new());
    assert_eq!(d.state.view().scope_revision(child_scope), Some(RevisionId::MAX));
    assert_eq!(d.state.view().highest_revision(), RevisionId::MAX);
    assert_eq!(d.state.view().scope_revision(ROOT_SCOPE_ID), Some(INITIAL_REVISION_ID));

    let accepted = d.state.event_log().accepted();
    let replayed = ExecutionState::replay(accepted)?;
    assert_eq!(replayed, d.state);

    // Replaying Scope B's RejectSplice before Scope A's RevisionId::MAX AdmitSplice must fail.
    let n = accepted.len();
    let mut swapped = accepted[..n - 2].to_vec();
    swapped.push(accepted[n - 1].clone());
    swapped.push(accepted[n - 2].clone());
    assert!(ExecutionState::replay(&swapped).is_err());
    Ok(())
}

fn multi_input_composite_workflow() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let child_wf = single_atomic_workflow(CapabilityId::const_new::<50>(), None)?;
    let net = PetriNet::try_new(
        vec![p1, p2, p3, p4],
        vec![
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3],
                CapabilityId::const_new::<1>(),
            )?,
            Transition::try_composite(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None), InputPort::dependency(p3, None)],
                vec![p4],
                child_wf,
            )?,
        ],
    )?;
    Ok(WorkflowNet::try_new(net, p1, p4, Vec::new())?)
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-14`).
#[test]
fn kernel_14_reject_composite_entry_forbids_single_and_same_context_without_store() -> TestResult {
    let ctx1 = ContextId::const_new::<1>();
    let ctx2 = ContextId::const_new::<2>();
    let tag = GuardTag::const_new::<1>();

    // Same-ContextId multi-port join cannot exceed MAX_CONTEXT_ITEMS and fails closed even without ContextStore.
    let mut same_ctx_driver = Driver::new();
    same_ctx_driver.start(14, multi_input_composite_workflow()?, ctx1, tag)?;
    same_ctx_driver.run_atomic(
        ROOT_SCOPE_ID,
        JobId::const_new::<1>(),
        TransitionId::const_new::<1>(),
        vec![0],
        tag,
        ctx2,
    )?;
    assert_eq!(
        same_ctx_driver.reject(Command::RejectCompositeEntry {
            parent_scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<2>(),
            selected_indices: vec![0, 0],
            reason: CompositeEntryRejectionReason::ContextLimitExceeded,
        })?,
        Refusal::DomainRejected(KernelError::CompositeEntryStillAdmissible {
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<2>(),
        })
    );

    // Single-dependency composite also fails closed without ContextStore.
    let mut single_driver = Driver::new();
    single_driver.start(14, guarded_branch_composite_workflow()?, ctx1, tag)?;
    assert_eq!(
        single_driver.reject(Command::RejectCompositeEntry {
            parent_scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            selected_indices: vec![0],
            reason: CompositeEntryRejectionReason::ContextLimitExceeded,
        })?,
        Refusal::DomainRejected(KernelError::CompositeEntryStillAdmissible {
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
        })
    );
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-14`).
#[test]
fn kernel_14_reject_composite_entry_consumes_tokens_and_enforces_validation() -> TestResult {
    let ctx1 = ContextId::const_new::<1>();
    let ctx2 = ContextId::const_new::<2>();
    let ctx3 = ContextId::const_new::<3>();
    let tag = GuardTag::const_new::<1>();

    let wf = two_branch_composite_workflow()?;
    let mut d = Driver::new();
    let start_ev = d.start(14, wf, ctx1, tag)?.id();

    // Atomic transition rejects RejectCompositeEntry with ExpectedCompositeTransition.
    assert_eq!(
        d.reject(Command::RejectCompositeEntry {
            parent_scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            selected_indices: vec![0],
            reason: CompositeEntryRejectionReason::ContextLimitExceeded,
        })?,
        Refusal::DomainRejected(KernelError::ExpectedCompositeTransition(
            TransitionId::const_new::<1>(),
        ))
    );

    // Unknown scope fails closed with UnknownScope.
    assert_eq!(
        d.reject(Command::RejectCompositeEntry {
            parent_scope: ScopeInstanceId::const_new::<99>(),
            transition: TransitionId::const_new::<4>(),
            selected_indices: vec![0, 0],
            reason: CompositeEntryRejectionReason::ContextLimitExceeded,
        })?,
        Refusal::DomainRejected(KernelError::UnknownScope(ScopeInstanceId::const_new::<99>()))
    );

    // Produce two distinct Dependency ContextIds on p4 and p5 to enable composite T4.
    d.run_atomic(
        ROOT_SCOPE_ID,
        JobId::const_new::<1>(),
        TransitionId::const_new::<1>(),
        vec![0],
        tag,
        ctx1,
    )?;
    let left_ev = d
        .run_atomic(
            ROOT_SCOPE_ID,
            JobId::const_new::<2>(),
            TransitionId::const_new::<2>(),
            vec![0],
            tag,
            ctx2,
        )?
        .id();
    let right_ev = d
        .run_atomic(
            ROOT_SCOPE_ID,
            JobId::const_new::<3>(),
            TransitionId::const_new::<3>(),
            vec![0],
            tag,
            ctx3,
        )?
        .id();
    assert_eq!(d.state.view().ready_composite_entries().len(), 1);

    // RejectCompositeEntry consumes both tokens, emits zero outputs, creates no child scope.
    let rejected = d.ok(Command::RejectCompositeEntry {
        parent_scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<4>(),
        selected_indices: vec![0, 0],
        reason: CompositeEntryRejectionReason::ContextLimitExceeded,
    })?;
    assert_eq!(
        rejected.payload(),
        &Fact::CompositeEntryRejected {
            parent_scope: ROOT_SCOPE_ID,
            parent_revision: INITIAL_REVISION_ID,
            transition: TransitionId::const_new::<4>(),
            consumed_tokens: vec![
                KernelToken::new(left_ev, ctx2, tag),
                KernelToken::new(right_ev, ctx3, tag),
            ],
            reason: CompositeEntryRejectionReason::ContextLimitExceeded,
            causes: vec![left_ev, right_ev, start_ev],
        }
    );
    assert_eq!(d.state.view().ready_composite_entries(), Vec::new());
    assert_eq!(d.state.view().scope_rollup().len(), 1);
    assert!(!d.state.view().is_root_exited());
    assert_eq!(d.state.view().scope_revision(ROOT_SCOPE_ID), Some(INITIAL_REVISION_ID));
    assert_eq!(d.state.view().scope_rollup()[0].drain_state, ScopeDrainState::Drained);

    // Re-rejecting the already-consumed tokens fails closed with TokenIndexOutOfBounds.
    assert_eq!(
        d.reject(Command::RejectCompositeEntry {
            parent_scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<4>(),
            selected_indices: vec![0, 0],
            reason: CompositeEntryRejectionReason::ContextLimitExceeded,
        })?,
        Refusal::DomainRejected(KernelError::Petri(FireError::TokenIndexOutOfBounds {
            place: PlaceId::const_new::<4>(),
            index: 0,
            available: 0,
        }))
    );

    let mut replayed = ExecutionState::replay(d.state.event_log().accepted())?;
    for &rej in d.state.event_log().rejected() {
        replayed.restore_rejected(rej)?;
    }
    assert_eq!(replayed, d.state);
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-14`).
#[test]
fn kernel_14_reject_composite_entry_supports_store_record_reasons() -> TestResult {
    let tag = GuardTag::const_new::<1>();
    for store_reason in [
        CompositeEntryRejectionReason::RecordTooLarge,
        CompositeEntryRejectionReason::InvalidRecord,
    ] {
        let mut store = ContextStore::<String>::new();
        let c1 = store.intern(Context::try_new(vec!["goal".to_owned()])?)?;
        let c2 = store.intern(Context::try_new(vec!["goal".to_owned(), "left".to_owned()])?)?;
        let c3 = store.intern(Context::try_new(vec!["goal".to_owned(), "right".to_owned()])?)?;
        let mut s = Driver::new();
        s.start(14, two_branch_composite_workflow()?, c1, tag)?;
        s.run_atomic(
            ROOT_SCOPE_ID,
            JobId::const_new::<1>(),
            TransitionId::const_new::<1>(),
            vec![0],
            tag,
            c1,
        )?;
        s.run_atomic(
            ROOT_SCOPE_ID,
            JobId::const_new::<2>(),
            TransitionId::const_new::<2>(),
            vec![0],
            tag,
            c2,
        )?;
        s.run_atomic(
            ROOT_SCOPE_ID,
            JobId::const_new::<3>(),
            TransitionId::const_new::<3>(),
            vec![0],
            tag,
            c3,
        )?;
        let eid = EventId::try_new(1, 50)?;
        let fact = s.state.apply_with_contexts(
            Proposal::new(
                eid,
                Command::RejectCompositeEntry {
                    parent_scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<4>(),
                    selected_indices: vec![0, 0],
                    reason: store_reason,
                },
            ),
            &store,
        )?;
        assert!(matches!(
            fact.payload(),
            Fact::CompositeEntryRejected { reason, .. } if *reason == store_reason
        ));
        let replayed_checked =
            ExecutionState::replay_with_contexts(s.state.event_log().accepted(), &store)?;
        assert_eq!(replayed_checked, s.state);
    }
    Ok(())
}

fn returned_child_confluence_workflow()
-> TestResult<(WorkflowNet<CapabilityId, GuardTag>, WorkflowNet<CapabilityId, GuardTag>)> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let p7 = PlaceId::const_new::<7>();
    let p8 = PlaceId::const_new::<8>();
    let p9 = PlaceId::const_new::<9>();
    let p10 = PlaceId::const_new::<10>();

    let inner_wf = single_atomic_workflow(CapabilityId::const_new::<50>(), None)?;
    let splice_wf = single_atomic_workflow(CapabilityId::const_new::<60>(), None)?;
    let child_wf = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p1, p2, p3, p4, p5, p6, p7, p8, p9, p10],
            vec![
                Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p3, p10, p8],
                    CapabilityId::const_new::<1>(),
                )?,
                Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p2, None)],
                    vec![p5],
                    CapabilityId::const_new::<2>(),
                )?,
                Transition::try_atomic(
                    TransitionId::const_new::<3>(),
                    vec![InputPort::dependency(p3, None)],
                    vec![p6],
                    CapabilityId::const_new::<3>(),
                )?,
                Transition::try_composite(
                    TransitionId::const_new::<4>(),
                    vec![InputPort::dependency(p4, None), InputPort::dependency(p9, None)],
                    vec![p7],
                    inner_wf,
                )?,
                Transition::try_atomic(
                    TransitionId::const_new::<5>(),
                    vec![InputPort::dependency(p8, None)],
                    vec![p9],
                    CapabilityId::const_new::<5>(),
                )?,
                Transition::try_atomic(
                    TransitionId::const_new::<6>(),
                    vec![InputPort::dependency(p10, None)],
                    vec![p4],
                    CapabilityId::const_new::<6>(),
                )?,
            ],
        )?,
        p1,
        p5,
        vec![p6, p7],
    )?;
    let parent_wf = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p1, p2],
            vec![Transition::try_composite(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                child_wf,
            )?],
        )?,
        p1,
        p2,
        Vec::new(),
    )?;
    Ok((parent_wf, splice_wf))
}

fn assert_confluent_replay_permutations(
    state: &ExecutionState,
    contexts: &ContextStore<u64>,
    child_scope: ScopeInstanceId,
) -> TestResult {
    let accepted = state.event_log().accepted();
    let n = accepted.len();
    let prefix = &accepted[..n - 3];
    let ev_exit = accepted[n - 3].clone();
    let ev_rej = accepted[n - 2].clone();
    let ev_splice = accepted[n - 1].clone();

    for tail in [
        [ev_exit.clone(), ev_rej.clone(), ev_splice.clone()],
        [ev_rej.clone(), ev_exit.clone(), ev_splice.clone()],
        [ev_rej.clone(), ev_splice.clone(), ev_exit.clone()],
    ] {
        let mut perm = prefix.to_vec();
        perm.extend(tail);
        let replayed = ExecutionState::replay_with_contexts(&perm, contexts)?;
        assert_eq!(replayed.view().scope_rollup(), state.view().scope_rollup());
        assert_eq!(
            replayed.view().scope_marking(child_scope),
            state.view().scope_marking(child_scope)
        );
        assert_eq!(
            replayed.view().scope_marking(ROOT_SCOPE_ID),
            state.view().scope_marking(ROOT_SCOPE_ID)
        );
        assert_eq!(
            replayed.view().scope_workflow(child_scope),
            state.view().scope_workflow(child_scope)
        );
    }

    // Replaying splice before rej must fail because splice causally depends on rej.
    let mut bad = prefix.to_vec();
    bad.extend([ev_splice, ev_rej, ev_exit]);
    assert!(ExecutionState::replay_with_contexts(&bad, contexts).is_err());
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-14`).
#[test]
fn kernel_14_reject_composite_entry_in_returned_child_scope_and_splice_confluence() -> TestResult {
    let (parent_wf, splice_wf) = returned_child_confluence_workflow()?;
    let mut store = ContextStore::<u64>::new();
    let ctx = store.intern(Context::empty())?;
    let ctx_left = store.intern(Context::try_new((1u64..=129).collect())?)?;
    let ctx_right = store.intern(Context::try_new((1001u64..=1128).collect())?)?;
    let tag = GuardTag::const_new::<1>();
    let child_scope = ScopeInstanceId::const_new::<2>();
    let mut state = ExecutionState::new();
    let mut seq = 0u64;
    let mut apply_cmd =
        |st: &mut ExecutionState, producer: u16, cmd: Command| -> TestResult<EventId> {
            seq += 1;
            let eid = EventId::try_new(producer, seq)?;
            Ok(st.apply_with_contexts(Proposal::new(eid, cmd), &store)?.id())
        };

    let _ = apply_cmd(
        &mut state,
        1,
        Command::StartSession {
            session: SessionId::const_new::<15>(),
            workflow: parent_wf,
            initial_context_id: ctx,
            entry_outcome: tag,
            run_salt: None,
        },
    )?;
    let _ = apply_cmd(
        &mut state,
        1,
        Command::EnterComposite {
            parent_scope: ROOT_SCOPE_ID,
            child_scope,
            transition: TransitionId::const_new::<1>(),
            selected_indices: vec![0],
            entry_context_id: ctx,
        },
    )?;

    // Execute T1 (fork), T2 (exit), T3 (splice proposal), T6 (left 129 items), and T5 (right 128 items).
    for (job_raw, tid_raw, out_ctx, exp) in [
        (1, 1, ctx, None),
        (2, 2, ctx, None),
        (3, 3, ctx, Some(splice_wf)),
        (5, 6, ctx_left, None),
        (4, 5, ctx_right, None),
    ] {
        let job = JobId::try_from_u64(job_raw).ok_or("invalid JobId")?;
        let _ = apply_cmd(
            &mut state,
            1,
            Command::CreateJob {
                scope: child_scope,
                job,
                transition: TransitionId::try_from_u16(tid_raw).ok_or("invalid TransitionId")?,
                selected_indices: vec![0],
            },
        )?;
        let _ = apply_cmd(
            &mut state,
            1,
            Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None },
        )?;
        let _ = apply_cmd(&mut state, 2, Command::MarkRunning { job })?;
        let _ = apply_cmd(
            &mut state,
            2,
            Command::ReportSuccess {
                job,
                outcome: tag,
                output_context_id: out_ctx,
                proposed_expansion: exp,
            },
        )?;
    }
    let splice_source_ev = state.view().pending_expansions()[0].1;

    // Return child exit output first so child_scope is ScopeOutputState::Returned.
    let _ = apply_cmd(&mut state, 3, Command::ExitComposite { child_scope, exit_token_index: 0 })?;
    assert_eq!(state.view().scope_output_state(child_scope), Some(ScopeOutputState::Returned));

    // RejectCompositeEntry succeeds in the Returned child scope and registers as structural reader.
    let rej_ev = apply_cmd(
        &mut state,
        4,
        Command::RejectCompositeEntry {
            parent_scope: child_scope,
            transition: TransitionId::const_new::<4>(),
            selected_indices: vec![0, 0],
            reason: CompositeEntryRejectionReason::ContextLimitExceeded,
        },
    )?;

    // Same-scope AdmitSplice cites rej_ev in its causes for pure Fact::causes() confluence.
    seq += 1;
    let splice_accepted = state.apply_with_contexts(
        Proposal::new(
            EventId::try_new(5, seq)?,
            Command::AdmitSplice {
                scope: child_scope,
                source_result_event: splice_source_ev,
                new_revision: RevisionId::const_new::<2>(),
            },
        ),
        &store,
    )?;
    assert!(splice_accepted.payload().causes().contains(&rej_ev));

    assert_confluent_replay_permutations(&state, &store, child_scope)
}

fn double_exit_composite_workflow() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let child_wf = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p1, p2, p3, p4],
            vec![
                Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p3],
                    CapabilityId::const_new::<1>(),
                )?,
                Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p2, None)],
                    vec![p4],
                    CapabilityId::const_new::<2>(),
                )?,
                Transition::try_atomic(
                    TransitionId::const_new::<3>(),
                    vec![InputPort::dependency(p3, None)],
                    vec![p4],
                    CapabilityId::const_new::<3>(),
                )?,
            ],
        )?,
        p1,
        p4,
        Vec::new(),
    )?;
    Ok(WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p1, p2],
            vec![Transition::try_composite(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                child_wf,
            )?],
        )?,
        p1,
        p2,
        Vec::new(),
    )?)
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-12`).
#[test]
fn kernel_12_child_scope_forwards_multiple_exit_tokens_confluently() -> TestResult {
    let wf = double_exit_composite_workflow()?;
    let ctx1 = ContextId::const_new::<1>();
    let ctx2 = ContextId::const_new::<2>();
    let ctx3 = ContextId::const_new::<3>();
    let tag = GuardTag::const_new::<1>();
    let child_scope = ScopeInstanceId::const_new::<2>();

    let mut d = Driver::new();
    d.start(12, wf, ctx1, tag)?;
    d.ok(Command::EnterComposite {
        parent_scope: ROOT_SCOPE_ID,
        child_scope,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
        entry_context_id: ctx1,
    })?;
    d.run_atomic(
        child_scope,
        JobId::const_new::<1>(),
        TransitionId::const_new::<1>(),
        vec![0],
        tag,
        ctx1,
    )?;
    d.run_atomic(
        child_scope,
        JobId::const_new::<2>(),
        TransitionId::const_new::<2>(),
        vec![0],
        tag,
        ctx2,
    )?;
    d.run_atomic(
        child_scope,
        JobId::const_new::<3>(),
        TransitionId::const_new::<3>(),
        vec![0],
        tag,
        ctx3,
    )?;

    // Both tokens reside on child.exit(); first ExitComposite leaves the second token ready
    // and keeps the child scope Active until every exit token is forwarded.
    assert_eq!(d.state.view().ready_composite_exits(), vec![(child_scope, 0)]);
    let exit_a = d.ok(Command::ExitComposite { child_scope, exit_token_index: 0 })?;
    assert_eq!(d.state.view().scope_output_state(child_scope), Some(ScopeOutputState::Returned));
    assert_eq!(d.state.view().ready_composite_exits(), vec![(child_scope, 0)]);
    assert_eq!(d.state.view().scope_rollup()[1].drain_state, ScopeDrainState::Active);
    assert_eq!(d.state.view().root_exit_tokens().len(), 1);

    let exit_b = d.ok(Command::ExitComposite { child_scope, exit_token_index: 0 })?;
    assert_eq!(d.state.view().ready_composite_exits(), Vec::new());
    assert_eq!(d.state.view().scope_rollup()[1].output_state, ScopeOutputState::Returned);
    assert_eq!(d.state.view().scope_rollup()[1].drain_state, ScopeDrainState::Drained);
    assert_eq!(d.state.view().scope_rollup()[0].drain_state, ScopeDrainState::Drained);
    let root_contexts: Vec<ContextId> =
        d.state.view().root_exit_tokens().into_iter().map(|tok| *tok.data()).collect();
    assert_eq!(root_contexts, vec![ctx2, ctx3]);

    // Both causal linearizations of the two independent ExitComposite events replay confluently.
    let accepted = d.state.event_log().accepted();
    let n = accepted.len();
    let mut swapped = accepted[..n - 2].to_vec();
    swapped.push(exit_b);
    swapped.push(exit_a);
    let replayed_orig = ExecutionState::replay(accepted)?;
    let replayed_swapped = ExecutionState::replay(&swapped)?;
    assert_eq!(replayed_orig, d.state);
    assert_eq!(replayed_swapped.view().scope_rollup(), d.state.view().scope_rollup());
    assert_eq!(replayed_swapped.view().root_exit_tokens(), d.state.view().root_exit_tokens());
    assert_eq!(
        replayed_swapped.view().scope_marking(child_scope),
        d.state.view().scope_marking(child_scope)
    );
    Ok(())
}

fn guarded_branch_composite_workflow() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let g1 = GuardTag::const_new::<1>();
    let g2 = GuardTag::const_new::<2>();
    let child_wf = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p1, p2],
            vec![
                Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, Some(g1))],
                    vec![p2],
                    CapabilityId::const_new::<11>(),
                )?,
                Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p1, Some(g2))],
                    vec![p2],
                    CapabilityId::const_new::<12>(),
                )?,
            ],
        )?,
        p1,
        p2,
        Vec::new(),
    )?;
    let parent_wf = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p1, p2],
            vec![Transition::try_composite(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                child_wf,
            )?],
        )?,
        p1,
        p2,
        Vec::new(),
    )?;
    Ok(parent_wf)
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-15`).
#[test]
fn kernel_15_enter_composite_derives_entry_outcome_and_rejects_tampered_replay() -> TestResult {
    let g1 = GuardTag::const_new::<1>();
    let g2 = GuardTag::const_new::<2>();
    let ctx1 = ContextId::const_new::<1>();
    let child_scope = ScopeInstanceId::const_new::<2>();

    let mut d = Driver::new();
    let start_acc = d.start(15, guarded_branch_composite_workflow()?, ctx1, g1)?;
    let enter_acc = d.ok(Command::EnterComposite {
        parent_scope: ROOT_SCOPE_ID,
        child_scope,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
        entry_context_id: ctx1,
    })?;

    // Derived entry_outcome matches parent token tag g1 and enables only child branch 1.
    assert!(matches!(
        enter_acc.payload(),
        Fact::CompositeEntered { entry_outcome, .. } if *entry_outcome == g1
    ));
    let ready_atomic = d.state.view().ready_atomic_transitions();
    assert_eq!(ready_atomic.len(), 1);
    assert_eq!(ready_atomic[0].scope, child_scope);
    assert_eq!(ready_atomic[0].transition, TransitionId::const_new::<1>());
    assert_eq!(ExecutionState::replay(d.state.event_log().accepted())?, d.state);

    // Replay rejects a tampered Fact::CompositeEntered that replaces entry_outcome g1 with g2.
    let mut forged_log = symbiote_event_log::EventLog::new();
    let forged_start = forged_log
        .admit(Proposal::new(start_acc.id(), start_acc.payload().clone()), |_, _| {
            Ok::<(), KernelError>(())
        })?;
    let forged_fact = match enter_acc.payload().clone() {
        Fact::CompositeEntered {
            parent_scope,
            child_scope,
            parent_revision,
            transition,
            consumed_tokens,
            entry_context_id,
            causes,
            ..
        } => Fact::CompositeEntered {
            parent_scope,
            child_scope,
            parent_revision,
            transition,
            consumed_tokens,
            entry_context_id,
            entry_outcome: g2,
            causes,
        },
        other => other,
    };
    let forged_enter = forged_log
        .admit(Proposal::new(enter_acc.id(), forged_fact), |_, _| Ok::<(), KernelError>(()))?;
    assert_eq!(
        ExecutionState::replay(&[forged_start, forged_enter]),
        Err(KernelError::ReplayLogMismatch(enter_acc.id()))
    );
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-15`).
#[test]
fn kernel_15_enter_composite_rejects_forged_single_dependency_context_in_apply_and_replay()
-> TestResult {
    let g1 = GuardTag::const_new::<1>();
    let child_scope = ScopeInstanceId::const_new::<2>();
    let mut store = ContextStore::<&'static str>::new();
    let parent_ctx = store.intern(Context::try_new(vec!["parent"])?)?;
    let unrelated_ctx = store.intern(Context::try_new(vec!["unrelated"])?)?;

    let mut d = Driver::new();
    let start_acc = d.start(15, guarded_branch_composite_workflow()?, parent_ctx, g1)?;
    let before = d.state.clone();

    // Passing an unrelated existing ContextId is rejected and leaves semantic state unchanged.
    assert_eq!(
        d.reject(Command::EnterComposite {
            parent_scope: ROOT_SCOPE_ID,
            child_scope,
            transition: TransitionId::const_new::<1>(),
            selected_indices: vec![0],
            entry_context_id: unrelated_ctx,
        })?,
        Refusal::DomainRejected(KernelError::CompositeEntryContextMismatch {
            expected: Some(parent_ctx),
            supplied: unrelated_ctx,
        })
    );
    assert_eq!(d.state.view().scope_rollup(), before.view().scope_rollup());

    // Entering with the consumed dependency token's ContextId delivers "parent" to the child Job.
    let enter_acc = d.ok(Command::EnterComposite {
        parent_scope: ROOT_SCOPE_ID,
        child_scope,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
        entry_context_id: parent_ctx,
    })?;
    let child_job = JobId::const_new::<1>();
    d.ok(Command::CreateJob {
        scope: child_scope,
        job: child_job,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    let effective = d.state.derive_effective_input(child_job, &store)?;
    assert_eq!(effective.context().items(), &["parent"]);

    // Replay rejects a tampered Fact::CompositeEntered carrying the unrelated ContextId.
    let mut forged_log = symbiote_event_log::EventLog::new();
    let forged_start = forged_log
        .admit(Proposal::new(start_acc.id(), start_acc.payload().clone()), |_, _| {
            Ok::<(), KernelError>(())
        })?;
    let forged_fact = match enter_acc.payload().clone() {
        Fact::CompositeEntered {
            parent_scope,
            child_scope,
            parent_revision,
            transition,
            consumed_tokens,
            entry_outcome,
            causes,
            ..
        } => Fact::CompositeEntered {
            parent_scope,
            child_scope,
            parent_revision,
            transition,
            consumed_tokens,
            entry_context_id: unrelated_ctx,
            entry_outcome,
            causes,
        },
        other => other,
    };
    let forged_enter = forged_log
        .admit(Proposal::new(enter_acc.id(), forged_fact), |_, _| Ok::<(), KernelError>(()))?;
    assert_eq!(
        ExecutionState::replay(&[forged_start, forged_enter]),
        Err(KernelError::CompositeEntryContextMismatch {
            expected: Some(parent_ctx),
            supplied: unrelated_ctx,
        })
    );
    Ok(())
}

fn two_branch_composite_workflow() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let child_wf = single_atomic_workflow(CapabilityId::const_new::<20>(), None)?;
    Ok(WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p1, p2, p3, p4, p5, p6],
            vec![
                Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p3],
                    CapabilityId::const_new::<1>(),
                )?,
                Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p2, None)],
                    vec![p4],
                    CapabilityId::const_new::<2>(),
                )?,
                Transition::try_atomic(
                    TransitionId::const_new::<3>(),
                    vec![InputPort::dependency(p3, None)],
                    vec![p5],
                    CapabilityId::const_new::<3>(),
                )?,
                Transition::try_composite(
                    TransitionId::const_new::<4>(),
                    vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                    vec![p6],
                    child_wf,
                )?,
            ],
        )?,
        p1,
        p6,
        Vec::new(),
    )?)
}

fn prepare_two_branch_state<
    Item: Clone + Eq + core::hash::Hash + symbiote_context::ContextItemBytes,
>(
    store: &ContextStore<Item>,
    seed_ctx: ContextId,
    left_ctx: ContextId,
    right_ctx: ContextId,
) -> TestResult<(ExecutionState, u64)> {
    let g1 = GuardTag::const_new::<1>();
    let mut state = ExecutionState::new();
    let mut seq = 1u64;
    let mut apply = |cmd| -> TestResult {
        let id = EventId::try_new(1, seq)?;
        seq += 1;
        state.apply_with_contexts(Proposal::new(id, cmd), store)?;
        Ok(())
    };
    apply(Command::StartSession {
        session: SessionId::const_new::<15>(),
        workflow: two_branch_composite_workflow()?,
        initial_context_id: seed_ctx,
        entry_outcome: g1,
        run_salt: None,
    })?;
    for (job_raw, tid_raw, out_ctx) in [(1, 1, seed_ctx), (2, 2, left_ctx), (3, 3, right_ctx)] {
        let job = JobId::try_from_u64(job_raw).ok_or("invalid JobId")?;
        let tid = TransitionId::try_from_u16(tid_raw).ok_or("invalid TransitionId")?;
        for cmd in [
            Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job,
                transition: tid,
                selected_indices: vec![0],
            },
            Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None },
            Command::MarkRunning { job },
            Command::ReportSuccess {
                job,
                outcome: g1,
                output_context_id: out_ctx,
                proposed_expansion: None,
            },
        ] {
            apply(cmd)?;
        }
    }
    Ok((state, seq))
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-15`).
#[test]
fn kernel_15_apply_with_contexts_rejects_forged_multi_port_and_zero_port_entries() -> TestResult {
    let child_scope = ScopeInstanceId::const_new::<2>();
    let mut store = ContextStore::<&'static str>::new();
    let seed_ctx = store.intern(Context::try_new(vec!["root"])?)?;
    let left_ctx = store.intern(Context::try_new(vec!["root", "left"])?)?;
    let right_ctx = store.intern(Context::try_new(vec!["root", "right"])?)?;
    let joined_ctx = store.intern(Context::try_new(vec!["root", "left", "right"])?)?;
    let unrelated_ctx = store.intern(Context::try_new(vec!["unrelated"])?)?;

    let (mut state, mut seq) = prepare_two_branch_state(&store, seed_ctx, left_ctx, right_ctx)?;
    let mut next_id = || -> TestResult<EventId> {
        let id = EventId::try_new(1, seq)?;
        seq += 1;
        Ok(id)
    };

    for forged in [unrelated_ctx, left_ctx] {
        assert_eq!(
            state.apply_with_contexts(
                Proposal::new(
                    next_id()?,
                    Command::EnterComposite {
                        parent_scope: ROOT_SCOPE_ID,
                        child_scope,
                        transition: TransitionId::const_new::<4>(),
                        selected_indices: vec![0, 0],
                        entry_context_id: forged,
                    },
                ),
                &store,
            ),
            Err(Refusal::DomainRejected(KernelError::CompositeEntryContextMismatch {
                expected: Some(joined_ctx),
                supplied: forged,
            }))
        );
    }
    assert_eq!(
        state.apply_with_contexts(
            Proposal::new(
                next_id()?,
                Command::RejectCompositeEntry {
                    parent_scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<4>(),
                    selected_indices: vec![0, 0],
                    reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                },
            ),
            &store,
        ),
        Err(Refusal::DomainRejected(KernelError::CompositeEntryStillAdmissible {
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<4>(),
        }))
    );

    state.apply_with_contexts(
        Proposal::new(
            next_id()?,
            Command::EnterComposite {
                parent_scope: ROOT_SCOPE_ID,
                child_scope,
                transition: TransitionId::const_new::<4>(),
                selected_indices: vec![0, 0],
                entry_context_id: joined_ctx,
            },
        ),
        &store,
    )?;
    let child_job = JobId::const_new::<4>();
    state.apply_with_contexts(
        Proposal::new(
            next_id()?,
            Command::CreateJob {
                scope: child_scope,
                job: child_job,
                transition: TransitionId::const_new::<1>(),
                selected_indices: vec![0],
            },
        ),
        &store,
    )?;
    assert_eq!(
        state.derive_effective_input(child_job, &store)?.context().items(),
        &["root", "left", "right"]
    );
    let mut replayed = ExecutionState::replay_with_contexts(state.event_log().accepted(), &store)?;
    for &rej in state.event_log().rejected() {
        replayed.restore_rejected(rej)?;
    }
    assert_eq!(replayed, state);
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-15`).
#[test]
fn kernel_15_replay_with_contexts_rejects_forged_multi_port_entry() -> TestResult {
    let child_scope = ScopeInstanceId::const_new::<2>();
    let mut store = ContextStore::<&'static str>::new();
    let seed_ctx = store.intern(Context::try_new(vec!["root"])?)?;
    let left_ctx = store.intern(Context::try_new(vec!["root", "left"])?)?;
    let right_ctx = store.intern(Context::try_new(vec!["root", "right"])?)?;
    let joined_ctx = store.intern(Context::try_new(vec!["root", "left", "right"])?)?;
    let unrelated_ctx = store.intern(Context::try_new(vec!["unrelated"])?)?;

    let (mut forged_state, seq_after_branches) =
        prepare_two_branch_state(&store, seed_ctx, left_ctx, right_ctx)?;
    forged_state.apply(Proposal::new(
        EventId::try_new(1, seq_after_branches)?,
        Command::EnterComposite {
            parent_scope: ROOT_SCOPE_ID,
            child_scope,
            transition: TransitionId::const_new::<4>(),
            selected_indices: vec![0, 0],
            entry_context_id: unrelated_ctx,
        },
    ))?;
    assert_eq!(
        ExecutionState::replay_with_contexts(forged_state.event_log().accepted(), &store),
        Err(KernelError::CompositeEntryContextMismatch {
            expected: Some(joined_ctx),
            supplied: unrelated_ctx,
        })
    );
    Ok(())
}

fn prepare_two_branch_atomic_join_state(
    store: &ContextStore<&'static str>,
    seed: ContextId,
    left: ContextId,
    right: ContextId,
) -> TestResult<(ExecutionState, u64)> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let t1 = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p3],
        CapabilityId::const_new::<1>(),
    )?;
    let t2 = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, None)],
        vec![p4],
        CapabilityId::const_new::<2>(),
    )?;
    let t3 = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p3, None)],
        vec![p5],
        CapabilityId::const_new::<3>(),
    )?;
    let t4 = Transition::try_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
        vec![p6],
        CapabilityId::const_new::<4>(),
    )?;
    let wf = WorkflowNet::try_new(
        PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t1, t2, t3, t4])?,
        p1,
        p6,
        Vec::new(),
    )?;
    let tag = GuardTag::const_new::<1>();
    let mut state = ExecutionState::new();
    let mut seq = 1u64;
    let mut apply = |cmd: Command| -> TestResult {
        let id = EventId::try_new(1, seq)?;
        seq += 1;
        state.apply_with_contexts(Proposal::new(id, cmd), store)?;
        Ok(())
    };
    apply(Command::StartSession {
        session: SessionId::const_new::<1>(),
        workflow: wf,
        initial_context_id: seed,
        entry_outcome: tag,
        run_salt: None,
    })?;
    for (job_raw, tid_raw, out_ctx) in [(1, 1, seed), (2, 2, left), (3, 3, right)] {
        let job = JobId::try_from_u64(job_raw).ok_or("invalid JobId")?;
        let tid = TransitionId::try_from_u16(tid_raw).ok_or("invalid TransitionId")?;
        apply(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job,
            transition: tid,
            selected_indices: vec![0],
        })?;
        apply(Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None })?;
        apply(Command::MarkRunning { job })?;
        apply(Command::ReportSuccess {
            job,
            outcome: tag,
            output_context_id: out_ctx,
            proposed_expansion: None,
        })?;
    }
    let join_job = JobId::const_new::<4>();
    apply(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: join_job,
        transition: TransitionId::const_new::<4>(),
        selected_indices: vec![0, 0],
    })?;
    apply(Command::SubmitJob {
        job: join_job,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    apply(Command::MarkRunning { job: join_job })?;
    Ok((state, seq))
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-16`).
#[test]
fn kernel_16_apply_and_replay_with_contexts_enforce_monotonic_job_output_contexts() -> TestResult {
    let mut store = ContextStore::<&'static str>::new();
    let seed = store.intern(Context::try_new(vec!["root"])?)?;
    let left = store.intern(Context::try_new(vec!["root", "left"])?)?;
    let right = store.intern(Context::try_new(vec!["root", "right"])?)?;
    let joined = store.intern(Context::try_new(vec!["root", "left", "right"])?)?;
    let joined_ext = store.intern(Context::try_new(vec!["root", "left", "right", "done"])?)?;
    let unrelated = store.intern(Context::try_new(vec!["other"])?)?;
    let tag = GuardTag::const_new::<1>();
    let join_job = JobId::const_new::<4>();

    let (mut state, mut seq) = prepare_two_branch_atomic_join_state(&store, seed, left, right)?;
    let report = |ctx| Command::ReportSuccess {
        job: join_job,
        outcome: tag,
        output_context_id: ctx,
        proposed_expansion: None,
    };

    // Non-monotonic outputs (unrelated or missing right branch) fail apply_with_contexts.
    for forged in [unrelated, left, right] {
        let eid = EventId::try_new(1, seq)?;
        seq += 1;
        assert_eq!(
            state.apply_with_contexts(Proposal::new(eid, report(forged)), &store),
            Err(Refusal::DomainRejected(KernelError::JobOutputNotMonotonic {
                job: join_job,
                output_context_id: forged,
            }))
        );
    }

    // Tampered unchecked Fact::JobSucceeded fails replay_with_contexts.
    let mut forged_state = state.clone();
    forged_state.apply(Proposal::new(EventId::try_new(1, seq)?, report(unrelated)))?;
    assert_eq!(
        ExecutionState::replay_with_contexts(forged_state.event_log().accepted(), &store),
        Err(KernelError::JobOutputNotMonotonic { job: join_job, output_context_id: unrelated })
    );

    // Both empty-delta (joined) and strict extension (joined_ext) succeed and replay cleanly.
    for valid_out in [joined, joined_ext] {
        let mut branch = state.clone();
        branch.apply_with_contexts(
            Proposal::new(EventId::try_new(1, seq)?, report(valid_out)),
            &store,
        )?;
        let mut replayed =
            ExecutionState::replay_with_contexts(branch.event_log().accepted(), &store)?;
        for &rej in branch.event_log().rejected() {
            replayed.restore_rejected(rej)?;
        }
        assert_eq!(replayed, branch);
    }
    Ok(())
}

fn build_overlapping_diamond_workflow()
-> Result<WorkflowNet<CapabilityId, GuardTag>, Box<dyn Error>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let p7 = PlaceId::const_new::<7>();
    let p8 = PlaceId::const_new::<8>();
    let p9 = PlaceId::const_new::<9>();

    let tr_a = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p3],
        CapabilityId::const_new::<101>(),
    )?;
    let tr_b = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, None)],
        vec![p4],
        CapabilityId::const_new::<102>(),
    )?;
    let tr_c = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p3, None)],
        vec![p5, p6],
        CapabilityId::const_new::<103>(),
    )?;
    let tr_d = Transition::try_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
        vec![p7],
        CapabilityId::const_new::<104>(),
    )?;
    let tr_e = Transition::try_atomic(
        TransitionId::const_new::<5>(),
        vec![InputPort::dependency(p6, None)],
        vec![p8],
        CapabilityId::const_new::<105>(),
    )?;
    let tr_f = Transition::try_atomic(
        TransitionId::const_new::<6>(),
        vec![InputPort::dependency(p7, None), InputPort::dependency(p8, None)],
        vec![p9],
        CapabilityId::const_new::<106>(),
    )?;
    let net = PetriNet::try_new(
        vec![p1, p2, p3, p4, p5, p6, p7, p8, p9],
        vec![tr_a, tr_b, tr_c, tr_d, tr_e, tr_f],
    )?;
    Ok(WorkflowNet::try_new(net, p1, p9, Vec::new())?)
}

fn run_atomic_step<Item: Clone + Eq + core::hash::Hash + symbiote_context::ContextItemBytes>(
    state: &mut ExecutionState,
    store: &mut ContextStore<Item>,
    seq: &mut u64,
    job: JobId,
    transition: TransitionId,
    selected_indices: Vec<usize>,
    delta: &[Item],
) -> Result<ContextId, Box<dyn Error>> {
    let tag = GuardTag::const_new::<1>();
    for cmd in [
        Command::CreateJob { scope: ROOT_SCOPE_ID, job, transition, selected_indices },
        Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None },
        Command::MarkRunning { job },
    ] {
        let eid = EventId::try_new(1, *seq)?;
        *seq += 1;
        state.apply_with_contexts(Proposal::new(eid, cmd), store)?;
    }
    let derived = state.derive_effective_input(job, store)?;
    let output_ctx = derived.context().extend(delta)?;
    let out_id = store.intern(output_ctx)?;
    let eid = EventId::try_new(1, *seq)?;
    *seq += 1;
    state.apply_with_contexts(
        Proposal::new(
            eid,
            Command::ReportSuccess {
                job,
                outcome: tag,
                output_context_id: out_id,
                proposed_expansion: None,
            },
        ),
        store,
    )?;
    Ok(out_id)
}

fn assert_overlapping_diamond_dedup() -> TestResult {
    let tag = GuardTag::const_new::<1>();
    let mut store = ContextStore::<&'static str>::new();
    let root_ctx = store.intern(Context::try_new(vec!["root"])?)?;
    let mut state = ExecutionState::new();
    let mut seq = 1u64;
    state.apply_with_contexts(
        Proposal::new(
            EventId::try_new(1, seq)?,
            Command::StartSession {
                session: SessionId::const_new::<1>(),
                workflow: build_overlapping_diamond_workflow()?,
                initial_context_id: root_ctx,
                entry_outcome: tag,
                run_salt: None,
            },
        ),
        &store,
    )?;
    seq += 1;

    let steps: [(u64, u16, &[usize], &[&str]); 5] = [
        (1, 1, &[0], &["a"]),
        (2, 2, &[0], &["b"]),
        (3, 3, &[0], &["c"]),
        (4, 4, &[0, 0], &["d"]),
        (5, 5, &[0], &["e"]),
    ];
    for (jid, tid, picks, delta) in steps {
        let _ = run_atomic_step(
            &mut state,
            &mut store,
            &mut seq,
            JobId::try_from_u64(jid).ok_or("invalid JobId")?,
            TransitionId::try_from_u16(tid).ok_or("invalid TransitionId")?,
            picks.to_vec(),
            delta,
        )?;
    }

    let job_f = JobId::const_new::<6>();
    state.apply_with_contexts(
        Proposal::new(
            EventId::try_new(1, seq)?,
            Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job: job_f,
                transition: TransitionId::const_new::<6>(),
                selected_indices: vec![0, 0],
            },
        ),
        &store,
    )?;
    let eff_f = state.derive_effective_input(job_f, &store)?;
    assert_eq!(eff_f.context().items(), &["root", "a", "b", "c", "d", "e"]);
    let replayed = ExecutionState::replay_with_contexts(state.event_log().accepted(), &store)?;
    assert_eq!(replayed, state);
    assert_eq!(replayed.derive_effective_input(job_f, &store)?, eff_f);

    // Prefix mismatch on branch B (ContextId 3) must NOT conceal missing ancestor C (ContextId 4)
    // by falling back to common-prefix LCP.
    let ctx_b = ContextId::const_new::<3>();
    let ctx_c = ContextId::const_new::<4>();
    let mut tampered_entries: Vec<(ContextId, Context<&'static str>)> = Vec::new();
    for (id, ctx) in store.entries() {
        if id == ctx_c {
            continue;
        }
        if id == ctx_b {
            tampered_entries.push((id, Context::try_new(vec!["bad", "a", "b"])?));
        } else {
            tampered_entries.push((id, ctx));
        }
    }
    let tampered_store = ContextStore::from_entries(tampered_entries)?;
    assert_eq!(
        state.derive_effective_input(job_f, &tampered_store),
        Err(KernelError::MissingContext(ctx_c))
    );
    let unchecked = ExecutionState::replay(state.event_log().accepted())?;
    assert_eq!(
        unchecked.derive_effective_input(job_f, &tampered_store),
        Err(KernelError::MissingContext(ctx_c))
    );

    // Single-input derivation against a partial store containing only the immediate input
    // (ContextId 4 for job 5) must still reject missing ancestor ContextId 1 consistently with
    // checked replay.
    let job_e = JobId::const_new::<5>();
    let only_immediate = ContextStore::from_entries([(
        ctx_c,
        store.get(ctx_c).cloned().ok_or("missing ctx_c in baseline store")?,
    )])?;
    assert_eq!(
        state.derive_effective_input(job_e, &only_immediate),
        Err(KernelError::MissingContext(root_ctx))
    );
    assert_eq!(
        ExecutionState::replay_with_contexts(state.event_log().accepted(), &only_immediate),
        Err(KernelError::MissingContext(root_ctx))
    );
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-17`).
#[test]
fn kernel_17_provenance_aware_context_join_deduplicates_shared_ancestors_and_preserves_siblings()
-> TestResult {
    // Part 1: Overlapping non-transitive diamond (A->B, A->C, B->D, C->D, C->E, D->F, E->F).
    assert_overlapping_diamond_dedup()?;

    // Part 2: Parallel independent sibling Jobs emitting equal text retain both copies
    // because each originates from a distinct EventId.
    let mut sib_store = ContextStore::<&'static str>::new();
    let sib_root = sib_store.intern(Context::try_new(vec!["root"])?)?;
    let sib_left = sib_store.intern(Context::try_new(vec!["root", "same"])?)?;
    let sib_right = sib_store.intern(Context::try_new(vec!["root", "same"])?)?;
    let (sib_state, _) =
        prepare_two_branch_atomic_join_state(&sib_store, sib_root, sib_left, sib_right)?;
    let sib_eff = sib_state.derive_effective_input(JobId::const_new::<4>(), &sib_store)?;
    assert_eq!(sib_eff.context().items(), &["root", "same", "same"]);

    // Missing ancestor [root] in store must propagate MissingContext instead of falling back to LCP.
    let partial_store =
        ContextStore::from_entries([(sib_left, Context::try_new(vec!["root", "same"])?)])?;
    assert_eq!(
        sib_state.derive_effective_input(JobId::const_new::<4>(), &partial_store),
        Err(KernelError::MissingContext(sib_root))
    );

    // Empty-seed missing ancestor must also propagate MissingContext(1) on checked state.
    let mut empty_seed_store = ContextStore::<&'static str>::new();
    let empty_root = empty_seed_store.intern(Context::empty())?;
    let empty_sib = empty_seed_store.intern(Context::try_new(vec!["same"])?)?;
    let (empty_seed_state, _) =
        prepare_two_branch_atomic_join_state(&empty_seed_store, empty_root, empty_sib, empty_sib)?;
    let partial_empty_seed =
        ContextStore::from_entries([(empty_sib, Context::try_new(vec!["same"])?)])?;
    assert_eq!(
        empty_seed_state.derive_effective_input(JobId::const_new::<4>(), &partial_empty_seed),
        Err(KernelError::MissingContext(empty_root))
    );

    // Swapped replacement store must reject non-monotonic join output confluently with replay.
    let c1 = ContextId::const_new::<1>();
    let c2 = ContextId::const_new::<2>();
    let c3 = ContextId::const_new::<3>();
    let orig_store = ContextStore::from_entries([
        (c1, Context::try_new(vec!["r"])?),
        (c2, Context::try_new(vec!["r", "x"])?),
    ])?;
    let repl_store = ContextStore::from_entries([
        (c1, Context::try_new(vec!["r"])?),
        (c2, Context::try_new(vec!["r", "x", "y"])?),
        (c3, Context::try_new(vec!["r", "x", "x"])?),
    ])?;
    let (mut swapped_state, next_seq) =
        prepare_two_branch_atomic_join_state(&orig_store, c1, c2, c2)?;
    let mut repl_state =
        ExecutionState::replay_with_contexts(swapped_state.event_log().accepted(), &repl_store)?;
    let join_success = Command::ReportSuccess {
        job: JobId::const_new::<4>(),
        outcome: GuardTag::const_new::<1>(),
        output_context_id: c3,
        proposed_expansion: None,
    };
    let swapped_res = swapped_state.apply_with_contexts(
        Proposal::new(EventId::try_new(1, next_seq)?, join_success.clone()),
        &repl_store,
    );
    let replay_res = repl_state.apply_with_contexts(
        Proposal::new(EventId::try_new(1, next_seq)?, join_success),
        &repl_store,
    );
    assert_eq!(
        swapped_res,
        Err(Refusal::DomainRejected(KernelError::JobOutputNotMonotonic {
            job: JobId::const_new::<4>(),
            output_context_id: c3,
        }))
    );
    assert_eq!(swapped_res, replay_res);

    // Part 3: Overflowing provenance-deduplicated join still fails closed with LimitExceeded.
    let mut big_store = ContextStore::<&'static str>::new();
    let big_root = big_store.intern(Context::try_new(vec!["root"])?)?;
    let mut left_items = vec!["root"];
    left_items.resize(151, "l");
    let big_left = big_store.intern(Context::try_new(left_items)?)?;
    let mut right_items = vec!["root"];
    right_items.resize(151, "r");
    let big_right = big_store.intern(Context::try_new(right_items)?)?;
    let (big_state, _) =
        prepare_two_branch_atomic_join_state(&big_store, big_root, big_left, big_right)?;
    assert_eq!(
        big_state.derive_effective_input(JobId::const_new::<4>(), &big_store),
        Err(KernelError::Context(ContextError::LimitExceeded))
    );

    // Part 4: Equal-text siblings sharing one interned ContextId into a Composite Transition
    // enter cleanly with [root, same, same] (rejecting [root, same]) and reject 257-item overflow.
    assert_equal_text_sibling_composite_entry_and_overflow()?;

    // Part 5: Guarded feedback loop consuming two dependency tokens across 1,000 iterations
    // replays and joins linearly without cubic ancestor re-traversal.
    assert_guarded_feedback_loop_joins_linearly()?;

    Ok(())
}

fn build_guarded_feedback_loop_workflow(
    g_loop: GuardTag,
    g_done: GuardTag,
) -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let p_entry = PlaceId::const_new::<1>();
    let p_left = PlaceId::const_new::<2>();
    let p_right = PlaceId::const_new::<3>();
    let p_exit = PlaceId::const_new::<4>();
    let t_seed = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p_entry, None)],
        vec![p_left, p_right],
        CapabilityId::const_new::<1>(),
    )?;
    let t_loop = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![
            InputPort::dependency(p_left, Some(g_loop)),
            InputPort::dependency(p_right, Some(g_loop)),
        ],
        vec![p_left, p_right],
        CapabilityId::const_new::<2>(),
    )?;
    let t_exit = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![
            InputPort::dependency(p_left, Some(g_done)),
            InputPort::dependency(p_right, Some(g_done)),
        ],
        vec![p_exit],
        CapabilityId::const_new::<3>(),
    )?;
    let net =
        PetriNet::try_new(vec![p_entry, p_left, p_right, p_exit], vec![t_seed, t_loop, t_exit])?;
    Ok(WorkflowNet::try_new(net, p_entry, p_exit, Vec::new())?)
}

struct AtomicCycleStep {
    job: JobId,
    transition: TransitionId,
    selected_indices: Vec<usize>,
    outcome: GuardTag,
    output_context_id: ContextId,
}

fn apply_atomic_cycle(
    state: &mut ExecutionState,
    store: &ContextStore<&'static str>,
    seq: &mut u64,
    step: AtomicCycleStep,
) -> TestResult {
    for cmd in [
        Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: step.job,
            transition: step.transition,
            selected_indices: step.selected_indices,
        },
        Command::SubmitJob { job: step.job, deadline_epoch_ms: None, producer_descriptor_id: None },
        Command::MarkRunning { job: step.job },
        Command::ReportSuccess {
            job: step.job,
            outcome: step.outcome,
            output_context_id: step.output_context_id,
            proposed_expansion: None,
        },
    ] {
        state.apply_with_contexts(Proposal::new(EventId::try_new(1, *seq)?, cmd), store)?;
        *seq += 1;
    }
    Ok(())
}

fn assert_guarded_feedback_loop_joins_linearly() -> TestResult {
    const ITERATIONS: usize = 1_000;
    let g_loop = GuardTag::const_new::<1>();
    let g_done = GuardTag::const_new::<2>();
    let wf = build_guarded_feedback_loop_workflow(g_loop, g_done)?;

    let mut store = ContextStore::<&'static str>::new();
    let root_ctx = store.intern(Context::try_new(vec!["root"])?)?;
    let final_ctx = store.intern(Context::try_new(vec!["root", "done"])?)?;

    let mut state = ExecutionState::new();
    let mut seq = 1u64;
    let mut job_raw = 1u64;

    state.apply_with_contexts(
        Proposal::new(
            EventId::try_new(1, seq)?,
            Command::StartSession {
                session: SessionId::const_new::<17>(),
                workflow: wf,
                initial_context_id: root_ctx,
                entry_outcome: g_loop,
                run_salt: None,
            },
        ),
        &store,
    )?;
    seq += 1;

    apply_atomic_cycle(
        &mut state,
        &store,
        &mut seq,
        AtomicCycleStep {
            job: JobId::try_from_u64(job_raw).ok_or("invalid JobId")?,
            transition: TransitionId::const_new::<1>(),
            selected_indices: vec![0],
            outcome: g_loop,
            output_context_id: root_ctx,
        },
    )?;
    job_raw += 1;

    for iter in 0..ITERATIONS {
        let outcome = if iter + 1 == ITERATIONS { g_done } else { g_loop };
        apply_atomic_cycle(
            &mut state,
            &store,
            &mut seq,
            AtomicCycleStep {
                job: JobId::try_from_u64(job_raw).ok_or("invalid JobId")?,
                transition: TransitionId::const_new::<2>(),
                selected_indices: vec![0, 0],
                outcome,
                output_context_id: root_ctx,
            },
        )?;
        job_raw += 1;
    }

    let exit_job = JobId::try_from_u64(job_raw).ok_or("invalid JobId")?;
    apply_atomic_cycle(
        &mut state,
        &store,
        &mut seq,
        AtomicCycleStep {
            job: exit_job,
            transition: TransitionId::const_new::<3>(),
            selected_indices: vec![0, 0],
            outcome: g_done,
            output_context_id: final_ctx,
        },
    )?;

    assert_eq!(state.derive_effective_input(exit_job, &store)?.context().items(), &["root"]);
    let replayed_checked =
        ExecutionState::replay_with_contexts(state.event_log().accepted(), &store)?;
    assert_eq!(replayed_checked, state);
    let replayed_unchecked = ExecutionState::replay(state.event_log().accepted())?;
    assert_eq!(replayed_unchecked, state);
    assert_eq!(
        replayed_unchecked.derive_effective_input(exit_job, &store)?.context().items(),
        &["root"]
    );
    Ok(())
}

fn assert_equal_text_sibling_composite_entry_and_overflow() -> TestResult {
    // 1. Equal-text siblings [root, same] share one ContextId, join to [root, same, same].
    let mut store = ContextStore::<&'static str>::new();
    let root_ctx = store.intern(Context::try_new(vec!["root"])?)?;
    let same_ctx = store.intern(Context::try_new(vec!["root", "same"])?)?;
    let joined_ctx = store.intern(Context::try_new(vec!["root", "same", "same"])?)?;
    let (mut state, seq) = prepare_two_branch_state(&store, root_ctx, same_ctx, same_ctx)?;
    let ready = state.view().ready_composite_entries().into_iter().next();
    let Some(ready) = ready else {
        return Err("expected ready composite entry for equal-text siblings".into());
    };
    let derived = state.view().derive_composite_entry_input(&ready, &store)?;
    assert_eq!(derived.context.items(), &["root", "same", "same"]);
    assert_eq!(
        state.apply_with_contexts(
            Proposal::new(
                EventId::try_new(1, seq)?,
                Command::EnterComposite {
                    parent_scope: ROOT_SCOPE_ID,
                    child_scope: ScopeInstanceId::const_new::<2>(),
                    transition: ready.transition,
                    selected_indices: ready.selected_indices.clone(),
                    entry_context_id: same_ctx,
                },
            ),
            &store,
        ),
        Err(Refusal::DomainRejected(KernelError::CompositeEntryContextMismatch {
            expected: Some(joined_ctx),
            supplied: same_ctx,
        }))
    );
    state.apply_with_contexts(
        Proposal::new(
            EventId::try_new(1, seq + 1)?,
            Command::EnterComposite {
                parent_scope: ROOT_SCOPE_ID,
                child_scope: ScopeInstanceId::const_new::<2>(),
                transition: ready.transition,
                selected_indices: ready.selected_indices,
                entry_context_id: joined_ctx,
            },
        ),
        &store,
    )?;
    let mut replayed_checked =
        ExecutionState::replay_with_contexts(state.event_log().accepted(), &store)?;
    replayed_checked.restore_rejected(EventId::try_new(1, seq)?)?;
    assert_eq!(replayed_checked, state);
    let mut replayed_unchecked = ExecutionState::replay(state.event_log().accepted())?;
    replayed_unchecked.restore_rejected(EventId::try_new(1, seq)?)?;
    assert_eq!(replayed_unchecked, state);

    // 2. Equal-text siblings each appending 128 identical items overflow (1 + 128 + 128 = 257).
    let mut ov_store = ContextStore::<&'static str>::new();
    let ov_root = ov_store.intern(Context::try_new(vec!["root"])?)?;
    let mut half = vec!["root"];
    half.resize(129, "x");
    let ov_same = ov_store.intern(Context::try_new(half)?)?;
    let (mut ov_state, ov_seq) = prepare_two_branch_state(&ov_store, ov_root, ov_same, ov_same)?;
    let ov_ready = ov_state.view().ready_composite_entries().into_iter().next();
    let Some(ov_ready) = ov_ready else {
        return Err("expected ready composite entry for overflowing equal-text siblings".into());
    };
    assert_eq!(
        ov_state.view().derive_composite_entry_input(&ov_ready, &ov_store),
        Err(KernelError::Context(ContextError::LimitExceeded))
    );
    ov_state.apply_with_contexts(
        Proposal::new(
            EventId::try_new(1, ov_seq)?,
            Command::RejectCompositeEntry {
                parent_scope: ROOT_SCOPE_ID,
                transition: ov_ready.transition,
                selected_indices: ov_ready.selected_indices,
                reason: CompositeEntryRejectionReason::ContextLimitExceeded,
            },
        ),
        &ov_store,
    )?;
    assert_eq!(
        ExecutionState::replay_with_contexts(ov_state.event_log().accepted(), &ov_store)?,
        ov_state
    );
    assert_eq!(ExecutionState::replay(ov_state.event_log().accepted())?, ov_state);
    Ok(())
}

fn append_accepted_fact_for_replay(
    base: &[Accepted<Fact>],
    id: EventId,
    fact: Fact,
) -> Result<Vec<Accepted<Fact>>, Box<dyn core::error::Error>> {
    let mut out = base.to_vec();
    let mut replay_log = symbiote_event_log::EventLog::new();
    for acc in &out {
        drop(replay_log.restore_accepted(acc.id(), acc.payload().clone())?);
    }
    let forged = replay_log
        .admit(Proposal::new(id, fact), |_, _| Ok::<(), core::convert::Infallible>(()))?;
    out.push(forged);
    Ok(out)
}

fn assert_cancel_forbids_retry_replay(
    base: &[Accepted<Fact>],
    id: EventId,
    fact: Fact,
    job: JobId,
) -> TestResult {
    let tampered = append_accepted_fact_for_replay(base, id, fact)?;
    assert_eq!(
        ExecutionState::replay(&tampered),
        Err(KernelError::CancelRequestedForbidsRetry(job))
    );
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-18`).
#[test]
fn kernel_18_cancel_requested_forbids_retry_and_preserves_reconcile_cancel() -> TestResult {
    let wf = single_atomic_workflow(CapabilityId::const_new::<1>(), None)?;
    let ctx1 = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let j1 = JobId::const_new::<1>();
    let j2 = JobId::const_new::<2>();
    let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<42>());

    // Case 1: CancelRequested while Submitted -> MarkInDoubt -> RecordRetryEvidence -> RetryJob refused.
    let mut d = Driver::new();
    d.start(1, wf.clone(), ctx1, tag)?;
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j1,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    d.ok(Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    d.ok(Command::RequestCancel { job: j1 })?;
    let in_doubt = d.ok(Command::MarkInDoubt { job: j1 })?;
    assert_eq!(
        d.reject(Command::RecordRetryEvidence { job: j1, evidence })?,
        Refusal::DomainRejected(KernelError::CancelRequestedForbidsRetry(j1))
    );
    assert_eq!(d.state.view().job(j2), None);
    assert_eq!(
        d.state.view().job(j1).map(|r| (r.phase(), r.is_cancel_requested())),
        Some((JobPhase::InDoubt, true))
    );

    // Historical Fact::RetryEvidenceRecorded after CancelRequested remains replay-compatible
    // for pre-guard persisted logs, while still forbidding Fact::JobRetried during replay.
    let legacy = append_accepted_fact_for_replay(
        d.state.event_log().accepted(),
        ev(1, 998)?,
        Fact::RetryEvidenceRecorded { job: j1, evidence, causes: vec![in_doubt.id()] },
    )?;
    let legacy_replayed = ExecutionState::replay(&legacy)?;
    assert_eq!(
        legacy_replayed.view().job(j1).map(|r| (r.phase(), r.is_cancel_requested())),
        Some((JobPhase::InDoubt, true))
    );
    assert_cancel_forbids_retry_replay(
        &legacy,
        ev(1, 999)?,
        Fact::JobRetried {
            superseded: j1,
            replacement: j2,
            evidence_event: ev(1, 998)?,
            causes: vec![ev(1, 998)?, in_doubt.id()],
        },
        j1,
    )?;

    // ReconcileRunning preserves cancel_requested so AcknowledgeCancel + Cancelled complete cleanly.
    d.ok(Command::ReconcileRunning { job: j1 })?;
    assert_eq!(
        d.state.view().job(j1).map(|r| (r.phase(), r.is_cancel_requested())),
        Some((JobPhase::Running, true))
    );
    let cancel_ev = d.state.view().cancel_requested_event(j1).ok_or("missing cancel request")?;
    d.ok(Command::AcknowledgeCancel { job: j1, cancel_event: cancel_ev })?;
    d.ok(Command::ReportFailure { job: j1, reason: FailureKind::Cancelled })?;
    assert_eq!(d.state.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
    assert_eq!(d.state.view().admission_count(), 0);
    let mut replayed = ExecutionState::replay(d.state.event_log().accepted())?;
    for &rej in d.state.event_log().rejected() {
        replayed.restore_rejected(rej)?;
    }
    assert_eq!(replayed, d.state);

    // Case 2: Evidence recorded BEFORE CancelRequested still cannot authorize RetryJob later.
    let mut d2 = Driver::new();
    d2.start(2, wf, ctx1, tag)?;
    d2.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j1,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    d2.ok(Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    d2.ok(Command::MarkInDoubt { job: j1 })?;
    let prior_evid = d2.ok(Command::RecordRetryEvidence { job: j1, evidence })?;
    d2.ok(Command::ReconcileRunning { job: j1 })?;
    d2.ok(Command::RequestCancel { job: j1 })?;
    let in_doubt_2 = d2.ok(Command::MarkInDoubt { job: j1 })?;
    assert_eq!(
        d2.reject(Command::RetryJob {
            superseded: j1,
            replacement: j2,
            evidence_event: prior_evid.id(),
        })?,
        Refusal::DomainRejected(KernelError::CancelRequestedForbidsRetry(j1))
    );
    assert_eq!(d2.state.view().job(j2), None);
    assert_cancel_forbids_retry_replay(
        d2.state.event_log().accepted(),
        ev(1, 999)?,
        Fact::JobRetried {
            superseded: j1,
            replacement: j2,
            evidence_event: prior_evid.id(),
            causes: vec![prior_evid.id(), in_doubt_2.id()],
        },
        j1,
    )?;
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-19`).
#[test]
fn kernel_19_late_notifications_enforces_per_job_bound_in_apply_and_replay() -> TestResult {
    use symbiote_kernel::{LateNotificationCount, MAX_LATE_NOTIFICATIONS_PER_JOB};

    let mut d = Driver::new();
    let ctx1 = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    d.start(1, parallel_two_branch_workflow()?, ctx1, tag)?;
    d.run_atomic(
        ROOT_SCOPE_ID,
        JobId::const_new::<1>(),
        TransitionId::const_new::<1>(),
        vec![0],
        tag,
        ctx1,
    )?;

    let j1 = JobId::const_new::<2>();
    let j2 = JobId::const_new::<3>();
    for (job, tr) in [(j1, TransitionId::const_new::<2>()), (j2, TransitionId::const_new::<3>())] {
        d.ok(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job,
            transition: tr,
            selected_indices: vec![0],
        })?;
        d.ok(Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    }
    let j1_failed =
        d.ok(Command::ReportFailure { job: j1, reason: FailureKind::CapabilityError })?;
    d.ok(Command::ReportFailure { job: j2, reason: FailureKind::Cancelled })?;

    assert_eq!(d.state.view().late_notification_count(j1), Some(LateNotificationCount::ZERO));
    assert_eq!(d.state.view().late_notification_count(JobId::const_new::<999>()), None);

    for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
        d.ok(Command::RecordLateNotification { job: j1, detail: format!("late-{idx}") })?;
    }
    assert_eq!(d.state.view().late_notification_count(j1), Some(LateNotificationCount::MAX));
    assert_eq!(d.state.view().late_notifications(j1).len(), MAX_LATE_NOTIFICATIONS_PER_JOB);

    // 65th late notification on j1 fails closed without mutating state.
    assert_eq!(
        d.reject(Command::RecordLateNotification { job: j1, detail: "overflow".to_owned() })?,
        Refusal::DomainRejected(KernelError::LateNotificationLimitExceeded {
            job: j1,
            max: MAX_LATE_NOTIFICATIONS_PER_JOB,
        })
    );
    assert_eq!(d.state.view().late_notification_count(j1), Some(LateNotificationCount::MAX));
    assert_eq!(d.state.view().late_notifications(j1).len(), MAX_LATE_NOTIFICATIONS_PER_JOB);

    // Tampered replay with a 65th LateNotificationRecorded fails closed.
    let mut tampered = d.state.event_log().accepted().to_vec();
    let mut replay_log = symbiote_event_log::EventLog::new();
    for acc in &tampered {
        drop(replay_log.restore_accepted(acc.id(), acc.payload().clone())?);
    }
    let forged = replay_log.admit(
        Proposal::new(
            ev(1, 9_999)?,
            Fact::LateNotificationRecorded {
                job: j1,
                detail: "forged-65".to_owned(),
                causes: vec![j1_failed.id()],
            },
        ),
        |_, _| Ok::<(), core::convert::Infallible>(()),
    )?;
    tampered.push(forged);
    assert_eq!(
        ExecutionState::replay(&tampered),
        Err(KernelError::LateNotificationLimitExceeded {
            job: j1,
            max: MAX_LATE_NOTIFICATIONS_PER_JOB,
        })
    );

    // Independent terminal job j2 retains its own budget of 64.
    d.ok(Command::RecordLateNotification { job: j2, detail: "j2-late-0".to_owned() })?;
    assert_eq!(
        d.state.view().late_notification_count(j2).map(LateNotificationCount::as_usize),
        Some(1)
    );
    let mut replayed = ExecutionState::replay(d.state.event_log().accepted())?;
    for &rej in d.state.event_log().rejected() {
        replayed.restore_rejected(rej)?;
    }
    assert_eq!(replayed, d.state);
    Ok(())
}

fn two_token_same_transition_workflow() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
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
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p4],
                CapabilityId::const_new::<2>(),
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p4],
                CapabilityId::const_new::<3>(),
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p4, None)],
                vec![p5],
                CapabilityId::const_new::<4>(),
            )?,
        ],
    )?;
    Ok(WorkflowNet::try_new(net, p1, p5, vec![])?)
}

fn seed_two_tokens_at_shared_transition(d: &mut Driver) -> TestResult {
    let tag = GuardTag::const_new::<1>();
    let ctx1 = ContextId::const_new::<1>();
    d.start(1, two_token_same_transition_workflow()?, ctx1, tag)?;
    d.run_atomic(
        ROOT_SCOPE_ID,
        JobId::const_new::<1>(),
        TransitionId::const_new::<1>(),
        vec![0],
        tag,
        ctx1,
    )?;
    d.run_atomic(
        ROOT_SCOPE_ID,
        JobId::const_new::<2>(),
        TransitionId::const_new::<2>(),
        vec![0],
        tag,
        ContextId::const_new::<2>(),
    )?;
    d.run_atomic(
        ROOT_SCOPE_ID,
        JobId::const_new::<3>(),
        TransitionId::const_new::<3>(),
        vec![0],
        tag,
        ContextId::const_new::<3>(),
    )?;
    Ok(())
}

fn assert_workflow_valid_and_roundtrips(wf: &WorkflowNet<CapabilityId, GuardTag>) -> TestResult {
    let re_net = PetriNet::try_new(wf.net().places().to_vec(), wf.net().transitions().to_vec())?;
    let re_wf = WorkflowNet::try_new(re_net, wf.entry(), wf.exit(), wf.terminals().to_vec())?;
    assert_eq!(re_wf, *wf);
    for &term in wf.terminals() {
        let in_degree = wf
            .net()
            .transitions()
            .iter()
            .flat_map(|tr| tr.outputs().iter())
            .filter(|&&out| out == term)
            .count();
        assert_eq!(in_degree, 1, "terminal {} must have exact in-degree 1", term.as_inner());
    }
    #[cfg(feature = "serde")]
    {
        let json = serde_json::to_string(wf)?;
        let decoded: WorkflowNet<CapabilityId, GuardTag> = serde_json::from_str(&json)?;
        assert_eq!(decoded, *wf);
    }
    Ok(())
}

fn assert_all_scope_workflows_valid(view: symbiote_kernel::ExecutionView<'_>) -> TestResult {
    for rollup in view.scope_rollup() {
        if let Some(wf) = view.scope_workflow(rollup.scope_id) {
            assert_workflow_valid_and_roundtrips(wf)?;
        }
        for (_, cont_wf) in view.scope_continuations(rollup.scope_id) {
            assert_workflow_valid_and_roundtrips(cont_wf)?;
        }
    }
    Ok(())
}

fn seed_two_running_sibling_jobs(
    d: &mut Driver,
    transition: TransitionId,
) -> TestResult<(JobId, JobId)> {
    let ja = JobId::const_new::<4>();
    let jb = JobId::const_new::<5>();
    for job in [ja, jb] {
        d.ok(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job,
            transition,
            selected_indices: vec![0],
        })?;
        d.ok(Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None })?;
        d.ok(Command::MarkRunning { job })?;
    }
    Ok((ja, jb))
}

fn assert_concurrent_sibling_splices_isolated() -> TestResult {
    let tag = GuardTag::const_new::<1>();
    let cap_a = CapabilityId::const_new::<101>();
    let cap_b = CapabilityId::const_new::<102>();
    let cap_grand_a = CapabilityId::const_new::<201>();
    let cap_grand_b = CapabilityId::const_new::<202>();
    let grand_a = single_atomic_workflow(cap_grand_a, None)?;
    let grand_b = single_atomic_workflow(cap_grand_b, None)?;

    let mut d = Driver::new();
    seed_two_tokens_at_shared_transition(&mut d)?;
    let (ja, jb) = seed_two_running_sibling_jobs(&mut d, TransitionId::const_new::<4>())?;
    for (job, ctx_id, cap, rev) in [
        (ja, ContextId::const_new::<10>(), cap_a, RevisionId::const_new::<2>()),
        (jb, ContextId::const_new::<20>(), cap_b, RevisionId::const_new::<3>()),
    ] {
        let res = d
            .ok(Command::ReportSuccess {
                job,
                outcome: tag,
                output_context_id: ctx_id,
                proposed_expansion: Some(single_atomic_workflow(cap, None)?),
            })?
            .id();
        d.ok(Command::AdmitSplice {
            scope: ROOT_SCOPE_ID,
            source_result_event: res,
            new_revision: rev,
        })?;
        assert_all_scope_workflows_valid(d.state.view())?;
    }
    assert_eq!(d.state.view().scope_continuations(ROOT_SCOPE_ID).len(), 1);
    assert_eq!(d.state.view().scope_continuations(ScopeInstanceId::const_new::<99>()).len(), 0);

    let mut next_job = 6_u64;
    let mut next_rev = 4_u64;
    let mut saw_grand_a = false;
    let mut saw_grand_b = false;
    while let Some(ready) = d.state.view().ready_atomic_transitions().into_iter().next() {
        let job = JobId::try_from_u64(next_job).ok_or("invalid JobId")?;
        next_job += 1;
        d.ok(Command::CreateJob {
            scope: ready.scope,
            job,
            transition: ready.transition,
            selected_indices: ready.selected_indices,
        })?;
        let rec = d.state.view().job(job).cloned().ok_or("missing job")?;
        let input_ctx = *rec.input_tokens[0].1.data();
        d.ok(Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None })?;
        d.ok(Command::MarkRunning { job })?;
        let (out_ctx, exp) = if rec.capability == cap_a {
            assert_eq!(input_ctx, ContextId::const_new::<10>());
            (ContextId::const_new::<11>(), Some(grand_a.clone()))
        } else if rec.capability == cap_grand_a {
            assert_eq!(input_ctx, ContextId::const_new::<11>());
            saw_grand_a = true;
            (ContextId::const_new::<12>(), None)
        } else if rec.capability == cap_b {
            assert_eq!(input_ctx, ContextId::const_new::<20>());
            (ContextId::const_new::<21>(), Some(grand_b.clone()))
        } else {
            assert_eq!(rec.capability, cap_grand_b);
            assert_eq!(input_ctx, ContextId::const_new::<21>());
            saw_grand_b = true;
            (ContextId::const_new::<22>(), None)
        };
        let succ = d
            .ok(Command::ReportSuccess {
                job,
                outcome: tag,
                output_context_id: out_ctx,
                proposed_expansion: exp,
            })?
            .id();
        if rec.capability == cap_a || rec.capability == cap_b {
            d.ok(Command::AdmitSplice {
                scope: ROOT_SCOPE_ID,
                source_result_event: succ,
                new_revision: RevisionId::try_from_u64(next_rev).ok_or("invalid RevisionId")?,
            })?;
            assert_all_scope_workflows_valid(d.state.view())?;
            next_rev += 1;
        }
    }
    assert!(saw_grand_a);
    assert!(saw_grand_b);
    let mut exit_ctxs: Vec<ContextId> =
        d.state.view().root_exit_tokens().into_iter().map(|tok| *tok.data()).collect();
    exit_ctxs.sort();
    assert_eq!(exit_ctxs, vec![ContextId::const_new::<12>(), ContextId::const_new::<22>()]);
    assert_alternate_causal_replay(&d.state)?;
    Ok(())
}

fn build_two_token_terminal_workflow() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let net = PetriNet::try_new(
        vec![p1, p2, p3, p4, p5, p6],
        vec![
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3, p6],
                CapabilityId::const_new::<1>(),
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p4],
                CapabilityId::const_new::<2>(),
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p4],
                CapabilityId::const_new::<3>(),
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p4, None)],
                vec![p5],
                CapabilityId::const_new::<4>(),
            )?,
        ],
    )?;
    Ok(WorkflowNet::try_new(net, p1, p6, vec![p5])?)
}

fn build_continuation_composite_child() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let g1 = GuardTag::const_new::<1>();
    let inner_comp_wf = single_atomic_workflow(CapabilityId::const_new::<121>(), None)?;
    Ok(WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p1, p2, p3],
            vec![
                Transition::try_composite(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, Some(g1))],
                    vec![p2],
                    inner_comp_wf,
                )?,
                Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p2, None)],
                    vec![p3],
                    CapabilityId::const_new::<122>(),
                )?,
            ],
        )?,
        p1,
        p3,
        vec![],
    )?)
}

fn build_two_writer_grandchild() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let g1 = GuardTag::const_new::<1>();
    let g2 = GuardTag::const_new::<2>();
    Ok(WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p1, p2],
            vec![
                Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, Some(g1))],
                    vec![p2],
                    CapabilityId::const_new::<131>(),
                )?,
                Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p1, Some(g2))],
                    vec![p2],
                    CapabilityId::const_new::<132>(),
                )?,
            ],
        )?,
        p1,
        p2,
        vec![],
    )?)
}

fn seed_terminal_sibling_splice_driver() -> TestResult<Driver> {
    let g1 = GuardTag::const_new::<1>();
    let ctx1 = ContextId::const_new::<1>();
    let mut d = Driver::new();
    d.start(10, build_two_token_terminal_workflow()?, ctx1, g1)?;
    for (job, tr, ctx) in [
        (JobId::const_new::<1>(), TransitionId::const_new::<1>(), ctx1),
        (JobId::const_new::<2>(), TransitionId::const_new::<2>(), ContextId::const_new::<2>()),
        (JobId::const_new::<3>(), TransitionId::const_new::<3>(), ContextId::const_new::<3>()),
    ] {
        d.run_atomic(ROOT_SCOPE_ID, job, tr, vec![0], g1, ctx)?;
    }
    let (ja, jb) = seed_two_running_sibling_jobs(&mut d, TransitionId::const_new::<4>())?;
    let res_a = d
        .ok(Command::ReportSuccess {
            job: ja,
            outcome: g1,
            output_context_id: ContextId::const_new::<10>(),
            proposed_expansion: Some(single_atomic_workflow(
                CapabilityId::const_new::<110>(),
                None,
            )?),
        })?
        .id();
    let res_b = d
        .ok(Command::ReportSuccess {
            job: jb,
            outcome: g1,
            output_context_id: ContextId::const_new::<20>(),
            proposed_expansion: Some(build_continuation_composite_child()?),
        })?
        .id();
    d.ok(Command::AdmitSplice {
        scope: ROOT_SCOPE_ID,
        source_result_event: res_a,
        new_revision: RevisionId::const_new::<2>(),
    })?;
    d.ok(Command::AdmitSplice {
        scope: ROOT_SCOPE_ID,
        source_result_event: res_b,
        new_revision: RevisionId::const_new::<3>(),
    })?;
    assert_all_scope_workflows_valid(d.state.view())?;
    Ok(d)
}

fn assert_terminal_sibling_splices_and_continuation_composite() -> TestResult {
    let p5 = PlaceId::const_new::<5>();
    let g1 = GuardTag::const_new::<1>();
    let g3 = GuardTag::const_new::<3>();
    let mut d = seed_terminal_sibling_splice_driver()?;

    let ready_comp = d
        .state
        .view()
        .ready_composite_entries()
        .into_iter()
        .next()
        .ok_or("missing continuation composite")?;
    let mut store2: ContextStore<String> = ContextStore::new();
    let mut seed_ctx_id = ContextId::const_new::<1>();
    for idx in 1..=20 {
        seed_ctx_id = store2.intern(Context::try_new(vec![format!("item-{idx}")])?)?;
    }
    assert_eq!(seed_ctx_id, ContextId::const_new::<20>());
    let comp_input = d.state.view().derive_composite_entry_input(&ready_comp, &store2)?;
    assert_eq!(comp_input.outcome, g1);

    let child_scope = ScopeInstanceId::const_new::<2>();
    d.ok(Command::EnterComposite {
        parent_scope: ready_comp.scope,
        child_scope,
        transition: ready_comp.transition,
        selected_indices: ready_comp.selected_indices,
        entry_context_id: ContextId::const_new::<20>(),
    })?;
    d.run_atomic(
        child_scope,
        JobId::const_new::<6>(),
        TransitionId::const_new::<1>(),
        vec![0],
        g1,
        ContextId::const_new::<21>(),
    )?;
    d.ok(Command::ExitComposite { child_scope, exit_token_index: 0 })?;

    let ready_atomics = d.state.view().ready_atomic_transitions();
    let cont_step = ready_atomics
        .iter()
        .find(|r| {
            d.state
                .view()
                .scope_continuations(ROOT_SCOPE_ID)
                .iter()
                .any(|(_, cwf)| cwf.net().transition(r.transition).is_some())
        })
        .cloned()
        .ok_or("missing continuation atomic step")?;
    let j_cont = JobId::const_new::<7>();
    d.ok(Command::CreateJob {
        scope: cont_step.scope,
        job: j_cont,
        transition: cont_step.transition,
        selected_indices: cont_step.selected_indices,
    })?;
    d.ok(Command::SubmitJob {
        job: j_cont,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    d.ok(Command::MarkRunning { job: j_cont })?;
    let bad_grand_ev = d
        .ok(Command::ReportSuccess {
            job: j_cont,
            outcome: g3,
            output_context_id: ContextId::const_new::<22>(),
            proposed_expansion: Some(build_two_writer_grandchild()?),
        })?
        .id();
    assert_eq!(
        d.state.view().pending_splice_admissibility(ROOT_SCOPE_ID, bad_grand_ev),
        Some(SpliceAdmissibility::Inadmissible)
    );
    assert_eq!(
        d.reject(Command::AdmitSplice {
            scope: ROOT_SCOPE_ID,
            source_result_event: bad_grand_ev,
            new_revision: RevisionId::const_new::<4>(),
        })?,
        Refusal::DomainRejected(KernelError::SpliceRejected(
            SpliceError::TerminalInDegreeExceeded { place: p5, in_degree: 2 }
        ))
    );
    d.ok(Command::RejectSplice { scope: ROOT_SCOPE_ID, source_result_event: bad_grand_ev })?;
    assert_all_scope_workflows_valid(d.state.view())?;
    assert_alternate_causal_replay(&d.state)?;
    Ok(())
}

fn assert_continuation_unmatched_guarded_tokens() -> TestResult {
    let g1 = GuardTag::const_new::<1>();
    let g3 = GuardTag::const_new::<3>();
    let mut u = Driver::new();
    seed_two_tokens_at_shared_transition(&mut u)?;
    let ua = JobId::const_new::<4>();
    let ub = JobId::const_new::<5>();
    for job in [ua, ub] {
        u.ok(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job,
            transition: TransitionId::const_new::<4>(),
            selected_indices: vec![0],
        })?;
        u.ok(Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None })?;
        u.ok(Command::MarkRunning { job })?;
    }
    let u_res_a = u
        .ok(Command::ReportSuccess {
            job: ua,
            outcome: g1,
            output_context_id: ContextId::const_new::<10>(),
            proposed_expansion: Some(single_atomic_workflow(
                CapabilityId::const_new::<141>(),
                None,
            )?),
        })?
        .id();
    let u_res_b = u
        .ok(Command::ReportSuccess {
            job: ub,
            outcome: g3,
            output_context_id: ContextId::const_new::<20>(),
            proposed_expansion: Some(single_atomic_workflow(
                CapabilityId::const_new::<142>(),
                Some(g1),
            )?),
        })?
        .id();
    u.ok(Command::AdmitSplice {
        scope: ROOT_SCOPE_ID,
        source_result_event: u_res_a,
        new_revision: RevisionId::const_new::<2>(),
    })?;
    u.ok(Command::AdmitSplice {
        scope: ROOT_SCOPE_ID,
        source_result_event: u_res_b,
        new_revision: RevisionId::const_new::<3>(),
    })?;
    assert_all_scope_workflows_valid(u.state.view())?;
    assert_eq!(u.state.view().unmatched_guarded_tokens().len(), 1);
    assert!(
        u.state
            .view()
            .scope_continuation_marking(ROOT_SCOPE_ID, RevisionId::const_new::<3>())
            .is_some()
    );
    assert_eq!(
        u.state.view().scope_continuation_marking(ROOT_SCOPE_ID, RevisionId::const_new::<2>()),
        None
    );

    // Drain branch A completely so zero ready transitions, open jobs, or pending expansions remain;
    // the unmatched token inside isolated continuation rev 3 alone must keep ROOT_SCOPE_ID Active.
    let ready_a =
        u.state.view().ready_atomic_transitions().into_iter().next().ok_or("missing branch A")?;
    u.run_atomic(
        ready_a.scope,
        JobId::const_new::<6>(),
        ready_a.transition,
        ready_a.selected_indices,
        g1,
        ContextId::const_new::<11>(),
    )?;
    let view = u.state.view();
    assert_eq!(view.ready_atomic_transitions(), Vec::new());
    assert_eq!(view.ready_composite_entries(), Vec::new());
    assert_eq!(view.ready_composite_exits(), Vec::new());
    assert_eq!(view.pending_expansions(), Vec::new());
    assert_eq!(view.unmatched_guarded_tokens().len(), 1);
    assert!(!view.is_all_scopes_drained());
    let rollup = view.scope_rollup();
    assert_eq!(rollup.len(), 1);
    assert_eq!(rollup[0].open_jobs, 0);
    assert_eq!(rollup[0].drain_state, ScopeDrainState::Active);

    assert_alternate_causal_replay(&u.state)?;
    Ok(())
}

fn build_forty_output_shared_workflow() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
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
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p4],
                CapabilityId::const_new::<2>(),
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p4],
                CapabilityId::const_new::<3>(),
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p4, None)],
                vec![p5; 40],
                CapabilityId::const_new::<4>(),
            )?,
        ],
    )?;
    Ok(WorkflowNet::try_new(net, p1, p5, vec![])?)
}

fn assert_nested_continuation_enforces_transitive_output_port_limit() -> TestResult {
    // Target T4 outputs 40 arcs to P5 (exit). Both 1st (structural) and 2nd (isolated)
    // sibling continuations must reject a grandchild writing 2 exit arcs (2 * 40 = 80 > 64)
    // with SpliceError::OutputPortLimitExceeded, matching structural splice semantics.
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let g1 = GuardTag::const_new::<1>();
    let ctx1 = ContextId::const_new::<1>();

    let mut d = Driver::new();
    d.start(11, build_forty_output_shared_workflow()?, ctx1, g1)?;
    for (job, tr, ctx) in [
        (JobId::const_new::<1>(), TransitionId::const_new::<1>(), ctx1),
        (JobId::const_new::<2>(), TransitionId::const_new::<2>(), ContextId::const_new::<2>()),
        (JobId::const_new::<3>(), TransitionId::const_new::<3>(), ContextId::const_new::<3>()),
    ] {
        d.run_atomic(ROOT_SCOPE_ID, job, tr, vec![0], g1, ctx)?;
    }
    let (ja, jb) = seed_two_running_sibling_jobs(&mut d, TransitionId::const_new::<4>())?;
    for (job, cap, rev) in [
        (ja, CapabilityId::const_new::<151>(), RevisionId::const_new::<2>()),
        (jb, CapabilityId::const_new::<152>(), RevisionId::const_new::<3>()),
    ] {
        let res = d
            .ok(Command::ReportSuccess {
                job,
                outcome: g1,
                output_context_id: ctx1,
                proposed_expansion: Some(single_atomic_workflow(cap, None)?),
            })?
            .id();
        d.ok(Command::AdmitSplice {
            scope: ROOT_SCOPE_ID,
            source_result_event: res,
            new_revision: rev,
        })?;
    }

    let double_exit_grand = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p1, p2],
            vec![Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p2],
                CapabilityId::const_new::<153>(),
            )?],
        )?,
        p1,
        p2,
        vec![],
    )?;
    let ready = d.state.view().ready_atomic_transitions();
    assert_eq!(ready.len(), 2);
    for (idx, r) in ready.into_iter().enumerate() {
        let job = JobId::try_from_u64(6 + u64::try_from(idx)?).ok_or("invalid JobId")?;
        d.ok(Command::CreateJob {
            scope: r.scope,
            job,
            transition: r.transition,
            selected_indices: r.selected_indices,
        })?;
        d.ok(Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None })?;
        d.ok(Command::MarkRunning { job })?;
        let ev = d
            .ok(Command::ReportSuccess {
                job,
                outcome: g1,
                output_context_id: ctx1,
                proposed_expansion: Some(double_exit_grand.clone()),
            })?
            .id();
        assert_eq!(
            d.state.view().pending_splice_admissibility(ROOT_SCOPE_ID, ev),
            Some(SpliceAdmissibility::Inadmissible)
        );
        assert_eq!(
            d.reject(Command::AdmitSplice {
                scope: ROOT_SCOPE_ID,
                source_result_event: ev,
                new_revision: RevisionId::const_new::<4>(),
            })?,
            Refusal::DomainRejected(KernelError::SpliceRejected(
                SpliceError::OutputPortLimitExceeded {
                    transition: TransitionId::const_new::<1>(),
                    count: 80,
                    max: symbiote_petri::MAX_OUTPUT_PLACES,
                }
            ))
        );
        d.ok(Command::RejectSplice { scope: ROOT_SCOPE_ID, source_result_event: ev })?;
    }
    assert_all_scope_workflows_valid(d.state.view())?;
    assert_alternate_causal_replay(&d.state)?;
    Ok(())
}

fn alternate_causal_linearization(accepted: &[Accepted<Fact>]) -> Vec<Accepted<Fact>> {
    use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

    let n = accepted.len();
    let mut id_to_idx: BTreeMap<EventId, usize> = BTreeMap::new();
    for (idx, ev) in accepted.iter().enumerate() {
        let _ = id_to_idx.insert(ev.id(), idx);
    }
    let mut adj: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
    let mut in_deg: Vec<usize> = vec![0; n];
    for (idx, ev) in accepted.iter().enumerate() {
        for cause in ev.payload().causes() {
            if let Some(&c_idx) = id_to_idx.get(cause)
                && adj[c_idx].insert(idx)
            {
                in_deg[idx] += 1;
            }
        }
    }
    let mut heap: BinaryHeap<usize> = (0..n).filter(|&i| in_deg[i] == 0).collect();
    let mut out = Vec::with_capacity(n);
    while let Some(node) = heap.pop() {
        out.push(accepted[node].clone());
        for &next in &adj[node] {
            in_deg[next] -= 1;
            if in_deg[next] == 0 {
                heap.push(next);
            }
        }
    }
    out
}

fn assert_alternate_causal_replay(state: &ExecutionState) -> TestResult {
    let accepted = state.event_log().accepted();
    let mut same_order = ExecutionState::replay(accepted)?;
    for &rej in state.event_log().rejected() {
        same_order.restore_rejected(rej)?;
    }
    assert_eq!(same_order, *state);

    let alt = alternate_causal_linearization(accepted);
    assert_eq!(alt.len(), accepted.len());
    assert_ne!(alt, accepted, "scenario must admit an alternate valid causal linearization");
    let mut alt_state = ExecutionState::replay(&alt)?;
    for &rej in state.event_log().rejected() {
        alt_state.restore_rejected(rej)?;
    }
    assert_eq!(alt_state.view().root_exit_tokens(), state.view().root_exit_tokens());
    assert_eq!(alt_state.view().scope_rollup(), state.view().scope_rollup());
    assert_eq!(
        alt_state.view().scope_continuations(ROOT_SCOPE_ID),
        state.view().scope_continuations(ROOT_SCOPE_ID)
    );
    for (rev, _) in state.view().scope_continuations(ROOT_SCOPE_ID) {
        assert_eq!(
            alt_state.view().scope_continuation_marking(ROOT_SCOPE_ID, rev),
            state.view().scope_continuation_marking(ROOT_SCOPE_ID, rev)
        );
    }
    assert_eq!(
        alt_state.view().scope_marking(ROOT_SCOPE_ID),
        state.view().scope_marking(ROOT_SCOPE_ID)
    );
    assert_eq!(
        alt_state.view().scope_workflow(ROOT_SCOPE_ID),
        state.view().scope_workflow(ROOT_SCOPE_ID)
    );
    assert_eq!(
        alt_state.view().unmatched_guarded_tokens(),
        state.view().unmatched_guarded_tokens()
    );
    Ok(())
}

fn build_two_token_subworkflow(cap_base: u16) -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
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
                CapabilityId::try_from_u16(cap_base).ok_or("invalid CapabilityId")?,
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p4],
                CapabilityId::try_from_u16(cap_base + 1).ok_or("invalid CapabilityId")?,
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p4],
                CapabilityId::try_from_u16(cap_base + 2).ok_or("invalid CapabilityId")?,
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p4, None)],
                vec![p5],
                CapabilityId::try_from_u16(cap_base + 3).ok_or("invalid CapabilityId")?,
            )?,
        ],
    )?;
    Ok(WorkflowNet::try_new(net, p1, p5, Vec::new())?)
}

fn seed_nested_isolated_grandchild_driver(
    cap_a: CapabilityId,
    cap_g1: CapabilityId,
    cap_g2: CapabilityId,
) -> TestResult<(Driver, EventId, u64)> {
    let g1 = GuardTag::const_new::<1>();
    let mut d = Driver::new();
    seed_two_tokens_at_shared_transition(&mut d)?;
    let (ja, jb) = seed_two_running_sibling_jobs(&mut d, TransitionId::const_new::<4>())?;
    let res_a = d
        .ok(Command::ReportSuccess {
            job: ja,
            outcome: g1,
            output_context_id: ContextId::const_new::<10>(),
            proposed_expansion: Some(single_atomic_workflow(cap_a, None)?),
        })?
        .id();
    let res_b = d
        .ok(Command::ReportSuccess {
            job: jb,
            outcome: g1,
            output_context_id: ContextId::const_new::<20>(),
            proposed_expansion: Some(build_two_token_subworkflow(200)?),
        })?
        .id();
    for (src, rev) in [(res_a, RevisionId::const_new::<2>()), (res_b, RevisionId::const_new::<3>())]
    {
        d.ok(Command::AdmitSplice {
            scope: ROOT_SCOPE_ID,
            source_result_event: src,
            new_revision: rev,
        })?;
    }
    assert_all_scope_workflows_valid(d.state.view())?;

    let rev3 = RevisionId::const_new::<3>();
    let rev3_wf = d
        .state
        .view()
        .scope_continuations(ROOT_SCOPE_ID)
        .into_iter()
        .find(|(rev, _)| *rev == rev3)
        .map(|(_, wf)| wf.clone())
        .ok_or("missing continuation rev 3")?;
    let rev3_tr_for_cap = |target_cap: u16| -> TestResult<TransitionId> {
        let cap = CapabilityId::try_from_u16(target_cap).ok_or("invalid CapabilityId")?;
        rev3_wf
            .net()
            .transitions()
            .iter()
            .find(|tr| matches!(tr.body(), symbiote_petri::TransitionBody::Atomic(c) if *c == cap))
            .map(Transition::id)
            .ok_or_else(|| "missing continuation transition for cap".into())
    };
    for (cap_num, job, ctx) in [
        (200u16, JobId::const_new::<6>(), ContextId::const_new::<21>()),
        (201, JobId::const_new::<7>(), ContextId::const_new::<22>()),
        (202, JobId::const_new::<8>(), ContextId::const_new::<23>()),
    ] {
        d.run_atomic(ROOT_SCOPE_ID, job, rev3_tr_for_cap(cap_num)?, vec![0], g1, ctx)?;
    }

    let shared_inner_tr = rev3_tr_for_cap(203)?;
    let (jg1, jg2) = (JobId::const_new::<9>(), JobId::const_new::<10>());
    let next_job = 11u64;
    for job in [jg1, jg2] {
        d.ok(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job,
            transition: shared_inner_tr,
            selected_indices: vec![0],
        })?;
        d.ok(Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None })?;
        d.ok(Command::MarkRunning { job })?;
    }
    let res_g1 = d
        .ok(Command::ReportSuccess {
            job: jg1,
            outcome: g1,
            output_context_id: ContextId::const_new::<31>(),
            proposed_expansion: Some(single_atomic_workflow(cap_g1, None)?),
        })?
        .id();
    let res_g2 = d
        .ok(Command::ReportSuccess {
            job: jg2,
            outcome: g1,
            output_context_id: ContextId::const_new::<32>(),
            proposed_expansion: Some(single_atomic_workflow(cap_g2, None)?),
        })?
        .id();
    for (src, rev) in
        [(res_g1, RevisionId::const_new::<4>()), (res_g2, RevisionId::const_new::<5>())]
    {
        d.ok(Command::AdmitSplice {
            scope: ROOT_SCOPE_ID,
            source_result_event: src,
            new_revision: rev,
        })?;
    }
    Ok((d, res_g2, next_job))
}

fn assert_nested_isolated_grandchild_inside_continuation() -> TestResult {
    // Exercises SplicePlan::Isolated { owner: Some(rev 3) } by firing a shared transition
    // inside isolated continuation rev 3 twice and admitting two distinct grandchild splices.
    let g1 = GuardTag::const_new::<1>();
    let cap_a = CapabilityId::const_new::<101>();
    let cap_g1 = CapabilityId::const_new::<301>();
    let cap_g2 = CapabilityId::const_new::<302>();
    let (mut d, res_g2, mut next_job) =
        seed_nested_isolated_grandchild_driver(cap_a, cap_g1, cap_g2)?;
    assert_all_scope_workflows_valid(d.state.view())?;

    let rev3 = RevisionId::const_new::<3>();
    let rev5 = RevisionId::const_new::<5>();
    let conts = d.state.view().scope_continuations(ROOT_SCOPE_ID);
    assert_eq!(conts.len(), 2);
    assert_eq!(conts[0].0, rev3);
    assert_eq!(conts[1].0, rev5);
    assert_eq!(
        d.state
            .view()
            .scope_continuation_marking(ROOT_SCOPE_ID, rev5)
            .map(|m| m.tokens_at(conts[1].1.entry())),
        Some(&[KernelToken::new(res_g2, ContextId::const_new::<32>(), g1)][..])
    );

    let mut saw_caps = Vec::new();
    while let Some(ready) = d.state.view().ready_atomic_transitions().into_iter().next() {
        let job = JobId::try_from_u64(next_job).ok_or("invalid JobId")?;
        next_job += 1;
        d.ok(Command::CreateJob {
            scope: ready.scope,
            job,
            transition: ready.transition,
            selected_indices: ready.selected_indices,
        })?;
        let rec = d.state.view().job(job).cloned().ok_or("missing drain job")?;
        saw_caps.push(rec.capability);
        let out_ctx = if rec.capability == cap_a {
            ContextId::const_new::<110>()
        } else if rec.capability == cap_g1 {
            ContextId::const_new::<131>()
        } else {
            assert_eq!(rec.capability, cap_g2);
            ContextId::const_new::<132>()
        };
        d.ok(Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None })?;
        d.ok(Command::MarkRunning { job })?;
        d.ok(Command::ReportSuccess {
            job,
            outcome: g1,
            output_context_id: out_ctx,
            proposed_expansion: None,
        })?;
    }
    saw_caps.sort();
    assert_eq!(saw_caps, vec![cap_a, cap_g1, cap_g2]);
    let mut exit_ctxs: Vec<ContextId> =
        d.state.view().root_exit_tokens().into_iter().map(|tok| *tok.data()).collect();
    exit_ctxs.sort();
    assert_eq!(
        exit_ctxs,
        vec![
            ContextId::const_new::<110>(),
            ContextId::const_new::<131>(),
            ContextId::const_new::<132>(),
        ]
    );
    assert!(d.state.view().is_all_scopes_drained());
    assert_alternate_causal_replay(&d.state)?;
    Ok(())
}

fn build_continuation_exit_join_workflow() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let p7 = PlaceId::const_new::<7>();
    let p8 = PlaceId::const_new::<8>();
    let inner_comp = single_atomic_workflow(CapabilityId::const_new::<400>(), None)?;
    let net = PetriNet::try_new(
        vec![p1, p2, p3, p4, p5, p6, p7, p8],
        vec![
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3, p8],
                CapabilityId::const_new::<1>(),
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p4],
                CapabilityId::const_new::<2>(),
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p4],
                CapabilityId::const_new::<3>(),
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p4, None)],
                vec![p5],
                CapabilityId::const_new::<4>(),
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<6>(),
                vec![InputPort::dependency(p8, None)],
                vec![p6],
                CapabilityId::const_new::<6>(),
            )?,
            Transition::try_composite(
                TransitionId::const_new::<5>(),
                vec![InputPort::dependency(p5, None), InputPort::dependency(p6, None)],
                vec![p7],
                inner_comp,
            )?,
        ],
    )?;
    Ok(WorkflowNet::try_new(net, p1, p7, Vec::new())?)
}

fn apply_checked_ctx(
    state: &mut ExecutionState,
    seq: &mut u64,
    contexts: &ContextStore<String>,
    cmd: Command,
) -> TestResult<Accepted<Fact>> {
    let id = EventId::try_new(1, *seq)?;
    *seq += 1;
    Ok(state.apply_with_contexts(Proposal::new(id, cmd), contexts)?)
}

fn run_checked_atomic(
    state: &mut ExecutionState,
    seq: &mut u64,
    contexts: &ContextStore<String>,
    scope: ScopeInstanceId,
    job: JobId,
    transition: TransitionId,
    out_ctx: ContextId,
) -> TestResult<Accepted<Fact>> {
    let g1 = GuardTag::const_new::<1>();
    apply_checked_ctx(
        state,
        seq,
        contexts,
        Command::CreateJob { scope, job, transition, selected_indices: vec![0] },
    )?;
    apply_checked_ctx(
        state,
        seq,
        contexts,
        Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None },
    )?;
    apply_checked_ctx(state, seq, contexts, Command::MarkRunning { job })?;
    apply_checked_ctx(
        state,
        seq,
        contexts,
        Command::ReportSuccess {
            job,
            outcome: g1,
            output_context_id: out_ctx,
            proposed_expansion: None,
        },
    )
}

fn intern_ctx(store: &mut ContextStore<String>, items: &[&str]) -> TestResult<ContextId> {
    let vec_items: Vec<String> = items.iter().map(|&s| s.to_owned()).collect();
    Ok(store.intern(Context::try_new(vec_items)?)?)
}

fn seed_checked_context_continuation_join()
-> TestResult<(ExecutionState, u64, ContextStore<String>, ContextId, ContextId)> {
    let g1 = GuardTag::const_new::<1>();
    let mut contexts: ContextStore<String> = ContextStore::new();
    let ctx_root = intern_ctx(&mut contexts, &["seed"])?;
    let ctx_t1 = intern_ctx(&mut contexts, &["seed", "t1"])?;
    let ctx_t2 = intern_ctx(&mut contexts, &["seed", "t1", "t2"])?;
    let ctx_t3 = intern_ctx(&mut contexts, &["seed", "t1", "t3"])?;
    let ctx_branch_six = intern_ctx(&mut contexts, &["seed", "t1", "t3", "branch6"])?;
    let ctx_a = intern_ctx(&mut contexts, &["seed", "t1", "t2", "a"])?;
    let ctx_b = intern_ctx(&mut contexts, &["seed", "t1", "t3", "b"])?;
    let ctx_cont_b = intern_ctx(&mut contexts, &["seed", "t1", "t3", "b", "cont_b"])?;

    let mut state = ExecutionState::new();
    let mut seq = 1u64;
    apply_checked_ctx(
        &mut state,
        &mut seq,
        &contexts,
        Command::StartSession {
            session: SessionId::const_new::<42>(),
            workflow: build_continuation_exit_join_workflow()?,
            initial_context_id: ctx_root,
            entry_outcome: g1,
            run_salt: None,
        },
    )?;
    for (job, tr, out_ctx) in [
        (JobId::const_new::<1>(), TransitionId::const_new::<1>(), ctx_t1),
        (JobId::const_new::<2>(), TransitionId::const_new::<2>(), ctx_t2),
        (JobId::const_new::<3>(), TransitionId::const_new::<3>(), ctx_t3),
        (JobId::const_new::<8>(), TransitionId::const_new::<6>(), ctx_branch_six),
    ] {
        run_checked_atomic(&mut state, &mut seq, &contexts, ROOT_SCOPE_ID, job, tr, out_ctx)?;
    }
    let ja = JobId::const_new::<4>();
    let jb = JobId::const_new::<5>();
    for job in [ja, jb] {
        apply_checked_ctx(
            &mut state,
            &mut seq,
            &contexts,
            Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job,
                transition: TransitionId::const_new::<4>(),
                selected_indices: vec![0],
            },
        )?;
        apply_checked_ctx(
            &mut state,
            &mut seq,
            &contexts,
            Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None },
        )?;
        apply_checked_ctx(&mut state, &mut seq, &contexts, Command::MarkRunning { job })?;
    }
    let res_a = apply_checked_ctx(
        &mut state,
        &mut seq,
        &contexts,
        Command::ReportSuccess {
            job: ja,
            outcome: g1,
            output_context_id: ctx_a,
            proposed_expansion: Some(single_atomic_workflow(
                CapabilityId::const_new::<501>(),
                None,
            )?),
        },
    )?
    .id();
    let res_b = apply_checked_ctx(
        &mut state,
        &mut seq,
        &contexts,
        Command::ReportSuccess {
            job: jb,
            outcome: g1,
            output_context_id: ctx_b,
            proposed_expansion: Some(single_atomic_workflow(
                CapabilityId::const_new::<502>(),
                None,
            )?),
        },
    )?
    .id();
    for (src, rev) in [(res_a, RevisionId::const_new::<2>()), (res_b, RevisionId::const_new::<3>())]
    {
        apply_checked_ctx(
            &mut state,
            &mut seq,
            &contexts,
            Command::AdmitSplice {
                scope: ROOT_SCOPE_ID,
                source_result_event: src,
                new_revision: rev,
            },
        )?;
    }
    Ok((state, seq, contexts, ctx_cont_b, ctx_branch_six))
}

fn assert_forged_join_rejected(
    state: &ExecutionState,
    seq: u64,
    contexts: &ContextStore<String>,
    ready_join: &symbiote_kernel::ReadyTransition,
    child_scope: ScopeInstanceId,
    expected_joined_ctx_id: ContextId,
    forged_ctx_id: ContextId,
) -> TestResult {
    let forged_cmd = Command::EnterComposite {
        parent_scope: ready_join.scope,
        child_scope,
        transition: ready_join.transition,
        selected_indices: ready_join.selected_indices.clone(),
        entry_context_id: forged_ctx_id,
    };
    let forged_event_id = EventId::try_new(1, seq)?;
    let expected_err = KernelError::CompositeEntryContextMismatch {
        expected: Some(expected_joined_ctx_id),
        supplied: forged_ctx_id,
    };
    assert_eq!(
        state
            .clone()
            .apply_with_contexts(Proposal::new(forged_event_id, forged_cmd.clone()), contexts),
        Err(Refusal::DomainRejected(expected_err.clone()))
    );

    let mut forged_state = state.clone();
    forged_state.apply(Proposal::new(forged_event_id, forged_cmd))?;
    assert_eq!(
        ExecutionState::replay_with_contexts(forged_state.event_log().accepted(), contexts),
        Err(expected_err)
    );
    Ok(())
}

fn assert_checked_context_replay_across_continuation_exit_join() -> TestResult {
    let (mut state, mut seq, mut contexts, ctx_cont_b, ctx_branch_six) =
        seed_checked_context_continuation_join()?;

    let cont_b_tr = state
        .view()
        .scope_continuations(ROOT_SCOPE_ID)
        .into_iter()
        .find(|(rev, _)| *rev == RevisionId::const_new::<3>())
        .and_then(|(_, wf)| wf.net().transitions().first().map(Transition::id))
        .ok_or("missing isolated continuation B transition")?;
    run_checked_atomic(
        &mut state,
        &mut seq,
        &contexts,
        ROOT_SCOPE_ID,
        JobId::const_new::<6>(),
        cont_b_tr,
        ctx_cont_b,
    )?;

    let ready_join = state
        .view()
        .ready_composite_entries()
        .into_iter()
        .next()
        .ok_or("missing continuation-exit join composite")?;
    let expected_joined_items: Vec<String> = ["seed", "t1", "t3", "b", "cont_b", "t3", "branch6"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let expected_joined_ctx = Context::try_new(expected_joined_items.clone())?;
    let expected_joined_ctx_id = contexts.intern(expected_joined_ctx.clone())?;
    let derived = state.view().derive_composite_entry_input(&ready_join, &contexts)?;
    assert_eq!(derived.context, expected_joined_ctx);

    let forged_common_prefix_id =
        intern_ctx(&mut contexts, &["seed", "t1", "t3", "b", "cont_b", "branch6"])?;
    let child_scope = ScopeInstanceId::const_new::<2>();
    for forged_ctx_id in [ctx_cont_b, ctx_branch_six, forged_common_prefix_id] {
        assert_forged_join_rejected(
            &state,
            seq,
            &contexts,
            &ready_join,
            child_scope,
            expected_joined_ctx_id,
            forged_ctx_id,
        )?;
    }

    apply_checked_ctx(
        &mut state,
        &mut seq,
        &contexts,
        Command::EnterComposite {
            parent_scope: ready_join.scope,
            child_scope,
            transition: ready_join.transition,
            selected_indices: ready_join.selected_indices,
            entry_context_id: expected_joined_ctx_id,
        },
    )?;
    let mut joined_items = expected_joined_items;
    joined_items.push("joined_done".to_owned());
    let joined_done_id = contexts.intern(Context::try_new(joined_items)?)?;
    run_checked_atomic(
        &mut state,
        &mut seq,
        &contexts,
        child_scope,
        JobId::const_new::<7>(),
        TransitionId::const_new::<1>(),
        joined_done_id,
    )?;
    apply_checked_ctx(
        &mut state,
        &mut seq,
        &contexts,
        Command::ExitComposite { child_scope, exit_token_index: 0 },
    )?;

    let accepted = state.event_log().accepted();
    assert_eq!(ExecutionState::replay_with_contexts(accepted, &contexts)?, state);
    let alt = alternate_causal_linearization(accepted);
    assert_ne!(alt, accepted);
    let alt_replayed = ExecutionState::replay_with_contexts(&alt, &contexts)?;
    assert_eq!(alt_replayed.view().root_exit_tokens(), state.view().root_exit_tokens());
    assert_eq!(alt_replayed.view().scope_rollup(), state.view().scope_rollup());
    assert_eq!(
        alt_replayed.view().scope_continuations(ROOT_SCOPE_ID),
        state.view().scope_continuations(ROOT_SCOPE_ID)
    );
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-20`).
#[test]
fn kernel_20_same_transition_sibling_splices_remain_isolated() -> TestResult {
    assert_concurrent_sibling_splices_isolated()?;
    assert_nested_isolated_grandchild_inside_continuation()?;
    assert_checked_context_replay_across_continuation_exit_join()?;
    assert_terminal_sibling_splices_and_continuation_composite()?;
    assert_continuation_unmatched_guarded_tokens()?;
    assert_nested_continuation_enforces_transitive_output_port_limit()?;

    // Mode 2 (FirstOnly, sequential): Job A splices C_A before Job B is even created on T4.
    // Job B does not expand and lands directly on P_exit without running C_A.
    let tag = GuardTag::const_new::<1>();
    let t_shared = TransitionId::const_new::<4>();
    let ja = JobId::const_new::<4>();
    let jb = JobId::const_new::<5>();
    let child_a = single_atomic_workflow(CapabilityId::const_new::<101>(), None)?;
    let mut seq_d = Driver::new();
    seed_two_tokens_at_shared_transition(&mut seq_d)?;
    seq_d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: ja,
        transition: t_shared,
        selected_indices: vec![0],
    })?;
    seq_d.ok(Command::SubmitJob {
        job: ja,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    seq_d.ok(Command::MarkRunning { job: ja })?;
    let seq_res_a = seq_d
        .ok(Command::ReportSuccess {
            job: ja,
            outcome: tag,
            output_context_id: ContextId::const_new::<30>(),
            proposed_expansion: Some(child_a),
        })?
        .id();
    seq_d.ok(Command::AdmitSplice {
        scope: ROOT_SCOPE_ID,
        source_result_event: seq_res_a,
        new_revision: RevisionId::const_new::<2>(),
    })?;
    assert_all_scope_workflows_valid(seq_d.state.view())?;

    seq_d.run_atomic(ROOT_SCOPE_ID, jb, t_shared, vec![0], tag, ContextId::const_new::<40>())?;
    let mut seq_exit: Vec<ContextId> =
        seq_d.state.view().root_exit_tokens().into_iter().map(|tok| *tok.data()).collect();
    assert_eq!(seq_exit, vec![ContextId::const_new::<40>()]);

    let ready_a =
        seq_d.state.view().ready_atomic_transitions().into_iter().next().ok_or("missing c_a")?;
    seq_d.run_atomic(
        ready_a.scope,
        JobId::const_new::<6>(),
        ready_a.transition,
        ready_a.selected_indices,
        tag,
        ContextId::const_new::<31>(),
    )?;
    seq_exit = seq_d.state.view().root_exit_tokens().into_iter().map(|tok| *tok.data()).collect();
    seq_exit.sort();
    assert_eq!(seq_exit, vec![ContextId::const_new::<31>(), ContextId::const_new::<40>()]);
    assert_alternate_causal_replay(&seq_d.state)?;
    Ok(())
}

#[test]
fn kernel_retry_evidence_per_job_cap_bounds_event_log_growth() -> TestResult {
    let mut d = Driver::new();
    let ctx1 = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let j1 = JobId::const_new::<1>();
    let wf = single_atomic_workflow(CapabilityId::const_new::<1>(), None)?;
    d.start(1, wf, ctx1, tag)?;
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j1,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    d.ok(Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    d.ok(Command::MarkInDoubt { job: j1 })?;

    for idx in 1..=u64::try_from(symbiote_kernel::MAX_RETRY_EVIDENCE_PER_JOB)? {
        let ev = RetrySafetyEvidence::typed_semantics(
            RetryWitnessId::try_from_u64(idx).ok_or("invalid RetryWitnessId")?,
        );
        d.ok(Command::RecordRetryEvidence { job: j1, evidence: ev })?;
    }
    assert_eq!(
        d.state.view().retry_evidence_count(j1),
        Some(symbiote_kernel::RetryEvidenceCount::MAX)
    );

    let extra = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<100>());
    assert_eq!(
        d.reject(Command::RecordRetryEvidence { job: j1, evidence: extra })?,
        Refusal::DomainRejected(KernelError::RetryEvidenceLimitExceeded {
            job: j1,
            max: symbiote_kernel::MAX_RETRY_EVIDENCE_PER_JOB,
        })
    );
    let mut replayed = ExecutionState::replay(d.state.event_log().accepted())?;
    for &id in d.state.event_log().rejected() {
        replayed.restore_rejected(id)?;
    }
    assert_eq!(replayed, d.state);
    Ok(())
}

#[test]
fn kernel_late_notifications_enforce_session_wide_cap_across_jobs() -> TestResult {
    let mut d = Driver::new();
    let ctx1 = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let wf = single_atomic_workflow(CapabilityId::const_new::<1>(), None)?;
    d.start(1, wf, ctx1, tag)?;

    let mut current = JobId::const_new::<1>();
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: current,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    let mut retired = Vec::new();
    for step in 1u64..=9 {
        d.ok(Command::SubmitJob {
            job: current,
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
        })?;
        d.ok(Command::MarkInDoubt { job: current })?;
        let ev = RetrySafetyEvidence::typed_semantics(
            RetryWitnessId::try_from_u64(step).ok_or("invalid RetryWitnessId")?,
        );
        let ev_id = d.ok(Command::RecordRetryEvidence { job: current, evidence: ev })?.id();
        let next_job = JobId::try_from_u64(step + 1).ok_or("invalid JobId")?;
        d.ok(Command::RetryJob {
            superseded: current,
            replacement: next_job,
            evidence_event: ev_id,
        })?;
        retired.push(current);
        current = next_job;
    }

    for &job in &retired[..8] {
        for idx in 0..symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB {
            d.ok(Command::RecordLateNotification { job, detail: format!("late-{idx}") })?;
        }
    }
    assert_eq!(
        d.state.view().session_late_notification_count(),
        symbiote_kernel::SessionLateNotificationCount::MAX
    );
    assert_eq!(
        d.reject(Command::RecordLateNotification {
            job: retired[8],
            detail: "beyond-session-cap".to_owned(),
        })?,
        Refusal::DomainRejected(KernelError::SessionLateNotificationLimitExceeded {
            max: symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_SESSION,
        })
    );
    let mut replayed = ExecutionState::replay(d.state.event_log().accepted())?;
    for &id in d.state.event_log().rejected() {
        replayed.restore_rejected(id)?;
    }
    assert_eq!(replayed, d.state);
    Ok(())
}

/// @KERNEL-21: Job submission admits and replays an optional content-addressed
/// `ArtifactDigest` (`Command::SubmitJob` -> `Fact::JobSubmitted` ->
/// `JobRecord::producer_descriptor_id`) while legacy JSON without the field
/// decodes with `producer_descriptor_id: None`.
#[test]
fn kernel_21_job_submission_preserves_producer_descriptor_id_and_legacy_decode() -> TestResult {
    let wf = single_atomic_workflow(CapabilityId::const_new::<1>(), None)?;
    let ctx = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let j1 = JobId::const_new::<1>();
    let digest = symbiote_kernel::ArtifactDigest::from_bytes(
        br#"{"format_version":1,"provider":"codex","model":"gpt-5"}"#,
    )?;

    let mut d = Driver::new();
    d.ok(Command::StartSession {
        session: SessionId::const_new::<1>(),
        workflow: wf,
        initial_context_id: ctx,
        entry_outcome: tag,
        run_salt: None,
    })?;
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j1,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    assert_eq!(d.state.view().job(j1).and_then(|rec| rec.producer_descriptor_id.clone()), None);

    let submitted = d.ok(Command::SubmitJob {
        job: j1,
        deadline_epoch_ms: None,
        producer_descriptor_id: Some(digest.clone()),
    })?;
    assert!(matches!(
        submitted.payload(),
        Fact::JobSubmitted { producer_descriptor_id: Some(actual), .. } if actual == &digest
    ));
    assert_eq!(
        d.state.view().job(j1).and_then(|rec| rec.producer_descriptor_id.clone()),
        Some(digest.clone())
    );

    let replayed = ExecutionState::replay(d.state.event_log().accepted())?;
    assert_eq!(replayed, d.state);
    assert_eq!(
        replayed.view().job(j1).and_then(|rec| rec.producer_descriptor_id.clone()),
        Some(digest)
    );

    #[cfg(feature = "serde")]
    {
        let legacy_json = r#"{"JobSubmitted":{"job":1,"causes":[{"producer":1,"seq":2}]}}"#;
        let decoded: Fact = serde_json::from_str(legacy_json)?;
        assert_eq!(
            decoded,
            Fact::JobSubmitted {
                job: j1,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
                consumed_guidance_count: None,
                causes: vec![ev(1, 2)?],
            }
        );
    }
    Ok(())
}

// @KERNEL-22
#[test]
fn kernel_22_durable_steering_pause_resume_and_guidance_replay() -> TestResult {
    use symbiote_kernel::{
        ConsumedGuidanceCount, CoordinatorSteeringState, MAX_PENDING_STEERING_GUIDANCE,
        SteeringGuidance,
    };

    let (p1, p2, p3) =
        (PlaceId::const_new::<1>(), PlaceId::const_new::<2>(), PlaceId::const_new::<3>());
    let t1 = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2],
        CapabilityId::const_new::<1>(),
    )?;
    let t2 = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, None)],
        vec![p3],
        CapabilityId::const_new::<2>(),
    )?;
    let wf =
        WorkflowNet::try_new(PetriNet::try_new(vec![p1, p2, p3], vec![t1, t2])?, p1, p3, vec![])?;

    let mut d = Driver::new();
    let (c1, c2, tag) =
        (ContextId::const_new::<1>(), ContextId::const_new::<2>(), GuardTag::const_new::<1>());
    let (j1, j2) = (JobId::const_new::<1>(), JobId::const_new::<2>());

    d.start(22, wf, c1, tag)?;
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j1,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    d.ok(Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    d.ok(Command::MarkRunning { job: j1 })?;

    // Pause admissions, queue bounded guidance, drain j1, materialize j2.
    d.ok(Command::PauseAdmissions)?;
    let g1 = SteeringGuidance::try_new("keep changes minimal".to_owned())?;
    let g2 = SteeringGuidance::try_new("verify replay parity".to_owned())?;
    d.ok(Command::QueueSteeringGuidance { guidance: g1.clone() })?;
    d.ok(Command::QueueSteeringGuidance { guidance: g2.clone() })?;
    d.ok(Command::ReportSuccess {
        job: j1,
        outcome: tag,
        output_context_id: c2,
        proposed_expansion: None,
    })?;
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j2,
        transition: TransitionId::const_new::<2>(),
        selected_indices: vec![0],
    })?;

    // Submission while paused fails closed.
    assert_eq!(
        d.reject(Command::SubmitJob {
            job: j2,
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
        })?,
        Refusal::DomainRejected(KernelError::AdmissionsPaused)
    );

    // Replay while paused reconstructs Paused state and exact FIFO guidance queue.
    let paused_replayed = ExecutionState::replay(d.state.event_log().accepted())?;
    assert_eq!(paused_replayed.view().steering_state(), CoordinatorSteeringState::Paused);
    assert_eq!(paused_replayed.view().pending_guidance(), &[g1.clone(), g2.clone()]);

    // Resume and submit j2: consumes both queued guidance entries atomically.
    d.ok(Command::ResumeAdmissions)?;
    let sub2 = d.ok(Command::SubmitJob {
        job: j2,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    assert!(matches!(
        sub2.payload(),
        Fact::JobSubmitted {
            job,
            consumed_guidance_count: Some(count),
            ..
        } if *job == j2 && *count == ConsumedGuidanceCount::const_new::<2>()
    ));
    assert_eq!(d.state.view().pending_guidance(), []);
    assert_eq!(d.state.view().job_consumed_guidance(j2), &[g1.clone(), g2.clone()]);

    let resumed_replayed = ExecutionState::replay(d.state.event_log().accepted())?;
    assert_eq!(resumed_replayed.view().steering_state(), CoordinatorSteeringState::Running);
    assert_eq!(resumed_replayed.view().pending_guidance(), []);
    assert_eq!(resumed_replayed.view().job_consumed_guidance(j2), &[g1, g2]);

    // Queue capacity overflow fails closed at MAX_PENDING_STEERING_GUIDANCE.
    for idx in 0..MAX_PENDING_STEERING_GUIDANCE {
        d.ok(Command::QueueSteeringGuidance {
            guidance: SteeringGuidance::try_new(format!("bound-{idx}"))?,
        })?;
    }
    assert_eq!(
        d.reject(Command::QueueSteeringGuidance {
            guidance: SteeringGuidance::try_new("overflow".to_owned())?,
        })?,
        Refusal::DomainRejected(KernelError::SteeringGuidanceQueueFull {
            max: MAX_PENDING_STEERING_GUIDANCE,
        })
    );
    Ok(())
}

type Kernel23Seed = (ExecutionState, ContextStore<String>, [ContextId; 7], u64);

fn seed_kernel_23_two_sessions() -> Result<Kernel23Seed, Box<dyn std::error::Error>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let t1 = TransitionId::const_new::<1>();
    let t2 = TransitionId::const_new::<2>();
    let wf = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p1, p2, p3, p4],
            vec![
                Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p3],
                    CapabilityId::const_new::<1>(),
                )?,
                Transition::try_atomic(
                    t2,
                    vec![InputPort::dependency(p2, None), InputPort::dependency(p3, None)],
                    vec![p4],
                    CapabilityId::const_new::<2>(),
                )?,
            ],
        )?,
        p1,
        p4,
        Vec::new(),
    )?;
    let mut store = ContextStore::<String>::new();
    let s1_c0 = store.intern(Context::try_new(vec!["s1".to_owned()])?)?;
    let s1_c1 = store.intern(Context::try_new(vec!["s1".to_owned(), "a".to_owned()])?)?;
    let s1_c2 =
        store.intern(Context::try_new(vec!["s1".to_owned(), "a".to_owned(), "b".to_owned()])?)?;
    let s1_c3 = store.intern(Context::try_new(vec![
        "s1".to_owned(),
        "a".to_owned(),
        "b".to_owned(),
        "head".to_owned(),
    ])?)?;
    let s2_c0 = store.intern(Context::try_new(vec!["s2".to_owned()])?)?;
    let s2_c1 = store.intern(Context::try_new(vec!["s2".to_owned(), "a".to_owned()])?)?;
    let bad_c = store.intern(Context::try_new(vec!["unrelated".to_owned()])?)?;

    let g = GuardTag::const_new::<1>();
    let mut state = ExecutionState::new();
    let mut seq = 0u64;
    let mut next_ev = || {
        seq += 1;
        ev(1, seq)
    };
    for (session, initial_context_id) in
        [(SessionId::const_new::<1>(), s1_c0), (SessionId::const_new::<2>(), s2_c0)]
    {
        state.apply_with_contexts(
            Proposal::new(
                next_ev()?,
                Command::StartSession {
                    session,
                    workflow: wf.clone(),
                    initial_context_id,
                    entry_outcome: g,
                    run_salt: None,
                },
            ),
            &store,
        )?;
    }
    for (job, out) in [(JobId::const_new::<1>(), s1_c1), (JobId::const_new::<2>(), s2_c1)] {
        advance_kernel_23_job(&mut state, &store, &mut seq, job, t1, vec![0], out)?;
    }
    Ok((state, store, [s1_c0, s1_c1, s1_c2, s1_c3, s2_c0, s2_c1, bad_c], seq))
}

fn advance_kernel_23_job(
    state: &mut ExecutionState,
    store: &ContextStore<String>,
    seq: &mut u64,
    job: JobId,
    transition: TransitionId,
    selected_indices: Vec<usize>,
    output_context_id: ContextId,
) -> TestResult {
    let g = GuardTag::const_new::<1>();
    let mut next_ev = || {
        *seq += 1;
        ev(1, *seq)
    };
    state.apply_with_contexts(
        Proposal::new(
            next_ev()?,
            Command::CreateJob { scope: ROOT_SCOPE_ID, job, transition, selected_indices },
        ),
        store,
    )?;
    state.apply_with_contexts(
        Proposal::new(
            next_ev()?,
            Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None },
        ),
        store,
    )?;
    state.apply_with_contexts(Proposal::new(next_ev()?, Command::MarkRunning { job }), store)?;
    state.apply_with_contexts(
        Proposal::new(
            next_ev()?,
            Command::ReportSuccess { job, outcome: g, output_context_id, proposed_expansion: None },
        ),
        store,
    )?;
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-23`).
#[test]
fn kernel_23_parallel_sessions_share_net_with_head_and_reverse_context_lookup() -> TestResult {
    let (mut state, store, [s1_c0, s1_c1, s1_c2, s1_c3, s2_c0, s2_c1, bad_c], mut seq) =
        seed_kernel_23_two_sessions()?;
    let s1 = SessionId::const_new::<1>();
    let s2 = SessionId::const_new::<2>();
    let t2 = TransitionId::const_new::<2>();
    let next_ev = |seq: &mut u64| {
        *seq += 1;
        ev(1, *seq)
    };

    assert_eq!(
        state.apply_with_contexts(
            Proposal::new(
                next_ev(&mut seq)?,
                Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: JobId::const_new::<3>(),
                    transition: t2,
                    selected_indices: vec![0, 1],
                },
            ),
            &store,
        ),
        Err(Refusal::DomainRejected(KernelError::CrossSessionTokenMix {
            expected: s1,
            actual: s2,
        }))
    );

    advance_kernel_23_job(
        &mut state,
        &store,
        &mut seq,
        JobId::const_new::<3>(),
        t2,
        vec![0, 0],
        s1_c2,
    )?;
    assert_eq!(
        state.apply_with_contexts(
            Proposal::new(
                next_ev(&mut seq)?,
                Command::UpdateSessionContext { session: s1, context_id: bad_c },
            ),
            &store,
        ),
        Err(Refusal::DomainRejected(KernelError::SessionContextNotMonotonic {
            session: s1,
            head: s1_c2,
            supplied: bad_c,
        }))
    );
    state.apply_with_contexts(
        Proposal::new(
            next_ev(&mut seq)?,
            Command::UpdateSessionContext { session: s1, context_id: s1_c3 },
        ),
        &store,
    )?;
    state.apply_with_contexts(
        Proposal::new(next_ev(&mut seq)?, Command::CompleteSession { session: s1 }),
        &store,
    )?;

    let view = state.view();
    assert_eq!(
        view.session(s1).map(|r| (r.status, r.head)),
        Some((symbiote_kernel::SessionStatus::Completed, s1_c3))
    );
    assert_eq!(
        view.session(s2).map(|r| (r.status, r.head)),
        Some((symbiote_kernel::SessionStatus::Active, s2_c1))
    );
    for cid in [s1_c0, s1_c1, s1_c2, s1_c3] {
        assert_eq!(view.session_for_context(cid), Some(s1));
        assert_eq!(view.session_head_for_context(cid), Some((s1, s1_c3)));
    }
    for cid in [s2_c0, s2_c1] {
        assert_eq!(view.session_for_context(cid), Some(s2));
        assert_eq!(view.session_head_for_context(cid), Some((s2, s2_c1)));
    }

    let mut replayed = ExecutionState::replay_with_contexts(state.event_log().accepted(), &store)?;
    for &rid in state.event_log().rejected() {
        replayed.restore_rejected(rid)?;
    }
    assert_eq!(replayed, state);
    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-24`).
#[test]
fn kernel_24_per_session_pause_guidance_and_cancellation_stay_isolated_across_replay() -> TestResult
{
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let t1 = TransitionId::const_new::<1>();
    let wf = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p1, p2],
            vec![Transition::try_atomic(
                t1,
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                CapabilityId::const_new::<1>(),
            )?],
        )?,
        p1,
        p2,
        Vec::new(),
    )?;
    let s1 = SessionId::const_new::<1>();
    let s2 = SessionId::const_new::<2>();
    let s3 = SessionId::const_new::<3>();
    let g = GuardTag::const_new::<1>();
    let j1 = JobId::const_new::<1>();
    let j2 = JobId::const_new::<2>();
    let j3 = JobId::const_new::<3>();

    let mut state = ExecutionState::new();
    let mut seq = 0u64;
    let mut next_ev = || {
        seq += 1;
        ev(1, seq)
    };

    for (sid, cid) in [
        (s1, ContextId::const_new::<1>()),
        (s2, ContextId::const_new::<2>()),
        (s3, ContextId::const_new::<3>()),
    ] {
        state.apply(Proposal::new(
            next_ev()?,
            Command::StartSession {
                session: sid,
                workflow: wf.clone(),
                initial_context_id: cid,
                entry_outcome: g,
                run_salt: None,
            },
        ))?;
    }
    for job in [j1, j2, j3] {
        state.apply(Proposal::new(
            next_ev()?,
            Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job,
                transition: t1,
                selected_indices: vec![0],
            },
        ))?;
    }

    // Pause s2 with per-session guidance and cancel s3; s1 submits without consuming s2's guidance.
    state.apply(Proposal::new(next_ev()?, Command::PauseSessionAdmissions { session: s2 }))?;
    let note = symbiote_kernel::SteeringGuidance::try_new("only-for-s2".to_owned())?;
    state.apply(Proposal::new(
        next_ev()?,
        Command::QueueSessionSteeringGuidance { session: s2, guidance: note.clone() },
    ))?;
    state.apply(Proposal::new(next_ev()?, Command::CancelSession { session: s3 }))?;

    assert_eq!(
        state.apply(Proposal::new(
            next_ev()?,
            Command::SubmitJob { job: j2, deadline_epoch_ms: None, producer_descriptor_id: None },
        )),
        Err(Refusal::DomainRejected(KernelError::AdmissionsPaused))
    );
    assert_eq!(
        state.apply(Proposal::new(
            next_ev()?,
            Command::SubmitJob { job: j3, deadline_epoch_ms: None, producer_descriptor_id: None },
        )),
        Err(Refusal::DomainRejected(KernelError::SessionNotActive {
            session: s3,
            status: symbiote_kernel::SessionStatus::Cancelled,
        }))
    );

    // s1 submits and finishes cleanly without touching s2's guidance.
    state.apply(Proposal::new(
        next_ev()?,
        Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None },
    ))?;
    assert_eq!(state.view().job_consumed_guidance(j1), &[]);
    assert_eq!(state.view().session_pending_guidance(s2), std::slice::from_ref(&note));

    // Resume s2: submitting j2 consumes s2's guidance exclusively.
    state.apply(Proposal::new(next_ev()?, Command::ResumeSessionAdmissions { session: s2 }))?;
    state.apply(Proposal::new(
        next_ev()?,
        Command::SubmitJob { job: j2, deadline_epoch_ms: None, producer_descriptor_id: None },
    ))?;
    assert_eq!(state.view().job_consumed_guidance(j2), &[note]);
    assert_eq!(state.view().session_pending_guidance(s2), &[]);

    let mut replayed = ExecutionState::replay(state.event_log().accepted())?;
    for &rid in state.event_log().rejected() {
        replayed.restore_rejected(rid)?;
    }
    assert_eq!(replayed, state);
    Ok(())
}

#[test]
fn multi_session_isolation_lifecycle_and_replay_guards_reject_invalid_commands() -> TestResult {
    let t1 = TransitionId::const_new::<1>();
    let g1 = GuardTag::const_new::<1>();
    let cap = CapabilityId::const_new::<1>();
    let s1 = SessionId::const_new::<1>();
    let s2 = SessionId::const_new::<2>();
    let c1 = ContextId::const_new::<1>();
    let c2 = ContextId::const_new::<2>();
    let j1 = JobId::const_new::<1>();
    let j2 = JobId::const_new::<2>();

    let wf = linear_chain_workflow(1, cap)?;
    let alt_wf = linear_chain_workflow(2, cap)?;

    let mut d = Driver::new();
    drop(d.start(1, wf.clone(), c1, g1)?);
    // 1. SessionWorkflowMismatch on second session with different workflow.
    assert_eq!(
        d.reject(Command::StartSession {
            session: s2,
            workflow: alt_wf,
            initial_context_id: c2,
            entry_outcome: g1,
            run_salt: None,
        })?,
        Refusal::DomainRejected(KernelError::SessionWorkflowMismatch { session: s2 })
    );
    drop(d.start(2, wf, c2, g1)?);

    // 2. SubmitJob on already-submitted job -> InvalidPhaseTransition; ReportSuccess with another session's context -> ContextOwnedByAnotherSession.
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: j1,
        transition: t1,
        selected_indices: vec![0],
    })?;
    d.ok(Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    assert_eq!(
        d.reject(Command::SubmitJob {
            job: j1,
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
        })?,
        Refusal::DomainRejected(KernelError::InvalidPhaseTransition {
            job: j1,
            phase: JobPhase::Submitted,
        })
    );
    d.ok(Command::MarkRunning { job: j1 })?;
    assert_eq!(
        d.reject(Command::ReportSuccess {
            job: j1,
            outcome: g1,
            output_context_id: c2,
            proposed_expansion: None,
        })?,
        Refusal::DomainRejected(KernelError::ContextOwnedByAnotherSession {
            context_id: c2,
            owner: s2,
            requester: s1,
        })
    );

    // 3. Cancel s1 while j1 is InDoubt with retry evidence -> RetryJob rejects SessionNotActive.
    d.ok(Command::MarkInDoubt { job: j1 })?;
    let ev = d
        .ok(Command::RecordRetryEvidence {
            job: j1,
            evidence: RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<7>()),
        })?
        .id();
    d.ok(Command::CancelSession { session: s1 })?;
    assert_eq!(
        d.reject(Command::RetryJob { superseded: j1, replacement: j2, evidence_event: ev })?,
        Refusal::DomainRejected(KernelError::SessionNotActive {
            session: s1,
            status: symbiote_kernel::SessionStatus::Cancelled,
        })
    );

    // 4. Cancel s2 while its entry token is still sitting at p1 -> CreateJob rejects SessionNotActive.
    d.ok(Command::CancelSession { session: s2 })?;
    assert_eq!(
        d.reject(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: j2,
            transition: t1,
            selected_indices: vec![0],
        })?,
        Refusal::DomainRejected(KernelError::SessionNotActive {
            session: s2,
            status: symbiote_kernel::SessionStatus::Cancelled,
        })
    );

    // 5. Replay CancelAcknowledged with empty causes -> ReplayLogMismatch.
    let start_acc = d.state.event_log().accepted()[0].clone();
    let bad_cancel_ack =
        admit_forged(&start_acc, Fact::CancelAcknowledged { job: j1, causes: Vec::new() })?;
    let bad_ev = bad_cancel_ack.id();
    assert_eq!(
        ExecutionState::replay(&[start_acc, bad_cancel_ack]),
        Err(KernelError::ReplayLogMismatch(bad_ev))
    );
    Ok(())
}

#[test]
fn multi_session_composite_guards_reject_cross_session_and_inactive_entries() -> TestResult {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let t1 = TransitionId::const_new::<1>();
    let g1 = GuardTag::const_new::<1>();
    let cap = CapabilityId::const_new::<1>();
    let s1 = SessionId::const_new::<1>();
    let s2 = SessionId::const_new::<2>();
    let c1 = ContextId::const_new::<1>();
    let c2 = ContextId::const_new::<2>();

    let child_wf = linear_chain_workflow(1, cap)?;
    let comp_2in_wf = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p1, p2],
            vec![Transition::try_composite(
                t1,
                vec![InputPort::dependency(p1, None), InputPort::dependency(p1, None)],
                vec![p2],
                child_wf,
            )?],
        )?,
        p1,
        p2,
        Vec::new(),
    )?;
    let mut cd = Driver::new();
    drop(cd.start(1, comp_2in_wf.clone(), c1, g1)?);
    drop(cd.start(2, comp_2in_wf, c2, g1)?);
    assert_eq!(
        cd.reject(Command::EnterComposite {
            parent_scope: ROOT_SCOPE_ID,
            child_scope: ScopeInstanceId::const_new::<2>(),
            transition: t1,
            selected_indices: vec![0, 1],
            entry_context_id: c1,
        })?,
        Refusal::DomainRejected(KernelError::CrossSessionTokenMix { expected: s1, actual: s2 })
    );
    assert_eq!(
        cd.reject(Command::RejectCompositeEntry {
            parent_scope: ROOT_SCOPE_ID,
            transition: t1,
            selected_indices: vec![0, 1],
            reason: CompositeEntryRejectionReason::InvalidRecord,
        })?,
        Refusal::DomainRejected(KernelError::CrossSessionTokenMix { expected: s1, actual: s2 })
    );
    Ok(())
}

#[test]
fn multi_session_composite_guards_reject_foreign_context_and_inactive_session() -> TestResult {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let t1 = TransitionId::const_new::<1>();
    let g1 = GuardTag::const_new::<1>();
    let cap = CapabilityId::const_new::<1>();
    let s1 = SessionId::const_new::<1>();
    let s2 = SessionId::const_new::<2>();
    let c1 = ContextId::const_new::<1>();
    let c2 = ContextId::const_new::<2>();
    let child_wf = linear_chain_workflow(1, cap)?;

    let comp_1in_wf = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p1, p2],
            vec![Transition::try_composite(
                t1,
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                child_wf,
            )?],
        )?,
        p1,
        p2,
        Vec::new(),
    )?;
    let mut cd1 = Driver::new();
    drop(cd1.start(1, comp_1in_wf.clone(), c1, g1)?);
    drop(cd1.start(2, comp_1in_wf, c2, g1)?);
    assert_eq!(
        cd1.reject(Command::EnterComposite {
            parent_scope: ROOT_SCOPE_ID,
            child_scope: ScopeInstanceId::const_new::<2>(),
            transition: t1,
            selected_indices: vec![0],
            entry_context_id: c2,
        })?,
        Refusal::DomainRejected(KernelError::ContextOwnedByAnotherSession {
            context_id: c2,
            owner: s2,
            requester: s1,
        })
    );
    cd1.ok(Command::CancelSession { session: s1 })?;
    assert_eq!(
        cd1.reject(Command::EnterComposite {
            parent_scope: ROOT_SCOPE_ID,
            child_scope: ScopeInstanceId::const_new::<2>(),
            transition: t1,
            selected_indices: vec![0],
            entry_context_id: c1,
        })?,
        Refusal::DomainRejected(KernelError::SessionNotActive {
            session: s1,
            status: symbiote_kernel::SessionStatus::Cancelled,
        })
    );
    assert_eq!(
        cd1.reject(Command::RejectCompositeEntry {
            parent_scope: ROOT_SCOPE_ID,
            transition: t1,
            selected_indices: vec![0],
            reason: CompositeEntryRejectionReason::InvalidRecord,
        })?,
        Refusal::DomainRejected(KernelError::SessionNotActive {
            session: s1,
            status: symbiote_kernel::SessionStatus::Cancelled,
        })
    );
    Ok(())
}

#[test]
fn unmatched_guarded_tokens_skips_cancelled_sessions() -> TestResult {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let t1 = TransitionId::const_new::<1>();
    let t2 = TransitionId::const_new::<2>();
    let g1 = GuardTag::const_new::<1>();
    let g2 = GuardTag::const_new::<2>();
    let cap = CapabilityId::const_new::<1>();
    let s1 = SessionId::const_new::<1>();
    let c1 = ContextId::const_new::<1>();

    let guarded_wf = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p1, p2, p3],
            vec![
                Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, Some(g2))],
                    vec![p2],
                    cap,
                )?,
                Transition::try_atomic(
                    t2,
                    vec![InputPort::dependency(p1, Some(g1))],
                    vec![p3],
                    cap,
                )?,
            ],
        )?,
        p1,
        p2,
        vec![p3],
    )?;
    let mut gd = Driver::new();
    drop(gd.start(1, guarded_wf, c1, GuardTag::const_new::<9>())?);
    assert_eq!(gd.state.view().unmatched_guarded_tokens().len(), 1);
    gd.ok(Command::CancelSession { session: s1 })?;
    assert_eq!(gd.state.view().unmatched_guarded_tokens().len(), 0);

    Ok(())
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-25`).
#[test]
fn kernel_25_replaces_only_the_failed_job_with_its_own_evidence() -> TestResult {
    let mut d = Driver::new();
    let job = JobId::const_new::<1>();
    let replacement = JobId::const_new::<2>();
    let third = JobId::const_new::<3>();
    let wf = single_atomic_workflow(CapabilityId::const_new::<1>(), None)?;
    d.start(1, wf, ContextId::const_new::<1>(), GuardTag::const_new::<1>())?;
    d.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job,
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    d.ok(Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    let failed = d.ok(Command::ReportFailure { job, reason: FailureKind::TimedOut })?.id();
    let late = d.ok(Command::RecordLateNotification { job, detail: "late".to_owned() })?.id();
    assert_eq!(d.state.view().admission_count(), 0);
    assert!(d.state.view().is_all_scopes_drained());
    assert_eq!(
        d.reject(Command::RetryJob { superseded: job, replacement, evidence_event: late })?,
        Refusal::DomainRejected(KernelError::RetryEvidenceNotFound { job, evidence_event: late })
    );

    let retry = d.ok(Command::RetryJob { superseded: job, replacement, evidence_event: failed })?;

    assert_eq!(retry.payload().causes(), &[failed]);
    let view = d.state.view();
    let old = view.job(job).ok_or("missing failed job")?;
    let new = view.job(replacement).ok_or("missing replacement")?;
    assert_eq!(old.phase(), JobPhase::Retried);
    assert_eq!(new.phase(), JobPhase::Created);
    assert_eq!(new.input_tokens, old.input_tokens);
    assert_eq!(new.scope, old.scope);
    assert_eq!(new.revision, old.revision);
    assert_eq!(new.transition, old.transition);
    assert_eq!(new.capability, old.capability);
    assert!(!view.is_all_scopes_drained());
    assert_eq!(view.admission_count(), 0);
    assert_eq!(view.root_exit_tokens(), []);
    assert_eq!(view.late_notifications(job), &[late]);
    assert_eq!(view.late_notifications(replacement), &[]);
    assert_eq!(
        d.reject(Command::RetryJob {
            superseded: job,
            replacement: third,
            evidence_event: failed
        })?,
        Refusal::DomainRejected(KernelError::InvalidPhaseTransition {
            job,
            phase: JobPhase::Retried
        })
    );
    d.ok(Command::SubmitJob {
        job: replacement,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    let second =
        d.ok(Command::ReportFailure { job: replacement, reason: FailureKind::TimedOut })?;
    assert_eq!(
        d.reject(Command::RetryJob {
            superseded: replacement,
            replacement: third,
            evidence_event: failed,
        })?,
        Refusal::DomainRejected(KernelError::RetryEvidenceNotFound {
            job: replacement,
            evidence_event: failed,
        })
    );
    assert!(d.state.view().job(third).is_none());
    let next = d.ok(Command::RetryJob {
        superseded: replacement,
        replacement: third,
        evidence_event: second.id(),
    })?;
    assert_eq!(next.payload().causes(), &[second.id()]);
    d.ok(Command::SubmitJob { job: third, deadline_epoch_ms: None, producer_descriptor_id: None })?;
    d.ok(Command::RequestCancel { job: third })?;
    let timeout = d.ok(Command::ReportFailure { job: third, reason: FailureKind::TimedOut })?;
    let fourth = JobId::const_new::<4>();
    assert_eq!(
        d.reject(Command::RetryJob {
            superseded: third,
            replacement: fourth,
            evidence_event: timeout.id(),
        })?,
        Refusal::DomainRejected(KernelError::CancelRequestedForbidsRetry(third))
    );
    assert!(d.state.view().job(fourth).is_none());
    assert_replay_matches_driver(&d)
}
