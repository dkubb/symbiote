use symbiote_context::ContextId;
use symbiote_event_log::{CausalDepth, EventId};
use symbiote_kernel::{
    CapabilityId, Command, CreatedJobSummary, INITIAL_REVISION_ID, JobId, KernelToken,
    ROOT_SCOPE_ID, ScopeInstanceId, SessionId, UnmatchedDataToken,
};
use symbiote_petri::{GuardTag, PlaceId, TransitionId};

use symbiote_scheduler::{
    AdmissionCount, BlockedCounts, CapabilityPriorityRanker, Capacity, CausalFifoRanker,
    CreatedJobCount, DiagnosisDisposition, DispositionKind, MAX_SELECTED_BATCH, Ranker,
    SchedulerPolicy, SelectedBatch, SelectedBatchError, SessionDisposition, SessionPriorityRanker,
    UnmatchedTokenBatch, UnmatchedTokenBatchError, plan_diagnosis, plan_session_submissions,
    plan_submissions, rank_created_jobs, verify_ranked_prefix,
};

#[path = "../common/plan_test_support.rs"]
mod common_support;
#[path = "plan_test_support.rs"]
mod unit_support;

use common_support::{
    apply_all, build_parallel_state, build_ready_work_state, single_atomic_workflow,
};
use unit_support::{build_enlarged_created_state, guarded_with_sibling};

fn summary(job_id: u64, capability: u16, depth: u16) -> CreatedJobSummary {
    let job_res = JobId::try_from_u64(job_id);
    assert!(job_res.is_some(), "invalid test JobId({job_id})");
    let cap_res = CapabilityId::try_from_u16(capability);
    assert!(cap_res.is_some(), "invalid test CapabilityId({capability})");
    let depth_res = CausalDepth::try_new(depth);
    assert!(depth_res.is_ok(), "invalid test CausalDepth({depth}): {depth_res:?}");
    CreatedJobSummary {
        job_id: job_res.unwrap_or(JobId::const_new::<1>()),
        session_id: symbiote_kernel::SessionId::const_new::<1>(),
        scope: ROOT_SCOPE_ID,
        revision: INITIAL_REVISION_ID,
        transition: TransitionId::const_new::<1>(),
        capability: cap_res.unwrap_or(CapabilityId::const_new::<1>()),
        causal_depth: match depth_res {
            Ok(d) => d,
            Err(_) => CausalDepth::ZERO,
        },
    }
}

struct ReverseCapabilityRanker;

impl Ranker for ReverseCapabilityRanker {
    type Key = core::cmp::Reverse<CapabilityId>;

    fn rank(&self, job: &CreatedJobSummary) -> Self::Key {
        core::cmp::Reverse(job.capability)
    }
}

mod selected_batch {
    use super::*;

    #[test]
    fn validates_non_empty_bounds_uniqueness_and_conversions() {
        assert_eq!(SelectedBatch::try_new(Vec::new()), Err(SelectedBatchError::Empty));
        assert!(SelectedBatchError::Empty.to_string().contains("at least one"));

        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        assert_eq!(
            SelectedBatch::try_new(vec![j1, j1]),
            Err(SelectedBatchError::DuplicateJobId(j1))
        );
        assert!(SelectedBatchError::DuplicateJobId(j1).to_string().contains("duplicate"));

        let oversized: Vec<JobId> =
            (1u64..=(MAX_SELECTED_BATCH as u64 + 1)).filter_map(JobId::try_from_u64).collect();
        assert_eq!(
            SelectedBatch::try_new(oversized),
            Err(SelectedBatchError::TooMany {
                count: MAX_SELECTED_BATCH + 1,
                max: MAX_SELECTED_BATCH,
            })
        );
        assert!(
            SelectedBatchError::TooMany { count: 1025, max: 1024 }
                .to_string()
                .contains("exceeds maximum")
        );

        let batch = SelectedBatch::try_new(vec![j2, j1]);
        assert!(batch.is_ok());
        if let Ok(batch) = batch {
            assert_eq!(&*batch, &[j2, j1]);
            assert_eq!(batch.as_slice(), &[j2, j1]);
            assert_eq!(batch.as_ref(), &[j2, j1]);
            let borrowed: Vec<JobId> = (&batch).into_iter().copied().collect();
            assert_eq!(borrowed, vec![j2, j1]);
            let owned_iter: Vec<JobId> = batch.clone().into_iter().collect();
            assert_eq!(owned_iter, vec![j2, j1]);
            assert_eq!(batch.into_vec(), vec![j2, j1]);
        }
    }
}

mod unmatched_token_batch {
    use super::*;

    #[test]
    fn validates_non_empty_slot_uniqueness_and_conversions() {
        assert_eq!(UnmatchedTokenBatch::try_new(Vec::new()), Err(UnmatchedTokenBatchError::Empty));
        assert!(UnmatchedTokenBatchError::Empty.to_string().contains("at least one"));

        if let Ok(eid) = EventId::try_new(1, 1) {
            let tok0 = UnmatchedDataToken {
                session_id: symbiote_kernel::SessionId::const_new::<1>(),
                scope: ROOT_SCOPE_ID,
                place: PlaceId::const_new::<1>(),
                token_index: 0,
                token: KernelToken::new(
                    eid,
                    ContextId::const_new::<1>(),
                    GuardTag::const_new::<1>(),
                ),
            };
            let tok1 = UnmatchedDataToken { token_index: 1, ..tok0 };
            let dup_err = UnmatchedTokenBatch::try_new(vec![tok0, tok0]);
            assert_eq!(dup_err, Err(UnmatchedTokenBatchError::DuplicateToken(tok0)));
            if let Err(err) = dup_err {
                assert!(err.to_string().contains("repeats unmatched token"));
            }

            let batch = UnmatchedTokenBatch::try_new(vec![tok0, tok1]);
            assert!(batch.is_ok());
            if let Ok(batch) = batch {
                assert_eq!(batch.as_slice(), &[tok0, tok1]);
                assert_eq!(batch.as_ref(), &[tok0, tok1]);
                let borrowed: Vec<UnmatchedDataToken> = (&batch).into_iter().copied().collect();
                assert_eq!(borrowed, vec![tok0, tok1]);
                let owned_iter: Vec<UnmatchedDataToken> = batch.clone().into_iter().collect();
                assert_eq!(owned_iter, vec![tok0, tok1]);
                assert_eq!(batch.into_vec(), vec![tok0, tok1]);
            }
        }
    }
}

mod session_disposition {
    use super::*;

    mod kind {
        use super::*;

        #[test]
        fn maps_every_variant_to_matching_disposition_kind() {
            let selected_batch = SelectedBatch::try_new(vec![JobId::const_new::<1>()]);
            let blocked_counts = BlockedCounts::try_new(
                AdmissionCount::const_new::<1>(),
                CreatedJobCount::const_new::<2>(),
            );
            let checked =
                EventId::try_new(1, 1).ok().zip(blocked_counts.ok()).zip(selected_batch.ok()).map(
                    |((eid, counts), batch)| {
                        let selected = SessionDisposition::Selected(batch);
                        assert_eq!(selected.kind(), DispositionKind::Selected);
                        let blocked = SessionDisposition::Blocked(counts);
                        assert_eq!(blocked.kind(), DispositionKind::Blocked);
                        let tok = UnmatchedDataToken {
                            session_id: symbiote_kernel::SessionId::const_new::<1>(),
                            scope: ROOT_SCOPE_ID,
                            place: PlaceId::const_new::<1>(),
                            token_index: 0,
                            token: KernelToken::new(
                                eid,
                                ContextId::const_new::<1>(),
                                GuardTag::const_new::<1>(),
                            ),
                        };
                        if let Ok(stuck_batch) = UnmatchedTokenBatch::try_new(vec![tok]) {
                            let stuck = SessionDisposition::Stuck(stuck_batch);
                            assert_eq!(stuck.kind(), DispositionKind::Stuck);
                        }
                    },
                );
            assert_eq!(checked, Some(()));
            assert_eq!(SessionDisposition::Waiting.kind(), DispositionKind::Waiting);
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_for_all_variants_and_rejects_empty_or_duplicate_batches() {
        let blocked = BlockedCounts::try_new(
            AdmissionCount::const_new::<1>(),
            CreatedJobCount::const_new::<3>(),
        )
        .ok();
        let selected = SelectedBatch::try_new(vec![JobId::const_new::<2>()]).ok();
        let tok = EventId::try_new(1, 1).ok().map(|eid| UnmatchedDataToken {
            session_id: symbiote_kernel::SessionId::const_new::<1>(),
            scope: ROOT_SCOPE_ID,
            place: PlaceId::const_new::<1>(),
            token_index: 0,
            token: KernelToken::new(eid, ContextId::const_new::<1>(), GuardTag::const_new::<1>()),
        });
        let stuck = tok.and_then(|t| UnmatchedTokenBatch::try_new(vec![t]).ok());

        let checked = blocked.zip(selected).zip(stuck).map(|((counts, sel), st)| {
            let cases = [
                SessionDisposition::Selected(sel),
                SessionDisposition::Blocked(counts),
                SessionDisposition::Stuck(st),
                SessionDisposition::Waiting,
            ];
            for case in cases {
                let round_tripped = serde_json::to_string(&case)
                    .ok()
                    .and_then(|json| serde_json::from_str::<SessionDisposition>(&json).ok());
                assert_eq!(round_tripped, Some(case));
            }
        });
        assert_eq!(checked, Some(()));

        // Standalone Serde holes from Astra audit must fail closed.
        assert!(serde_json::from_str::<SelectedBatch>("123").is_err());
        assert!(serde_json::from_str::<UnmatchedTokenBatch>("123").is_err());
        assert!(serde_json::from_str::<SessionDisposition>(r#"{"Selected":[]}"#).is_err());
        assert!(serde_json::from_str::<SessionDisposition>(r#"{"Selected":[1,1]}"#).is_err());
        assert!(serde_json::from_str::<SessionDisposition>(r#"{"Stuck":[]}"#).is_err());
        if let Some(t) = tok
            && let Ok(dup_wire) = serde_json::to_string(&serde_json::json!({ "Stuck": [t, t] }))
        {
            assert!(serde_json::from_str::<SessionDisposition>(&dup_wire).is_err());
        }
    }
}

mod rank_created_jobs {
    use super::*;

    #[test]
    fn returns_empty_vec_for_empty_slice() {
        assert_eq!(rank_created_jobs(&[], &CausalFifoRanker), Vec::new());
    }

    #[test]
    fn breaks_ties_by_causal_depth_then_job_id_regardless_of_input_order() {
        let j1 = summary(10, 5, 2);
        let j2 = summary(4, 2, 1);
        let j3 = summary(2, 9, 1);
        let j4 = summary(7, 1, 2);
        let expected = vec![j3.job_id, j2.job_id, j4.job_id, j1.job_id];

        assert_eq!(rank_created_jobs(&[j1, j2, j3, j4], &CausalFifoRanker), expected);
        assert_eq!(rank_created_jobs(&[j4, j3, j2, j1], &CausalFifoRanker), expected);
        assert_eq!(rank_created_jobs(&[j2, j1, j4, j3], &CausalFifoRanker), expected);
    }

    #[test]
    fn orders_by_ranker_key_before_causal_depth_and_job_id() {
        let j1 = summary(1, 3, 0);
        let j2 = summary(5, 1, 4);
        let j3 = summary(2, 1, 4);
        let j4 = summary(9, 1, 2);

        assert_eq!(
            rank_created_jobs(&[j1, j2, j3, j4], &CapabilityPriorityRanker),
            vec![j4.job_id, j3.job_id, j2.job_id, j1.job_id]
        );
        assert_eq!(
            rank_created_jobs(&[j1, j2, j3, j4], &ReverseCapabilityRanker),
            vec![j1.job_id, j4.job_id, j3.job_id, j2.job_id]
        );
    }

    #[test]
    fn preserves_all_six_jobs_without_truncation() {
        let jobs = [
            summary(6, 3, 2),
            summary(5, 1, 2),
            summary(4, 4, 1),
            summary(3, 2, 1),
            summary(2, 5, 0),
            summary(1, 2, 0),
        ];
        assert_eq!(
            rank_created_jobs(&jobs, &CausalFifoRanker),
            vec![
                jobs[5].job_id,
                jobs[4].job_id,
                jobs[3].job_id,
                jobs[2].job_id,
                jobs[1].job_id,
                jobs[0].job_id,
            ]
        );
        assert_eq!(
            rank_created_jobs(&jobs, &CapabilityPriorityRanker),
            vec![
                jobs[1].job_id,
                jobs[5].job_id,
                jobs[3].job_id,
                jobs[0].job_id,
                jobs[2].job_id,
                jobs[4].job_id,
            ]
        );
    }

    #[test]
    fn resolves_rank_depth_job_id_and_equal_entry_comparisons() {
        let rank_low = summary(2, 1, 1);
        let rank_high = summary(1, 2, 0);
        assert_eq!(
            rank_created_jobs(&[rank_high, rank_low], &CapabilityPriorityRanker),
            vec![rank_low.job_id, rank_high.job_id]
        );
        assert_eq!(
            rank_created_jobs(&[rank_low, rank_high], &CapabilityPriorityRanker),
            vec![rank_low.job_id, rank_high.job_id]
        );

        let depth_low = summary(2, 1, 0);
        let depth_high = summary(1, 1, 1);
        assert_eq!(
            rank_created_jobs(&[depth_high, depth_low], &CapabilityPriorityRanker),
            vec![depth_low.job_id, depth_high.job_id]
        );
        assert_eq!(
            rank_created_jobs(&[depth_low, depth_high], &CapabilityPriorityRanker),
            vec![depth_low.job_id, depth_high.job_id]
        );

        let id_low = summary(1, 1, 1);
        let id_high = summary(2, 1, 1);
        assert_eq!(
            rank_created_jobs(&[id_high, id_low], &CapabilityPriorityRanker),
            vec![id_low.job_id, id_high.job_id]
        );
        assert_eq!(
            rank_created_jobs(&[id_low, id_high], &CapabilityPriorityRanker),
            vec![id_low.job_id, id_high.job_id]
        );

        assert_eq!(
            rank_created_jobs(&[id_low, id_low], &CapabilityPriorityRanker),
            vec![id_low.job_id, id_low.job_id]
        );
    }
}

mod plan_submissions {
    use super::*;

    #[test]
    fn selects_ranked_prefix_and_blocks_at_capacity() {
        let checked = build_parallel_state(3, 0)
            .zip(build_parallel_state(3, 1))
            .zip(build_parallel_state(3, 2))
            .map(|((zero_admitted, one_admitted), two_admitted)| {
                let fifo_cap2 = SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker);
                assert_eq!(
                    Ok(plan_submissions(&zero_admitted.view(), &fifo_cap2)),
                    SelectedBatch::try_new(vec![JobId::const_new::<2>(), JobId::const_new::<3>(),])
                        .map(SessionDisposition::Selected)
                );

                // Branch capabilities are descending: J2=cap 4, J3=cap 3, J4=cap 2.
                let cap_prio_2 =
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CapabilityPriorityRanker);
                assert_eq!(
                    Ok(plan_submissions(&zero_admitted.view(), &cap_prio_2)),
                    SelectedBatch::try_new(vec![JobId::const_new::<4>(), JobId::const_new::<3>(),])
                        .map(SessionDisposition::Selected)
                );
                assert_eq!(
                    Ok(plan_submissions(&one_admitted.view(), &cap_prio_2)),
                    SelectedBatch::try_new(vec![JobId::const_new::<4>()])
                        .map(SessionDisposition::Selected)
                );
                assert_eq!(
                    Ok(plan_submissions(&two_admitted.view(), &cap_prio_2)),
                    BlockedCounts::try_new(
                        AdmissionCount::const_new::<2>(),
                        CreatedJobCount::const_new::<1>(),
                    )
                    .map(SessionDisposition::Blocked)
                );
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn classifies_unstarted_as_waiting_and_unmatched_as_stuck() {
        let policy = SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker);
        let checked =
            build_ready_work_state(0).zip(build_ready_work_state(1)).map(|(empty, stuck_state)| {
                assert_eq!(plan_submissions(&empty.view(), &policy), SessionDisposition::Waiting);
                let disp = plan_submissions(&stuck_state.view(), &policy);
                assert_eq!(disp.kind(), DispositionKind::Stuck);
                assert!(matches!(disp, SessionDisposition::Stuck(tokens) if tokens.len() == 1));
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn classifies_multiple_unmatched_guarded_tokens_as_stuck_preserving_all_tokens() {
        use symbiote_petri::{InputPort, PetriNet, Transition, WorkflowNet};
        // Fork emits 2 tokens onto p2 and p3 whose outgoing transitions only accept guard 99,
        // leaving 2 distinct unmatched guarded tokens across p2 and p3 with zero ready work.
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let p5 = PlaceId::const_new::<5>();
        let p6 = PlaceId::const_new::<6>();
        let wf = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p3],
            CapabilityId::const_new::<1>(),
        )
        .ok()
        .zip(
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, Some(GuardTag::const_new::<99>()))],
                vec![p4],
                CapabilityId::const_new::<2>(),
            )
            .ok(),
        )
        .zip(
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, Some(GuardTag::const_new::<99>()))],
                vec![p5],
                CapabilityId::const_new::<3>(),
            )
            .ok()
            .zip(
                Transition::try_atomic(
                    TransitionId::const_new::<4>(),
                    vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                    vec![p6],
                    CapabilityId::const_new::<4>(),
                )
                .ok(),
            ),
        )
        .and_then(|((t1, t2), (t3, t4))| {
            PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t1, t2, t3, t4]).ok()
        })
        .and_then(|net| WorkflowNet::try_new(net, p1, p6, Vec::new()).ok());

        let state = wf.and_then(|workflow| {
            let ctx = ContextId::const_new::<1>();
            let tag = GuardTag::const_new::<1>();
            apply_all(vec![
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow,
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
            ])
        });
        assert!(state.is_some());
        if let Some(stuck_state) = state {
            let policy = SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker);
            let disp = plan_submissions(&stuck_state.view(), &policy);
            assert_eq!(disp.kind(), DispositionKind::Stuck);
            if let SessionDisposition::Stuck(tokens) = disp {
                assert_eq!(tokens.len(), 2);
                assert_eq!(tokens[0].place, p2);
                assert_eq!(tokens[1].place, p3);
            }
        }
    }

    #[test]
    fn suppresses_stuck_when_atomic_transition_or_expansion_is_ready() {
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let policy = SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker);
        let base_cmds = |workflow| {
            vec![
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow,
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
            ]
        };

        let checked = guarded_with_sibling(false)
            .zip(single_atomic_workflow(CapabilityId::const_new::<8>(), None))
            .and_then(|(wf, exp)| {
                let mut exp_cmds = base_cmds(wf.clone());
                exp_cmds.extend([
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<2>(),
                        transition: TransitionId::const_new::<3>(),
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
                        output_context_id: ctx,
                        proposed_expansion: Some(exp),
                    },
                ]);
                apply_all(base_cmds(wf)).zip(apply_all(exp_cmds))
            })
            .map(|(ready_atomic, pending_exp)| {
                assert_eq!(ready_atomic.view().unmatched_guarded_tokens().len(), 1);
                assert_eq!(ready_atomic.view().ready_atomic_transitions().len(), 1);
                assert_eq!(
                    plan_submissions(&ready_atomic.view(), &policy),
                    SessionDisposition::Waiting
                );

                assert_eq!(pending_exp.view().unmatched_guarded_tokens().len(), 1);
                assert_eq!(pending_exp.view().ready_atomic_transitions().len(), 0);
                assert_eq!(pending_exp.view().ready_composite_entries().len(), 0);
                assert_eq!(pending_exp.view().ready_composite_exits().len(), 0);
                assert_eq!(pending_exp.view().pending_expansions().len(), 1);
                assert_eq!(
                    plan_submissions(&pending_exp.view(), &policy),
                    SessionDisposition::Waiting
                );
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn suppresses_stuck_when_composite_entry_or_exit_is_ready() {
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let policy = SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker);
        let child_scope = ScopeInstanceId::const_new::<2>();
        let base_cmds = |workflow| {
            vec![
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow,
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
            ]
        };

        let checked = guarded_with_sibling(true)
            .and_then(|wf| {
                let mut exit_cmds = base_cmds(wf.clone());
                exit_cmds.extend([
                    Command::EnterComposite {
                        parent_scope: ROOT_SCOPE_ID,
                        child_scope,
                        transition: TransitionId::const_new::<3>(),
                        selected_indices: vec![0],
                        entry_context_id: ctx,
                    },
                    Command::CreateJob {
                        scope: child_scope,
                        job: JobId::const_new::<2>(),
                        transition: TransitionId::const_new::<1>(),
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
                        output_context_id: ctx,
                        proposed_expansion: None,
                    },
                ]);
                apply_all(base_cmds(wf)).zip(apply_all(exit_cmds))
            })
            .map(|(ready_entry, ready_exit)| {
                assert_eq!(ready_entry.view().unmatched_guarded_tokens().len(), 1);
                assert_eq!(ready_entry.view().ready_atomic_transitions().len(), 0);
                assert_eq!(ready_entry.view().ready_composite_entries().len(), 1);
                assert_eq!(
                    plan_submissions(&ready_entry.view(), &policy),
                    SessionDisposition::Waiting
                );

                assert_eq!(ready_exit.view().unmatched_guarded_tokens().len(), 1);
                assert_eq!(ready_exit.view().ready_atomic_transitions().len(), 0);
                assert_eq!(ready_exit.view().ready_composite_entries().len(), 0);
                assert_eq!(ready_exit.view().ready_composite_exits().len(), 1);
                assert_eq!(
                    plan_submissions(&ready_exit.view(), &policy),
                    SessionDisposition::Waiting
                );
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn preserves_exact_blocked_counts_at_max_event_capacity() {
        assert!(symbiote_event_log::EventCapacity::try_from_usize(65_537).is_none());
        let checked = build_enlarged_created_state(60_000).map(|state| {
            let policy = SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker);
            let disposition = plan_submissions(&state.view(), &policy);
            assert!(matches!(
                disposition,
                SessionDisposition::Blocked(counts)
                    if counts.admitted().as_usize() == 1
                        && counts.queued().as_usize() == 59_999
            ));
        });
        assert_eq!(checked, Some(()));
    }
}

mod verify_ranked_prefix {
    use super::*;

    #[test]
    fn accepts_valid_prefixes_and_rejects_skips_reorders_duplicates_and_overflow() {
        let checked = build_parallel_state(3, 0).zip(build_parallel_state(3, 2)).map(
            |(zero_admitted, two_admitted)| {
                // Under CapabilityPriorityRanker, ranked order is [J4, J3, J2].
                let cap2 =
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CapabilityPriorityRanker);
                let view = zero_admitted.view();
                let j2 = JobId::const_new::<2>();
                let j3 = JobId::const_new::<3>();
                let j4 = JobId::const_new::<4>();
                let unknown = JobId::const_new::<99>();

                // Valid prefixes within capacity 2.
                assert!(verify_ranked_prefix(&view, &cap2, &[]));
                assert!(verify_ranked_prefix(&view, &cap2, &[j4]));
                assert!(verify_ranked_prefix(&view, &cap2, &[j4, j3]));

                // Over capacity (len 3 > cap 2).
                assert!(!verify_ranked_prefix(&view, &cap2, &[j4, j3, j2]));
                // Skips highest-ranked J4.
                assert!(!verify_ranked_prefix(&view, &cap2, &[j3]));
                assert!(!verify_ranked_prefix(&view, &cap2, &[j4, j2]));
                // Reordered batch.
                assert!(!verify_ranked_prefix(&view, &cap2, &[j3, j4]));
                // Duplicate JobId.
                assert!(!verify_ranked_prefix(&view, &cap2, &[j4, j4]));
                // Unknown JobId.
                assert!(!verify_ranked_prefix(&view, &cap2, &[unknown]));

                // Exhausted capacity (admitted = 2, cap = 2) allows only empty batch.
                let full_view = two_admitted.view();
                assert!(verify_ranked_prefix(&full_view, &cap2, &[]));
                assert!(!verify_ranked_prefix(&full_view, &cap2, &[j4]));
            },
        );
        assert_eq!(checked, Some(()));
    }
}

mod plan_diagnosis {
    use super::*;

    #[test]
    fn matches_selected_blocked_stuck_and_waiting_without_fallbacks() {
        let checked = build_parallel_state(3, 0).zip(build_parallel_state(3, 2)).map(
            |(zero_admitted, two_admitted)| {
                let cap2 =
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CapabilityPriorityRanker);
                let sel_view = zero_admitted.view();
                if let SessionDisposition::Selected(batch) = plan_submissions(&sel_view, &cap2) {
                    assert_eq!(batch.first(), JobId::const_new::<4>());
                }
                assert!(matches!(
                    plan_diagnosis(&sel_view, &cap2),
                    DiagnosisDisposition::Selected(counts)
                        if counts.admitted().as_usize() == 0 && counts.queued().as_usize() == 3
                ));
                let full_view = two_admitted.view();
                assert!(matches!(
                    plan_diagnosis(&full_view, &cap2),
                    DiagnosisDisposition::Blocked(counts)
                        if counts.admitted().as_usize() == 2 && counts.queued().as_usize() == 1
                ));
                let empty_state = symbiote_kernel::ExecutionState::new();
                assert_eq!(
                    plan_diagnosis(&empty_state.view(), &cap2),
                    DiagnosisDisposition::Waiting
                );
                if let Some(stuck_state) = build_ready_work_state(1) {
                    assert!(matches!(
                        plan_diagnosis(&stuck_state.view(), &cap2),
                        DiagnosisDisposition::Stuck(tokens) if tokens.len() == 1
                    ));
                }
            },
        );
        assert_eq!(checked, Some(()));
    }
}

mod plan_session_submissions {
    use symbiote_context::ContextId;
    use symbiote_event_log::{EventId, Proposal};
    use symbiote_kernel::{Command, ExecutionState, ROOT_SCOPE_ID, SessionId};
    use symbiote_petri::{
        GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
    };

    use super::*;

    fn single_step_wf(cap: CapabilityId) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let t1 = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2],
            cap,
        )
        .ok()?;
        let net = PetriNet::try_new(vec![p1, p2], vec![t1]).ok()?;
        WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
    }

    #[test]
    fn isolates_paused_session_while_selecting_active_sibling_session() {
        let checked = (|| -> Option<()> {
            let wf = single_step_wf(CapabilityId::const_new::<10>())?;
            let mut state = ExecutionState::new();
            let s1 = SessionId::const_new::<1>();
            let s2 = SessionId::const_new::<2>();
            let g = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();

            drop(
                state
                    .apply(Proposal::new(
                        EventId::try_new(1, 1).ok()?,
                        Command::StartSession {
                            session: s1,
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
                            session: s2,
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<2>(),
                            entry_outcome: g,
                            run_salt: None,
                        },
                    ))
                    .ok()?,
            );
            drop(
                state
                    .apply(Proposal::new(
                        EventId::try_new(1, 3).ok()?,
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
                        EventId::try_new(1, 4).ok()?,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j2,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ))
                    .ok()?,
            );
            drop(
                state
                    .apply(Proposal::new(
                        EventId::try_new(1, 5).ok()?,
                        Command::PauseSessionAdmissions { session: s1 },
                    ))
                    .ok()?,
            );

            let view = state.view();
            let policy = SchedulerPolicy::new(Capacity::const_new::<2>(), SessionPriorityRanker);
            // Global scheduler skips paused s1 and selects s2!
            assert!(matches!(
                plan_submissions(&view, &policy),
                SessionDisposition::Selected(batch) if batch.as_slice() == [j2]
            ));
            assert!(verify_ranked_prefix(&view, &policy, &[j2]));
            assert!(!verify_ranked_prefix(&view, &policy, &[j1]));

            // Per-session planner reports Blocked for paused s1 and Selected([j2]) for active s2.
            assert!(matches!(
                plan_session_submissions(&view, &policy, s1),
                SessionDisposition::Blocked(counts) if counts.queued().as_usize() == 1
            ));
            assert!(matches!(
                plan_session_submissions(&view, &policy, s2),
                SessionDisposition::Selected(batch) if batch.as_slice() == [j2]
            ));
            assert_eq!(
                plan_session_submissions(&view, &policy, SessionId::const_new::<99>()),
                SessionDisposition::Waiting
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reports_waiting_for_ready_work_and_stuck_for_session_unmatched_tokens() {
        let checked = (|| -> Option<()> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let tr = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, Some(GuardTag::const_new::<1>()))],
                vec![p2],
                CapabilityId::const_new::<1>(),
            )
            .ok()?;
            let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
            let wf = WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()?;

            let s1 = SessionId::const_new::<1>();
            let s2 = SessionId::const_new::<2>();
            let mut state = ExecutionState::new();
            drop(
                state
                    .apply(Proposal::new(
                        EventId::try_new(1, 1).ok()?,
                        Command::StartSession {
                            session: s1,
                            workflow: wf.clone(),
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
                        EventId::try_new(1, 2).ok()?,
                        Command::StartSession {
                            session: s2,
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<2>(),
                            entry_outcome: GuardTag::const_new::<2>(),
                            run_salt: None,
                        },
                    ))
                    .ok()?,
            );

            let view = state.view();
            let policy = SchedulerPolicy::new(Capacity::const_new::<2>(), SessionPriorityRanker);
            assert_eq!(plan_session_submissions(&view, &policy, s1), SessionDisposition::Waiting);
            assert!(matches!(
                plan_session_submissions(&view, &policy, s2),
                SessionDisposition::Stuck(batch) if batch.as_slice().len() == 1
            ));

            // Materialize and submit s1's job so s1 has 0 created jobs and 1 admitted job -> Blocked.
            let j1 = JobId::const_new::<1>();
            drop(
                state
                    .apply(Proposal::new(
                        EventId::try_new(1, 3).ok()?,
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
                        EventId::try_new(1, 4).ok()?,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ))
                    .ok()?,
            );
            assert!(matches!(
                plan_session_submissions(&state.view(), &policy, s1),
                SessionDisposition::Blocked(counts)
                    if counts.admitted().as_usize() == 1 && counts.queued().as_usize() == 0
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}
