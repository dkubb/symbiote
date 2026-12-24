//! Behavioral integration tests bound 1:1 to `spec/features/scheduler.feature`.

#![forbid(unsafe_code)]

use std::error::Error;

use symbiote_context::ContextId;
use symbiote_event_log::{CausalDepth, EventId, Proposal};
use symbiote_kernel::{
    CapabilityId, Command, CreatedJobSummary, ExecutionState, INITIAL_REVISION_ID, JobId,
    ROOT_SCOPE_ID, RetrySafetyEvidence, RetryWitnessId, ScopeInstanceId, SessionId,
};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};
use symbiote_scheduler::{
    AdmissionCount, BlockedCounts, CapabilityPriorityRanker, Capacity, CausalFifoRanker,
    CreatedJobCount, DispositionKind, SchedulerPolicy, SelectedBatch, SessionDisposition,
    plan_submissions, rank_created_jobs, verify_ranked_prefix,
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

    fn ok(&mut self, command: Command) -> TestResult<EventId> {
        let eid = EventId::try_new(1, self.next_seq)?;
        self.next_seq += 1;
        drop(self.state.apply(Proposal::new(eid, command))?);
        Ok(eid)
    }

    fn start(
        &mut self,
        workflow: WorkflowNet<CapabilityId, GuardTag>,
        outcome: GuardTag,
    ) -> TestResult<EventId> {
        self.ok(Command::StartSession {
            session: SessionId::const_new::<1>(),
            workflow,
            initial_context_id: ContextId::const_new::<1>(),
            entry_outcome: outcome,
            run_salt: None,
        })
    }
}

fn summary(job_id: u64, capability: u16, depth: u16) -> TestResult<CreatedJobSummary> {
    Ok(CreatedJobSummary {
        job_id: JobId::try_from_u64(job_id).ok_or("invalid JobId")?,
        session_id: SessionId::const_new::<1>(),
        scope: ROOT_SCOPE_ID,
        revision: INITIAL_REVISION_ID,
        transition: TransitionId::const_new::<1>(),
        capability: CapabilityId::try_from_u16(capability).ok_or("invalid CapabilityId")?,
        causal_depth: CausalDepth::try_new(depth)?,
    })
}

fn single_atomic_workflow(
    cap: CapabilityId,
    guard: Option<GuardTag>,
) -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let tr = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, guard)],
        vec![p2],
        cap,
    )?;
    let net = PetriNet::try_new(vec![p1, p2], vec![tr])?;
    Ok(WorkflowNet::try_new(net, p1, p2, Vec::new())?)
}

fn fan_out_three_workflow() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let p7 = PlaceId::const_new::<7>();
    let p8 = PlaceId::const_new::<8>();

    let t_fork = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p3, p4],
        CapabilityId::const_new::<1>(),
    )?;
    let t_a = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, None)],
        vec![p5],
        CapabilityId::const_new::<30>(),
    )?;
    let t_b = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p3, None)],
        vec![p6],
        CapabilityId::const_new::<10>(),
    )?;
    let t_c = Transition::try_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(p4, None)],
        vec![p7],
        CapabilityId::const_new::<20>(),
    )?;
    let t_join = Transition::try_atomic(
        TransitionId::const_new::<5>(),
        vec![
            InputPort::dependency(p5, None),
            InputPort::dependency(p6, None),
            InputPort::dependency(p7, None),
        ],
        vec![p8],
        CapabilityId::const_new::<2>(),
    )?;
    let net = PetriNet::try_new(
        vec![p1, p2, p3, p4, p5, p6, p7, p8],
        vec![t_fork, t_a, t_b, t_c, t_join],
    )?;
    Ok(WorkflowNet::try_new(net, p1, p8, Vec::new())?)
}

fn create_three_parallel_jobs() -> TestResult<Driver> {
    let mut drv = Driver::new();
    let tag = GuardTag::const_new::<1>();
    let ctx = ContextId::const_new::<1>();
    let _ = drv.start(fan_out_three_workflow()?, tag)?;
    let _ = drv.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: JobId::const_new::<1>(),
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    let _ = drv.ok(Command::SubmitJob {
        job: JobId::const_new::<1>(),
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    let _ = drv.ok(Command::MarkRunning { job: JobId::const_new::<1>() })?;
    let _ = drv.ok(Command::ReportSuccess {
        job: JobId::const_new::<1>(),
        outcome: tag,
        output_context_id: ctx,
        proposed_expansion: None,
    })?;
    for (job_raw, tr_raw) in [(2u64, 2u16), (3u64, 3u16), (4u64, 4u16)] {
        let _ = drv.ok(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: JobId::try_from_u64(job_raw).ok_or("invalid JobId")?,
            transition: TransitionId::try_from_u16(tr_raw).ok_or("invalid TransitionId")?,
            selected_indices: vec![0],
        })?;
    }
    Ok(drv)
}

/// Scenario `@SCHED-01`: `Capacity` enforces positive bounds and `DispositionKind` defines strict priority order.
#[test]
fn sched_01_capacity_bounds_and_disposition_kind_priority() -> TestResult {
    assert_eq!(Capacity::try_from_u16(0), None);
    assert_eq!(Capacity::try_from_u16(1025), None);
    assert_eq!(Capacity::try_from_u16(1).ok_or("invalid Capacity")?.as_usize(), 1);
    assert_eq!(Capacity::try_from_u16(1024).ok_or("invalid Capacity")?.as_usize(), 1024);

    assert_eq!(
        DispositionKind::members(),
        &[
            DispositionKind::Selected,
            DispositionKind::Blocked,
            DispositionKind::Stuck,
            DispositionKind::Waiting,
        ]
    );
    assert!(DispositionKind::Selected < DispositionKind::Blocked);
    assert!(DispositionKind::Blocked < DispositionKind::Stuck);
    assert!(DispositionKind::Stuck < DispositionKind::Waiting);
    Ok(())
}

/// Scenario `@SCHED-02`: `rank_created_jobs` orders `Created` `Job`s deterministically under built-in `Ranker`s.
#[test]
fn sched_02_rank_created_jobs_deterministic_and_permutation_invariant() -> TestResult {
    let j1 = summary(9, 4, 2)?;
    let j2 = summary(3, 2, 1)?;
    let j3 = summary(1, 8, 1)?;
    let j4 = summary(5, 2, 2)?;
    let j5 = summary(2, 2, 2)?;

    let forward = [j1, j2, j3, j4, j5];
    let reversed = [j5, j4, j3, j2, j1];
    let scrambled = [j4, j1, j5, j3, j2];

    let expected_fifo = vec![j3.job_id, j2.job_id, j5.job_id, j4.job_id, j1.job_id];
    assert_eq!(rank_created_jobs(&forward, &CausalFifoRanker), expected_fifo);
    assert_eq!(rank_created_jobs(&reversed, &CausalFifoRanker), expected_fifo);
    assert_eq!(rank_created_jobs(&scrambled, &CausalFifoRanker), expected_fifo);

    let expected_cap = vec![j2.job_id, j5.job_id, j4.job_id, j1.job_id, j3.job_id];
    assert_eq!(rank_created_jobs(&forward, &CapabilityPriorityRanker), expected_cap);
    assert_eq!(rank_created_jobs(&reversed, &CapabilityPriorityRanker), expected_cap);
    assert_eq!(rank_created_jobs(&scrambled, &CapabilityPriorityRanker), expected_cap);
    Ok(())
}

/// Scenario `@SCHED-03`: `plan_submissions` returns `Selected` with the ranked prefix bounded by remaining capacity.
#[test]
fn sched_03_plan_submissions_selects_ranked_prefix_within_capacity() -> TestResult {
    let drv = create_three_parallel_jobs()?;
    let view = drv.state.view();

    let fifo = SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker);
    assert_eq!(
        plan_submissions(&view, &fifo),
        SessionDisposition::Selected(SelectedBatch::try_new(vec![
            JobId::const_new::<2>(),
            JobId::const_new::<3>(),
        ])?)
    );

    let cap_prio = SchedulerPolicy::new(Capacity::const_new::<2>(), CapabilityPriorityRanker);
    assert_eq!(
        plan_submissions(&view, &cap_prio),
        SessionDisposition::Selected(SelectedBatch::try_new(vec![
            JobId::const_new::<3>(),
            JobId::const_new::<4>(),
        ])?)
    );
    Ok(())
}

/// Scenario `@SCHED-04`: `plan_submissions` returns `Blocked` when capacity is full or admitted `Job`s remain in flight.
#[test]
fn sched_04_plan_submissions_blocks_across_all_admitted_phases() -> TestResult {
    let mut drv = create_three_parallel_jobs()?;
    let policy_cap2 = SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker);

    // Move J2 -> Submitted -> InDoubt, and J3 -> Submitted -> Running -> CancelObserved.
    let _ = drv.ok(Command::SubmitJob {
        job: JobId::const_new::<2>(),
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    let _ = drv.ok(Command::MarkInDoubt { job: JobId::const_new::<2>() })?;
    let _ = drv.ok(Command::SubmitJob {
        job: JobId::const_new::<3>(),
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    let _ = drv.ok(Command::MarkRunning { job: JobId::const_new::<3>() })?;
    let cancel_ev = drv.ok(Command::RequestCancel { job: JobId::const_new::<3>() })?;
    let _ = drv
        .ok(Command::AcknowledgeCancel { job: JobId::const_new::<3>(), cancel_event: cancel_ev })?;

    // Both InDoubt and CancelObserved count as admitted -> capacity 2 full, J4 queued.
    assert_eq!(
        plan_submissions(&drv.state.view(), &policy_cap2),
        SessionDisposition::Blocked(BlockedCounts::try_new(
            AdmissionCount::const_new::<2>(),
            CreatedJobCount::const_new::<1>(),
        )?)
    );

    // Retrying InDoubt J2 frees 1 admission unit and creates replacement J5.
    let ev_evidence = drv.ok(Command::RecordRetryEvidence {
        job: JobId::const_new::<2>(),
        evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<7>()),
    })?;
    let _ = drv.ok(Command::RetryJob {
        superseded: JobId::const_new::<2>(),
        replacement: JobId::const_new::<5>(),
        evidence_event: ev_evidence,
    })?;
    assert_eq!(
        plan_submissions(&drv.state.view(), &policy_cap2),
        SessionDisposition::Selected(SelectedBatch::try_new(vec![JobId::const_new::<4>()])?)
    );

    // Submit both J4 and J5 under a higher capacity policy, then verify zero Created + admitted > 0 -> Blocked.
    let _ = drv.ok(Command::SubmitJob {
        job: JobId::const_new::<4>(),
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    let _ = drv.ok(Command::SubmitJob {
        job: JobId::const_new::<5>(),
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    let policy_cap10 = SchedulerPolicy::new(Capacity::const_new::<10>(), CausalFifoRanker);
    assert_eq!(
        plan_submissions(&drv.state.view(), &policy_cap10),
        SessionDisposition::Blocked(BlockedCounts::try_new(
            AdmissionCount::const_new::<3>(),
            CreatedJobCount::const_new::<0>(),
        )?)
    );
    Ok(())
}

/// Scenario `@SCHED-05`: `plan_submissions` returns `Stuck` when unmatched guarded `Token`s exist with zero ready work.
#[test]
fn sched_05_plan_submissions_detects_stuck_unmatched_guarded_token() -> TestResult {
    let mut drv = Driver::new();
    let wf =
        single_atomic_workflow(CapabilityId::const_new::<1>(), Some(GuardTag::const_new::<2>()))?;
    let _ = drv.start(wf, GuardTag::const_new::<1>())?;

    let policy = SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker);
    let disp = plan_submissions(&drv.state.view(), &policy);
    assert_eq!(disp.kind(), DispositionKind::Stuck);
    match disp {
        SessionDisposition::Stuck(tokens) => {
            assert_eq!(tokens.len(), 1);
            assert_eq!(tokens[0].place, PlaceId::const_new::<1>());
            assert_eq!(*tokens[0].token.tag(), GuardTag::const_new::<1>());
        }
        other => return Err(format!("expected Stuck disposition, got {other:?}").into()),
    }
    Ok(())
}

fn composite_with_guarded_sibling_workflow() -> TestResult<WorkflowNet<CapabilityId, GuardTag>> {
    let child = single_atomic_workflow(CapabilityId::const_new::<9>(), None)?;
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
                vec![p2, p3],
                CapabilityId::const_new::<1>(),
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, Some(GuardTag::const_new::<99>()))],
                vec![p4],
                CapabilityId::const_new::<2>(),
            )?,
            Transition::try_composite(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p5],
                child,
            )?,
            Transition::try_atomic(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                vec![p6],
                CapabilityId::const_new::<3>(),
            )?,
        ],
    )?;
    Ok(WorkflowNet::try_new(net, p1, p6, Vec::new())?)
}

/// Scenario `@SCHED-06`: `plan_submissions` returns `Waiting` when quiescent, exited, or ready work suppresses `Stuck`.
#[test]
fn sched_06_plan_submissions_waiting_when_quiescent_exited_or_ready_work_exists() -> TestResult {
    let policy = SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker);
    let ctx = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();

    assert_eq!(
        plan_submissions(&ExecutionState::new().view(), &policy),
        SessionDisposition::Waiting
    );

    let mut exited = Driver::new();
    let _ = exited.start(single_atomic_workflow(CapabilityId::const_new::<1>(), None)?, tag)?;
    let _ = exited.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: JobId::const_new::<1>(),
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    let _ = exited.ok(Command::SubmitJob {
        job: JobId::const_new::<1>(),
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    let _ = exited.ok(Command::MarkRunning { job: JobId::const_new::<1>() })?;
    let _ = exited.ok(Command::ReportSuccess {
        job: JobId::const_new::<1>(),
        outcome: tag,
        output_context_id: ctx,
        proposed_expansion: None,
    })?;
    assert!(exited.state.view().is_root_exited());
    assert_eq!(plan_submissions(&exited.state.view(), &policy), SessionDisposition::Waiting);

    let mut comp = Driver::new();
    let _ = comp.start(composite_with_guarded_sibling_workflow()?, tag)?;
    let _ = comp.ok(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: JobId::const_new::<1>(),
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    let _ = comp.ok(Command::SubmitJob {
        job: JobId::const_new::<1>(),
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    let _ = comp.ok(Command::MarkRunning { job: JobId::const_new::<1>() })?;
    let _ = comp.ok(Command::ReportSuccess {
        job: JobId::const_new::<1>(),
        outcome: tag,
        output_context_id: ctx,
        proposed_expansion: None,
    })?;
    assert_eq!(comp.state.view().unmatched_guarded_tokens().len(), 1);
    assert_eq!(comp.state.view().ready_composite_entries().len(), 1);
    assert_eq!(plan_submissions(&comp.state.view(), &policy), SessionDisposition::Waiting);

    let child_scope = ScopeInstanceId::const_new::<2>();
    let _ = comp.ok(Command::EnterComposite {
        parent_scope: ROOT_SCOPE_ID,
        child_scope,
        transition: TransitionId::const_new::<3>(),
        selected_indices: vec![0],
        entry_context_id: ctx,
    })?;
    let _ = comp.ok(Command::CreateJob {
        scope: child_scope,
        job: JobId::const_new::<2>(),
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    let _ = comp.ok(Command::SubmitJob {
        job: JobId::const_new::<2>(),
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    let _ = comp.ok(Command::MarkRunning { job: JobId::const_new::<2>() })?;
    let _ = comp.ok(Command::ReportSuccess {
        job: JobId::const_new::<2>(),
        outcome: tag,
        output_context_id: ctx,
        proposed_expansion: None,
    })?;
    assert_eq!(comp.state.view().unmatched_guarded_tokens().len(), 1);
    assert_eq!(comp.state.view().ready_composite_exits().len(), 1);
    assert_eq!(plan_submissions(&comp.state.view(), &policy), SessionDisposition::Waiting);
    Ok(())
}

/// Scenario `@SCHED-07`: `plan_submissions` is read-only, replay-order independent, and unlogged in `EventLog`.
#[test]
fn sched_07_plan_submissions_replay_order_independent_and_unlogged() -> TestResult {
    let drv = create_three_parallel_jobs()?;
    let accepted = drv.state.event_log().accepted();
    assert_eq!(accepted.len(), 8);

    // Reorder the three independent CreateJob facts (indices 5, 6, 7) in reverse order.
    let mut reordered = accepted[..5].to_vec();
    reordered.push(accepted[7].clone());
    reordered.push(accepted[6].clone());
    reordered.push(accepted[5].clone());

    let state_forward = ExecutionState::replay(accepted)?;
    let state_reordered = ExecutionState::replay(&reordered)?;
    let before_log_len = state_forward.event_log().accepted().len();

    let fifo = SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker);
    let cap_prio = SchedulerPolicy::new(Capacity::const_new::<2>(), CapabilityPriorityRanker);
    let cap_all = SchedulerPolicy::new(Capacity::const_new::<4>(), CapabilityPriorityRanker);

    assert_eq!(
        plan_submissions(&state_forward.view(), &fifo),
        plan_submissions(&state_reordered.view(), &fifo)
    );
    assert_eq!(
        plan_submissions(&state_forward.view(), &cap_prio),
        plan_submissions(&state_reordered.view(), &cap_prio)
    );
    assert_eq!(
        plan_submissions(&state_forward.view(), &cap_all),
        plan_submissions(&state_reordered.view(), &cap_all)
    );
    assert_eq!(state_forward.event_log().accepted().len(), before_log_len);
    Ok(())
}

/// Scenario `@SCHED-08`: `verify_ranked_prefix` accepts valid prefixes and rejects skips, reorders, duplicates, and capacity overflow.
#[test]
fn sched_08_verify_ranked_prefix_enforces_order_and_capacity() -> TestResult {
    let mut drv = create_three_parallel_jobs()?;
    let j2 = JobId::const_new::<2>();
    let j3 = JobId::const_new::<3>();
    let j4 = JobId::const_new::<4>();
    let unknown = JobId::const_new::<99>();

    // Fan-out capabilities: J2=30, J3=10, J4=20 -> CapabilityPriorityRanker order is [J3, J4, J2].
    let policy = SchedulerPolicy::new(Capacity::const_new::<2>(), CapabilityPriorityRanker);
    let view = drv.state.view();

    assert!(verify_ranked_prefix(&view, &policy, &[]));
    assert!(verify_ranked_prefix(&view, &policy, &[j3]));
    assert!(verify_ranked_prefix(&view, &policy, &[j3, j4]));

    assert!(!verify_ranked_prefix(&view, &policy, &[j3, j4, j2]));
    assert!(!verify_ranked_prefix(&view, &policy, &[j4]));
    assert!(!verify_ranked_prefix(&view, &policy, &[j3, j2]));
    assert!(!verify_ranked_prefix(&view, &policy, &[j4, j3]));
    assert!(!verify_ranked_prefix(&view, &policy, &[j3, j3]));
    assert!(!verify_ranked_prefix(&view, &policy, &[unknown]));

    // Submit J3 and J4 to fill Capacity 2; submitting J2 now exceeds remaining capacity.
    let _ = drv.ok(Command::SubmitJob {
        job: j3,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    let _ = drv.ok(Command::SubmitJob {
        job: j4,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
    })?;
    let full_view = drv.state.view();
    assert!(verify_ranked_prefix(&full_view, &policy, &[]));
    assert!(!verify_ranked_prefix(&full_view, &policy, &[j2]));
    Ok(())
}

/// Scenario `@SCHED-09`: `SessionPriorityRanker` and `plan_session_submissions` isolate paused or cancelled `Session`s without starving active sibling `Session`s.
#[test]
fn sched_09_multi_session_scheduling_isolates_paused_and_cancelled_sessions() -> TestResult {
    use symbiote_scheduler::{SessionPriorityRanker, plan_session_submissions};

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
                CapabilityId::const_new::<10>(),
            )?],
        )?,
        p1,
        p2,
        Vec::new(),
    )?;
    let s1 = SessionId::const_new::<1>();
    let s2 = SessionId::const_new::<2>();
    let s3 = SessionId::const_new::<3>();
    let j1 = JobId::const_new::<1>();
    let j2 = JobId::const_new::<2>();
    let j3 = JobId::const_new::<3>();
    let g = GuardTag::const_new::<1>();

    let mut state = ExecutionState::new();
    let mut seq = 0u64;
    let mut next_ev = || {
        seq += 1;
        EventId::try_new(1, seq)
    };

    for (sid, cid) in [
        (s1, ContextId::const_new::<1>()),
        (s2, ContextId::const_new::<2>()),
        (s3, ContextId::const_new::<3>()),
    ] {
        drop(state.apply(Proposal::new(
            next_ev()?,
            Command::StartSession {
                session: sid,
                workflow: wf.clone(),
                initial_context_id: cid,
                entry_outcome: g,
                run_salt: None,
            },
        ))?);
    }
    for job in [j1, j2, j3] {
        drop(state.apply(Proposal::new(
            next_ev()?,
            Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job,
                transition: t1,
                selected_indices: vec![0],
            },
        ))?);
    }
    drop(state.apply(Proposal::new(next_ev()?, Command::PauseSessionAdmissions { session: s1 }))?);
    drop(state.apply(Proposal::new(next_ev()?, Command::CancelSession { session: s3 }))?);

    let policy = SchedulerPolicy::new(Capacity::const_new::<2>(), SessionPriorityRanker);
    let view = state.view();
    assert!(matches!(
        plan_submissions(&view, &policy),
        SessionDisposition::Selected(batch) if batch.as_slice() == [j2]
    ));
    assert!(verify_ranked_prefix(&view, &policy, &[j2]));
    assert!(!verify_ranked_prefix(&view, &policy, &[j1]));
    assert!(!verify_ranked_prefix(&view, &policy, &[j3]));
    assert!(matches!(plan_session_submissions(&view, &policy, s1), SessionDisposition::Blocked(_)));
    assert!(matches!(
        plan_session_submissions(&view, &policy, s2),
        SessionDisposition::Selected(batch) if batch.as_slice() == [j2]
    ));
    assert!(matches!(plan_session_submissions(&view, &policy, s3), SessionDisposition::Blocked(_)));
    Ok(())
}
