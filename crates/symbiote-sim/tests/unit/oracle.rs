use core::hash::Hash;

use symbiote_atlas::{composite_step, fan_out_join, sequence};
use symbiote_context::{Context, ContextId, ContextItemBytes, ContextStore};
use symbiote_event_log::{EventId, Proposal};
use symbiote_kernel::{
    CapabilityId, Command, ExecutionState, FailureKind, INITIAL_REVISION_ID, JobId, KernelError,
    ROOT_SCOPE_ID, RetrySafetyEvidence, RetryWitnessId, RevisionId, ScopeDrainState,
    ScopeInstanceId, ScopeOutputState, ScopeRollup, SessionId, SessionLateNotificationCount,
    SessionRunSalt,
};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_runtime::{EventLogSnapshot, EventLogStore, InMemoryEventLogStore, StoreError};
use symbiote_scheduler::Capacity;

use super::{
    InvariantOracle, OracleError, StateFingerprint, check_disjoint_event_ids,
    check_fingerprint_match, check_step_invariants, check_store_parity, verify_replay_confluence,
};

fn apply_seq_with_contexts<Item: Clone + Eq + Hash + ContextItemBytes>(
    cmds: Vec<(u16, u64, Command)>,
    contexts: &ContextStore<Item>,
) -> Option<ExecutionState> {
    cmds.into_iter().try_fold(ExecutionState::new(), |mut st, (p, s, cmd)| {
        EventId::try_new(p, s)
            .ok()
            .and_then(|eid| st.apply_with_contexts(Proposal::new(eid, cmd), contexts).ok())
            .map(|_| st)
    })
}

fn apply_seq(cmds: Vec<(u16, u64, Command)>) -> Option<ExecutionState> {
    cmds.into_iter().try_fold(ExecutionState::new(), |mut st, (p, s, cmd)| {
        EventId::try_new(p, s)
            .ok()
            .and_then(|eid| st.apply(Proposal::new(eid, cmd)).ok())
            .map(|_| st)
    })
}

fn create_cmd(
    scope: ScopeInstanceId,
    job: JobId,
    transition: TransitionId,
    selected_indices: Vec<usize>,
) -> Command {
    Command::CreateJob { scope, job, transition, selected_indices }
}

const fn submit_cmd(job: JobId) -> Command {
    Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None }
}

fn succeed_cmd(
    job: JobId,
    ctx: ContextId,
    tag: GuardTag,
    proposed_expansion: Option<symbiote_petri::WorkflowNet<CapabilityId, GuardTag>>,
) -> Command {
    Command::ReportSuccess { job, outcome: tag, output_context_id: ctx, proposed_expansion }
}

fn build_fork_join_state() -> Option<ExecutionState> {
    let wf = fan_out_join(
        CapabilityId::const_new::<1>(),
        vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
        CapabilityId::const_new::<4>(),
    )
    .ok();
    let ctx = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let j1 = JobId::const_new::<1>();
    let j2 = JobId::const_new::<2>();
    let j3 = JobId::const_new::<3>();
    let j4 = JobId::const_new::<4>();
    wf.and_then(|wf| {
        apply_seq(vec![
            (
                1,
                1,
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: ctx,
                    entry_outcome: tag,
                    run_salt: None,
                },
            ),
            (1, 2, create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0])),
            (
                1,
                3,
                Command::SubmitJob {
                    job: j1,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                },
            ),
            (2, 1, Command::MarkRunning { job: j1 }),
            (2, 2, succeed_cmd(j1, ctx, tag, None)),
            (1, 4, create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0])),
            (1, 5, create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0])),
            (
                1,
                6,
                Command::SubmitJob {
                    job: j2,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                },
            ),
            (
                1,
                7,
                Command::SubmitJob {
                    job: j3,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                },
            ),
            (1, 8, Command::RequestCancel { job: j3 }),
            (2, 3, Command::MarkRunning { job: j2 }),
            (2, 4, Command::MarkRunning { job: j3 }),
            (1, 9, Command::RequestCancel { job: j2 }),
            (2, 5, succeed_cmd(j2, ctx, tag, None)),
            (2, 6, succeed_cmd(j3, ctx, tag, None)),
            (1, 10, create_cmd(ROOT_SCOPE_ID, j4, TransitionId::const_new::<4>(), vec![0, 0])),
            (
                1,
                11,
                Command::SubmitJob {
                    job: j4,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                },
            ),
            (2, 7, Command::MarkRunning { job: j4 }),
            (2, 8, succeed_cmd(j4, ctx, tag, None)),
        ])
    })
}

fn evid_cmd(job: JobId, evidence: RetrySafetyEvidence) -> Command {
    Command::RecordRetryEvidence { job, evidence }
}

fn splice_cmd(
    scope: ScopeInstanceId,
    source_result_event: EventId,
    new_revision: RevisionId,
) -> Command {
    Command::AdmitSplice { scope, source_result_event, new_revision }
}

fn reject_splice_cmd(scope: ScopeInstanceId, source_result_event: EventId) -> Command {
    Command::RejectSplice { scope, source_result_event }
}

fn build_retry_splice_state() -> Option<ExecutionState> {
    let wf =
        sequence(vec![CapabilityId::const_new::<2>()]).ok().and_then(|c| composite_step(c).ok())?;
    let e1 = sequence(vec![CapabilityId::const_new::<3>()]).ok()?;
    let e2 = sequence(vec![CapabilityId::const_new::<4>()]).ok()?;
    let mut ctx_store = ContextStore::<String>::new();
    let ctx = ctx_store.intern(Context::empty()).ok()?;
    let tag = GuardTag::const_new::<1>();
    let c_scope = ScopeInstanceId::const_new::<2>();
    let j1 = JobId::const_new::<1>();
    let j2 = JobId::const_new::<2>();
    let j3 = JobId::const_new::<3>();
    let j4 = JobId::const_new::<4>();
    let evid_id = EventId::try_new(2, 2).ok()?;
    let succ_j2 = EventId::try_new(2, 4).ok()?;
    let succ_j3 = EventId::try_new(2, 8).ok()?;

    apply_seq(vec![
        (
            1,
            1,
            Command::StartSession {
                session: SessionId::const_new::<1>(),
                workflow: wf,
                initial_context_id: ctx,
                entry_outcome: tag,
                run_salt: None,
            },
        ),
        (
            1,
            2,
            Command::EnterComposite {
                parent_scope: ROOT_SCOPE_ID,
                child_scope: c_scope,
                transition: TransitionId::const_new::<1>(),
                selected_indices: vec![0],
                entry_context_id: ctx,
            },
        ),
        (1, 3, create_cmd(c_scope, j1, TransitionId::const_new::<1>(), vec![0])),
        (
            1,
            4,
            Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None },
        ),
        (2, 1, Command::MarkInDoubt { job: j1 }),
        (
            2,
            2,
            evid_cmd(j1, RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>())),
        ),
        (1, 5, Command::RetryJob { superseded: j1, replacement: j2, evidence_event: evid_id }),
        (
            1,
            6,
            Command::SubmitJob { job: j2, deadline_epoch_ms: None, producer_descriptor_id: None },
        ),
        (2, 3, Command::MarkRunning { job: j2 }),
        (2, 4, succeed_cmd(j2, ctx, tag, Some(e1))),
        (1, 7, splice_cmd(c_scope, succ_j2, RevisionId::const_new::<2>())),
        (1, 8, create_cmd(c_scope, j3, TransitionId::const_new::<2>(), vec![0])),
        (
            1,
            9,
            Command::SubmitJob { job: j3, deadline_epoch_ms: None, producer_descriptor_id: None },
        ),
        (2, 5, Command::MarkInDoubt { job: j3 }),
        (
            2,
            6,
            evid_cmd(j3, RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<9>())),
        ),
        (2, 7, Command::ReconcileRunning { job: j3 }),
        (2, 8, succeed_cmd(j3, ctx, tag, Some(e2))),
        (1, 10, splice_cmd(c_scope, succ_j3, RevisionId::const_new::<3>())),
        (1, 11, create_cmd(c_scope, j4, TransitionId::const_new::<3>(), vec![0])),
        (
            1,
            12,
            Command::SubmitJob { job: j4, deadline_epoch_ms: None, producer_descriptor_id: None },
        ),
        (2, 9, Command::MarkInDoubt { job: j4 }),
        (
            2,
            10,
            evid_cmd(j4, RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<10>())),
        ),
        (2, 11, Command::ReportFailure { job: j4, reason: FailureKind::TimedOut }),
    ])
}

mod oracle_error {
    use super::*;

    #[test]
    fn displays_all_variants() {
        let checked = EventId::try_new(1, 2).ok().map(|eid| {
            let cases = [
                OracleError::CapacityExceeded { admitted: 3, capacity: Capacity::const_new::<2>() },
                OracleError::AcceptedRejectedOverlap(eid),
                OracleError::ReplayFailed(KernelError::SessionNotStarted),
                OracleError::StateMismatch { field: "admission_count" },
                OracleError::StoreLoadFailed(StoreError::Io {
                    op: symbiote_runtime::StoreIoOp::ReadFile,
                    kind: symbiote_runtime::StoreIoErrorKind::Other,
                }),
                OracleError::StoreSnapshotMismatch { detail: "accepted" },
                OracleError::RankedPrefixViolation { submitted: vec![JobId::const_new::<2>()] },
                OracleError::ProducerProvenanceMismatch {
                    job: JobId::const_new::<3>(),
                    detail: "missing descriptor".to_owned(),
                },
            ];
            for err in cases {
                assert_eq!(err.clone(), err);
                assert_ne!(format!("{err:?}"), "");
                assert_ne!(err.to_string(), "");
            }
        });
        assert_eq!(checked, Some(()));
    }
}

mod check_ranked_prefix {
    use symbiote_atlas::fan_out_join;
    use symbiote_scheduler::{CapabilityPriorityRanker, CausalFifoRanker, SchedulerPolicy};

    use super::*;
    use crate::oracle::{check_last_submission_ranked_prefix, check_ranked_prefix};

    fn two_created_jobs_state() -> Option<ExecutionState> {
        let wf = fan_out_join(
            CapabilityId::const_new::<1>(),
            vec![CapabilityId::const_new::<20>(), CapabilityId::const_new::<10>()],
            CapabilityId::const_new::<30>(),
        )
        .ok()?;
        let mut state = ExecutionState::new();
        drop(
            state
                .apply(Proposal::new(
                    EventId::try_new(1, 1).ok()?,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                ))
                .ok()?,
        );
        let split = state.view().ready_atomic_transitions().first().cloned()?;
        drop(
            state
                .apply(Proposal::new(
                    EventId::try_new(1, 2).ok()?,
                    Command::CreateJob {
                        job: JobId::const_new::<1>(),
                        scope: split.scope,
                        transition: split.transition,
                        selected_indices: split.selected_indices,
                    },
                ))
                .ok()?,
        );
        drop(
            state
                .apply(Proposal::new(
                    EventId::try_new(1, 3).ok()?,
                    Command::SubmitJob {
                        job: JobId::const_new::<1>(),
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                ))
                .ok()?,
        );
        drop(
            state
                .apply(Proposal::new(
                    EventId::try_new(1, 4).ok()?,
                    Command::MarkRunning { job: JobId::const_new::<1>() },
                ))
                .ok()?,
        );
        drop(
            state
                .apply(Proposal::new(
                    EventId::try_new(1, 5).ok()?,
                    Command::ReportSuccess {
                        job: JobId::const_new::<1>(),
                        outcome: GuardTag::const_new::<1>(),
                        output_context_id: ContextId::const_new::<2>(),
                        proposed_expansion: None,
                    },
                ))
                .ok()?,
        );
        let ready = state.view().ready_atomic_transitions();
        let first = ready.first()?.clone();
        let second = ready.get(1)?.clone();
        drop(
            state
                .apply(Proposal::new(
                    EventId::try_new(1, 6).ok()?,
                    Command::CreateJob {
                        job: JobId::const_new::<2>(),
                        scope: first.scope,
                        transition: first.transition,
                        selected_indices: first.selected_indices,
                    },
                ))
                .ok()?,
        );
        drop(
            state
                .apply(Proposal::new(
                    EventId::try_new(1, 7).ok()?,
                    Command::CreateJob {
                        job: JobId::const_new::<3>(),
                        scope: second.scope,
                        transition: second.transition,
                        selected_indices: second.selected_indices,
                    },
                ))
                .ok()?,
        );
        Some(state)
    }

    #[test]
    fn validates_fifo_and_capability_priority_prefixes_and_rejects_out_of_order_submissions() {
        let checked = two_created_jobs_state().map(|mut state| {
            let fifo = SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker);
            let cap_prio =
                SchedulerPolicy::new(Capacity::const_new::<2>(), CapabilityPriorityRanker);
            let cap_one = SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker);

            assert_eq!(
                InvariantOracle::check_ranked_prefix(
                    &state.view(),
                    &fifo,
                    &[JobId::const_new::<2>()],
                ),
                Ok(())
            );
            assert_eq!(
                check_ranked_prefix(
                    &state.view(),
                    &fifo,
                    &[JobId::const_new::<2>(), JobId::const_new::<3>()],
                ),
                Ok(())
            );
            assert_eq!(
                check_ranked_prefix(
                    &state.view(),
                    &cap_one,
                    &[JobId::const_new::<2>(), JobId::const_new::<3>()],
                ),
                Err(OracleError::RankedPrefixViolation {
                    submitted: vec![JobId::const_new::<2>(), JobId::const_new::<3>()],
                })
            );
            // CapabilityPriority ranks Job 3 (Capability 10) ahead of Job 2 (Capability 20).
            assert_eq!(
                check_ranked_prefix(&state.view(), &cap_prio, &[JobId::const_new::<3>()]),
                Ok(())
            );
            assert!(
                check_ranked_prefix(&state.view(), &cap_prio, &[JobId::const_new::<2>()]).is_err()
            );

            // On an empty state or before any submission, check_last_submission_ranked_prefix is a no-op.
            assert_eq!(
                InvariantOracle::check_last_submission_ranked_prefix(
                    &ExecutionState::new().view(),
                    &fifo,
                ),
                Ok(())
            );
            assert_eq!(
                InvariantOracle::check_last_submission_ranked_prefix(&state.view(), &fifo),
                Ok(())
            );
            if let Ok(eid) = EventId::try_new(1, 8) {
                assert!(
                    state
                        .apply(Proposal::new(
                            eid,
                            Command::SubmitJob {
                                job: JobId::const_new::<2>(),
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok()
                );
                assert_eq!(check_last_submission_ranked_prefix(&state.view(), &fifo), Ok(()));
                assert!(check_last_submission_ranked_prefix(&state.view(), &cap_prio).is_err());
            }
        });
        assert_eq!(checked, Some(()));
    }

    fn build_unequal_depth_workflow() -> Option<symbiote_petri::WorkflowNet<CapabilityId, GuardTag>>
    {
        use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, WorkflowNet};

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
                // Branch A: two sequential steps (p2 -> p4 -> p5) so second step has deeper causal_depth.
                Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p2, None)],
                    vec![p4],
                    CapabilityId::const_new::<2>(),
                )
                .ok()?,
                Transition::try_atomic(
                    TransitionId::const_new::<3>(),
                    vec![InputPort::dependency(p4, None)],
                    vec![p5],
                    CapabilityId::const_new::<10>(),
                )
                .ok()?,
                // Branch B: single step (p3 -> p5) with identical capability (10) and shallower causal_depth.
                Transition::try_atomic(
                    TransitionId::const_new::<4>(),
                    vec![InputPort::dependency(p3, None)],
                    vec![p5],
                    CapabilityId::const_new::<10>(),
                )
                .ok()?,
            ],
        )
        .ok()?;
        WorkflowNet::try_new(net, p1, p5, Vec::new()).ok()
    }

    fn build_unequal_causal_depth_state() -> Option<ExecutionState> {
        let wf = build_unequal_depth_workflow()?;
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        // Job 1 splits into p2 and p3; Job 10 advances p2 -> p4; then:
        // - Job 2 (smaller JobId) sits at deeper causal_depth on p4 (transition 3)
        // - Job 99 (larger JobId) sits at shallower causal_depth on p3 (transition 4)
        apply_seq(vec![
            (
                1,
                1,
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: ctx,
                    entry_outcome: tag,
                    run_salt: None,
                },
            ),
            (
                1,
                2,
                create_cmd(
                    ROOT_SCOPE_ID,
                    JobId::const_new::<1>(),
                    TransitionId::const_new::<1>(),
                    vec![0],
                ),
            ),
            (1, 3, submit_cmd(JobId::const_new::<1>())),
            (2, 1, Command::MarkRunning { job: JobId::const_new::<1>() }),
            (2, 2, succeed_cmd(JobId::const_new::<1>(), ctx, tag, None)),
            (
                1,
                4,
                create_cmd(
                    ROOT_SCOPE_ID,
                    JobId::const_new::<10>(),
                    TransitionId::const_new::<2>(),
                    vec![0],
                ),
            ),
            (1, 5, submit_cmd(JobId::const_new::<10>())),
            (2, 3, Command::MarkRunning { job: JobId::const_new::<10>() }),
            (2, 4, succeed_cmd(JobId::const_new::<10>(), ctx, tag, None)),
            (
                1,
                6,
                create_cmd(
                    ROOT_SCOPE_ID,
                    JobId::const_new::<2>(),
                    TransitionId::const_new::<3>(),
                    vec![0],
                ),
            ),
            (
                1,
                7,
                create_cmd(
                    ROOT_SCOPE_ID,
                    JobId::const_new::<99>(),
                    TransitionId::const_new::<4>(),
                    vec![0],
                ),
            ),
        ])
    }

    #[test]
    fn negative_controls_reject_causal_depth_job_id_capacity_duplicate_and_unknown_defects() {
        // 1. Causal-depth tie-break: same rank (both CausalFifo and CapabilityPriority)
        //    with opposing JobIds (Job 99 shallower < Job 2 deeper).
        let depth_checked = build_unequal_causal_depth_state().map(|state| {
            let j_deep = JobId::const_new::<2>();
            let j_shallow = JobId::const_new::<99>();
            let created = state.view().created_jobs();
            let deep_depth = created.iter().find(|c| c.job_id == j_deep).map(|c| c.causal_depth);
            let shallow_depth =
                created.iter().find(|c| c.job_id == j_shallow).map(|c| c.causal_depth);
            assert!(shallow_depth < deep_depth);

            for (fifo_ok, cap_ok) in [(true, false), (false, true)] {
                if fifo_ok {
                    let policy = SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker);
                    assert_eq!(check_ranked_prefix(&state.view(), &policy, &[]), Ok(()));
                    assert_eq!(check_ranked_prefix(&state.view(), &policy, &[j_shallow]), Ok(()));
                    assert_eq!(
                        check_ranked_prefix(&state.view(), &policy, &[j_shallow, j_deep]),
                        Ok(())
                    );
                    // Injecting JobId-first order instead of causal_depth-first MUST fail.
                    assert_eq!(
                        check_ranked_prefix(&state.view(), &policy, &[j_deep]),
                        Err(OracleError::RankedPrefixViolation { submitted: vec![j_deep] })
                    );
                    assert_eq!(
                        check_ranked_prefix(&state.view(), &policy, &[j_deep, j_shallow]),
                        Err(OracleError::RankedPrefixViolation {
                            submitted: vec![j_deep, j_shallow],
                        })
                    );
                }
                if cap_ok {
                    let policy =
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CapabilityPriorityRanker);
                    assert_eq!(
                        check_ranked_prefix(&state.view(), &policy, &[j_shallow, j_deep]),
                        Ok(())
                    );
                    assert_eq!(
                        check_ranked_prefix(&state.view(), &policy, &[j_deep, j_shallow]),
                        Err(OracleError::RankedPrefixViolation {
                            submitted: vec![j_deep, j_shallow],
                        })
                    );
                }
            }
        });
        assert_eq!(depth_checked, Some(()));

        // 2. JobId tie-break, duplicate, unknown, over-length, and admitted-capacity saturation.
        let tie_checked = two_created_jobs_state().map(|mut state| {
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let j_unknown = JobId::const_new::<777>();
            let fifo4 = SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker);

            // Equal rank & equal causal_depth: swapping Job 3 ahead of Job 2 MUST fail.
            assert_eq!(
                check_ranked_prefix(&state.view(), &fifo4, &[j3]),
                Err(OracleError::RankedPrefixViolation { submitted: vec![j3] })
            );
            assert_eq!(
                check_ranked_prefix(&state.view(), &fifo4, &[j3, j2]),
                Err(OracleError::RankedPrefixViolation { submitted: vec![j3, j2] })
            );
            // Duplicate top JobId MUST fail.
            assert_eq!(
                check_ranked_prefix(&state.view(), &fifo4, &[j2, j2]),
                Err(OracleError::RankedPrefixViolation { submitted: vec![j2, j2] })
            );
            // Unknown JobId and over-length batch MUST fail even within capacity.
            assert_eq!(
                check_ranked_prefix(&state.view(), &fifo4, &[j_unknown]),
                Err(OracleError::RankedPrefixViolation { submitted: vec![j_unknown] })
            );
            assert_eq!(
                check_ranked_prefix(&state.view(), &fifo4, &[j2, j3, j_unknown]),
                Err(OracleError::RankedPrefixViolation { submitted: vec![j2, j3, j_unknown] })
            );

            // With 1 admitted job (j2 submitted), remaining capacity for Capacity(1) is 0
            // and for Capacity(2) is 1.
            if let Ok(eid) = EventId::try_new(1, 8) {
                assert!(state.apply(Proposal::new(eid, submit_cmd(j2))).is_ok());
                let fifo1 = SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker);
                let fifo2 = SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker);
                assert_eq!(check_ranked_prefix(&state.view(), &fifo1, &[]), Ok(()));
                assert_eq!(
                    check_ranked_prefix(&state.view(), &fifo1, &[j3]),
                    Err(OracleError::RankedPrefixViolation { submitted: vec![j3] })
                );
                assert_eq!(check_ranked_prefix(&state.view(), &fifo2, &[j3]), Ok(()));
                // Non-Created (already Submitted) job j2 MUST fail.
                assert_eq!(
                    check_ranked_prefix(&state.view(), &fifo2, &[j2]),
                    Err(OracleError::RankedPrefixViolation { submitted: vec![j2] })
                );
            }
        });
        assert_eq!(tie_checked, Some(()));
    }
}

mod check_store_parity {
    use std::collections::BTreeMap;

    use symbiote_atlas::{InMemoryPatternCatalog, PatternId, PatternVersion};
    use symbiote_event_log::Accepted;
    use symbiote_kernel::Fact;
    use symbiote_runtime::{
        AcceptedReportMetadata, Coordinator, DeterministicEnv, DispatchedJob,
        ExpansionProposalIdentity, JobReportCursor, JobReportSeq, OrderedWorkerPort,
        ProducerProvenance, SequencedWorkerReport, TickOutcome, WORKER_PRODUCER, WorkerError,
        WorkerPort, WorkerReport, WorkerReportDigest,
    };
    use symbiote_scheduler::{CausalFifoRanker, SchedulerPolicy};

    use super::*;

    struct StaticSnapshotStore {
        snapshot: Result<EventLogSnapshot, StoreError>,
        metadata: BTreeMap<EventId, AcceptedReportMetadata>,
        cursors: BTreeMap<JobId, JobReportCursor>,
    }

    impl StaticSnapshotStore {
        fn ok(snapshot: EventLogSnapshot) -> Self {
            Self { snapshot: Ok(snapshot), metadata: BTreeMap::new(), cursors: BTreeMap::new() }
        }

        fn err(error: StoreError) -> Self {
            Self { snapshot: Err(error), metadata: BTreeMap::new(), cursors: BTreeMap::new() }
        }
    }

    impl EventLogStore for StaticSnapshotStore {
        fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
            self.snapshot.clone()
        }

        fn persist_accepted(&mut self, _event: &Accepted<Fact>) -> Result<(), StoreError> {
            Ok(())
        }

        fn accepted_report_metadata(&self, event_id: EventId) -> Option<AcceptedReportMetadata> {
            self.metadata.get(&event_id).cloned()
        }

        fn persist_rejected(&mut self, _id: EventId, _reason: &str) -> Result<(), StoreError> {
            Ok(())
        }

        fn job_report_cursors(&self) -> BTreeMap<JobId, JobReportCursor> {
            self.cursors.clone()
        }
    }

    fn metadata_for_accepted_worker_fact(
        accepted: &Accepted<Fact>,
        next_seq_by_job: &mut BTreeMap<JobId, u64>,
    ) -> AcceptedReportMetadata {
        if *accepted.id().producer() != WORKER_PRODUCER.as_u16() {
            return AcceptedReportMetadata::default();
        }
        let Some((job, outcome, expansion)) = (match accepted.payload() {
            Fact::JobSucceeded { job, outcome, proposed_expansion, .. } => {
                let exp_id = if proposed_expansion.is_some() {
                    ExpansionProposalIdentity::Inline
                } else {
                    ExpansionProposalIdentity::None
                };
                Some((*job, Some(*outcome), Some(exp_id)))
            }
            Fact::JobRunning { job, .. }
            | Fact::JobInDoubt { job, .. }
            | Fact::RetryEvidenceRecorded { job, .. }
            | Fact::CancelAcknowledged { job, .. }
            | Fact::JobFailed { job, .. }
            | Fact::JobCancelled { job, .. }
            | Fact::LateNotificationRecorded { job, .. } => Some((*job, None, None)),
            Fact::SessionStarted { .. }
            | Fact::JobCreated { .. }
            | Fact::CompositeEntered { .. }
            | Fact::CompositeEntryRejected { .. }
            | Fact::CompositeExited { .. }
            | Fact::JobSubmitted { .. }
            | Fact::JobRetried { .. }
            | Fact::CancelRequested { .. }
            | Fact::SpliceAdmitted { .. }
            | Fact::SpliceRejected { .. }
            | Fact::AdmissionsPaused { .. }
            | Fact::AdmissionsResumed { .. }
            | Fact::SteeringGuidanceQueued { .. }
            | Fact::SessionCompleted { .. }
            | Fact::SessionCancelled { .. }
            | Fact::ContextUpdated { .. } => None,
        }) else {
            return AcceptedReportMetadata::default();
        };
        let entry = next_seq_by_job.entry(job).or_insert(1);
        let seq = JobReportSeq::try_from_u64(*entry);
        *entry += 1;
        AcceptedReportMetadata {
            report_digest: Some(WorkerReportDigest::from_u128(u128::from(*accepted.id().seq()))),
            expansion_identity: expansion,
            resolved_pattern: None,
            succeeded_outcome: outcome,
            job_report_cursor: seq.map(|s| (job, JobReportCursor::after_consumed(s))),
        }
    }

    #[test]
    fn passes_on_exact_match_and_detects_load_error_and_all_divergences() {
        let checked = build_fork_join_state()
            .zip(EventId::try_new(2, 99).ok())
            .zip(EventId::try_new(2, 100).ok())
            .map(|((mut state, rej_a), rej_b)| {
                assert!(state.restore_rejected(rej_a).is_ok());
                assert!(state.restore_rejected(rej_b).is_ok());

                let mut store = InMemoryEventLogStore::new();
                let mut metadata = BTreeMap::new();
                let mut next_seq_by_job = BTreeMap::new();
                for accepted in state.view().event_log().accepted() {
                    let meta = metadata_for_accepted_worker_fact(accepted, &mut next_seq_by_job);
                    assert_eq!(store.persist_accepted_with_metadata(accepted, &meta), Ok(()));
                    if !meta.is_empty() {
                        drop(metadata.insert(accepted.id(), meta));
                    }
                }
                assert_eq!(store.persist_rejected(rej_b, "late"), Ok(()));
                assert_eq!(store.persist_rejected(rej_a, "stale"), Ok(()));

                assert_eq!(check_store_parity(&state.view(), &store), Ok(()));
                assert_eq!(InvariantOracle::check_store_parity(&state.view(), &store), Ok(()));

                let load_err = StoreError::Io {
                    op: symbiote_runtime::StoreIoOp::ReadFile,
                    kind: symbiote_runtime::StoreIoErrorKind::Other,
                };
                let failing = StaticSnapshotStore::err(load_err);
                assert_eq!(
                    check_store_parity(&state.view(), &failing),
                    Err(OracleError::StoreLoadFailed(load_err))
                );

                let base_snap = store.load_snapshot();
                assert!(base_snap.is_ok());
                if let Ok(base_snap) = base_snap {
                    let matching_static = StaticSnapshotStore {
                        snapshot: Ok(base_snap.clone()),
                        metadata,
                        cursors: store.job_report_cursors(),
                    };
                    assert_eq!(check_store_parity(&state.view(), &matching_static), Ok(()));

                    let mut missing_accepted = base_snap.clone();
                    drop(missing_accepted.accepted.pop());
                    assert_eq!(
                        check_store_parity(
                            &state.view(),
                            &StaticSnapshotStore::ok(missing_accepted)
                        ),
                        Err(OracleError::StoreSnapshotMismatch { detail: "accepted" })
                    );

                    let mut dup_rejected = base_snap.clone();
                    dup_rejected.rejected.push(rej_a);
                    assert_eq!(
                        check_store_parity(&state.view(), &StaticSnapshotStore::ok(dup_rejected)),
                        Err(OracleError::StoreSnapshotMismatch { detail: "rejected_duplicates" })
                    );

                    let mut missing_rejected = base_snap;
                    let _ = missing_rejected.rejected.pop();
                    assert_eq!(
                        check_store_parity(
                            &state.view(),
                            &StaticSnapshotStore::ok(missing_rejected)
                        ),
                        Err(OracleError::StoreSnapshotMismatch { detail: "rejected" })
                    );
                }
            });
        assert_eq!(checked, Some(()));
    }

    struct SequencedSingleJobWorker;

    impl WorkerPort<String> for SequencedSingleJobWorker {
        fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
            Ok(())
        }
        fn producer_provenance(&self, _job: &DispatchedJob<String>) -> ProducerProvenance {
            ProducerProvenance::Synthetic
        }
        fn send_cancel(&mut self, _job: JobId, _signal: symbiote_runtime::CancelSignal) {}
        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            None
        }
        fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
            None
        }
        fn poll_sequenced_report(
            &mut self,
        ) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
            None
        }
        fn acknowledge_report(&mut self, _job: JobId) {}
        fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
            None
        }
        fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
            None
        }
        fn job_ownership(&self, _job: JobId) -> symbiote_runtime::WorkerJobOwnership {
            symbiote_runtime::WorkerJobOwnership::Unknown
        }
        fn next_job_deadline(
            &self,
            _target: symbiote_runtime::JobDeadlineTarget,
        ) -> Option<symbiote_kernel::EpochMillis> {
            None
        }
        fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
            None
        }
        fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
            None
        }
        fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
            symbiote_runtime::WorkerRetentionState::Clean
        }
        fn verify_session_binding(
            &self,
            expected: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            symbiote_runtime::verify_worker_session_binding(
                self.session_binding(),
                self.retention_state(),
                expected,
            )
        }
        fn bind_session(
            &mut self,
            _binding: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }
        fn session_initial_context(&self) -> Option<&symbiote_runtime::Context<String>> {
            None
        }
        fn verify_session_binding_with_context(
            &self,
            expected: symbiote_runtime::SessionBinding,
            _expected_initial_context: &symbiote_runtime::Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.verify_session_binding(expected)
        }
        fn bind_session_with_context(
            &mut self,
            binding: symbiote_runtime::SessionBinding,
            _initial_context: &symbiote_runtime::Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.bind_session(binding)
        }
        fn restore_job_report_cursor(
            &mut self,
            _job: JobId,
            _cursor: symbiote_runtime::JobReportCursor,
        ) {
        }
        fn deliver_steering_guidance(
            &mut self,
            _job: JobId,
            _guidance: &[symbiote_runtime::SteeringGuidance],
        ) {
        }
    }

    type SequencedCoord = Coordinator<
        String,
        InMemoryEventLogStore,
        InMemoryPatternCatalog<CapabilityId, GuardTag>,
        OrderedWorkerPort<SequencedSingleJobWorker, String>,
        DeterministicEnv,
        CausalFifoRanker,
    >;

    fn run_sequenced_single_job_coord() -> Option<(SequencedCoord, EventLogSnapshot)> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let worker = OrderedWorkerPort::new(SequencedSingleJobWorker);
        let j1 = JobId::const_new::<1>();
        let s1 = JobReportSeq::const_new::<1>();
        let s2 = JobReportSeq::const_new::<2>();
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(
            coord
                .start_session(
                    SessionId::const_new::<1>(),
                    wf,
                    sim_context!("init"),
                    GuardTag::const_new::<1>(),
                )
                .ok()?,
        );
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);
        assert!(
            coord
                .worker_mut()
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: s1,
                    report: WorkerReport::Started { job: j1 },
                })
                .is_ok()
        );
        assert!(
            coord
                .worker_mut()
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: s2,
                    report: WorkerReport::Succeeded {
                        job: j1,
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec!["done".to_owned()],
                        expansion: None,
                    },
                })
                .is_ok()
        );
        for _ in 0..16 {
            let outcome = coord.tick().ok()?;
            assert_eq!(check_store_parity(&coord.view(), coord.store()), Ok(()));
            if matches!(outcome, TickOutcome::Completed(_)) {
                break;
            }
        }
        let snap = coord.store().load_snapshot().ok()?;
        Some((coord, snap))
    }

    #[test]
    fn negative_controls_reject_dropped_or_regressed_metadata_and_sequenced_cursors() {
        let checked = run_sequenced_single_job_coord().and_then(|(coord, snap)| {
            let j1 = JobId::const_new::<1>();
            let s2 = JobReportSeq::const_new::<2>();
            let mut all_meta = BTreeMap::new();
            for ev in &snap.accepted {
                if let Some(meta) = coord.store().accepted_report_metadata(ev.id()) {
                    drop(all_meta.insert(ev.id(), meta));
                }
            }
            let all_cursors = coord.store().job_report_cursors();
            assert!(!all_meta.is_empty());
            assert_eq!(
                all_cursors.get(&j1),
                Some(&JobReportCursor::Next(JobReportSeq::const_new::<3>()))
            );

            let dropped_meta = StaticSnapshotStore {
                snapshot: Ok(snap.clone()),
                metadata: BTreeMap::new(),
                cursors: all_cursors.clone(),
            };
            assert_eq!(
                check_store_parity(&coord.view(), &dropped_meta),
                Err(OracleError::StoreSnapshotMismatch { detail: "accepted_report_metadata" })
            );

            let dropped_cursors = StaticSnapshotStore {
                snapshot: Ok(snap.clone()),
                metadata: all_meta.clone(),
                cursors: BTreeMap::new(),
            };
            assert_eq!(
                check_store_parity(&coord.view(), &dropped_cursors),
                Err(OracleError::StoreSnapshotMismatch { detail: "job_report_cursors" })
            );

            let mut regressed_cursors = BTreeMap::new();
            let _ = regressed_cursors.insert(j1, JobReportCursor::Next(s2));
            let regressed_store = StaticSnapshotStore {
                snapshot: Ok(snap.clone()),
                metadata: all_meta.clone(),
                cursors: regressed_cursors.clone(),
            };
            assert_eq!(
                check_store_parity(&coord.view(), &regressed_store),
                Err(OracleError::StoreSnapshotMismatch { detail: "job_report_cursors" })
            );

            let unsequenced_meta: BTreeMap<EventId, AcceptedReportMetadata> = all_meta
                .iter()
                .map(|(&id, meta)| {
                    let mut stripped = meta.clone();
                    stripped.job_report_cursor = None;
                    (id, stripped)
                })
                .collect();
            let stale_cursor_store = StaticSnapshotStore {
                snapshot: Ok(snap.clone()),
                metadata: unsequenced_meta,
                cursors: regressed_cursors,
            };
            assert_eq!(
                check_store_parity(&coord.view(), &stale_cursor_store),
                Err(OracleError::StoreSnapshotMismatch { detail: "job_report_cursors" })
            );

            let coord_ev = snap
                .accepted
                .iter()
                .find(|ev| *ev.id().producer() != WORKER_PRODUCER.as_u16())?
                .id();
            let mut stray_meta = all_meta;
            drop(stray_meta.insert(
                coord_ev,
                AcceptedReportMetadata {
                    report_digest: Some(WorkerReportDigest::from_u128(55)),
                    ..AcceptedReportMetadata::default()
                },
            ));
            let stray_store = StaticSnapshotStore {
                snapshot: Ok(snap),
                metadata: stray_meta,
                cursors: all_cursors,
            };
            assert_eq!(
                check_store_parity(&coord.view(), &stray_store),
                Err(OracleError::StoreSnapshotMismatch { detail: "accepted_report_metadata" })
            );
            Some(())
        });
        assert_eq!(checked, Some(()));
    }

    fn build_multi_kind_worker_state()
    -> Option<(ExecutionState, EventLogSnapshot, BTreeMap<EventId, AcceptedReportMetadata>)> {
        let wf = fan_out_join(
            CapabilityId::const_new::<1>(),
            vec![
                CapabilityId::const_new::<2>(),
                CapabilityId::const_new::<3>(),
                CapabilityId::const_new::<4>(),
            ],
            CapabilityId::const_new::<5>(),
        )
        .ok()?;
        let expansion = sequence(vec![CapabilityId::const_new::<9>()]).ok()?;
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let j4 = JobId::const_new::<4>();
        let state = apply_seq(vec![
            (
                1,
                1,
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: ctx,
                    entry_outcome: tag,
                    run_salt: None,
                },
            ),
            (1, 2, create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0])),
            (1, 3, submit_cmd(j1)),
            (2, 1, Command::MarkRunning { job: j1 }),
            (2, 2, succeed_cmd(j1, ctx, tag, None)),
            (1, 4, create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0])),
            (1, 5, submit_cmd(j2)),
            (2, 3, Command::MarkRunning { job: j2 }),
            (2, 4, succeed_cmd(j2, ctx, tag, Some(expansion))),
            (1, 6, create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0])),
            (1, 7, submit_cmd(j3)),
            (2, 5, Command::MarkRunning { job: j3 }),
            (2, 6, Command::ReportFailure { job: j3, reason: FailureKind::ValidationRejected }),
            (1, 8, create_cmd(ROOT_SCOPE_ID, j4, TransitionId::const_new::<4>(), vec![0])),
            (1, 9, submit_cmd(j4)),
            (1, 10, Command::MarkInDoubt { job: j4 }),
            (2, 7, Command::ReportFailure { job: j4, reason: FailureKind::TimedOut }),
        ])?;
        let snap = EventLogSnapshot {
            accepted: state.view().event_log().accepted().to_vec(),
            rejected: Vec::new(),
        };
        let pat_id = PatternId::try_new("pat-a".to_owned()).ok()?;
        let v1 = PatternVersion::const_new::<1>();
        let digest = Some(WorkerReportDigest::from_u128(7));
        let mut base_meta = BTreeMap::new();
        for seq in [1u64, 3, 5, 7] {
            drop(base_meta.insert(
                EventId::try_new(2, seq).ok()?,
                AcceptedReportMetadata {
                    report_digest: digest,
                    ..AcceptedReportMetadata::default()
                },
            ));
        }
        drop(base_meta.insert(
            EventId::try_new(2, 2).ok()?,
            AcceptedReportMetadata {
                report_digest: digest,
                expansion_identity: Some(ExpansionProposalIdentity::None),
                resolved_pattern: None,
                succeeded_outcome: Some(tag),
                job_report_cursor: None,
            },
        ));
        drop(base_meta.insert(
            EventId::try_new(2, 4).ok()?,
            AcceptedReportMetadata {
                report_digest: digest,
                expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
                    id: pat_id.clone(),
                    version: Some(v1),
                }),
                resolved_pattern: Some((pat_id.clone(), v1)),
                succeeded_outcome: Some(tag),
                job_report_cursor: None,
            },
        ));
        drop(base_meta.insert(
            EventId::try_new(2, 6).ok()?,
            AcceptedReportMetadata {
                report_digest: digest,
                expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
                    id: pat_id.clone(),
                    version: None,
                }),
                resolved_pattern: Some((pat_id, v1)),
                succeeded_outcome: Some(tag),
                job_report_cursor: None,
            },
        ));
        Some((state, snap, base_meta))
    }

    #[test]
    fn negative_controls_reject_inconsistent_metadata_fields_across_fact_kinds() {
        let checked = build_multi_kind_worker_state().and_then(|(state, snap, base_meta)| {
            let other_tag = GuardTag::const_new::<2>();
            let j2 = JobId::const_new::<2>();
            let ev_run = EventId::try_new(2, 1).ok()?;
            let ev_succ = EventId::try_new(2, 4).ok()?;
            let pat_id = PatternId::try_new("pat-a".to_owned()).ok()?;
            let pat_other = PatternId::try_new("pat-b".to_owned()).ok()?;
            let v1 = PatternVersion::const_new::<1>();
            let v2 = PatternVersion::const_new::<2>();
            let digest = Some(WorkerReportDigest::from_u128(7));

            let base_store = StaticSnapshotStore {
                snapshot: Ok(snap.clone()),
                metadata: base_meta.clone(),
                cursors: BTreeMap::new(),
            };
            assert_eq!(StateFingerprint::from_view(&state.view()).pending_expansions.len(), 1);
            assert_eq!(check_store_parity(&state.view(), &base_store), Ok(()));

            let assert_meta_rejected = |ev_id: EventId, mutated: AcceptedReportMetadata| {
                let mut meta = base_meta.clone();
                drop(meta.insert(ev_id, mutated));
                let store = StaticSnapshotStore {
                    snapshot: Ok(snap.clone()),
                    metadata: meta,
                    cursors: BTreeMap::new(),
                };
                assert_eq!(
                    check_store_parity(&state.view(), &store),
                    Err(OracleError::StoreSnapshotMismatch { detail: "accepted_report_metadata" })
                );
            };

            let succ_base = base_meta.get(&ev_succ)?.clone();
            assert_meta_rejected(ev_run, AcceptedReportMetadata::default());
            assert_meta_rejected(
                ev_run,
                AcceptedReportMetadata {
                    report_digest: digest,
                    job_report_cursor: Some((j2, JobReportCursor::INITIAL)),
                    ..AcceptedReportMetadata::default()
                },
            );
            assert_meta_rejected(
                ev_succ,
                AcceptedReportMetadata { succeeded_outcome: Some(other_tag), ..succ_base.clone() },
            );
            assert_meta_rejected(
                ev_succ,
                AcceptedReportMetadata {
                    expansion_identity: Some(ExpansionProposalIdentity::None),
                    resolved_pattern: None,
                    ..succ_base.clone()
                },
            );
            assert_meta_rejected(
                ev_succ,
                AcceptedReportMetadata {
                    resolved_pattern: Some((pat_id.clone(), v2)),
                    ..succ_base.clone()
                },
            );
            assert_meta_rejected(
                ev_succ,
                AcceptedReportMetadata {
                    resolved_pattern: Some((pat_other, v1)),
                    ..succ_base.clone()
                },
            );
            assert_meta_rejected(
                ev_succ,
                AcceptedReportMetadata {
                    expansion_identity: Some(ExpansionProposalIdentity::Inline),
                    resolved_pattern: Some((pat_id, v1)),
                    ..succ_base
                },
            );
            Some(())
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn negative_controls_reject_inconsistent_failure_and_other_worker_metadata() {
        let checked = build_multi_kind_worker_state().and_then(|(state, snap, base_meta)| {
            let tag = GuardTag::const_new::<1>();
            let ev_val_rej = EventId::try_new(2, 6).ok()?;
            let ev_timeout = EventId::try_new(2, 7).ok()?;
            let pat_id = PatternId::try_new("pat-a".to_owned()).ok()?;
            let v1 = PatternVersion::const_new::<1>();
            let digest = Some(WorkerReportDigest::from_u128(7));
            for (ev_id, mutated) in [
                (
                    ev_val_rej,
                    AcceptedReportMetadata {
                        report_digest: digest,
                        expansion_identity: Some(ExpansionProposalIdentity::None),
                        ..AcceptedReportMetadata::default()
                    },
                ),
                (
                    ev_val_rej,
                    AcceptedReportMetadata {
                        report_digest: digest,
                        resolved_pattern: Some((pat_id.clone(), v1)),
                        ..AcceptedReportMetadata::default()
                    },
                ),
                (
                    ev_timeout,
                    AcceptedReportMetadata {
                        report_digest: digest,
                        succeeded_outcome: Some(tag),
                        ..AcceptedReportMetadata::default()
                    },
                ),
                (
                    ev_timeout,
                    AcceptedReportMetadata {
                        report_digest: digest,
                        expansion_identity: Some(ExpansionProposalIdentity::None),
                        ..AcceptedReportMetadata::default()
                    },
                ),
                (
                    ev_timeout,
                    AcceptedReportMetadata {
                        report_digest: digest,
                        resolved_pattern: Some((pat_id, v1)),
                        ..AcceptedReportMetadata::default()
                    },
                ),
            ] {
                let mut meta = base_meta.clone();
                drop(meta.insert(ev_id, mutated));
                let store = StaticSnapshotStore {
                    snapshot: Ok(snap.clone()),
                    metadata: meta,
                    cursors: BTreeMap::new(),
                };
                assert_eq!(
                    check_store_parity(&state.view(), &store),
                    Err(OracleError::StoreSnapshotMismatch { detail: "accepted_report_metadata" })
                );
            }
            Some(())
        });
        assert_eq!(checked, Some(()));
    }
}

mod check_disjoint_event_ids {
    use super::*;

    #[test]
    fn accepts_disjoint_sets_and_rejects_overlap() {
        let checked = EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok()).map(|(a, b)| {
            assert_eq!(check_disjoint_event_ids(&[a], &[b]), Ok(()));
            assert_eq!(
                check_disjoint_event_ids(&[a, b], &[b]),
                Err(OracleError::AcceptedRejectedOverlap(b))
            );
        });
        assert_eq!(checked, Some(()));
    }
}

mod check_fingerprint_match {
    use std::collections::BTreeMap;

    use symbiote_event_log::CausalDepth;
    use symbiote_kernel::{
        CreatedJobSummary, JobRecord, KernelToken, ReadyTransition, SpliceAdmissibility,
        UnmatchedDataToken,
    };
    use symbiote_petri::{Marking, PlaceId};

    use super::*;

    fn sample_base_fingerprint() -> StateFingerprint {
        StateFingerprint {
            session_id: Some(SessionId::const_new::<1>()),
            sessions: BTreeMap::new(),
            context_owners: BTreeMap::new(),
            run_salt: None,
            highest_revision: INITIAL_REVISION_ID,
            session_late_notification_count: SessionLateNotificationCount::ZERO,
            admission_count: 1,
            is_root_exited: false,
            root_exit_tokens: Vec::new(),
            scope_rollup: vec![ScopeRollup {
                scope_id: ROOT_SCOPE_ID,
                parent: None,
                session_id: None,
                revision: INITIAL_REVISION_ID,
                open_jobs: 1,
                completed_jobs: 0,
                output_state: ScopeOutputState::Pending,
                drain_state: ScopeDrainState::Active,
            }],
            created_jobs: Vec::new(),
            ready_atomic_transitions: Vec::new(),
            ready_composite_entries: Vec::new(),
            ready_composite_exits: Vec::new(),
            pending_expansions: Vec::new(),
            unmatched_guarded_tokens: Vec::new(),
            scope_markings: BTreeMap::new(),
            scope_workflows: BTreeMap::new(),
            scope_continuations: BTreeMap::new(),
            scope_continuation_markings: BTreeMap::new(),
            jobs: BTreeMap::new(),
            late_notifications: BTreeMap::new(),
            retry_evidence_events: BTreeMap::new(),
            current_retry_evidence: BTreeMap::new(),
            steering_state: symbiote_kernel::CoordinatorSteeringState::Running,
            pending_guidance: Vec::new(),
            session_pending_guidance: BTreeMap::new(),
            job_consumed_guidance: BTreeMap::new(),
        }
    }

    fn assert_field_mismatch(
        base: &StateFingerprint,
        field: &'static str,
        mutate: impl FnOnce(&mut StateFingerprint),
    ) {
        let mut altered = base.clone();
        mutate(&mut altered);
        assert_eq!(
            check_fingerprint_match(base, &altered),
            Err(OracleError::StateMismatch { field })
        );
    }

    #[test]
    fn detects_mismatch_on_every_observable_field() {
        let checked = EventId::try_new(1, 1)
            .ok()
            .zip(sequence(vec![CapabilityId::const_new::<1>()]).ok())
            .map(|(eid, wf)| {
                let base = sample_base_fingerprint();
                assert_eq!(check_fingerprint_match(&base, &base), Ok(()));

                let tok =
                    KernelToken::new(eid, ContextId::const_new::<1>(), GuardTag::const_new::<1>());
                let ready = ReadyTransition {
                    session_id: SessionId::const_new::<1>(),
                    scope: ROOT_SCOPE_ID,
                    revision: INITIAL_REVISION_ID,
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                };
                let job_rec = JobRecord {
                    job_id: JobId::const_new::<1>(),
                    session_id: SessionId::const_new::<1>(),
                    scope: ROOT_SCOPE_ID,
                    revision: INITIAL_REVISION_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1>(),
                    lifecycle: symbiote_kernel::JobLifecycle::Created,
                    input_tokens: Vec::new(),
                    causal_depth: CausalDepth::ZERO,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                };

                assert_field_mismatch(&base, "session_id", |fp| fp.session_id = None);
                assert_field_mismatch(&base, "admission_count", |fp| fp.admission_count = 2);
                assert_field_mismatch(&base, "is_root_exited", |fp| fp.is_root_exited = true);
                assert_field_mismatch(&base, "root_exit_tokens", |fp| {
                    fp.root_exit_tokens.push(tok);
                });
                assert_field_mismatch(&base, "scope_rollup", |fp| fp.scope_rollup.clear());
                assert_field_mismatch(&base, "created_jobs", |fp| {
                    fp.created_jobs.push(CreatedJobSummary {
                        job_id: JobId::const_new::<1>(),
                        session_id: SessionId::const_new::<1>(),
                        scope: ROOT_SCOPE_ID,
                        revision: INITIAL_REVISION_ID,
                        transition: TransitionId::const_new::<1>(),
                        capability: CapabilityId::const_new::<1>(),
                        causal_depth: CausalDepth::ZERO,
                    });
                });
                assert_field_mismatch(&base, "ready_atomic_transitions", |fp| {
                    fp.ready_atomic_transitions.push(ready.clone());
                });
                assert_field_mismatch(&base, "ready_composite_entries", |fp| {
                    fp.ready_composite_entries.push(ready);
                });
                assert_field_mismatch(&base, "ready_composite_exits", |fp| {
                    fp.ready_composite_exits.push((ScopeInstanceId::const_new::<2>(), 0));
                });
                assert_field_mismatch(&base, "pending_expansions", |fp| {
                    fp.pending_expansions.push((
                        ROOT_SCOPE_ID,
                        eid,
                        Some(SpliceAdmissibility::Admissible),
                    ));
                });
                assert_field_mismatch(&base, "unmatched_guarded_tokens", |fp| {
                    fp.unmatched_guarded_tokens.push(UnmatchedDataToken {
                        session_id: SessionId::const_new::<1>(),
                        scope: ROOT_SCOPE_ID,
                        place: PlaceId::const_new::<1>(),
                        token_index: 0,
                        token: tok,
                    });
                });
                assert_field_mismatch(&base, "scope_markings", |fp| {
                    drop(fp.scope_markings.insert(
                        ROOT_SCOPE_ID,
                        Marking::with_token(PlaceId::const_new::<1>(), tok),
                    ));
                });
                assert_field_mismatch(&base, "scope_workflows", |fp| {
                    drop(fp.scope_workflows.insert(ROOT_SCOPE_ID, wf));
                });
                assert_field_mismatch(&base, "jobs", |fp| {
                    drop(fp.jobs.insert(JobId::const_new::<1>(), job_rec));
                });
                assert_field_mismatch(&base, "late_notifications", |fp| {
                    drop(fp.late_notifications.insert(JobId::const_new::<1>(), vec![eid]));
                });
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn detects_mismatch_on_run_salt_revision_late_count_and_retry_evidence_fields() {
        let checked = EventId::try_new(1, 1).ok().map(|eid| {
            let base = sample_base_fingerprint();
            assert_field_mismatch(&base, "run_salt", |fp| {
                fp.run_salt = Some(SessionRunSalt::const_new::<77>());
            });
            assert_field_mismatch(&base, "highest_revision", |fp| {
                fp.highest_revision = RevisionId::const_new::<2>();
            });
            assert_field_mismatch(&base, "session_late_notification_count", |fp| {
                fp.session_late_notification_count = SessionLateNotificationCount::const_new::<1>();
            });
            assert_field_mismatch(&base, "retry_evidence_events", |fp| {
                let mut inner = BTreeMap::new();
                let _ = inner.insert(
                    eid,
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
                );
                drop(fp.retry_evidence_events.insert(JobId::const_new::<1>(), inner));
            });
            assert_field_mismatch(&base, "current_retry_evidence", |fp| {
                let mut inner = BTreeMap::new();
                let _ = inner.insert(
                    eid,
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
                );
                drop(fp.current_retry_evidence.insert(JobId::const_new::<1>(), inner));
            });
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn detects_mismatch_on_continuation_fields() {
        let checked = EventId::try_new(1, 1)
            .ok()
            .zip(sequence(vec![CapabilityId::const_new::<1>()]).ok())
            .map(|(eid, wf)| {
                let base = sample_base_fingerprint();
                let tok =
                    KernelToken::new(eid, ContextId::const_new::<1>(), GuardTag::const_new::<1>());
                assert_field_mismatch(&base, "scope_continuations", |fp| {
                    drop(
                        fp.scope_continuations
                            .insert(ROOT_SCOPE_ID, vec![(RevisionId::const_new::<3>(), wf)]),
                    );
                });
                assert_field_mismatch(&base, "scope_continuation_markings", |fp| {
                    drop(fp.scope_continuation_markings.insert(
                        ROOT_SCOPE_ID,
                        vec![(
                            RevisionId::const_new::<3>(),
                            Marking::with_token(PlaceId::const_new::<1>(), tok),
                        )],
                    ));
                });
            });
        assert_eq!(checked, Some(()));
    }
}

mod check_step_invariants {
    use super::*;

    #[test]
    fn passes_within_capacity_and_rejects_excess_admissions() {
        let wf = fan_out_join(
            CapabilityId::const_new::<1>(),
            vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
            CapabilityId::const_new::<4>(),
        )
        .ok();
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let state = wf.and_then(|wf| {
            apply_seq(vec![
                (
                    1,
                    1,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ctx,
                        entry_outcome: tag,
                        run_salt: None,
                    },
                ),
                (1, 2, create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0])),
                (1, 3, submit_cmd(j1)),
                (2, 1, Command::MarkRunning { job: j1 }),
                (2, 2, succeed_cmd(j1, ctx, tag, None)),
                (1, 4, create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0])),
                (1, 5, create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0])),
                (1, 6, submit_cmd(j2)),
                (1, 7, submit_cmd(j3)),
            ])
        });
        let checked = state.map(|st| {
            assert_eq!(
                InvariantOracle::check_step_invariants(&st.view(), Capacity::const_new::<2>()),
                Ok(())
            );
            assert_eq!(
                check_step_invariants(&st.view(), Capacity::const_new::<1>()),
                Err(OracleError::CapacityExceeded {
                    admitted: 2,
                    capacity: Capacity::const_new::<1>(),
                })
            );
            let mut valid_contexts = ContextStore::<String>::new();
            let _ = valid_contexts.intern(Context::empty());
            assert_eq!(
                InvariantOracle::check_step_invariants_with_contexts(
                    &st.view(),
                    &valid_contexts,
                    Capacity::const_new::<1>(),
                ),
                Err(OracleError::CapacityExceeded {
                    admitted: 2,
                    capacity: Capacity::const_new::<1>(),
                })
            );
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn with_contexts_passes_valid_store_and_rejects_missing_context() {
        let checked = build_fork_join_state().map(|st| {
            let mut valid_contexts = ContextStore::<String>::new();
            let _ = valid_contexts.intern(symbiote_context::Context::empty());
            let cap = Capacity::const_new::<4>();
            assert_eq!(
                InvariantOracle::check_step_invariants_with_contexts(
                    &st.view(),
                    &valid_contexts,
                    cap,
                ),
                Ok(())
            );
            let snap = EventLogSnapshot {
                accepted: st.view().event_log().accepted().to_vec(),
                rejected: Vec::new(),
            };
            let confluence = InvariantOracle::verify_replay_confluence_with_contexts(
                &snap,
                &valid_contexts,
                19,
                8,
            );
            assert!(matches!(
                confluence,
                Ok(ref rep) if rep.trials_passed == 8 && rep.seed == crate::SimSeed(19)
            ));

            // Empty ContextStore lacks ContextId(1) -> ReplayFailed(MissingContext).
            let empty_contexts = ContextStore::<String>::new();
            assert!(matches!(
                InvariantOracle::check_step_invariants_with_contexts(
                    &st.view(),
                    &empty_contexts,
                    cap,
                ),
                Err(OracleError::ReplayFailed(KernelError::MissingContext(_)))
            ));
            assert!(matches!(
                InvariantOracle::verify_replay_confluence_with_contexts(
                    &snap,
                    &empty_contexts,
                    19,
                    4,
                ),
                Err(OracleError::ReplayFailed(KernelError::MissingContext(_)))
            ));
        });
        assert_eq!(checked, Some(()));
    }

    fn build_full_projection_state() -> Option<(ExecutionState, SessionRunSalt, EventId)> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let expansion = sequence(vec![CapabilityId::const_new::<2>()]).ok()?;
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let salt = SessionRunSalt::const_new::<42>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let ev_evidence = EventId::try_new(2, 2).ok()?;
        let ev_succ = EventId::try_new(2, 5).ok()?;

        let state = apply_seq(vec![
            (
                1,
                1,
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: ctx,
                    entry_outcome: tag,
                    run_salt: Some(salt),
                },
            ),
            (1, 2, create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0])),
            (1, 3, submit_cmd(j1)),
            (2, 1, Command::MarkInDoubt { job: j1 }),
            (
                2,
                2,
                evid_cmd(
                    j1,
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<7>()),
                ),
            ),
            (
                1,
                4,
                Command::RetryJob { superseded: j1, replacement: j2, evidence_event: ev_evidence },
            ),
            (2, 3, Command::RecordLateNotification { job: j1, detail: "late-ping".to_owned() }),
            (1, 5, submit_cmd(j2)),
            (2, 4, Command::MarkRunning { job: j2 }),
            (2, 5, succeed_cmd(j2, ctx, tag, Some(expansion))),
            (1, 6, splice_cmd(ROOT_SCOPE_ID, ev_succ, RevisionId::const_new::<2>())),
        ])?;
        Some((state, salt, ev_evidence))
    }

    #[test]
    fn negative_controls_reject_injected_materialized_view_projection_defects() {
        use std::collections::BTreeMap;

        use super::super::verify_view_projection_against_facts;

        let checked = build_full_projection_state().map(|(state, salt, ev_evidence)| {
            let j1 = JobId::const_new::<1>();
            let view = state.view();
            let fp = StateFingerprint::from_view(&view);
            assert_eq!(fp.run_salt, Some(salt));
            assert_eq!(fp.highest_revision, RevisionId::const_new::<2>());
            assert_eq!(
                fp.session_late_notification_count,
                SessionLateNotificationCount::const_new::<1>()
            );
            assert_eq!(
                fp.retry_evidence_events.get(&j1).and_then(|m| m.get(&ev_evidence)).copied(),
                view.retry_evidence(j1, ev_evidence).copied()
            );
            assert_eq!(check_step_invariants(&view, Capacity::const_new::<2>()), Ok(()));

            let accepted = view.event_log().accepted();
            let late_counts: BTreeMap<JobId, usize> = fp
                .jobs
                .keys()
                .filter_map(|&job| {
                    view.late_notification_count(job).map(|c| (job, usize::from(*c.as_inner())))
                })
                .collect();
            let retry_counts: BTreeMap<JobId, usize> = fp
                .jobs
                .keys()
                .filter_map(|&job| {
                    view.retry_evidence_count(job).map(|c| (job, usize::from(*c.as_inner())))
                })
                .collect();
            assert_eq!(
                verify_view_projection_against_facts(accepted, &fp, &late_counts, &retry_counts),
                Ok(())
            );

            let assert_fp_defect = |field: &'static str, mutate: fn(&mut StateFingerprint)| {
                let mut mutated = fp.clone();
                mutate(&mut mutated);
                assert_eq!(
                    verify_view_projection_against_facts(
                        accepted,
                        &mutated,
                        &late_counts,
                        &retry_counts,
                    ),
                    Err(OracleError::StateMismatch { field })
                );
            };
            assert_fp_defect("retry_evidence_events", |m| {
                drop(m.retry_evidence_events.remove(&JobId::const_new::<1>()));
            });
            assert_fp_defect("current_retry_evidence", |m| {
                let job = JobId::const_new::<1>();
                let mut inner = BTreeMap::new();
                if let Some((&ev_id, &ev)) =
                    m.retry_evidence_events.get(&job).and_then(|map| map.iter().next())
                {
                    let _ = inner.insert(ev_id, ev);
                }
                drop(m.current_retry_evidence.insert(job, inner));
            });
            assert_fp_defect("run_salt", |m| m.run_salt = None);
            assert_fp_defect("highest_revision", |m| m.highest_revision = INITIAL_REVISION_ID);
            assert_fp_defect("session_late_notification_count", |m| {
                m.session_late_notification_count = SessionLateNotificationCount::ZERO;
            });
            assert_fp_defect("late_notifications", |m| {
                drop(m.late_notifications.remove(&JobId::const_new::<1>()));
            });

            let mut bad_retry_counts = retry_counts.clone();
            let _ = bad_retry_counts.insert(j1, 1);
            assert_eq!(
                verify_view_projection_against_facts(
                    accepted,
                    &fp,
                    &late_counts,
                    &bad_retry_counts,
                ),
                Err(OracleError::StateMismatch { field: "retry_evidence_count" })
            );

            let mut bad_late_counts = late_counts;
            let _ = bad_late_counts.insert(j1, 0);
            assert_eq!(
                verify_view_projection_against_facts(
                    accepted,
                    &fp,
                    &bad_late_counts,
                    &retry_counts,
                ),
                Err(OracleError::StateMismatch { field: "late_notification_count" })
            );
        });
        assert_eq!(checked, Some(()));
    }

    fn build_replayed_retry_evidence_state(count: usize) -> Option<ExecutionState> {
        use symbiote_event_log::EventLog;
        use symbiote_kernel::{
            Fact, MAX_RETRY_EVIDENCE_PER_JOB, RetrySafetyEvidence, RetryWitnessId,
        };

        let j1 = JobId::const_new::<1>();
        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<3>());
        let mut state = ExecutionState::new();
        let mut seq = 1u64;
        let mut next_id = || -> Option<EventId> {
            let id = EventId::try_new(1, seq).ok()?;
            seq += 1;
            Some(id)
        };
        drop(
            state
                .apply(Proposal::new(
                    next_id()?,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
                        initial_context_id: ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                ))
                .ok()?,
        );
        drop(
            state
                .apply(Proposal::new(
                    next_id()?,
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: j1,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                ))
                .ok()?,
        );
        drop(state.apply(Proposal::new(next_id()?, submit_cmd(j1))).ok()?);
        let doubt_id = next_id()?;
        drop(state.apply(Proposal::new(doubt_id, Command::MarkInDoubt { job: j1 })).ok()?);

        let live_count = count.min(MAX_RETRY_EVIDENCE_PER_JOB);
        for _ in 0..live_count {
            drop(
                state
                    .apply(Proposal::new(
                        next_id()?,
                        Command::RecordRetryEvidence { job: j1, evidence },
                    ))
                    .ok()?,
            );
        }
        let mut log = EventLog::<Fact>::new();
        for event in state.view().event_log().accepted() {
            drop(
                log.admit(Proposal::new(event.id(), event.payload().clone()), |_, _| {
                    Ok::<(), ()>(())
                })
                .ok()?,
            );
        }
        let mut prev = log.accepted().last()?.id();
        for _ in live_count..count {
            let id = next_id()?;
            drop(
                log.admit(
                    Proposal::new(
                        id,
                        Fact::RetryEvidenceRecorded {
                            job: j1,
                            evidence,
                            causes: vec![doubt_id, prev],
                        },
                    ),
                    |_, _| Ok::<(), ()>(()),
                )
                .ok()?,
            );
            prev = id;
        }
        ExecutionState::replay(log.accepted()).ok()
    }

    #[test]
    fn projection_clamps_replayed_retry_evidence_counts_across_below_at_and_above_limit() {
        use std::collections::BTreeMap;

        use symbiote_kernel::{MAX_RETRY_EVIDENCE_PER_JOB, RetryEvidenceCount};

        use super::super::verify_view_projection_against_facts;

        let checked = (|| -> Option<()> {
            let j1 = JobId::const_new::<1>();
            for count in [
                1usize,
                MAX_RETRY_EVIDENCE_PER_JOB - 1,
                MAX_RETRY_EVIDENCE_PER_JOB,
                MAX_RETRY_EVIDENCE_PER_JOB + 1,
                MAX_RETRY_EVIDENCE_PER_JOB + 3,
            ] {
                let replayed = build_replayed_retry_evidence_state(count)?;
                let view = replayed.view();
                let expected_clamped = RetryEvidenceCount::try_new(
                    u8::try_from(count.min(MAX_RETRY_EVIDENCE_PER_JOB)).ok()?,
                )
                .ok()?;
                assert_eq!(view.current_retry_evidence(j1).len(), count);
                assert_eq!(view.retry_evidence_count(j1), Some(expected_clamped));
                assert_eq!(check_step_invariants(&view, Capacity::const_new::<2>()), Ok(()));

                let fp = StateFingerprint::from_view(&view);
                let late_counts: BTreeMap<JobId, usize> = fp
                    .jobs
                    .keys()
                    .filter_map(|&job| {
                        view.late_notification_count(job).map(|c| (job, c.as_usize()))
                    })
                    .collect();
                let mut wrong_retry = BTreeMap::new();
                let wrong_val = if expected_clamped == RetryEvidenceCount::MAX {
                    MAX_RETRY_EVIDENCE_PER_JOB - 1
                } else {
                    MAX_RETRY_EVIDENCE_PER_JOB
                };
                let _ = wrong_retry.insert(j1, wrong_val);
                assert_eq!(
                    verify_view_projection_against_facts(
                        view.event_log().accepted(),
                        &fp,
                        &late_counts,
                        &wrong_retry,
                    ),
                    Err(OracleError::StateMismatch { field: "retry_evidence_count" })
                );
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    fn build_at_limit_session_late_state() -> Option<(ExecutionState, JobId, EventId, u64)> {
        use symbiote_kernel::{
            FailureKind, MAX_LATE_NOTIFICATIONS_PER_JOB, MAX_LATE_NOTIFICATIONS_PER_SESSION,
            RetrySafetyEvidence, RetryWitnessId,
        };

        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<3>());
        let mut state = ExecutionState::new();
        let mut seq = 1u64;
        let mut next_id = || -> Option<EventId> {
            let id = EventId::try_new(1, seq).ok()?;
            seq += 1;
            Some(id)
        };
        drop(
            state
                .apply(Proposal::new(
                    next_id()?,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
                        initial_context_id: ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                ))
                .ok()?,
        );
        drop(
            state
                .apply(Proposal::new(
                    next_id()?,
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<1>(),
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                ))
                .ok()?,
        );
        let full_jobs = MAX_LATE_NOTIFICATIONS_PER_SESSION / MAX_LATE_NOTIFICATIONS_PER_JOB;
        let mut retired_jobs = Vec::with_capacity(full_jobs);
        for idx in 1..=full_jobs {
            let superseded = JobId::try_from_u64(u64::try_from(idx).ok()?)?;
            let replacement = JobId::try_from_u64(u64::try_from(idx + 1).ok()?)?;
            drop(state.apply(Proposal::new(next_id()?, submit_cmd(superseded))).ok()?);
            drop(
                state
                    .apply(Proposal::new(next_id()?, Command::MarkInDoubt { job: superseded }))
                    .ok()?,
            );
            let ev_id = next_id()?;
            drop(
                state
                    .apply(Proposal::new(
                        ev_id,
                        Command::RecordRetryEvidence { job: superseded, evidence },
                    ))
                    .ok()?,
            );
            drop(
                state
                    .apply(Proposal::new(
                        next_id()?,
                        Command::RetryJob { superseded, replacement, evidence_event: ev_id },
                    ))
                    .ok()?,
            );
            retired_jobs.push(superseded);
        }
        let extra_job = JobId::try_from_u64(u64::try_from(full_jobs + 1).ok()?)?;
        let extra_fail_id = next_id()?;
        drop(
            state
                .apply(Proposal::new(
                    extra_fail_id,
                    Command::ReportFailure { job: extra_job, reason: FailureKind::CapabilityError },
                ))
                .ok()?,
        );
        for job in retired_jobs {
            for n in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                drop(
                    state
                        .apply(Proposal::new(
                            next_id()?,
                            Command::RecordLateNotification {
                                job,
                                detail: format!("late-{job}-{n}"),
                            },
                        ))
                        .ok()?,
                );
            }
        }
        Some((state, extra_job, extra_fail_id, seq))
    }

    #[test]
    fn projection_clamps_replayed_session_late_notification_counts_and_rejects_defects() {
        use std::collections::BTreeMap;

        use symbiote_event_log::EventLog;
        use symbiote_kernel::Fact;

        use super::super::verify_view_projection_against_facts;

        let checked = (|| -> Option<()> {
            let (state, extra_job, extra_fail_id, mut seq) = build_at_limit_session_late_state()?;
            assert_eq!(
                state.view().session_late_notification_count(),
                SessionLateNotificationCount::MAX
            );
            assert_eq!(check_step_invariants(&state.view(), Capacity::const_new::<2>()), Ok(()));

            let mut log = EventLog::<Fact>::new();
            for event in state.view().event_log().accepted() {
                drop(
                    log.admit(Proposal::new(event.id(), event.payload().clone()), |_, _| {
                        Ok::<(), ()>(())
                    })
                    .ok()?,
                );
            }
            for extra in 0..2 {
                let id = EventId::try_new(1, seq).ok()?;
                seq += 1;
                drop(
                    log.admit(
                        Proposal::new(
                            id,
                            Fact::LateNotificationRecorded {
                                job: extra_job,
                                detail: format!("overflow-{extra}"),
                                causes: vec![extra_fail_id],
                            },
                        ),
                        |_, _| Ok::<(), ()>(()),
                    )
                    .ok()?,
                );
            }
            let replayed = ExecutionState::replay(log.accepted()).ok()?;
            let view = replayed.view();
            assert_eq!(view.session_late_notification_count(), SessionLateNotificationCount::MAX);
            assert_eq!(check_step_invariants(&view, Capacity::const_new::<2>()), Ok(()));

            let fp = StateFingerprint::from_view(&view);
            let late_counts: BTreeMap<JobId, usize> = fp
                .jobs
                .keys()
                .filter_map(|&job| view.late_notification_count(job).map(|c| (job, c.as_usize())))
                .collect();
            let retry_counts: BTreeMap<JobId, usize> = fp
                .jobs
                .keys()
                .filter_map(|&job| view.retry_evidence_count(job).map(|c| (job, c.as_usize())))
                .collect();
            let mut bad_fp = fp.clone();
            bad_fp.session_late_notification_count =
                SessionLateNotificationCount::const_new::<511>();
            assert_eq!(
                verify_view_projection_against_facts(
                    view.event_log().accepted(),
                    &bad_fp,
                    &late_counts,
                    &retry_counts,
                ),
                Err(OracleError::StateMismatch { field: "session_late_notification_count" })
            );
            let mut bad_session_rec = fp;
            if let Some(rec) = bad_session_rec.sessions.get_mut(&SessionId::const_new::<1>()) {
                rec.late_notification_count = SessionLateNotificationCount::const_new::<511>();
            }
            assert_eq!(
                verify_view_projection_against_facts(
                    view.event_log().accepted(),
                    &bad_session_rec,
                    &late_counts,
                    &retry_counts,
                ),
                Err(OracleError::StateMismatch { field: "sessions" })
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn tracks_current_retry_evidence_separately_from_historical_evidence_across_doubts() {
        let checked = (|| -> Option<()> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let mut state = ExecutionState::new();
            let ev = |n| EventId::try_new(1, n).ok();
            let j1 = JobId::const_new::<1>();
            let e_first = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
            let e_second = RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<2>());

            drop(
                state
                    .apply(Proposal::new(
                        ev(1)?,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    ))
                    .ok()?,
            );
            drop(
                state
                    .apply(Proposal::new(
                        ev(2)?,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j1,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ))
                    .ok()?,
            );
            drop(
                state
                    .apply(Proposal::new(
                        ev(3)?,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ))
                    .ok()?,
            );
            drop(state.apply(Proposal::new(ev(4)?, Command::MarkInDoubt { job: j1 })).ok()?);
            let ev1 = state
                .apply(Proposal::new(
                    ev(5)?,
                    Command::RecordRetryEvidence { job: j1, evidence: e_first },
                ))
                .ok()?
                .id();
            drop(state.apply(Proposal::new(ev(6)?, Command::ReconcileRunning { job: j1 })).ok()?);
            drop(state.apply(Proposal::new(ev(7)?, Command::MarkInDoubt { job: j1 })).ok()?);
            let ev2 = state
                .apply(Proposal::new(
                    ev(8)?,
                    Command::RecordRetryEvidence { job: j1, evidence: e_second },
                ))
                .ok()?
                .id();

            let view = state.view();
            assert_eq!(check_step_invariants(&view, Capacity::const_new::<1>()), Ok(()));
            let fp = StateFingerprint::from_view(&view);
            assert_eq!(fp.retry_evidence_events.get(&j1)?.len(), 2);
            assert_eq!(fp.retry_evidence_events.get(&j1)?.get(&ev1), Some(&e_first));
            assert_eq!(fp.current_retry_evidence.get(&j1)?.len(), 1);
            assert_eq!(fp.current_retry_evidence.get(&j1)?.get(&ev2), Some(&e_second));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod invariant_oracle {
    use super::*;

    mod verify_replay_confluence_with_contexts {
        use symbiote_context::ContextStore;
        use symbiote_kernel::KernelError;

        use crate::{InvariantOracle, OracleError, SimSeed};

        use super::*;

        #[test]
        fn forwards_seed_and_trials_and_enforces_context_and_overlap_checks() {
            let checked = build_fork_join_state().map(|st| {
                let mut valid_contexts = ContextStore::<String>::new();
                let _ = valid_contexts.intern(symbiote_context::Context::empty());
                let snapshot = EventLogSnapshot {
                    accepted: st.view().event_log().accepted().to_vec(),
                    rejected: Vec::new(),
                };
                let report = InvariantOracle::verify_replay_confluence_with_contexts(
                    &snapshot,
                    &valid_contexts,
                    42,
                    16,
                );
                let verified = report.map(|rep| {
                    assert_eq!(rep.seed, SimSeed(42));
                    assert_eq!(rep.trials_passed, 16);
                    assert_eq!(rep.accepted_events, snapshot.accepted.len());
                    assert!(rep.distinct_linearizations >= 2);
                    assert!(rep.fingerprint.is_root_exited);
                });
                assert_eq!(verified, Ok(()));

                let empty_contexts = ContextStore::<String>::new();
                assert!(matches!(
                    InvariantOracle::verify_replay_confluence_with_contexts(
                        &snapshot,
                        &empty_contexts,
                        42,
                        4,
                    ),
                    Err(OracleError::ReplayFailed(KernelError::MissingContext(_)))
                ));

                let overlap = EventLogSnapshot {
                    accepted: snapshot.accepted.clone(),
                    rejected: vec![snapshot.accepted[0].id()],
                };
                assert_eq!(
                    InvariantOracle::verify_replay_confluence_with_contexts(
                        &overlap,
                        &valid_contexts,
                        42,
                        4,
                    ),
                    Err(OracleError::AcceptedRejectedOverlap(snapshot.accepted[0].id()))
                );
            });
            assert_eq!(checked, Some(()));
        }
    }
}

mod verify_replay_confluence_with_contexts {
    use crate::{SimSeed, verify_replay_confluence_with_contexts};

    use super::*;

    #[test]
    fn proves_context_verified_confluence_and_rejects_missing_or_overlapping_snapshots() {
        let checked = build_fork_join_state().map(|st| {
            let mut valid_contexts = ContextStore::<String>::new();
            let _ = valid_contexts.intern(symbiote_context::Context::empty());
            let snapshot = EventLogSnapshot {
                accepted: st.view().event_log().accepted().to_vec(),
                rejected: Vec::new(),
            };
            let report = verify_replay_confluence_with_contexts(&snapshot, &valid_contexts, 73, 16);
            let verified = report.map(|rep| {
                assert_eq!(rep.seed, SimSeed(73));
                assert_eq!(rep.trials_passed, 16);
                assert_eq!(rep.accepted_events, snapshot.accepted.len());
                assert!(rep.distinct_linearizations >= 2);
                assert!(rep.fingerprint.is_root_exited);
            });
            assert_eq!(verified, Ok(()));

            let empty_contexts = ContextStore::<String>::new();
            assert!(matches!(
                verify_replay_confluence_with_contexts(&snapshot, &empty_contexts, 73, 4),
                Err(OracleError::ReplayFailed(KernelError::MissingContext(_)))
            ));

            let overlap = EventLogSnapshot {
                accepted: snapshot.accepted.clone(),
                rejected: vec![snapshot.accepted[0].id()],
            };
            assert_eq!(
                verify_replay_confluence_with_contexts(&overlap, &valid_contexts, 73, 4),
                Err(OracleError::AcceptedRejectedOverlap(snapshot.accepted[0].id()))
            );
        });
        assert_eq!(checked, Some(()));
    }
}

mod verify_replay_confluence {
    use super::*;

    #[test]
    fn proves_confluence_across_random_linearizations_with_concurrent_branches() {
        let checked = build_fork_join_state().map(|st| {
            let snapshot = EventLogSnapshot {
                accepted: st.view().event_log().accepted().to_vec(),
                rejected: Vec::new(),
            };
            let report = InvariantOracle::verify_replay_confluence(&snapshot, 42, 16);
            let verified = report.map(|rep| {
                assert_eq!(rep.trials_passed, 16);
                assert_eq!(rep.accepted_events, snapshot.accepted.len());
                assert!(rep.distinct_linearizations >= 2);
                assert!(rep.fingerprint.is_root_exited);
                assert_eq!(rep.fingerprint.admission_count, 0);
            });
            assert_eq!(verified, Ok(()));

            // Reject overlapping accepted/rejected snapshot.
            let overlap = EventLogSnapshot {
                accepted: snapshot.accepted.clone(),
                rejected: vec![snapshot.accepted[0].id()],
            };
            assert_eq!(
                verify_replay_confluence(&overlap, 42, 4),
                Err(OracleError::AcceptedRejectedOverlap(snapshot.accepted[0].id()))
            );

            // Reject invalid baseline snapshot (missing SessionStarted).
            let broken = EventLogSnapshot {
                accepted: snapshot.accepted[1..].to_vec(),
                rejected: Vec::new(),
            };
            assert!(matches!(
                verify_replay_confluence(&broken, 42, 4),
                Err(OracleError::ReplayFailed(_))
            ));
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn preserves_retry_evidence_reconcile_and_multi_splice_precedence() {
        let checked = build_retry_splice_state().map(|st| {
            let snapshot = EventLogSnapshot {
                accepted: st.view().event_log().accepted().to_vec(),
                rejected: Vec::new(),
            };
            verify_replay_confluence(&snapshot, 77, 12)
        });
        assert!(matches!(checked, Some(Ok(ref rep)) if rep.trials_passed == 12));
    }

    fn build_fork_with_side_terminal(
        side_composite: Option<symbiote_petri::WorkflowNet<CapabilityId, GuardTag>>,
    ) -> Option<symbiote_petri::WorkflowNet<CapabilityId, GuardTag>> {
        use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, WorkflowNet};

        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let p5 = PlaceId::const_new::<5>();
        let t1 = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p3],
            CapabilityId::const_new::<1>(),
        )
        .ok()?;
        let t2 = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p2, None)],
            vec![p4],
            CapabilityId::const_new::<2>(),
        )
        .ok()?;
        let t3 = match side_composite {
            Some(child) => Transition::try_composite(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p5],
                child,
            )
            .ok()?,
            None => Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p5],
                CapabilityId::const_new::<3>(),
            )
            .ok()?,
        };
        let net = PetriNet::try_new(vec![p1, p2, p3, p4, p5], vec![t1, t2, t3]).ok()?;
        WorkflowNet::try_new(net, p1, p4, vec![p5]).ok()
    }

    /// Regression test for sibling bug 1a: `CompositeExited(child_scope)`
    /// is causally concurrent with same-scope `JobCreated(child_scope)` and
    /// replays confluently across all causal linearizations.
    #[test]
    fn child_scope_exit_replays_confluently_across_concurrent_job_created() {
        let parent_wf = build_fork_with_side_terminal(None).and_then(|c| composite_step(c).ok());
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let c_scope = ScopeInstanceId::const_new::<2>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let checked = parent_wf
            .and_then(|wf| {
                apply_seq(vec![
                    (
                        1,
                        1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx,
                            entry_outcome: tag,
                            run_salt: None,
                        },
                    ),
                    (
                        1,
                        2,
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope: c_scope,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                            entry_context_id: ctx,
                        },
                    ),
                    (1, 3, create_cmd(c_scope, j1, TransitionId::const_new::<1>(), vec![0])),
                    (
                        1,
                        4,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 1, Command::MarkRunning { job: j1 }),
                    (2, 2, succeed_cmd(j1, ctx, tag, None)),
                    (1, 5, create_cmd(c_scope, j2, TransitionId::const_new::<2>(), vec![0])),
                    (
                        1,
                        6,
                        Command::SubmitJob {
                            job: j2,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 3, Command::MarkRunning { job: j2 }),
                    (2, 4, succeed_cmd(j2, ctx, tag, None)),
                    (1, 7, create_cmd(c_scope, j3, TransitionId::const_new::<3>(), vec![0])),
                    (1, 8, Command::ExitComposite { child_scope: c_scope, exit_token_index: 0 }),
                ])
            })
            .map(|st| {
                let snapshot = EventLogSnapshot {
                    accepted: st.view().event_log().accepted().to_vec(),
                    rejected: Vec::new(),
                };
                verify_replay_confluence(&snapshot, 1, 16)
            });
        assert!(matches!(checked, Some(Ok(ref rep)) if rep.trials_passed == 16));
    }

    /// Regression test for sibling bug 1b: `CompositeExited(child_scope)`
    /// is causally concurrent with same-scope `CompositeEntered(child_scope)`
    /// and replays confluently across all causal linearizations.
    #[test]
    fn child_scope_exit_replays_confluently_across_concurrent_composite_entered() {
        let parent_wf = sequence(vec![CapabilityId::const_new::<9>()])
            .ok()
            .and_then(|gc| build_fork_with_side_terminal(Some(gc)))
            .and_then(|c| composite_step(c).ok());
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let c_scope = ScopeInstanceId::const_new::<2>();
        let gc_scope = ScopeInstanceId::const_new::<3>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let checked = parent_wf
            .and_then(|wf| {
                apply_seq(vec![
                    (
                        1,
                        1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx,
                            entry_outcome: tag,
                            run_salt: None,
                        },
                    ),
                    (
                        1,
                        2,
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope: c_scope,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                            entry_context_id: ctx,
                        },
                    ),
                    (1, 3, create_cmd(c_scope, j1, TransitionId::const_new::<1>(), vec![0])),
                    (
                        1,
                        4,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 1, Command::MarkRunning { job: j1 }),
                    (2, 2, succeed_cmd(j1, ctx, tag, None)),
                    (1, 5, create_cmd(c_scope, j2, TransitionId::const_new::<2>(), vec![0])),
                    (
                        1,
                        6,
                        Command::SubmitJob {
                            job: j2,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 3, Command::MarkRunning { job: j2 }),
                    (2, 4, succeed_cmd(j2, ctx, tag, None)),
                    (
                        1,
                        7,
                        Command::EnterComposite {
                            parent_scope: c_scope,
                            child_scope: gc_scope,
                            transition: TransitionId::const_new::<3>(),
                            selected_indices: vec![0],
                            entry_context_id: ctx,
                        },
                    ),
                    (1, 8, Command::ExitComposite { child_scope: c_scope, exit_token_index: 0 }),
                ])
            })
            .map(|st| {
                let snapshot = EventLogSnapshot {
                    accepted: st.view().event_log().accepted().to_vec(),
                    rejected: Vec::new(),
                };
                verify_replay_confluence(&snapshot, 1, 16)
            });
        assert!(matches!(checked, Some(Ok(ref rep)) if rep.trials_passed == 16));
    }

    /// Regression test for sibling bug 1c: `CompositeExited(child_scope)`
    /// is causally concurrent with same-scope `SpliceAdmitted(child_scope)` and
    /// replays confluently across all causal linearizations.
    #[test]
    fn child_scope_exit_replays_confluently_across_concurrent_splice_admitted() {
        let parent_wf = build_fork_with_side_terminal(None).and_then(|c| composite_step(c).ok());
        let exp_wf = sequence(vec![CapabilityId::const_new::<9>()]).ok();
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let c_scope = ScopeInstanceId::const_new::<2>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let succ_j3 = EventId::try_new(2, 4).ok();
        let checked = parent_wf
            .zip(exp_wf)
            .zip(succ_j3)
            .and_then(|((wf, exp), succ_j3)| {
                apply_seq(vec![
                    (
                        1,
                        1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx,
                            entry_outcome: tag,
                            run_salt: None,
                        },
                    ),
                    (
                        1,
                        2,
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope: c_scope,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                            entry_context_id: ctx,
                        },
                    ),
                    (1, 3, create_cmd(c_scope, j1, TransitionId::const_new::<1>(), vec![0])),
                    (
                        1,
                        4,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 1, Command::MarkRunning { job: j1 }),
                    (2, 2, succeed_cmd(j1, ctx, tag, None)),
                    (1, 5, create_cmd(c_scope, j2, TransitionId::const_new::<2>(), vec![0])),
                    (1, 6, create_cmd(c_scope, j3, TransitionId::const_new::<3>(), vec![0])),
                    (
                        1,
                        7,
                        Command::SubmitJob {
                            job: j3,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 3, Command::MarkRunning { job: j3 }),
                    (2, 4, succeed_cmd(j3, ctx, tag, Some(exp))),
                    (1, 8, splice_cmd(c_scope, succ_j3, RevisionId::const_new::<2>())),
                    (
                        1,
                        9,
                        Command::SubmitJob {
                            job: j2,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 5, Command::MarkRunning { job: j2 }),
                    (2, 6, succeed_cmd(j2, ctx, tag, None)),
                    (1, 10, Command::ExitComposite { child_scope: c_scope, exit_token_index: 0 }),
                ])
            })
            .map(|st| {
                let snapshot = EventLogSnapshot {
                    accepted: st.view().event_log().accepted().to_vec(),
                    rejected: Vec::new(),
                };
                verify_replay_confluence(&snapshot, 1, 16)
            });
        assert!(matches!(checked, Some(Ok(ref rep)) if rep.trials_passed == 16));
    }

    /// Regression test for sibling bug 2 (`JobCreated`): same-scope
    /// `SpliceAdmitted` cites every pre-splice `JobCreated` structural reader
    /// at the superseded revision, so pure `Fact::causes()` forbids stale
    /// post-splice ordering while preserving concurrency among same-revision
    /// readers.
    #[test]
    fn pre_splice_job_created_replays_confluently_under_pure_fact_causes() {
        use symbiote_event_log::CausalRecord;

        let wf = build_fork_with_side_terminal(None);
        let exp_wf = sequence(vec![CapabilityId::const_new::<9>()]).ok();
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let succ_j2 = EventId::try_new(2, 4).ok();
        let checked = wf
            .zip(exp_wf)
            .zip(succ_j2)
            .and_then(|((wf, exp), succ_j2)| {
                apply_seq(vec![
                    (
                        1,
                        1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx,
                            entry_outcome: tag,
                            run_salt: None,
                        },
                    ),
                    (1, 2, create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0])),
                    (1, 3, submit_cmd(j1)),
                    (2, 1, Command::MarkRunning { job: j1 }),
                    (2, 2, succeed_cmd(j1, ctx, tag, None)),
                    (3, 1, create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0])),
                    (1, 4, submit_cmd(j2)),
                    (2, 3, Command::MarkRunning { job: j2 }),
                    (2, 4, succeed_cmd(j2, ctx, tag, Some(exp))),
                    (4, 1, create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0])),
                    (1, 5, splice_cmd(ROOT_SCOPE_ID, succ_j2, RevisionId::const_new::<2>())),
                ])
            })
            .map(|st| {
                let accepted = st.view().event_log().accepted().to_vec();
                let len = accepted.len();
                let j2_created_id = accepted[5].id();
                let j3_created_id = accepted[len - 2].id();
                let splice_causes = accepted[len - 1].payload().causes();
                assert!(splice_causes.contains(&j2_created_id));
                assert!(splice_causes.contains(&j3_created_id));

                // Swapping pre-splice JobCreated across same-scope SpliceAdmitted
                // is causally forbidden under pure Fact::causes().
                let mut invalid = accepted.clone();
                invalid.swap(len - 2, len - 1);
                let invalid_ids: Vec<EventId> =
                    invalid.iter().map(symbiote_event_log::Accepted::id).collect();
                assert!(!st.event_log().is_valid_causal_order(&invalid_ids));

                // Moving concurrent pre-splice JobCreated(j3) ahead of JobCreated(j2)
                // remains a valid causal order and replays identically.
                let mut concurrent = accepted.clone();
                let j3_ev = concurrent.remove(len - 2);
                concurrent.insert(5, j3_ev);
                let concurrent_ids: Vec<EventId> =
                    concurrent.iter().map(symbiote_event_log::Accepted::id).collect();
                assert!(st.event_log().is_valid_causal_order(&concurrent_ids));
                let replayed = ExecutionState::replay(&concurrent);
                assert!(replayed.is_ok());
                if let Ok(replayed_st) = replayed {
                    assert_eq!(
                        StateFingerprint::from_view(&replayed_st.view()),
                        StateFingerprint::from_view(&st.view())
                    );
                }

                let snapshot = EventLogSnapshot { accepted, rejected: Vec::new() };
                verify_replay_confluence(&snapshot, 19, 24)
            });
        assert!(
            matches!(
                checked,
                Some(Ok(ref rep))
                    if rep.trials_passed == 24 && rep.distinct_linearizations >= 2
            ),
            "got {checked:?}"
        );
    }

    /// Regression test for sibling bug 2 (`CompositeEntered`): same-scope
    /// `SpliceAdmitted` cites every pre-splice `CompositeEntered` structural
    /// reader at the superseded revision, so pure `Fact::causes()` forbids
    /// stale post-splice ordering while preserving concurrency among
    /// same-revision readers.
    #[test]
    fn pre_splice_composite_entered_replays_confluently_under_pure_fact_causes() {
        use symbiote_event_log::CausalRecord;

        let wf = sequence(vec![CapabilityId::const_new::<8>()])
            .ok()
            .and_then(|child| build_fork_with_side_terminal(Some(child)));
        let exp_wf = sequence(vec![CapabilityId::const_new::<9>()]).ok();
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let c_scope = ScopeInstanceId::const_new::<2>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let succ_j2 = EventId::try_new(2, 4).ok();
        let checked = wf
            .zip(exp_wf)
            .zip(succ_j2)
            .and_then(|((wf, exp), succ_j2)| {
                apply_seq(vec![
                    (
                        1,
                        1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx,
                            entry_outcome: tag,
                            run_salt: None,
                        },
                    ),
                    (1, 2, create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0])),
                    (1, 3, submit_cmd(j1)),
                    (2, 1, Command::MarkRunning { job: j1 }),
                    (2, 2, succeed_cmd(j1, ctx, tag, None)),
                    (3, 1, create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0])),
                    (1, 4, submit_cmd(j2)),
                    (2, 3, Command::MarkRunning { job: j2 }),
                    (2, 4, succeed_cmd(j2, ctx, tag, Some(exp))),
                    (
                        4,
                        1,
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope: c_scope,
                            transition: TransitionId::const_new::<3>(),
                            selected_indices: vec![0],
                            entry_context_id: ctx,
                        },
                    ),
                    (1, 5, splice_cmd(ROOT_SCOPE_ID, succ_j2, RevisionId::const_new::<2>())),
                ])
            })
            .map(|st| {
                let accepted = st.view().event_log().accepted().to_vec();
                let len = accepted.len();
                let j2_created_id = accepted[5].id();
                let enter_id = accepted[len - 2].id();
                let splice_causes = accepted[len - 1].payload().causes();
                assert!(splice_causes.contains(&j2_created_id));
                assert!(splice_causes.contains(&enter_id));

                // Swapping pre-splice CompositeEntered across same-scope SpliceAdmitted
                // is causally forbidden under pure Fact::causes().
                let mut invalid = accepted.clone();
                invalid.swap(len - 2, len - 1);
                let invalid_ids: Vec<EventId> =
                    invalid.iter().map(symbiote_event_log::Accepted::id).collect();
                assert!(!st.event_log().is_valid_causal_order(&invalid_ids));

                // Moving concurrent pre-splice CompositeEntered ahead of JobCreated(j2)
                // remains a valid causal order and replays identically.
                let mut concurrent = accepted.clone();
                let enter_ev = concurrent.remove(len - 2);
                concurrent.insert(5, enter_ev);
                let concurrent_ids: Vec<EventId> =
                    concurrent.iter().map(symbiote_event_log::Accepted::id).collect();
                assert!(st.event_log().is_valid_causal_order(&concurrent_ids));
                let replayed = ExecutionState::replay(&concurrent);
                assert!(replayed.is_ok());
                if let Ok(replayed_st) = replayed {
                    assert_eq!(
                        StateFingerprint::from_view(&replayed_st.view()),
                        StateFingerprint::from_view(&st.view())
                    );
                }

                let snapshot = EventLogSnapshot { accepted, rejected: Vec::new() };
                verify_replay_confluence(&snapshot, 29, 24)
            });
        assert!(
            matches!(
                checked,
                Some(Ok(ref rep))
                    if rep.trials_passed == 24 && rep.distinct_linearizations >= 2
            ),
            "got {checked:?}"
        );
    }

    /// Regression test for sibling bug 3: concurrent `LateNotificationRecorded`
    /// facts on the same terminal `Job` replay cleanly under `Fact::causes()`
    /// and converge to identical canonical `EventId` order in
    /// `ExecutionView::late_notifications`.
    #[test]
    fn concurrent_late_notifications_converge_to_identical_view() {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let checked = wf
            .and_then(|wf| {
                apply_seq(vec![
                    (
                        1,
                        1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx,
                            entry_outcome: tag,
                            run_salt: None,
                        },
                    ),
                    (1, 2, create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0])),
                    (
                        1,
                        3,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 1, Command::ReportFailure { job: j1, reason: FailureKind::TimedOut }),
                    (
                        2,
                        2,
                        Command::RecordLateNotification { job: j1, detail: "late-1".to_owned() },
                    ),
                    (
                        3,
                        1,
                        Command::RecordLateNotification { job: j1, detail: "late-2".to_owned() },
                    ),
                ])
            })
            .map(|st| {
                let orig = st.view().event_log().accepted().to_vec();
                let mut swapped = orig.clone();
                let len = swapped.len();
                let l1 = orig[len - 2].id();
                let l2 = orig[len - 1].id();
                swapped.swap(len - 2, len - 1);
                let ids: Vec<EventId> =
                    swapped.iter().map(symbiote_event_log::Accepted::id).collect();
                assert!(st.event_log().is_valid_causal_order(&ids));
                let r1 = ExecutionState::replay(&orig);
                let r2 = ExecutionState::replay(&swapped);
                assert_eq!(
                    r1.as_ref().map(|s| s.view().late_notifications(j1).to_vec()),
                    Ok(vec![l1, l2])
                );
                assert_eq!(
                    r2.as_ref().map(|s| s.view().late_notifications(j1).to_vec()),
                    Ok(vec![l1, l2])
                );
                let snapshot = EventLogSnapshot { accepted: orig, rejected: Vec::new() };
                let report = verify_replay_confluence(&snapshot, 31, 16);
                (report, l1, l2)
            });
        assert!(matches!(
            checked,
            Some((Ok(ref rep), l1, l2))
                if rep.trials_passed == 16
                    && rep.distinct_linearizations >= 2
                    && rep.fingerprint.late_notifications.get(&j1) == Some(&vec![l1, l2])
        ));
    }

    #[test]
    fn splice_rejected_after_concurrent_overflow_replays_confluently() {
        let wf = fan_out_join(
            CapabilityId::const_new::<1>(),
            vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
            CapabilityId::const_new::<4>(),
        )
        .ok();
        let half_plus = (symbiote_petri::MAX_PLACES / 2) + 2;
        let exp_a = sequence(vec![CapabilityId::const_new::<10>(); half_plus]).ok();
        let exp_b = sequence(vec![CapabilityId::const_new::<11>(); half_plus]).ok();
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let succ_j2 = EventId::try_new(2, 4).ok();
        let succ_j3 = EventId::try_new(2, 6).ok();

        let checked = wf
            .zip(exp_a.zip(exp_b))
            .zip(succ_j2.zip(succ_j3))
            .and_then(|((wf, (exp_a, exp_b)), (succ_j2, succ_j3))| {
                apply_seq(vec![
                    (
                        1,
                        1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx,
                            entry_outcome: tag,
                            run_salt: None,
                        },
                    ),
                    (1, 2, create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0])),
                    (
                        1,
                        3,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 1, Command::MarkRunning { job: j1 }),
                    (2, 2, succeed_cmd(j1, ctx, tag, None)),
                    (1, 4, create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0])),
                    (1, 5, create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0])),
                    (
                        1,
                        6,
                        Command::SubmitJob {
                            job: j2,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (
                        1,
                        7,
                        Command::SubmitJob {
                            job: j3,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 3, Command::MarkRunning { job: j2 }),
                    (2, 4, succeed_cmd(j2, ctx, tag, Some(exp_a))),
                    (2, 5, Command::MarkRunning { job: j3 }),
                    (2, 6, succeed_cmd(j3, ctx, tag, Some(exp_b))),
                    (1, 8, splice_cmd(ROOT_SCOPE_ID, succ_j2, RevisionId::const_new::<2>())),
                    (1, 9, reject_splice_cmd(ROOT_SCOPE_ID, succ_j3)),
                ])
            })
            .map(|st| {
                let snapshot = EventLogSnapshot {
                    accepted: st.view().event_log().accepted().to_vec(),
                    rejected: Vec::new(),
                };
                verify_replay_confluence(&snapshot, 17, 16)
            });
        assert!(matches!(checked, Some(Ok(ref rep)) if rep.trials_passed == 16));
    }

    #[test]
    fn splice_rejected_before_same_scope_splice_and_concurrent_rejections_replay_confluently() {
        // Three parallel branches:
        // - branch 1 (t2) proposes an oversized expansion rejected at rev 1
        // - branch 2 (t3) proposes an oversized expansion rejected at rev 1 (concurrent with branch 1!)
        // - branch 3 (t4) proposes a small expansion admitted at rev 2 (must cite both rejections!)
        let wf = fan_out_join(
            CapabilityId::const_new::<1>(),
            vec![
                CapabilityId::const_new::<2>(),
                CapabilityId::const_new::<3>(),
                CapabilityId::const_new::<4>(),
            ],
            CapabilityId::const_new::<5>(),
        )
        .ok();
        let oversized_1 =
            sequence(vec![CapabilityId::const_new::<10>(); symbiote_petri::MAX_PLACES - 1]).ok();
        let oversized_2 =
            sequence(vec![CapabilityId::const_new::<11>(); symbiote_petri::MAX_PLACES - 1]).ok();
        let small = sequence(vec![CapabilityId::const_new::<12>()]).ok();
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let j4 = JobId::const_new::<4>();
        let succ_j2 = EventId::try_new(2, 4).ok();
        let succ_j3 = EventId::try_new(2, 6).ok();
        let succ_j4 = EventId::try_new(2, 8).ok();

        let checked = wf
            .zip(oversized_1.zip(oversized_2).zip(small))
            .zip(succ_j2.zip(succ_j3).zip(succ_j4))
            .and_then(|((wf, ((ov1, ov2), small)), ((s2, s3), s4))| {
                apply_seq(vec![
                    (
                        1,
                        1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx,
                            entry_outcome: tag,
                            run_salt: None,
                        },
                    ),
                    (1, 2, create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0])),
                    (1, 3, submit_cmd(j1)),
                    (2, 1, Command::MarkRunning { job: j1 }),
                    (2, 2, succeed_cmd(j1, ctx, tag, None)),
                    (1, 4, create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0])),
                    (1, 5, create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0])),
                    (1, 6, create_cmd(ROOT_SCOPE_ID, j4, TransitionId::const_new::<4>(), vec![0])),
                    (1, 7, submit_cmd(j2)),
                    (1, 8, submit_cmd(j3)),
                    (1, 9, submit_cmd(j4)),
                    (2, 3, Command::MarkRunning { job: j2 }),
                    (2, 4, succeed_cmd(j2, ctx, tag, Some(ov1))),
                    (2, 5, Command::MarkRunning { job: j3 }),
                    (2, 6, succeed_cmd(j3, ctx, tag, Some(ov2))),
                    (2, 7, Command::MarkRunning { job: j4 }),
                    (2, 8, succeed_cmd(j4, ctx, tag, Some(small))),
                    // Two concurrent SpliceRejected from distinct producers at rev 1:
                    (3, 1, reject_splice_cmd(ROOT_SCOPE_ID, s2)),
                    (4, 1, reject_splice_cmd(ROOT_SCOPE_ID, s3)),
                    // Followed by SpliceAdmitted at rev 2 in the same scope:
                    (1, 10, splice_cmd(ROOT_SCOPE_ID, s4, RevisionId::const_new::<2>())),
                ])
            })
            .map(|st| {
                let orig = st.view().event_log().accepted().to_vec();
                // Explicitly swap the two concurrent SpliceRejected events and verify
                // pure Fact::causes() replay produces an identical StateFingerprint.
                let mut swapped = orig.clone();
                let len = swapped.len();
                swapped.swap(len - 3, len - 2);
                let swapped_ids: Vec<EventId> =
                    swapped.iter().map(symbiote_event_log::Accepted::id).collect();
                assert!(st.event_log().is_valid_causal_order(&swapped_ids));
                let replayed_swapped = ExecutionState::replay(&swapped);
                assert!(replayed_swapped.is_ok());
                if let Ok(replayed_st) = replayed_swapped {
                    assert_eq!(
                        StateFingerprint::from_view(&replayed_st.view()),
                        StateFingerprint::from_view(&st.view())
                    );
                }

                let snapshot = EventLogSnapshot { accepted: orig, rejected: Vec::new() };
                verify_replay_confluence(&snapshot, 23, 24)
            });
        assert!(matches!(checked, Some(Ok(ref rep)) if rep.trials_passed == 24));
    }

    fn build_concurrent_exit_workflow()
    -> Option<symbiote_petri::WorkflowNet<CapabilityId, GuardTag>> {
        use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, WorkflowNet};

        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let t1 = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p3],
            CapabilityId::const_new::<1>(),
        )
        .ok()?;
        let t2 = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p2, None)],
            vec![p4],
            CapabilityId::const_new::<2>(),
        )
        .ok()?;
        let t3 = Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p3, None)],
            vec![p4],
            CapabilityId::const_new::<3>(),
        )
        .ok()?;
        let net = PetriNet::try_new(vec![p1, p2, p3, p4], vec![t1, t2, t3]).ok()?;
        WorkflowNet::try_new(net, p1, p4, vec![]).ok()
    }

    fn build_concurrent_shared_guarded_place_workflow()
    -> Option<symbiote_petri::WorkflowNet<CapabilityId, GuardTag>> {
        use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, WorkflowNet};

        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let p5 = PlaceId::const_new::<5>();
        let p6 = PlaceId::const_new::<6>();
        let child = sequence(vec![CapabilityId::const_new::<9>()]).ok()?;
        let t1 = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p3],
            CapabilityId::const_new::<1>(),
        )
        .ok()?;
        let t2 = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p2, None)],
            vec![p4],
            CapabilityId::const_new::<2>(),
        )
        .ok()?;
        let t3 = Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p3, None)],
            vec![p4],
            CapabilityId::const_new::<3>(),
        )
        .ok()?;
        let t4 = Transition::try_atomic(
            TransitionId::const_new::<4>(),
            vec![InputPort::dependency(p4, Some(GuardTag::const_new::<1>()))],
            vec![p5],
            CapabilityId::const_new::<4>(),
        )
        .ok()?;
        let t5 = Transition::try_composite(
            TransitionId::const_new::<5>(),
            vec![InputPort::dependency(p4, Some(GuardTag::const_new::<2>()))],
            vec![p6],
            child,
        )
        .ok()?;
        let net = PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t1, t2, t3, t4, t5]).ok()?;
        WorkflowNet::try_new(net, p1, p5, vec![p6]).ok()
    }

    #[test]
    fn concurrent_same_place_root_exit_writes_converge_canonically() {
        let wf = build_concurrent_exit_workflow();
        let ctx1 = ContextId::const_new::<1>();
        let ctx2 = ContextId::const_new::<2>();
        let tag1 = GuardTag::const_new::<1>();
        let tag2 = GuardTag::const_new::<2>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let checked = wf
            .and_then(|wf| {
                apply_seq(vec![
                    (
                        1,
                        1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx1,
                            entry_outcome: tag1,
                            run_salt: None,
                        },
                    ),
                    (1, 2, create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0])),
                    (
                        1,
                        3,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 1, Command::MarkRunning { job: j1 }),
                    (2, 2, succeed_cmd(j1, ctx1, tag1, None)),
                    (1, 4, create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0])),
                    (1, 5, create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0])),
                    (
                        1,
                        6,
                        Command::SubmitJob {
                            job: j2,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (
                        1,
                        7,
                        Command::SubmitJob {
                            job: j3,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 3, Command::MarkRunning { job: j2 }),
                    (3, 1, Command::MarkRunning { job: j3 }),
                    (2, 4, succeed_cmd(j2, ctx1, tag1, None)),
                    (3, 2, succeed_cmd(j3, ctx2, tag2, None)),
                ])
            })
            .map(|st| {
                let orig = st.view().event_log().accepted().to_vec();
                let mut swapped = orig.clone();
                let len = swapped.len();
                swapped.swap(len - 2, len - 1);
                let swapped_ids: Vec<EventId> =
                    swapped.iter().map(symbiote_event_log::Accepted::id).collect();
                assert!(st.event_log().is_valid_causal_order(&swapped_ids));

                let r1 = ExecutionState::replay(&orig);
                let r2 = ExecutionState::replay(&swapped);
                assert!(r1.is_ok() && r2.is_ok());
                if let (Ok(s1), Ok(s2)) = (r1, r2) {
                    assert_eq!(s1.view().root_exit_tokens().len(), 2);
                    assert_eq!(s1.view().root_exit_tokens(), s2.view().root_exit_tokens());
                    assert_eq!(
                        StateFingerprint::from_view(&s1.view()),
                        StateFingerprint::from_view(&s2.view())
                    );
                }
                let snapshot = EventLogSnapshot { accepted: orig, rejected: Vec::new() };
                verify_replay_confluence(&snapshot, 41, 16)
            });
        assert!(matches!(
            checked,
            Some(Ok(ref rep))
                if rep.trials_passed == 16
                    && rep.distinct_linearizations >= 2
                    && rep.fingerprint.root_exit_tokens.len() == 2
        ));
    }

    #[test]
    fn concurrent_same_place_internal_writes_converge_ready_transitions_and_markings() {
        let wf = build_concurrent_shared_guarded_place_workflow();
        let ctx1 = ContextId::const_new::<1>();
        let ctx2 = ContextId::const_new::<2>();
        let tag1 = GuardTag::const_new::<1>();
        let tag2 = GuardTag::const_new::<2>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let checked = wf
            .and_then(|wf| {
                apply_seq(vec![
                    (
                        1,
                        1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx1,
                            entry_outcome: tag1,
                            run_salt: None,
                        },
                    ),
                    (1, 2, create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0])),
                    (
                        1,
                        3,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 1, Command::MarkRunning { job: j1 }),
                    (2, 2, succeed_cmd(j1, ctx1, tag1, None)),
                    (1, 4, create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0])),
                    (1, 5, create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0])),
                    (
                        1,
                        6,
                        Command::SubmitJob {
                            job: j2,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (
                        1,
                        7,
                        Command::SubmitJob {
                            job: j3,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 3, Command::MarkRunning { job: j2 }),
                    (3, 1, Command::MarkRunning { job: j3 }),
                    (2, 4, succeed_cmd(j2, ctx1, tag1, None)),
                    (3, 2, succeed_cmd(j3, ctx2, tag2, None)),
                ])
            })
            .map(|st| {
                let orig = st.view().event_log().accepted().to_vec();
                let mut swapped = orig.clone();
                let len = swapped.len();
                swapped.swap(len - 2, len - 1);
                let swapped_ids: Vec<EventId> =
                    swapped.iter().map(symbiote_event_log::Accepted::id).collect();
                assert!(st.event_log().is_valid_causal_order(&swapped_ids));

                let r1 = ExecutionState::replay(&orig);
                let r2 = ExecutionState::replay(&swapped);
                assert!(r1.is_ok() && r2.is_ok());
                if let (Ok(s1), Ok(s2)) = (r1, r2) {
                    assert_eq!(s1.view().ready_atomic_transitions().len(), 1);
                    assert_eq!(s1.view().ready_composite_entries().len(), 1);
                    assert_eq!(
                        StateFingerprint::from_view(&s1.view()),
                        StateFingerprint::from_view(&s2.view())
                    );
                }
                let snapshot = EventLogSnapshot { accepted: orig, rejected: Vec::new() };
                verify_replay_confluence(&snapshot, 43, 16)
            });
        assert!(matches!(
            checked,
            Some(Ok(ref rep))
                if rep.trials_passed == 16
                    && rep.distinct_linearizations >= 2
                    && rep.fingerprint.ready_atomic_transitions.len() == 1
                    && rep.fingerprint.ready_composite_entries.len() == 1
        ));
    }

    #[test]
    fn concurrent_same_place_child_composite_exit_writes_converge_canonically() {
        let wf = build_concurrent_exit_workflow().and_then(|c| composite_step(c).ok());
        let ctx1 = ContextId::const_new::<1>();
        let ctx2 = ContextId::const_new::<2>();
        let tag1 = GuardTag::const_new::<1>();
        let tag2 = GuardTag::const_new::<2>();
        let c_scope = ScopeInstanceId::const_new::<2>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let checked = wf
            .and_then(|wf| {
                apply_seq(vec![
                    (
                        1,
                        1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx1,
                            entry_outcome: tag1,
                            run_salt: None,
                        },
                    ),
                    (
                        1,
                        2,
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope: c_scope,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                            entry_context_id: ctx1,
                        },
                    ),
                    (1, 3, create_cmd(c_scope, j1, TransitionId::const_new::<1>(), vec![0])),
                    (
                        1,
                        4,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 1, Command::MarkRunning { job: j1 }),
                    (2, 2, succeed_cmd(j1, ctx1, tag1, None)),
                    (1, 5, create_cmd(c_scope, j2, TransitionId::const_new::<2>(), vec![0])),
                    (1, 6, create_cmd(c_scope, j3, TransitionId::const_new::<3>(), vec![0])),
                    (
                        1,
                        7,
                        Command::SubmitJob {
                            job: j2,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (
                        1,
                        8,
                        Command::SubmitJob {
                            job: j3,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 3, Command::MarkRunning { job: j2 }),
                    (3, 1, Command::MarkRunning { job: j3 }),
                    (2, 4, succeed_cmd(j2, ctx1, tag1, None)),
                    (3, 2, succeed_cmd(j3, ctx2, tag2, None)),
                ])
            })
            .map(|st| {
                let orig = st.view().event_log().accepted().to_vec();
                let mut swapped = orig.clone();
                let len = swapped.len();
                swapped.swap(len - 2, len - 1);
                let swapped_ids: Vec<EventId> =
                    swapped.iter().map(symbiote_event_log::Accepted::id).collect();
                assert!(st.event_log().is_valid_causal_order(&swapped_ids));

                let r1 = ExecutionState::replay(&orig);
                let r2 = ExecutionState::replay(&swapped);
                assert!(r1.is_ok() && r2.is_ok());
                if let (Ok(s1), Ok(s2)) = (r1, r2) {
                    assert_eq!(s1.view().ready_composite_exits(), vec![(c_scope, 0)]);
                    assert_eq!(
                        StateFingerprint::from_view(&s1.view()),
                        StateFingerprint::from_view(&s2.view())
                    );
                }
                let snapshot = EventLogSnapshot { accepted: orig, rejected: Vec::new() };
                verify_replay_confluence(&snapshot, 45, 16)
            });
        assert!(matches!(
            checked,
            Some(Ok(ref rep))
                if rep.trials_passed == 16
                    && rep.distinct_linearizations >= 2
                    && rep.fingerprint.ready_composite_exits == vec![(c_scope, 0)]
        ));
    }

    #[test]
    fn concurrent_same_place_unmatched_guarded_tokens_converge_indices_and_order() {
        let wf = build_concurrent_shared_guarded_place_workflow();
        let ctx1 = ContextId::const_new::<1>();
        let ctx2 = ContextId::const_new::<2>();
        let entry_tag = GuardTag::const_new::<1>();
        let unmatched_a = GuardTag::const_new::<3>();
        let unmatched_b = GuardTag::const_new::<4>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let checked = wf
            .and_then(|wf| {
                apply_seq(vec![
                    (
                        1,
                        1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx1,
                            entry_outcome: entry_tag,
                            run_salt: None,
                        },
                    ),
                    (1, 2, create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0])),
                    (
                        1,
                        3,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 1, Command::MarkRunning { job: j1 }),
                    (2, 2, succeed_cmd(j1, ctx1, entry_tag, None)),
                    (1, 4, create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0])),
                    (1, 5, create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0])),
                    (
                        1,
                        6,
                        Command::SubmitJob {
                            job: j2,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (
                        1,
                        7,
                        Command::SubmitJob {
                            job: j3,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 3, Command::MarkRunning { job: j2 }),
                    (3, 1, Command::MarkRunning { job: j3 }),
                    (2, 4, succeed_cmd(j2, ctx1, unmatched_a, None)),
                    (3, 2, succeed_cmd(j3, ctx2, unmatched_b, None)),
                ])
            })
            .map(|st| {
                let orig = st.view().event_log().accepted().to_vec();
                let mut swapped = orig.clone();
                let len = swapped.len();
                swapped.swap(len - 2, len - 1);
                let swapped_ids: Vec<EventId> =
                    swapped.iter().map(symbiote_event_log::Accepted::id).collect();
                assert!(st.event_log().is_valid_causal_order(&swapped_ids));

                let r1 = ExecutionState::replay(&orig);
                let r2 = ExecutionState::replay(&swapped);
                assert!(r1.is_ok() && r2.is_ok());
                if let (Ok(s1), Ok(s2)) = (r1, r2) {
                    assert_eq!(s1.view().unmatched_guarded_tokens().len(), 2);
                    assert_eq!(
                        StateFingerprint::from_view(&s1.view()),
                        StateFingerprint::from_view(&s2.view())
                    );
                }
                let snapshot = EventLogSnapshot { accepted: orig, rejected: Vec::new() };
                verify_replay_confluence(&snapshot, 47, 16)
            });
        assert!(matches!(
            checked,
            Some(Ok(ref rep))
                if rep.trials_passed == 16
                    && rep.distinct_linearizations >= 2
                    && rep.fingerprint.unmatched_guarded_tokens.len() == 2
        ));
    }

    fn build_composite_entry_rejected_confluence_workflow()
    -> Option<symbiote_petri::WorkflowNet<CapabilityId, GuardTag>> {
        use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, WorkflowNet};

        let nested_rejected = sequence(vec![CapabilityId::const_new::<99>()]).ok()?;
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
        let p11 = PlaceId::const_new::<11>();
        let transitions = vec![
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3, p11, p10, p6],
                CapabilityId::const_new::<1>(),
            )
            .ok()?,
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p3, None)],
                vec![p7],
                CapabilityId::const_new::<2>(),
            )
            .ok()?,
            Transition::try_composite(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                vec![p8],
                nested_rejected,
            )
            .ok()?,
            Transition::try_atomic(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p6, None)],
                vec![p9],
                CapabilityId::const_new::<3>(),
            )
            .ok()?,
            Transition::try_atomic(
                TransitionId::const_new::<5>(),
                vec![InputPort::dependency(p10, None)],
                vec![p5],
                CapabilityId::const_new::<5>(),
            )
            .ok()?,
            Transition::try_atomic(
                TransitionId::const_new::<6>(),
                vec![InputPort::dependency(p11, None)],
                vec![p4],
                CapabilityId::const_new::<6>(),
            )
            .ok()?,
        ];
        let child_net =
            PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6, p7, p8, p9, p10, p11], transitions)
                .ok()?;
        let child_wf = WorkflowNet::try_new(child_net, p1, p2, vec![p7, p8, p9]).ok()?;
        composite_step(child_wf).ok()
    }

    fn build_composite_entry_rejected_confluence_state(
        store: &ContextStore<u64>,
        ctx: ContextId,
        ctx_left: ContextId,
        ctx_right: ContextId,
    ) -> Option<ExecutionState> {
        let wf = build_composite_entry_rejected_confluence_workflow()?;
        let splice_wf = sequence(vec![CapabilityId::const_new::<4>()]).ok()?;
        let splice_source = EventId::try_new(2, 8).ok()?;
        let tag = GuardTag::const_new::<1>();
        let c_scope = ScopeInstanceId::const_new::<2>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let j4 = JobId::const_new::<4>();
        let j5 = JobId::const_new::<5>();
        let start = Command::StartSession {
            session: SessionId::const_new::<1>(),
            workflow: wf,
            initial_context_id: ctx,
            entry_outcome: tag,
            run_salt: None,
        };
        let enter = Command::EnterComposite {
            parent_scope: ROOT_SCOPE_ID,
            child_scope: c_scope,
            transition: TransitionId::const_new::<1>(),
            selected_indices: vec![0],
            entry_context_id: ctx,
        };
        let exit = Command::ExitComposite { child_scope: c_scope, exit_token_index: 0 };
        let reject = Command::RejectCompositeEntry {
            parent_scope: c_scope,
            transition: TransitionId::const_new::<3>(),
            selected_indices: vec![0, 0],
            reason: symbiote_kernel::CompositeEntryRejectionReason::ContextLimitExceeded,
        };
        apply_seq_with_contexts(
            vec![
                (1, 1, start),
                (1, 2, enter),
                (1, 3, create_cmd(c_scope, j1, TransitionId::const_new::<1>(), vec![0])),
                (
                    1,
                    4,
                    Command::SubmitJob {
                        job: j1,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                ),
                (2, 1, Command::MarkRunning { job: j1 }),
                (2, 2, succeed_cmd(j1, ctx, tag, None)),
                // Two genuinely divergent branches: 129 + 128 = 257 > MAX_CONTEXT_ITEMS.
                (1, 5, create_cmd(c_scope, j5, TransitionId::const_new::<6>(), vec![0])),
                (
                    1,
                    6,
                    Command::SubmitJob {
                        job: j5,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                ),
                (2, 3, Command::MarkRunning { job: j5 }),
                (2, 4, succeed_cmd(j5, ctx_left, tag, None)),
                (1, 7, create_cmd(c_scope, j4, TransitionId::const_new::<5>(), vec![0])),
                (
                    1,
                    8,
                    Command::SubmitJob {
                        job: j4,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                ),
                (2, 5, Command::MarkRunning { job: j4 }),
                (2, 6, succeed_cmd(j4, ctx_right, tag, None)),
                // Interleave CompositeExited, CompositeEntryRejected, JobCreated, and SpliceAdmitted
                // in the same child scope so pure Fact::causes() explores multiple linearizations.
                (1, 9, exit),
                (1, 10, reject),
                (1, 11, create_cmd(c_scope, j3, TransitionId::const_new::<4>(), vec![0])),
                (1, 12, create_cmd(c_scope, j2, TransitionId::const_new::<2>(), vec![0])),
                (
                    1,
                    13,
                    Command::SubmitJob {
                        job: j2,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                ),
                (2, 7, Command::MarkRunning { job: j2 }),
                (2, 8, succeed_cmd(j2, ctx, tag, Some(splice_wf))),
                (1, 14, splice_cmd(c_scope, splice_source, RevisionId::const_new::<2>())),
            ],
            store,
        )
    }

    #[test]
    fn composite_entry_rejected_replays_confluently_across_splice_exit_and_job_created() {
        let mut store = ContextStore::<u64>::new();
        let ctx = store.intern(Context::empty()).ok();
        let ctx_left =
            Context::try_new((1u64..=129).collect()).ok().and_then(|c| store.intern(c).ok());
        let ctx_right =
            Context::try_new((1001u64..=1128).collect()).ok().and_then(|c| store.intern(c).ok());
        let checked = ctx
            .zip(ctx_left)
            .zip(ctx_right)
            .and_then(|((ctx, ctx_left), ctx_right)| {
                build_composite_entry_rejected_confluence_state(&store, ctx, ctx_left, ctx_right)
            })
            .map(|st| {
                let snapshot = EventLogSnapshot {
                    accepted: st.view().event_log().accepted().to_vec(),
                    rejected: Vec::new(),
                };
                crate::verify_replay_confluence_with_contexts(&snapshot, &store, 53, 32)
            });
        assert!(matches!(
            checked,
            Some(Ok(ref rep))
                if rep.trials_passed == 32
                    && rep.distinct_linearizations >= 4
                    && rep.fingerprint.scope_rollup.len() == 2
                    && rep.fingerprint.scope_rollup[1].revision == RevisionId::const_new::<2>()
                    && rep.fingerprint.scope_rollup[1].output_state.is_returned()
                    && rep.fingerprint.ready_composite_entries.is_empty()
        ));
    }

    #[test]
    fn distinguishes_histories_differing_only_by_retry_evidence_event_id() {
        let build_in_doubt_history = |evidence_seq: u64| -> Option<ExecutionState> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let job = JobId::const_new::<1>();
            let evidence = RetrySafetyEvidence::typed_semantics(
                symbiote_kernel::RetryWitnessId::const_new::<7>(),
            );
            let mut state = ExecutionState::new();
            for (prod, seq, cmd) in [
                (
                    1u16,
                    1u64,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                ),
                (
                    1,
                    2,
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                ),
                (
                    1,
                    3,
                    Command::SubmitJob {
                        job,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                ),
                (2, 1, Command::MarkInDoubt { job }),
                (2, evidence_seq, Command::RecordRetryEvidence { job, evidence }),
            ] {
                let eid = EventId::try_new(prod, seq).ok()?;
                drop(state.apply(Proposal::new(eid, cmd)).ok()?);
            }
            Some(state)
        };

        let res = build_in_doubt_history(10).zip(build_in_doubt_history(11)).and_then(
            |(mut hist_a, mut hist_b)| {
                let fp_a = StateFingerprint::from_view(&hist_a.view());
                let fp_b = StateFingerprint::from_view(&hist_b.view());
                let mismatch = check_fingerprint_match(&fp_a, &fp_b);

                let retry_ev = EventId::try_new(1, 4).ok()?;
                let ev_10 = EventId::try_new(2, 10).ok()?;
                let retry_cmd = Command::RetryJob {
                    superseded: JobId::const_new::<1>(),
                    replacement: JobId::const_new::<2>(),
                    evidence_event: ev_10,
                };
                let a_retry = hist_a.apply(Proposal::new(retry_ev, retry_cmd.clone()));
                let b_retry = hist_b.apply(Proposal::new(retry_ev, retry_cmd));
                Some((fp_a, fp_b, mismatch, a_retry, b_retry))
            },
        );

        assert!(matches!(
            res,
            Some((
                ref fp_a,
                ref fp_b,
                Err(OracleError::StateMismatch { field: "retry_evidence_events" }),
                Ok(_),
                Err(_),
            )) if fp_a != fp_b
        ));
    }
}

mod state_fingerprint {
    use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, WorkflowNet};

    use super::*;

    fn build_isolated_continuation_state(
        cap_b: CapabilityId,
        ctx_b: ContextId,
    ) -> Option<ExecutionState> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let p5 = PlaceId::const_new::<5>();
        let root_wf = PetriNet::try_new(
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
        .ok()
        .and_then(|net| WorkflowNet::try_new(net, p1, p5, Vec::new()).ok())?;
        let child_a = sequence(vec![CapabilityId::const_new::<101>()]).ok()?;
        let child_b = sequence(vec![cap_b]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let ctx1 = ContextId::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let ja = JobId::const_new::<4>();
        let jb = JobId::const_new::<5>();
        let res_a = EventId::try_new(2, 4).ok()?;
        let res_b = EventId::try_new(2, 5).ok()?;

        apply_seq(vec![
            (
                1,
                1,
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: root_wf,
                    initial_context_id: ctx1,
                    entry_outcome: tag,
                    run_salt: None,
                },
            ),
            (1, 2, create_cmd(ROOT_SCOPE_ID, j1, TransitionId::const_new::<1>(), vec![0])),
            (1, 3, submit_cmd(j1)),
            (2, 1, Command::MarkRunning { job: j1 }),
            (2, 2, succeed_cmd(j1, ctx1, tag, None)),
            (1, 4, create_cmd(ROOT_SCOPE_ID, j2, TransitionId::const_new::<2>(), vec![0])),
            (1, 5, submit_cmd(j2)),
            (1, 6, create_cmd(ROOT_SCOPE_ID, j3, TransitionId::const_new::<3>(), vec![0])),
            (1, 7, submit_cmd(j3)),
            (2, 3, Command::MarkRunning { job: j2 }),
            (1, 8, succeed_cmd(j2, ContextId::const_new::<2>(), tag, None)),
            (1, 9, Command::MarkRunning { job: j3 }),
            (1, 10, succeed_cmd(j3, ContextId::const_new::<3>(), tag, None)),
            (1, 11, create_cmd(ROOT_SCOPE_ID, ja, TransitionId::const_new::<4>(), vec![0])),
            (1, 12, submit_cmd(ja)),
            (1, 13, Command::MarkRunning { job: ja }),
            (1, 14, create_cmd(ROOT_SCOPE_ID, jb, TransitionId::const_new::<4>(), vec![0])),
            (1, 15, submit_cmd(jb)),
            (1, 16, Command::MarkRunning { job: jb }),
            (2, 4, succeed_cmd(ja, ContextId::const_new::<10>(), tag, Some(child_a))),
            (2, 5, succeed_cmd(jb, ctx_b, tag, Some(child_b))),
            (1, 17, splice_cmd(ROOT_SCOPE_ID, res_a, RevisionId::const_new::<2>())),
            (1, 18, splice_cmd(ROOT_SCOPE_ID, res_b, RevisionId::const_new::<3>())),
        ])
    }

    mod from_view {
        use super::*;

        #[test]
        fn detects_isolated_continuation_capability_and_marking_changes() {
            let base = build_isolated_continuation_state(
                CapabilityId::const_new::<102>(),
                ContextId::const_new::<20>(),
            );
            let alt_cap = build_isolated_continuation_state(
                CapabilityId::const_new::<103>(),
                ContextId::const_new::<20>(),
            );
            let alt_ctx = build_isolated_continuation_state(
                CapabilityId::const_new::<102>(),
                ContextId::const_new::<21>(),
            );
            let checked = base.zip(alt_cap).zip(alt_ctx).map(|((base, alt_cap), alt_ctx)| {
                let fp_base = StateFingerprint::from_view(&base.view());
                let fp_alt_cap = StateFingerprint::from_view(&alt_cap.view());
                let fp_alt_ctx = StateFingerprint::from_view(&alt_ctx.view());

                assert_eq!(fp_base.scope_continuations.get(&ROOT_SCOPE_ID).map(Vec::len), Some(1));
                assert_eq!(
                    fp_base.scope_continuation_markings.get(&ROOT_SCOPE_ID).map(Vec::len),
                    Some(1)
                );
                assert_eq!(fp_base.scope_workflows, fp_alt_cap.scope_workflows);
                assert_eq!(fp_base.scope_markings, fp_alt_cap.scope_markings);
                assert_ne!(fp_base, fp_alt_cap);
                assert_eq!(
                    check_fingerprint_match(&fp_base, &fp_alt_cap),
                    Err(OracleError::StateMismatch { field: "scope_continuations" })
                );

                assert_eq!(fp_base.scope_workflows, fp_alt_ctx.scope_workflows);
                assert_eq!(fp_base.scope_markings, fp_alt_ctx.scope_markings);
                assert_eq!(fp_base.scope_continuations, fp_alt_ctx.scope_continuations);
                assert_ne!(fp_base, fp_alt_ctx);
                assert_eq!(
                    check_fingerprint_match(&fp_base, &fp_alt_ctx),
                    Err(OracleError::StateMismatch { field: "sessions" })
                );
                let mut fp_alt_marking_only = fp_alt_ctx;
                fp_alt_marking_only.sessions.clone_from(&fp_base.sessions);
                assert_eq!(
                    check_fingerprint_match(&fp_base, &fp_alt_marking_only),
                    Err(OracleError::StateMismatch { field: "context_owners" })
                );
                fp_alt_marking_only.context_owners.clone_from(&fp_base.context_owners);
                assert_eq!(
                    check_fingerprint_match(&fp_base, &fp_alt_marking_only),
                    Err(OracleError::StateMismatch { field: "scope_continuation_markings" })
                );
            });
            assert_eq!(checked, Some(()));
        }
    }
}

mod verify_producer_provenance {
    use symbiote_atlas::{InMemoryPatternCatalog, sequence};
    use symbiote_context::{Context, ContextStore};
    use symbiote_kernel::{CapabilityId, Fact, SessionId};
    use symbiote_petri::GuardTag;
    use symbiote_runtime::{
        ArtifactStatus, ArtifactStoreError, Coordinator, DeterministicEnv, InMemoryEventLogStore,
        RuntimeError, TickOutcome,
    };
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

    use super::*;
    use crate::{
        CapabilityBehavior, FaultProfile, Percent, SimArtifactStore, SimSeed, SimWorker,
        verify_producer_provenance,
    };

    #[test]
    fn resolves_and_preserves_producer_provenance_across_replay_and_rejects_faults() {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let checked = wf.and_then(|workflow| {
            let mut worker = SimWorker::new(SimSeed(7), FaultProfile::clean());
            let _ = worker.register_capability(
                CapabilityId::const_new::<1>(),
                CapabilityBehavior::ok("done"),
            );
            let artifacts = SimArtifactStore::new(SimSeed(11), Percent::ZERO);
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::new(),
            )
            .with_artifact_store(artifacts);
            let init = Context::try_new(vec!["goal".to_owned()]).ok()?;
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        workflow,
                        init,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );

            // Tick 1 creates job; tick 2 submits job and persists ProducerDescriptor.
            let _t1 = coord.tick().ok()?;
            let t2 = coord.tick().ok()?;
            let TickOutcome::Progressed(accepted) = t2 else {
                return None;
            };
            let Fact::JobSubmitted { job, producer_descriptor_id: Some(digest), .. } =
                accepted.payload().clone()
            else {
                return None;
            };

            // Positive control: live view + artifact store verify cleanly.
            assert_eq!(
                InvariantOracle::verify_producer_provenance(&coord.view(), coord.artifacts()),
                Ok(1)
            );

            // Replay confluence preserves producer_descriptor_id identically.
            let snap = coord.store().load_snapshot().ok()?;
            let conf = verify_replay_confluence(&snap, 99, 6).ok()?;
            assert_eq!(
                conf.fingerprint.jobs.get(&job).and_then(|r| r.producer_descriptor_id.clone()),
                Some(digest.clone())
            );

            // Negative control 1: DurablyMissing artifact fails closed.
            let mut missing_store = coord.artifacts().clone();
            missing_store.set_status_override(digest.clone(), ArtifactStatus::DurablyMissing);
            assert!(matches!(
                verify_producer_provenance(&coord.view(), &missing_store),
                Err(OracleError::ProducerProvenanceMismatch { job: j, .. }) if j == job
            ));

            // Negative control 2: Invalid/corrupt artifact fails closed.
            let mut corrupt_store = coord.artifacts().clone();
            corrupt_store.set_status_override(digest.clone(), ArtifactStatus::Invalid);
            assert!(matches!(
                verify_producer_provenance(&coord.view(), &corrupt_store),
                Err(OracleError::ProducerProvenanceMismatch { job: j, .. }) if j == job
            ));

            {
                let symbiote_runtime::ProducerDescriptorLookup::Available(desc) =
                    symbiote_runtime::ProducerDescriptor::load_canonical_from(
                        coord.artifacts(),
                        &digest,
                    )
                else {
                    return None;
                };
                let instr_digest = desc.instruction_digest()?.clone();
                let prompt_digest = desc.prompt_digest()?.clone();

                // Negative control 3: Missing standing instruction artifact fails closed.
                let mut missing_instr = coord.artifacts().clone();
                missing_instr
                    .set_status_override(instr_digest.clone(), ArtifactStatus::DurablyMissing);
                assert!(matches!(
                    verify_producer_provenance(&coord.view(), &missing_instr),
                    Err(OracleError::ProducerProvenanceMismatch { job: j, ref detail })
                        if j == job && detail.contains("instruction")
                ));

                // Negative control 4: Missing rendered prompt artifact fails closed.
                let mut missing_prompt = coord.artifacts().clone();
                missing_prompt
                    .set_status_override(prompt_digest.clone(), ArtifactStatus::DurablyMissing);
                assert!(matches!(
                    verify_producer_provenance(&coord.view(), &missing_prompt),
                    Err(OracleError::ProducerProvenanceMismatch { job: j, ref detail })
                        if j == job && detail.contains("prompt")
                ));

                // Negative control 5: Invalid/corrupted referenced artifact fails closed.
                let mut corrupt_prompt = coord.artifacts().clone();
                corrupt_prompt.set_status_override(prompt_digest, ArtifactStatus::Invalid);
                assert!(matches!(
                    verify_producer_provenance(&coord.view(), &corrupt_prompt),
                    Err(OracleError::ProducerProvenanceMismatch { job: j, ref detail })
                        if j == job && detail.contains("prompt")
                ));
            }

            Some(())
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fault_injecting_artifact_store_fails_closed_without_mutating_event_log() {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let checked = wf.and_then(|workflow| {
            let mut worker = SimWorker::new(SimSeed(19), FaultProfile::clean());
            let _ = worker.register_capability(
                CapabilityId::const_new::<1>(),
                CapabilityBehavior::ok("done"),
            );
            let artifacts = SimArtifactStore::new(SimSeed(23), Percent::HUNDRED);
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::new(),
            )
            .with_artifact_store(artifacts);
            let init = Context::try_new(vec!["goal".to_owned()]).ok()?;
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        workflow,
                        init,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );

            // Tick 1 creates the job.
            drop(coord.tick().ok()?);
            let events_before = coord.view().event_log().accepted().len();

            // Tick 2 attempts to submit the job, hits 100% artifact store fault, and fails closed.
            let err = coord.tick();
            assert!(matches!(err, Err(RuntimeError::Artifact(ArtifactStoreError::Backend(_)))));
            assert_eq!(coord.view().event_log().accepted().len(), events_before);
            assert_eq!(coord.view().admission_count(), 0);
            Some(())
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn negative_controls_cover_lineage_bijection_and_submitted_record_failures() {
        use symbiote_event_log::CausalDepth;
        use symbiote_kernel::{ArtifactDigest, JobRecord};

        use super::super::{
            check_cancel_lineage_facts, verify_context_entries_bijection, verify_submitted_record,
        };

        let checked =
            EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 3).ok()).map(|(ev1, ev3)| {
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let j9 = JobId::const_new::<9>();
                let j10 = JobId::const_new::<10>();
                let violating = vec![
                    Fact::JobRetried {
                        superseded: j9,
                        replacement: j10,
                        evidence_event: ev3,
                        causes: vec![ev1, ev3],
                    },
                    Fact::CancelRequested { job: j1, causes: vec![ev1] },
                    Fact::JobRetried {
                        superseded: j1,
                        replacement: j2,
                        evidence_event: ev3,
                        causes: vec![ev1, ev3],
                    },
                ];
                assert_eq!(
                    check_cancel_lineage_facts(&violating),
                    Err(OracleError::StateMismatch { field: "cancel_lineage_retry" })
                );

                let dup_entries = vec![
                    (ContextId::const_new::<1>(), Context::<String>::empty()),
                    (ContextId::const_new::<2>(), Context::<String>::empty()),
                ];
                assert_eq!(
                    verify_context_entries_bijection(dup_entries),
                    Err(OracleError::StateMismatch { field: "context_store_bijection" })
                );

                let digest_a = ArtifactDigest::from_bytes(b"payload-a").ok();
                assert!(matches!(
                    verify_submitted_record(j1, digest_a.as_ref(), None),
                    Err(OracleError::ProducerProvenanceMismatch { job, .. }) if job == j1
                ));
                let mismatched_rec = JobRecord {
                    job_id: j1,
                    session_id: SessionId::const_new::<1>(),
                    scope: ROOT_SCOPE_ID,
                    revision: INITIAL_REVISION_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1>(),
                    lifecycle: symbiote_kernel::JobLifecycle::Submitted { cancel_request: None },
                    input_tokens: Vec::new(),
                    causal_depth: CausalDepth::ZERO,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                };
                assert!(matches!(
                    verify_submitted_record(j1, digest_a.as_ref(), Some(&mismatched_rec)),
                    Err(OracleError::ProducerProvenanceMismatch { job, .. }) if job == j1
                ));
            });
        assert_eq!(checked, Some(()));
    }

    struct MapArtifactStore(std::collections::BTreeMap<symbiote_kernel::ArtifactDigest, Vec<u8>>);

    impl symbiote_runtime::ArtifactStore for MapArtifactStore {
        fn put(
            &mut self,
            bytes: &[u8],
        ) -> Result<symbiote_kernel::ArtifactDigest, ArtifactStoreError> {
            let d = symbiote_kernel::ArtifactDigest::from_bytes(bytes)
                .map_err(|_| ArtifactStoreError::Backend("oversized".to_owned()))?;
            drop(self.0.insert(d.clone(), bytes.to_vec()));
            Ok(d)
        }
        fn get(
            &self,
            digest: &symbiote_kernel::ArtifactDigest,
        ) -> symbiote_runtime::ArtifactLookup {
            self.0.get(digest).cloned().map_or(
                symbiote_runtime::ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing),
                symbiote_runtime::ArtifactLookup::Available,
            )
        }
    }

    #[test]
    fn verifies_checked_in_historical_v0_v1_and_v2_producer_descriptor_fixtures() {
        use std::collections::BTreeMap;

        use symbiote_kernel::{ArtifactDigest, Command};
        use symbiote_runtime::ArtifactStore;

        const PRODUCER_V0: &[u8] =
            include_bytes!("../../../symbiote-runtime/tests/fixtures/producer_descriptor_v0.json");
        const PRODUCER_V1: &[u8] =
            include_bytes!("../../../symbiote-runtime/tests/fixtures/producer_descriptor_v1.json");
        const PRODUCER_V2: &[u8] =
            include_bytes!("../../../symbiote-runtime/tests/fixtures/producer_descriptor_v2.json");

        struct FixtureCase {
            descriptor_bytes: &'static [u8],
            referenced_blobs: &'static [&'static [u8]],
            expected_hex: Option<&'static str>,
        }

        let checked = (|| -> Option<()> {
            let cases = [
                FixtureCase {
                    descriptor_bytes: PRODUCER_V0,
                    referenced_blobs: &[b"foobar"],
                    expected_hex: None,
                },
                FixtureCase {
                    descriptor_bytes: PRODUCER_V1,
                    referenced_blobs: &[b"foobar"],
                    expected_hex: Some("f6fa19a3b350370ba375daaf2cb5df76"),
                },
                FixtureCase {
                    descriptor_bytes: PRODUCER_V2,
                    referenced_blobs: &[b"standing-policy-v2", b"rendered-prompt-v2"],
                    expected_hex: Some("aed22a07af77b99de1a27b8ccfa72a48"),
                },
            ];

            for FixtureCase { descriptor_bytes, referenced_blobs, expected_hex } in cases {
                let mut store = MapArtifactStore(BTreeMap::new());
                for blob in referenced_blobs {
                    drop(store.put(blob).ok()?);
                }
                let digest = store.put(descriptor_bytes).ok()?;
                if let Some(hex) = expected_hex {
                    assert_eq!(digest.as_str(), hex);
                }

                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let state = apply_seq(vec![
                    (
                        1,
                        1,
                        Command::StartSession {
                            session: SessionId::const_new::<42>(),
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    ),
                    (
                        1,
                        2,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<1>(),
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ),
                    (
                        1,
                        3,
                        Command::SubmitJob {
                            job: JobId::const_new::<1>(),
                            deadline_epoch_ms: None,
                            producer_descriptor_id: Some(digest),
                        },
                    ),
                ])?;

                assert_eq!(verify_producer_provenance(&state.view(), &store), Ok(1));

                // Brace-delimited non-descriptor JSON fails closed with or without file-store.
                let empty_obj = b"{}".to_vec();
                let empty_digest = ArtifactDigest::from_bytes(&empty_obj).ok()?;
                let mut empty_store = MapArtifactStore(BTreeMap::new());
                drop(empty_store.0.insert(empty_digest.clone(), empty_obj));
                assert!(matches!(
                    super::super::verify_producer_artifact(
                        JobId::const_new::<1>(),
                        &empty_digest,
                        &empty_store
                    ),
                    Err(OracleError::ProducerProvenanceMismatch { .. })
                ));
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn negative_controls_cover_artifact_integrity_and_descriptor_decode_failures() {
        use std::collections::BTreeMap;

        use symbiote_kernel::ArtifactDigest;

        let job = JobId::const_new::<1>();

        let invalid_json_bytes = b"{not-json".to_vec();
        if let Ok(bad_json_digest) = ArtifactDigest::from_bytes(&invalid_json_bytes) {
            let mut bad_json = MapArtifactStore(BTreeMap::new());
            drop(bad_json.0.insert(bad_json_digest.clone(), invalid_json_bytes));
            assert!(matches!(
                super::super::verify_producer_artifact(job, &bad_json_digest, &bad_json),
                Err(OracleError::ProducerProvenanceMismatch { job: j, .. }) if j == job
            ));
        }

        let bad_ver_bytes = br#"{"format_version":999}"#.to_vec();
        if let Ok(bad_ver_digest) = ArtifactDigest::from_bytes(&bad_ver_bytes) {
            let mut bad_ver = MapArtifactStore(BTreeMap::new());
            drop(bad_ver.0.insert(bad_ver_digest.clone(), bad_ver_bytes));
            assert!(matches!(
                super::super::verify_producer_artifact(job, &bad_ver_digest, &bad_ver),
                Err(OracleError::ProducerProvenanceMismatch { job: j, .. }) if j == job
            ));
        }

        if let Ok(provider) = symbiote_runtime::ProviderName::try_new("other".to_owned()) {
            let alt_desc = symbiote_runtime::ProducerDescriptor::new(provider, None, None, None);
            let alt_bytes = alt_desc.encode_canonical_json();
            let mut non_canon_bytes = b" ".to_vec();
            non_canon_bytes.extend_from_slice(&alt_bytes);
            if let Ok(non_canon_digest) = ArtifactDigest::from_bytes(&non_canon_bytes) {
                let mut wrong_canon = MapArtifactStore(BTreeMap::new());
                drop(wrong_canon.0.insert(non_canon_digest.clone(), non_canon_bytes));
                assert!(matches!(
                    super::super::verify_producer_artifact(job, &non_canon_digest, &wrong_canon),
                    Err(OracleError::ProducerProvenanceMismatch { job: j, ref detail })
                        if j == job
                            && (detail.contains("canonical digest")
                                || detail.contains("JSON object"))
                ));
            }
            if let Ok(alt_digest) = alt_desc.content_digest() {
                let mut bare_store = MapArtifactStore(BTreeMap::new());
                drop(bare_store.0.insert(alt_digest.clone(), alt_bytes));
                assert_eq!(
                    super::super::verify_producer_artifact(job, &alt_digest, &bare_store),
                    Ok(())
                );
            }
        }

        if let Some(st) = build_fork_join_state() {
            assert_eq!(
                verify_producer_provenance(
                    &st.view(),
                    &SimArtifactStore::new(SimSeed(1), Percent::ZERO),
                ),
                Ok(0)
            );
        }

        if let Ok(instr_digest) = ArtifactDigest::from_bytes(b"real-instruction")
            && let Ok(prompt_digest) = ArtifactDigest::from_bytes(b"real-prompt")
            && let Ok(provider) = symbiote_runtime::ProviderName::try_new("sim".to_owned())
        {
            let full_desc = symbiote_runtime::ProducerDescriptor::new(
                provider.clone(),
                None,
                Some(instr_digest.clone()),
                Some(prompt_digest.clone()),
            );
            let full_bytes = full_desc.encode_canonical_json();
            if let Ok(full_digest) = full_desc.content_digest() {
                let mut valid_store = MapArtifactStore(BTreeMap::new());
                drop(valid_store.0.insert(full_digest.clone(), full_bytes));
                drop(valid_store.0.insert(instr_digest.clone(), b"real-instruction".to_vec()));
                drop(valid_store.0.insert(prompt_digest, b"real-prompt".to_vec()));
                assert_eq!(
                    super::super::verify_producer_artifact(job, &full_digest, &valid_store),
                    Ok(())
                );
            }

            let desc = symbiote_runtime::ProducerDescriptor::new(
                provider,
                None,
                Some(instr_digest.clone()),
                None,
            );
            let desc_bytes = desc.encode_canonical_json();
            if let Ok(desc_digest) = desc.content_digest() {
                let mut tampered = MapArtifactStore(BTreeMap::new());
                drop(tampered.0.insert(desc_digest.clone(), desc_bytes));
                drop(tampered.0.insert(instr_digest, b"tampered-bytes".to_vec()));
                assert!(matches!(
                    super::super::verify_producer_artifact(job, &desc_digest, &tampered),
                    Err(OracleError::ProducerProvenanceMismatch { job: j, ref detail })
                        if j == job && detail.contains("digest verification")
                ));
            }
        }
    }
}

mod strict_default_oracles {
    use symbiote_atlas::sequence;
    use symbiote_context::{ContextId, ContextStore};
    use symbiote_kernel::{
        CapabilityId, Command, ExecutionState, Fact, JobId, JobPhase, ROOT_SCOPE_ID, RevisionId,
        SessionId,
    };
    use symbiote_petri::GuardTag;
    use symbiote_runtime::{
        DispatchedJob, ProducerProvenance, WorkerError, WorkerJobOwnership, WorkerPort,
        WorkerReport, WorkerRetentionState,
    };

    use super::super::{
        FaultFiredCounts, FaultFiredFloor, OracleError, check_cancel_lineage_facts,
        check_min_faults_fired, check_no_secret_echo, check_no_stranded_jobs,
        check_splice_isolation, check_splice_isolation_facts, check_worker_clean_on_completion,
        check_worker_ownership_on_completion, check_working_dir_contract,
    };
    use crate::fault::{FaultProfile, Percent};

    struct OwnershipProbeWorker {
        owned_job: Option<JobId>,
        retaining: bool,
    }

    impl WorkerPort<String> for OwnershipProbeWorker {
        fn producer_provenance(&self, _job: &DispatchedJob<String>) -> ProducerProvenance {
            ProducerProvenance::Synthetic
        }

        fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
            Ok(())
        }

        fn send_cancel(&mut self, _job: JobId, _signal: symbiote_runtime::CancelSignal) {}

        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            None
        }

        fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
            None
        }

        fn poll_sequenced_report(
            &mut self,
        ) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
            None
        }

        fn acknowledge_report(&mut self, _job: JobId) {}

        fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
            None
        }

        fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
            None
        }

        fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
            if self.owned_job == Some(job) {
                WorkerJobOwnership::Owned
            } else {
                WorkerJobOwnership::Unknown
            }
        }

        fn next_job_deadline(
            &self,
            _target: symbiote_runtime::JobDeadlineTarget,
        ) -> Option<symbiote_kernel::EpochMillis> {
            None
        }

        fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
            None
        }

        fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
            None
        }

        fn retention_state(&self) -> WorkerRetentionState {
            if self.retaining {
                WorkerRetentionState::RetainingWork
            } else {
                WorkerRetentionState::Clean
            }
        }

        fn verify_session_binding(
            &self,
            expected: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            symbiote_runtime::verify_worker_session_binding(
                self.session_binding(),
                self.retention_state(),
                expected,
            )
        }

        fn bind_session(
            &mut self,
            _binding: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }

        fn session_initial_context(&self) -> Option<&symbiote_runtime::Context<String>> {
            None
        }

        fn verify_session_binding_with_context(
            &self,
            expected: symbiote_runtime::SessionBinding,
            _expected_initial_context: &symbiote_runtime::Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.verify_session_binding(expected)
        }

        fn bind_session_with_context(
            &mut self,
            binding: symbiote_runtime::SessionBinding,
            _initial_context: &symbiote_runtime::Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.bind_session(binding)
        }

        fn restore_job_report_cursor(
            &mut self,
            _job: JobId,
            _cursor: symbiote_runtime::JobReportCursor,
        ) {
        }

        fn deliver_steering_guidance(
            &mut self,
            _job: JobId,
            _guidance: &[symbiote_runtime::SteeringGuidance],
        ) {
        }
    }

    #[test]
    fn displays_all_new_strict_oracle_error_variants() {
        let errs = [
            OracleError::SecretEchoDetected { output_index: 2 },
            OracleError::WorkingDirMismatch {
                expected: Some("/work/a".to_owned()),
                observed: Some("/work/b".to_owned()),
            },
            OracleError::WorkerOwnershipViolation {
                job: JobId::const_new::<3>(),
                detail: "terminal_job_still_owned",
            },
            OracleError::StrandedJobDetected {
                job: JobId::const_new::<4>(),
                phase: JobPhase::InDoubt,
            },
            OracleError::InsufficientFaultsFired {
                fault_class: "crashes",
                observed: 0,
                minimum: 1,
            },
        ];
        for err in errs {
            assert_ne!(err.to_string(), "");
        }
    }

    #[test]
    fn cancel_lineage_and_splice_isolation_negative_controls_fail_closed() {
        let j1 = JobId::const_new::<1>();
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        if let (Ok(e1), Ok(e2), Ok(e3)) = (
            symbiote_event_log::EventId::try_new(1, 1),
            symbiote_event_log::EventId::try_new(1, 2),
            symbiote_event_log::EventId::try_new(1, 3),
        ) {
            let ack_then_success = [
                Fact::CancelAcknowledged { job: j1, causes: vec![e1] },
                Fact::JobSucceeded {
                    job: j1,
                    outcome: tag,
                    output_context_id: ctx,
                    proposed_expansion: None,
                    causes: vec![e1],
                },
            ];
            assert_eq!(
                check_cancel_lineage_facts(&ack_then_success),
                Err(OracleError::StateMismatch { field: "cancel_lineage_observed_success" })
            );

            let duplicate_rev = [
                Fact::SpliceAdmitted {
                    scope: ROOT_SCOPE_ID,
                    source_result_event: e2,
                    new_revision: RevisionId::const_new::<2>(),
                    causes: vec![e2],
                },
                Fact::SpliceAdmitted {
                    scope: ROOT_SCOPE_ID,
                    source_result_event: e3,
                    new_revision: RevisionId::const_new::<2>(),
                    causes: vec![e3],
                },
            ];
            assert_eq!(
                check_splice_isolation_facts(&duplicate_rev),
                Err(OracleError::StateMismatch { field: "splice_revision_collision" })
            );
        }
    }

    #[test]
    fn stranded_job_and_worker_ownership_negative_controls_fail_closed() {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let mut contexts = ContextStore::new();
        let init_ctx = contexts.intern(sim_context!("init")).ok();
        let eid = |seq: u64| symbiote_event_log::EventId::try_new(1, seq).ok();
        if let (Some(wf), Some(ctx_id), Some(e1), Some(e2), Some(e3), Some(e4), Some(e5)) =
            (wf, init_ctx, eid(1), eid(2), eid(3), eid(4), eid(5))
        {
            let mut state = ExecutionState::new();
            let job1 = JobId::const_new::<1>();
            let cmds = [
                (
                    e1,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ctx_id,
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                ),
                (
                    e2,
                    Command::CreateJob {
                        job: job1,
                        scope: ROOT_SCOPE_ID,
                        transition: symbiote_petri::TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                ),
            ];
            for (ev, cmd) in cmds {
                assert!(state.apply(symbiote_event_log::Proposal::new(ev, cmd)).is_ok());
            }
            assert_eq!(check_splice_isolation(state.view()), Ok(()));
            assert_eq!(
                check_no_stranded_jobs(state.view()),
                Err(OracleError::StrandedJobDetected { job: job1, phase: JobPhase::Created })
            );

            let finish = [
                (
                    e3,
                    Command::SubmitJob {
                        job: job1,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                ),
                (e4, Command::MarkRunning { job: job1 }),
                (
                    e5,
                    Command::ReportSuccess {
                        job: job1,
                        outcome: GuardTag::const_new::<1>(),
                        output_context_id: ctx_id,
                        proposed_expansion: None,
                    },
                ),
            ];
            for (ev, cmd) in finish {
                assert!(state.apply(symbiote_event_log::Proposal::new(ev, cmd)).is_ok());
            }
            assert_eq!(check_no_stranded_jobs(state.view()), Ok(()));

            let clean = OwnershipProbeWorker { owned_job: None, retaining: false };
            assert_eq!(check_worker_ownership_on_completion(&clean, state.view()), Ok(()));
            assert_eq!(check_worker_clean_on_completion(&clean, state.view()), Ok(()));

            let leaking = OwnershipProbeWorker { owned_job: Some(job1), retaining: false };
            assert_eq!(
                check_worker_ownership_on_completion(&leaking, state.view()),
                Err(OracleError::WorkerOwnershipViolation {
                    job: job1,
                    detail: "terminal_job_still_owned",
                })
            );

            let retaining = OwnershipProbeWorker { owned_job: None, retaining: true };
            assert_eq!(
                check_worker_clean_on_completion(&retaining, state.view()),
                Err(OracleError::WorkerOwnershipViolation {
                    job: job1,
                    detail: "worker_still_retaining_work",
                })
            );
        }
    }

    #[test]
    fn secret_echo_working_dir_and_min_fault_fired_oracles_enforce_contracts() {
        assert_eq!(
            check_no_secret_echo(&["clean stdout", "ok stderr"], &["sk-live-secret", ""]),
            Ok(())
        );
        assert_eq!(
            check_no_secret_echo(&["clean", "leaked sk-live-secret here"], &["sk-live-secret"]),
            Err(OracleError::SecretEchoDetected { output_index: 1 })
        );

        assert_eq!(check_working_dir_contract(None, None), Ok(()));
        assert_eq!(check_working_dir_contract(Some("/repo/wt"), Some("/repo/wt")), Ok(()));
        assert_eq!(
            check_working_dir_contract(Some("/repo/wt"), None),
            Err(OracleError::WorkingDirMismatch {
                expected: Some("/repo/wt".to_owned()),
                observed: None,
            })
        );

        let small_floor = FaultFiredFloor::for_chaos_sweep(FaultProfile::chaos(), 5);
        assert_eq!(small_floor, FaultFiredFloor::default());

        let clean_floor = FaultFiredFloor::for_chaos_sweep(FaultProfile::clean(), 12);
        assert_eq!(clean_floor, FaultFiredFloor::default());

        let chaos_floor = FaultFiredFloor::for_chaos_sweep(FaultProfile::chaos(), 10);
        assert_eq!(chaos_floor.min_crashes, 1);
        assert_eq!(chaos_floor.min_store_faults, 1);
        assert_eq!(chaos_floor.min_retries, 1);
        assert_eq!(chaos_floor.min_cancel_races, 1);
        assert_eq!(chaos_floor.min_splices_rejected, 1);
        assert_eq!(chaos_floor.min_reports_refused, 1);

        let partial_profile =
            FaultProfile { reorder_pct: Percent::HUNDRED, ..FaultProfile::clean() };
        let partial_floor = FaultFiredFloor::for_chaos_sweep(partial_profile, 10);
        assert_eq!(partial_floor.min_crashes, 0);
        assert_eq!(partial_floor.min_reports_refused, 1);

        let full_ok = FaultFiredCounts {
            crashes: 1,
            store_faults: 1,
            retries: 1,
            cancel_races: 1,
            splices_rejected: 1,
            reports_refused: 1,
        };
        assert_eq!(check_min_faults_fired(full_ok, chaos_floor), Ok(()));

        let cases: &[(FaultFiredCounts, &'static str)] = &[
            (FaultFiredCounts { crashes: 0, ..full_ok }, "crashes"),
            (FaultFiredCounts { store_faults: 0, ..full_ok }, "store_faults"),
            (FaultFiredCounts { retries: 0, ..full_ok }, "retries"),
            (FaultFiredCounts { cancel_races: 0, ..full_ok }, "cancel_races"),
            (FaultFiredCounts { splices_rejected: 0, ..full_ok }, "splices_rejected"),
            (FaultFiredCounts { reports_refused: 0, ..full_ok }, "reports_refused"),
        ];
        for &(counts, expected_class) in cases {
            assert_eq!(
                check_min_faults_fired(counts, chaos_floor),
                Err(OracleError::InsufficientFaultsFired {
                    fault_class: expected_class,
                    observed: 0,
                    minimum: 1,
                })
            );
        }
    }

    fn build_steering_confluence_state() -> Option<(
        ExecutionState,
        ContextStore<String>,
        symbiote_kernel::SteeringGuidance,
        symbiote_kernel::SteeringGuidance,
        symbiote_kernel::SteeringGuidance,
    )> {
        use symbiote_context::Context;
        use symbiote_kernel::SteeringGuidance;

        let wf = sequence(vec![
            CapabilityId::const_new::<1>(),
            CapabilityId::const_new::<2>(),
            CapabilityId::const_new::<3>(),
        ])
        .ok()?;
        let mut contexts = ContextStore::new();
        let c1 = contexts.intern(sim_context!("start")).ok()?;
        let c2 = contexts
            .intern(Context::try_new(vec!["start".to_owned(), "j1".to_owned()]).ok()?)
            .ok()?;
        let c3 = contexts
            .intern(
                Context::try_new(vec!["start".to_owned(), "j1".to_owned(), "j2".to_owned()])
                    .ok()?,
            )
            .ok()?;
        let tag = GuardTag::const_new::<1>();
        let (j1, j2, j3) =
            (JobId::const_new::<1>(), JobId::const_new::<2>(), JobId::const_new::<3>());
        let g1 = SteeringGuidance::try_new("guide-1".to_owned()).ok()?;
        let g2 = SteeringGuidance::try_new("guide-2".to_owned()).ok()?;
        let g3 = SteeringGuidance::try_new("guide-3".to_owned()).ok()?;
        let ev = |n: u64| symbiote_event_log::EventId::try_new(1, n).ok();

        let mut state = ExecutionState::new();
        let cmds = vec![
            Command::StartSession {
                session: SessionId::const_new::<901>(),
                workflow: wf,
                initial_context_id: c1,
                entry_outcome: tag,
                run_salt: None,
            },
            Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job: j1,
                transition: symbiote_petri::TransitionId::const_new::<1>(),
                selected_indices: vec![0],
            },
            Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None },
            Command::PauseAdmissions,
            Command::QueueSteeringGuidance { guidance: g1.clone() },
            Command::QueueSteeringGuidance { guidance: g2.clone() },
            Command::MarkRunning { job: j1 },
            Command::ReportSuccess {
                job: j1,
                outcome: tag,
                output_context_id: c2,
                proposed_expansion: None,
            },
            Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job: j2,
                transition: symbiote_petri::TransitionId::const_new::<2>(),
                selected_indices: vec![0],
            },
            Command::ResumeAdmissions,
            Command::SubmitJob { job: j2, deadline_epoch_ms: None, producer_descriptor_id: None },
            Command::MarkRunning { job: j2 },
            Command::ReportSuccess {
                job: j2,
                outcome: tag,
                output_context_id: c3,
                proposed_expansion: None,
            },
            Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job: j3,
                transition: symbiote_petri::TransitionId::const_new::<3>(),
                selected_indices: vec![0],
            },
            Command::SubmitJob { job: j3, deadline_epoch_ms: None, producer_descriptor_id: None },
            Command::PauseAdmissions,
            Command::QueueSteeringGuidance { guidance: g3.clone() },
        ];
        for (idx, cmd) in cmds.into_iter().enumerate() {
            drop(
                state
                    .apply_with_contexts(
                        symbiote_event_log::Proposal::new(ev((idx + 1) as u64)?, cmd),
                        &contexts,
                    )
                    .ok()?,
            );
        }
        Some((state, contexts, g1, g2, g3))
    }

    #[test]
    fn durable_steering_and_guidance_replay_confluence_and_negative_controls() {
        use symbiote_kernel::CoordinatorSteeringState;
        use symbiote_runtime::EventLogSnapshot;

        use crate::oracle::{
            InvariantOracle, check_fingerprint_match, check_view_projection_parity,
        };

        let checked = (|| -> Option<()> {
            let (state, contexts, g1, g2, g3) = build_steering_confluence_state()?;
            let (j1, j2, j3) =
                (JobId::const_new::<1>(), JobId::const_new::<2>(), JobId::const_new::<3>());

            let snapshot = EventLogSnapshot {
                accepted: state.event_log().accepted().to_vec(),
                rejected: Vec::new(),
            };
            let report = InvariantOracle::verify_replay_confluence_with_contexts(
                &snapshot, &contexts, 42, 64,
            )
            .ok()?;
            assert_eq!(report.trials_passed, 64);
            assert!(report.distinct_linearizations >= 2);
            assert_eq!(report.fingerprint.steering_state, CoordinatorSteeringState::Paused);
            assert_eq!(report.fingerprint.pending_guidance, vec![g3.clone()]);
            assert_eq!(report.fingerprint.job_consumed_guidance.get(&j2), Some(&vec![g1, g2]));
            assert_eq!(report.fingerprint.job_consumed_guidance.get(&j1), None);
            assert_eq!(report.fingerprint.job_consumed_guidance.get(&j3), None);

            let mut bad_state = report.fingerprint.clone();
            bad_state.steering_state = CoordinatorSteeringState::Running;
            assert_eq!(
                check_fingerprint_match(&report.fingerprint, &bad_state),
                Err(OracleError::StateMismatch { field: "steering_state" })
            );
            assert_eq!(
                check_view_projection_parity(state.view(), &bad_state),
                Err(OracleError::StateMismatch { field: "steering_state" })
            );

            let mut bad_pending = report.fingerprint.clone();
            bad_pending.pending_guidance.clear();
            assert_eq!(
                check_fingerprint_match(&report.fingerprint, &bad_pending),
                Err(OracleError::StateMismatch { field: "pending_guidance" })
            );
            assert_eq!(
                check_view_projection_parity(state.view(), &bad_pending),
                Err(OracleError::StateMismatch { field: "pending_guidance" })
            );

            let mut bad_consumed = report.fingerprint.clone();
            drop(bad_consumed.job_consumed_guidance.insert(j3, vec![g3]));
            assert_eq!(
                check_fingerprint_match(&report.fingerprint, &bad_consumed),
                Err(OracleError::StateMismatch { field: "job_consumed_guidance" })
            );
            assert_eq!(
                check_view_projection_parity(state.view(), &bad_consumed),
                Err(OracleError::StateMismatch { field: "job_consumed_guidance" })
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn simulated_crash_sentinel_rejects_arbitrary_panics_and_renders_all_payloads() {
        use std::panic::{catch_unwind, resume_unwind};

        use crate::oracle::{
            SimulatedCrash, panic_payload_text, run_until_simulated_crash, simulate_crash,
        };

        assert_eq!(run_until_simulated_crash(|| 42u8), Ok(42u8));
        let crashed = run_until_simulated_crash(|| -> u8 { simulate_crash() });
        assert!(crashed.is_err());
        if let Err(token) = crashed {
            let token_copy: SimulatedCrash = token;
            assert_eq!(token, token_copy);
            assert_ne!(format!("{token:?}"), "");
        }

        // Negative control: arbitrary product panics must propagate, NEVER count as SimulatedCrash.
        let str_panic = catch_unwind(|| {
            run_until_simulated_crash(|| -> u8 { resume_unwind(Box::new("bug-str")) })
        });
        assert_eq!(
            str_panic.map_err(|payload| panic_payload_text(&*payload)),
            Err("bug-str".to_owned())
        );

        let string_panic = catch_unwind(|| {
            run_until_simulated_crash(|| -> u8 { resume_unwind(Box::new(format!("bug-{}", 99))) })
        });
        assert_eq!(
            string_panic.map_err(|payload| panic_payload_text(&*payload)),
            Err("bug-99".to_owned())
        );

        let non_string_panic = catch_unwind(|| {
            run_until_simulated_crash(|| -> u8 { resume_unwind(Box::new(123u32)) })
        });
        assert_eq!(
            non_string_panic.map_err(|payload| panic_payload_text(&*payload)),
            Err("non-string panic payload".to_owned())
        );
    }

    #[test]
    fn partial_secret_echo_and_exact_redaction_oracles_reject_partial_leaks() {
        use crate::oracle::{check_exact_redacted_format, check_no_partial_secret_echo};

        let secret = "sk-live-9f8e7d6c5b4a";
        // Clean output passes.
        assert_eq!(
            check_no_partial_secret_echo(&["clean <redacted 20 bytes>"], &[secret, "short"], 6),
            Ok(())
        );
        // Zero fragment length checks full match only.
        assert_eq!(check_no_partial_secret_echo(&["prefix sk-live"], &[secret], 0), Ok(()));
        // Negative controls: prefix, suffix, and interior slice leaks all fail closed.
        assert_eq!(
            check_no_partial_secret_echo(&["ok", "leaked sk-liv"], &[secret], 6),
            Err(OracleError::SecretEchoDetected { output_index: 1 })
        );
        assert_eq!(
            check_no_partial_secret_echo(&["full: sk-live-9f8e7d6c5b4a"], &[secret], 6),
            Err(OracleError::SecretEchoDetected { output_index: 0 })
        );
        assert_eq!(
            check_no_partial_secret_echo(&["dropped first: k-live-9f8e7d6c5b4a"], &[secret], 6),
            Err(OracleError::SecretEchoDetected { output_index: 0 })
        );
        assert_eq!(
            check_no_partial_secret_echo(&["tail 6c5b4a"], &[secret], 6),
            Err(OracleError::SecretEchoDetected { output_index: 0 })
        );

        // Exact redaction format check catches any Display or Debug drift.
        assert_eq!(
            check_exact_redacted_format(
                "<redacted 20 bytes>",
                "CommandStdin(<redacted 20 bytes>)",
                "<redacted 20 bytes>",
                "CommandStdin(<redacted 20 bytes>)",
            ),
            Ok(())
        );
        assert_eq!(
            check_exact_redacted_format(
                "k-live-9f8e7d6c5b4a",
                "CommandStdin(<redacted 20 bytes>)",
                "<redacted 20 bytes>",
                "CommandStdin(<redacted 20 bytes>)",
            ),
            Err(OracleError::SecretEchoDetected { output_index: 0 })
        );
        assert_eq!(
            check_exact_redacted_format(
                "<redacted 20 bytes>",
                "CommandStdin(k-live-9f8e7d6c5b4a)",
                "<redacted 20 bytes>",
                "CommandStdin(<redacted 20 bytes>)",
            ),
            Err(OracleError::SecretEchoDetected { output_index: 1 })
        );
    }

    #[test]
    fn enospc_probe_oracle_requires_genuine_storage_full_and_clean_recovery() {
        use symbiote_runtime::{StoreError, StoreIoErrorKind, StoreIoOp};

        use crate::oracle::{
            EnospcProbeOutcome, is_enospc_store_error, verify_enospc_probe_outcome,
        };

        let storage_full =
            StoreError::Io { op: StoreIoOp::WriteFile, kind: StoreIoErrorKind::StorageFull };
        let other_io =
            StoreError::Io { op: StoreIoOp::WriteFile, kind: StoreIoErrorKind::PermissionDenied };

        assert!(is_enospc_store_error(&storage_full));
        assert!(!is_enospc_store_error(&other_io));
        assert!(!is_enospc_store_error(&StoreError::LockHeld));

        let passing = EnospcProbeOutcome {
            full_disk_write: Err(storage_full),
            no_leftover_files: true,
            retry_after_free_ok: true,
            reopen_parity_ok: true,
        };
        assert_eq!(verify_enospc_probe_outcome(passing), Ok(()));

        // Negative controls: every single defect class must fail closed.
        assert_eq!(
            verify_enospc_probe_outcome(EnospcProbeOutcome { full_disk_write: Ok(()), ..passing }),
            Err(OracleError::StateMismatch { field: "enospc_write_succeeded_on_full_disk" })
        );
        assert_eq!(
            verify_enospc_probe_outcome(EnospcProbeOutcome {
                full_disk_write: Err(other_io),
                ..passing
            }),
            Err(OracleError::StateMismatch { field: "enospc_failed_for_non_storage_full_reason" })
        );
        assert_eq!(
            verify_enospc_probe_outcome(EnospcProbeOutcome { no_leftover_files: false, ..passing }),
            Err(OracleError::StateMismatch { field: "enospc_leftover_files_after_failure" })
        );
        assert_eq!(
            verify_enospc_probe_outcome(EnospcProbeOutcome {
                retry_after_free_ok: false,
                ..passing
            }),
            Err(OracleError::StateMismatch { field: "enospc_retry_after_free_failed" })
        );
        assert_eq!(
            verify_enospc_probe_outcome(EnospcProbeOutcome { reopen_parity_ok: false, ..passing }),
            Err(OracleError::StateMismatch { field: "enospc_reopen_parity_mismatch" })
        );
    }

    #[test]
    fn process_group_probe_and_scoped_path_leak_oracles_isolate_errors_and_unrelated_writes() {
        use std::path::PathBuf;

        use crate::oracle::{
            ProcessGroupProbeStatus, check_scoped_paths_not_created,
            classify_process_group_probe_exit, collect_absent_relative_paths,
        };

        assert_eq!(classify_process_group_probe_exit(Some(0)), Ok(ProcessGroupProbeStatus::Alive));
        assert_eq!(classify_process_group_probe_exit(Some(1)), Ok(ProcessGroupProbeStatus::Dead));
        // Negative controls: usage error (e.g. dash exit 2) or signal death NEVER reads as Dead.
        assert_eq!(
            classify_process_group_probe_exit(Some(2)),
            Err(OracleError::StateMismatch { field: "process_group_probe_error" })
        );
        assert_eq!(
            classify_process_group_probe_exit(None),
            Err(OracleError::StateMismatch { field: "process_group_probe_error" })
        );

        #[cfg(all(feature = "adapters", unix))]
        {
            use core::time::Duration;

            use crate::oracle::{
                probe_process_group_alive, probe_process_group_alive_with_timeout,
            };

            // Missing shell fails closed with spawn error instead of Dead.
            assert_eq!(
                probe_process_group_alive("/nonexistent-symbiote-probe-shell", 0),
                Err(OracleError::StateMismatch { field: "process_group_probe_spawn" })
            );
            // POSIX `kill -0 -0` checks our own process group and reports Alive.
            assert_eq!(probe_process_group_alive("/bin/sh", 0), Ok(ProcessGroupProbeStatus::Alive));
            // Exit status 1 reports Dead.
            let false_bin = if std::path::Path::new("/usr/bin/false").exists() {
                "/usr/bin/false"
            } else {
                "/bin/false"
            };
            assert_eq!(probe_process_group_alive(false_bin, 0), Ok(ProcessGroupProbeStatus::Dead));
            // Bounded deadline kills and rejects a slow/hanging probe helper instead of blocking.
            assert_eq!(
                probe_process_group_alive_with_timeout("/bin/sh", 0, Duration::ZERO),
                Err(OracleError::StateMismatch { field: "process_group_probe_timeout" })
            );
        }

        // Scoped path-leak checks ignore unrelated existing paths and catch targeted creations.
        let pid = std::process::id();
        let target_rel = format!("symbiote-sim-nonexistent-scoped-{pid}.tmp");
        let argv = vec![
            "   ".to_owned(),
            format!("--state-dir={target_rel}"),
            "/absolute/ignored/path".to_owned(),
        ];
        let absent = collect_absent_relative_paths(&argv);
        assert!(absent.contains(&PathBuf::from(&target_rel)));
        assert_eq!(check_scoped_paths_not_created(&absent), Ok(()));

        // Negative control: creating a tracked path in temp_dir triggers failure without touching workspace.
        let leak_path = std::env::temp_dir().join(format!("symbiote-sim-scoped-leak-{pid}.tmp"));
        drop(std::fs::remove_file(&leak_path));
        assert_eq!(check_scoped_paths_not_created(std::slice::from_ref(&leak_path)), Ok(()));
        let created = std::fs::write(&leak_path, b"leak");
        assert!(created.is_ok());
        assert_eq!(
            check_scoped_paths_not_created(std::slice::from_ref(&leak_path)),
            Err(OracleError::StateMismatch { field: "scoped_path_leaked_outside_scratch" })
        );
        drop(std::fs::remove_file(&leak_path));
    }
}

mod check_session_context_invariants {
    use symbiote_atlas::sequence;
    use symbiote_context::ContextId;
    use symbiote_event_log::{EventId, Proposal};
    use symbiote_kernel::{CapabilityId, Command, ExecutionState, SessionId};
    use symbiote_petri::GuardTag;

    use crate::check_session_context_invariants;

    #[test]
    fn passes_for_empty_and_multi_session_execution_views() {
        let checked = (|| -> Option<()> {
            let mut state = ExecutionState::new();
            assert_eq!(check_session_context_invariants(state.view()), Ok(()));

            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let g = GuardTag::const_new::<1>();
            drop(
                state
                    .apply(Proposal::new(
                        EventId::try_new(1, 1).ok()?,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf.clone(),
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: g,
                            run_salt: None,
                        },
                    ))
                    .ok()?,
            );
            drop(
                state
                    .apply(Proposal::new(
                        EventId::try_new(1, 2).ok()?,
                        Command::StartSession {
                            session: SessionId::const_new::<2>(),
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<2>(),
                            entry_outcome: g,
                            run_salt: None,
                        },
                    ))
                    .ok()?,
            );
            assert_eq!(check_session_context_invariants(state.view()), Ok(()));

            // Two concurrent sessions both materialize T1 and propose splices:
            // rev 2 splices structurally, rev 3 creates an isolated scope continuation.
            let j1 = symbiote_kernel::JobId::const_new::<1>();
            let j2 = symbiote_kernel::JobId::const_new::<2>();
            let exp_wf = sequence(vec![CapabilityId::const_new::<9>()]).ok()?;
            let steps = [
                Command::CreateJob {
                    scope: symbiote_kernel::ROOT_SCOPE_ID,
                    job: j1,
                    transition: symbiote_petri::TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                },
                Command::CreateJob {
                    scope: symbiote_kernel::ROOT_SCOPE_ID,
                    job: j2,
                    transition: symbiote_petri::TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                },
                Command::SubmitJob {
                    job: j1,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                },
                Command::MarkRunning { job: j1 },
                Command::ReportSuccess {
                    job: j1,
                    outcome: g,
                    output_context_id: ContextId::const_new::<1>(),
                    proposed_expansion: Some(exp_wf.clone()),
                },
                Command::SubmitJob {
                    job: j2,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                },
                Command::MarkRunning { job: j2 },
                Command::ReportSuccess {
                    job: j2,
                    outcome: g,
                    output_context_id: ContextId::const_new::<2>(),
                    proposed_expansion: Some(exp_wf),
                },
                Command::AdmitSplice {
                    scope: symbiote_kernel::ROOT_SCOPE_ID,
                    source_result_event: EventId::try_new(1, 7).ok()?,
                    new_revision: symbiote_kernel::RevisionId::const_new::<2>(),
                },
                Command::AdmitSplice {
                    scope: symbiote_kernel::ROOT_SCOPE_ID,
                    source_result_event: EventId::try_new(1, 10).ok()?,
                    new_revision: symbiote_kernel::RevisionId::const_new::<3>(),
                },
            ];
            for (idx, cmd) in steps.into_iter().enumerate() {
                let seq = u64::try_from(idx + 3).ok()?;
                drop(state.apply(Proposal::new(EventId::try_new(1, seq).ok()?, cmd)).ok()?);
                assert_eq!(check_session_context_invariants(state.view()), Ok(()));
            }
            assert_eq!(state.view().scope_continuations(symbiote_kernel::ROOT_SCOPE_ID).len(), 1);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn audit_detects_every_multi_session_violation() {
        use std::collections::BTreeMap;

        use symbiote_kernel::{
            CoordinatorSteeringState, SessionLateNotificationCount, SessionRecord, SessionStatus,
        };

        use super::super::{OracleError, SessionContextAudit, verify_session_context_audit};

        let s1 = SessionId::const_new::<1>();
        let s2 = SessionId::const_new::<2>();
        let c1 = ContextId::const_new::<1>();
        let c2 = ContextId::const_new::<2>();
        let c9 = ContextId::const_new::<9>();
        let checked = (|| -> Option<()> {
            let rec1 = SessionRecord {
                session_id: s1,
                status: SessionStatus::Active,
                initial_context_id: c1,
                head: c2,
                start_event: EventId::try_new(1, 1).ok()?,
                run_salt: None,
                steering_state: CoordinatorSteeringState::Running,
                late_notification_count: SessionLateNotificationCount::ZERO,
            };
            let mut base_owners = BTreeMap::new();
            let _ = base_owners.insert(c1, s1);
            let _ = base_owners.insert(c2, s1);
            let base = SessionContextAudit {
                sessions: vec![rec1],
                context_owners: base_owners,
                head_lookups: vec![(s1, c2, Some((s1, c2)))],
                marking_tokens: vec![(Some(s1), c2)],
                job_tokens: vec![(s1, c1)],
            };
            assert_eq!(verify_session_context_audit(&base), Ok(()));

            let mut bad = base.clone();
            let _ = bad.context_owners.insert(c1, s2);
            assert_eq!(
                verify_session_context_audit(&bad),
                Err(OracleError::StateMismatch { field: "session_initial_context_owner" })
            );

            let mut bad = base.clone();
            let _ = bad.context_owners.insert(c2, s2);
            assert_eq!(
                verify_session_context_audit(&bad),
                Err(OracleError::StateMismatch { field: "session_head_context_owner" })
            );

            let mut bad = base.clone();
            bad.head_lookups = vec![(s1, c2, None)];
            assert_eq!(
                verify_session_context_audit(&bad),
                Err(OracleError::StateMismatch { field: "session_head_reverse_lookup" })
            );

            let mut bad = base.clone();
            let _ = bad.context_owners.insert(c9, s2);
            assert_eq!(
                verify_session_context_audit(&bad),
                Err(OracleError::StateMismatch { field: "dangling_context_owner" })
            );

            let mut bad = base.clone();
            bad.marking_tokens = vec![(Some(s1), c9)];
            assert_eq!(
                verify_session_context_audit(&bad),
                Err(OracleError::StateMismatch { field: "unowned_marking_token" })
            );

            let mut bad = base.clone();
            bad.marking_tokens = vec![(Some(s2), c2)];
            assert_eq!(
                verify_session_context_audit(&bad),
                Err(OracleError::StateMismatch { field: "scope_session_mismatch" })
            );

            let mut bad = base;
            bad.job_tokens = vec![(s2, c1)];
            assert_eq!(
                verify_session_context_audit(&bad),
                Err(OracleError::StateMismatch { field: "job_token_session_mismatch" })
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn projection_detects_multi_session_mismatches() {
        use std::collections::BTreeMap;

        use symbiote_kernel::{
            CoordinatorSteeringState, SessionLateNotificationCount, SessionRecord, SessionStatus,
            SteeringGuidance,
        };

        use super::super::{
            OracleError, StateFingerprint, check_fingerprint_match,
            verify_view_projection_against_facts,
        };

        let s1 = SessionId::const_new::<1>();
        let c1 = ContextId::const_new::<1>();
        let c2 = ContextId::const_new::<2>();
        let checked = (|| -> Option<()> {
            let rec1 = SessionRecord {
                session_id: s1,
                status: SessionStatus::Active,
                initial_context_id: c1,
                head: c2,
                start_event: EventId::try_new(1, 1).ok()?,
                run_salt: None,
                steering_state: CoordinatorSteeringState::Running,
                late_notification_count: SessionLateNotificationCount::ZERO,
            };
            let state = ExecutionState::new();
            let fp_a = StateFingerprint::from_view(&state.view());
            let mut fp_b = fp_a.clone();
            let g = SteeringGuidance::try_new("note".to_owned()).ok()?;
            drop(fp_b.session_pending_guidance.insert(s1, vec![g]));
            assert_eq!(
                check_fingerprint_match(&fp_a, &fp_b),
                Err(OracleError::StateMismatch { field: "session_pending_guidance" })
            );
            assert_eq!(
                verify_view_projection_against_facts(
                    &[],
                    &fp_b,
                    &BTreeMap::new(),
                    &BTreeMap::new()
                ),
                Err(OracleError::StateMismatch { field: "session_pending_guidance" })
            );

            let mut fp_c = fp_a.clone();
            let _ = fp_c.context_owners.insert(c1, s1);
            assert_eq!(
                verify_view_projection_against_facts(
                    &[],
                    &fp_c,
                    &BTreeMap::new(),
                    &BTreeMap::new()
                ),
                Err(OracleError::StateMismatch { field: "context_owners" })
            );

            let mut fp_d = fp_a;
            let _ = fp_d.sessions.insert(s1, rec1);
            assert_eq!(
                verify_view_projection_against_facts(
                    &[],
                    &fp_d,
                    &BTreeMap::new(),
                    &BTreeMap::new()
                ),
                Err(OracleError::StateMismatch { field: "sessions" })
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fact_derived_projection_ignores_orphan_facts() {
        use symbiote_event_log::EventLog;
        use symbiote_kernel::{
            Fact, FailureKind, JobId, KernelToken, ROOT_SCOPE_ID, RetrySafetyEvidence,
            RetryWitnessId, RevisionId, ScopeInstanceId,
        };
        use symbiote_petri::{PortKind, TransitionId};

        use super::super::FactDerivedProjection;

        let s1 = SessionId::const_new::<1>();
        let c1 = ContextId::const_new::<1>();
        let c2 = ContextId::const_new::<2>();
        let c9 = ContextId::const_new::<9>();
        let checked = (|| -> Option<()> {
            let mut log = EventLog::new();
            let orphan_tok =
                KernelToken::new(EventId::try_new(1, 1).ok()?, c9, GuardTag::const_new::<1>());
            let orphan_facts = [
                Fact::SessionCompleted { session: s1, head_context_id: c1, causes: Vec::new() },
                Fact::ContextUpdated {
                    session: s1,
                    previous_head: c1,
                    context_id: c2,
                    causes: Vec::new(),
                },
                Fact::JobCreated {
                    scope: ROOT_SCOPE_ID,
                    revision: RevisionId::const_new::<1>(),
                    job: JobId::const_new::<1>(),
                    transition: TransitionId::const_new::<1>(),
                    input_tokens: Vec::new(),
                    causes: Vec::new(),
                },
                Fact::JobCreated {
                    scope: ROOT_SCOPE_ID,
                    revision: RevisionId::const_new::<1>(),
                    job: JobId::const_new::<3>(),
                    transition: TransitionId::const_new::<1>(),
                    input_tokens: vec![(PortKind::Dependency, orphan_tok)],
                    causes: Vec::new(),
                },
                Fact::CompositeEntered {
                    parent_scope: ROOT_SCOPE_ID,
                    parent_revision: RevisionId::const_new::<1>(),
                    child_scope: ScopeInstanceId::const_new::<2>(),
                    transition: TransitionId::const_new::<1>(),
                    consumed_tokens: Vec::new(),
                    entry_context_id: c1,
                    entry_outcome: GuardTag::const_new::<1>(),
                    causes: Vec::new(),
                },
                Fact::CompositeEntered {
                    parent_scope: ROOT_SCOPE_ID,
                    parent_revision: RevisionId::const_new::<1>(),
                    child_scope: ScopeInstanceId::const_new::<3>(),
                    transition: TransitionId::const_new::<1>(),
                    consumed_tokens: vec![orphan_tok],
                    entry_context_id: c1,
                    entry_outcome: GuardTag::const_new::<1>(),
                    causes: Vec::new(),
                },
                Fact::LateNotificationRecorded {
                    job: JobId::const_new::<1>(),
                    detail: "late".to_owned(),
                    causes: Vec::new(),
                },
                Fact::RetryEvidenceRecorded {
                    job: JobId::const_new::<1>(),
                    evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
                    causes: Vec::new(),
                },
                Fact::JobSucceeded {
                    job: JobId::const_new::<1>(),
                    outcome: GuardTag::const_new::<1>(),
                    output_context_id: c2,
                    proposed_expansion: None,
                    causes: Vec::new(),
                },
                Fact::JobRetried {
                    superseded: JobId::const_new::<1>(),
                    replacement: JobId::const_new::<2>(),
                    evidence_event: EventId::try_new(1, 6).ok()?,
                    causes: Vec::new(),
                },
                Fact::JobFailed {
                    job: JobId::const_new::<2>(),
                    reason: FailureKind::ValidationRejected,
                    causes: Vec::new(),
                },
            ];
            for (idx, fact) in orphan_facts.into_iter().enumerate() {
                let seq = u64::try_from(idx + 1).ok()?;
                drop(log.restore_accepted(EventId::try_new(1, seq).ok()?, fact).ok()?);
            }
            let proj = FactDerivedProjection::from_accepted(log.accepted());
            assert_eq!(proj.sessions.len(), 0);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}
