use std::collections::BTreeMap;

use proptest::prelude::*;
use symbiote_context::ContextId;
use symbiote_event_log::{CausalDepth, EventId};
use symbiote_kernel::{
    CapabilityId, CreatedJobSummary, INITIAL_REVISION_ID, JobId, KernelToken, ROOT_SCOPE_ID,
    UnmatchedDataToken,
};
use symbiote_petri::{GuardTag, PlaceId, TransitionId};

use super::test_support::{build_parallel_state, build_ready_work_state};
use super::{
    DiagnosisDisposition, MAX_SELECTED_BATCH, SelectedBatch, SelectedBatchError,
    SessionDisposition, UnmatchedTokenBatch, UnmatchedTokenBatchError, plan_diagnosis,
    plan_submissions, rank_created_jobs, verify_ranked_prefix,
};
use crate::domain::{AdmissionCount, BlockedCounts, Capacity, CreatedJobCount, DispositionKind};
use crate::policy::{CapabilityPriorityRanker, CausalFifoRanker, SchedulerPolicy};
use crate::proofs::selected_count;

mod selected_batch {
    use std::collections::BTreeSet;

    use super::*;

    proptest! {
        #[test]
        fn accepts_iff_non_empty_within_cap_and_unique(
            raw_ids in prop::collection::vec(1u64..=32, 0..=16),
        ) {
            let jobs: Vec<JobId> =
                raw_ids.iter().filter_map(|&id| JobId::try_from_u64(id)).collect();
            let mut seen = BTreeSet::new();
            let all_unique = jobs.iter().all(|&id| seen.insert(id));
            let res = SelectedBatch::try_new(jobs.clone());
            if jobs.is_empty() {
                prop_assert_eq!(res, Err(SelectedBatchError::Empty));
            } else if !all_unique {
                prop_assert!(matches!(res, Err(SelectedBatchError::DuplicateJobId(_))));
            } else {
                prop_assert_eq!(res.as_ref().map(SelectedBatch::as_slice), Ok(jobs.as_slice()));
                if let Ok(batch) = res {
                    let deref_slice: &[JobId] = &batch;
                    let as_ref_slice: &[JobId] = batch.as_ref();
                    let by_ref: Vec<JobId> = (&batch).into_iter().copied().collect();
                    let by_val: Vec<JobId> = batch.clone().into_iter().collect();
                    prop_assert_eq!(batch.first(), jobs[0]);
                    prop_assert_eq!(deref_slice, jobs.as_slice());
                    prop_assert_eq!(as_ref_slice, jobs.as_slice());
                    prop_assert_eq!(by_ref.as_slice(), jobs.as_slice());
                    prop_assert_eq!(by_val.as_slice(), jobs.as_slice());
                    #[cfg(feature = "serde")]
                    {
                        if let Ok(encoded) = serde_json::to_string(&batch) {
                            prop_assert_eq!(
                                serde_json::from_str::<SelectedBatch>(&encoded).ok(),
                                Some(batch.clone())
                            );
                        }
                    }
                    let owned = batch.into_vec();
                    prop_assert_eq!(owned.as_slice(), jobs.as_slice());
                }
            }
            #[cfg(feature = "serde")]
            {
                if let Ok(encoded) = serde_json::to_string(&jobs) {
                    let expected_ok = !jobs.is_empty() && all_unique;
                    prop_assert_eq!(
                        serde_json::from_str::<SelectedBatch>(&encoded).is_ok(),
                        expected_ok
                    );
                }
                prop_assert!(serde_json::from_str::<SelectedBatch>("123").is_err());
            }
        }

        #[test]
        fn rejects_counts_above_max_selected_batch(extra in 1usize..=8) {
            let jobs: Vec<JobId> = (1u64..=(MAX_SELECTED_BATCH + extra) as u64)
                .filter_map(JobId::try_from_u64)
                .collect();
            prop_assert_eq!(
                SelectedBatch::try_new(jobs),
                Err(SelectedBatchError::TooMany {
                    count: MAX_SELECTED_BATCH + extra,
                    max: MAX_SELECTED_BATCH,
                })
            );
        }
    }
}

mod unmatched_token_batch {
    use std::collections::BTreeSet;

    use super::*;

    proptest! {
        #[test]
        fn accepts_iff_non_empty_and_slot_unique(
            indices in prop::collection::vec(0usize..=8, 0..=8),
        ) {
            if let Ok(eid) = EventId::try_new(1, 1) {
                let tokens: Vec<UnmatchedDataToken> = indices
                    .iter()
                    .map(|&token_index| UnmatchedDataToken {
                        session_id: symbiote_kernel::SessionId::const_new::<1>(),
                        scope: ROOT_SCOPE_ID,
                        place: PlaceId::const_new::<1>(),
                        token_index,
                        token: KernelToken::new(
                            eid,
                            ContextId::const_new::<1>(),
                            GuardTag::const_new::<1>(),
                        ),
                    })
                    .collect();
                let mut seen = BTreeSet::new();
                let all_unique =
                    tokens.iter().all(|t| seen.insert((t.scope, t.place, t.token_index)));
                let res = UnmatchedTokenBatch::try_new(tokens.clone());
                if tokens.is_empty() {
                    prop_assert_eq!(res, Err(UnmatchedTokenBatchError::Empty));
                } else if !all_unique {
                    prop_assert!(matches!(res, Err(UnmatchedTokenBatchError::DuplicateToken(_))));
                } else {
                    prop_assert_eq!(
                        res.as_ref().map(UnmatchedTokenBatch::as_slice),
                        Ok(tokens.as_slice())
                    );
                    if let Ok(batch) = res {
                        let deref_slice: &[UnmatchedDataToken] = &batch;
                        let as_ref_slice: &[UnmatchedDataToken] = batch.as_ref();
                        let by_ref: Vec<UnmatchedDataToken> = (&batch).into_iter().copied().collect();
                        let by_val: Vec<UnmatchedDataToken> = batch.clone().into_iter().collect();
                        prop_assert_eq!(deref_slice, tokens.as_slice());
                        prop_assert_eq!(as_ref_slice, tokens.as_slice());
                        prop_assert_eq!(by_ref.as_slice(), tokens.as_slice());
                        prop_assert_eq!(by_val.as_slice(), tokens.as_slice());
                        #[cfg(feature = "serde")]
                        {
                            if let Ok(encoded) = serde_json::to_string(&batch) {
                                prop_assert_eq!(
                                    serde_json::from_str::<UnmatchedTokenBatch>(&encoded).ok(),
                                    Some(batch.clone())
                                );
                            }
                        }
                        let owned = batch.into_vec();
                        prop_assert_eq!(owned.as_slice(), tokens.as_slice());
                    }
                }
                #[cfg(feature = "serde")]
                {
                    if let Ok(encoded) = serde_json::to_string(&tokens) {
                        let expected_ok = !tokens.is_empty() && all_unique;
                        prop_assert_eq!(
                            serde_json::from_str::<UnmatchedTokenBatch>(&encoded).is_ok(),
                            expected_ok
                        );
                    }
                    prop_assert!(serde_json::from_str::<UnmatchedTokenBatch>("123").is_err());
                }
            }
        }
    }
}

mod session_disposition {
    use super::*;

    mod kind {
        use super::*;

        proptest! {
            #[test]
            fn matches_variant_discriminant(
                variant in 0u8..4,
                admitted in 1usize..=16,
                queued in 0usize..=16,
            ) {
                let counts = AdmissionCount::try_from_usize(admitted)
                    .zip(CreatedJobCount::try_from_usize(queued))
                    .and_then(|(a, q)| BlockedCounts::try_new(a, q).ok());
                let disp = match variant {
                    0 => SelectedBatch::try_new(vec![JobId::const_new::<1>()])
                        .map_or(SessionDisposition::Waiting, SessionDisposition::Selected),
                    1 => match counts {
                        Some(c) => SessionDisposition::Blocked(c),
                        None => SessionDisposition::Waiting,
                    },
                    2 => EventId::try_new(1, 1)
                        .ok()
                        .and_then(|eid| {
                            UnmatchedTokenBatch::try_new(vec![UnmatchedDataToken {
                                session_id: symbiote_kernel::SessionId::const_new::<1>(),
                                scope: ROOT_SCOPE_ID,
                                place: PlaceId::const_new::<1>(),
                                token_index: 0,
                                token: KernelToken::new(
                                    eid,
                                    ContextId::const_new::<1>(),
                                    GuardTag::const_new::<1>(),
                                ),
                            }])
                            .ok()
                        })
                        .map_or(SessionDisposition::Waiting, SessionDisposition::Stuck),
                    _ => SessionDisposition::Waiting,
                };
                let expected = match &disp {
                    SessionDisposition::Selected(_) => DispositionKind::Selected,
                    SessionDisposition::Blocked(_) => DispositionKind::Blocked,
                    SessionDisposition::Stuck(_) => DispositionKind::Stuck,
                    SessionDisposition::Waiting => DispositionKind::Waiting,
                };
                prop_assert_eq!(disp.kind(), expected);
            }
        }
    }
}

mod rank_created_jobs {
    use super::*;

    proptest! {
        #[test]
        fn is_permutation_invariant_and_strictly_ordered(
            entries in prop::collection::vec((1u16..=4, 0u16..=4), 0..=12),
            rotation in 0usize..=12,
        ) {
            let mut summaries = Vec::with_capacity(entries.len());
            let mut by_id = BTreeMap::new();
            for (idx, (cap_raw, depth_raw)) in entries.into_iter().enumerate() {
                let job_raw = (idx as u64) + 1;
                let built = JobId::try_from_u64(job_raw)
                    .zip(CapabilityId::try_from_u16(cap_raw))
                    .zip(CausalDepth::try_new(depth_raw).ok())
                    .map(|((job_id, capability), causal_depth)| CreatedJobSummary {
                        job_id,
                        session_id: symbiote_kernel::SessionId::const_new::<1>(),
                        scope: ROOT_SCOPE_ID,
                        revision: INITIAL_REVISION_ID,
                        transition: TransitionId::const_new::<1>(),
                        capability,
                        causal_depth,
                    });
                let inserted = built.map(|summary| {
                    let _ = by_id.insert(summary.job_id, summary);
                    summaries.push(summary);
                });
                prop_assert_eq!(inserted, Some(()));
            }

            let mut reversed = summaries.clone();
            reversed.reverse();
            let mut rotated = summaries.clone();
            if !rotated.is_empty() {
                let shift = rotation % rotated.len();
                rotated.rotate_left(shift);
            }

            let mut expected_multiset: Vec<JobId> =
                summaries.iter().map(|summary| summary.job_id).collect();
            expected_multiset.sort();

            let fifo_a = rank_created_jobs(&summaries, &CausalFifoRanker);
            let fifo_b = rank_created_jobs(&reversed, &CausalFifoRanker);
            let fifo_c = rank_created_jobs(&rotated, &CausalFifoRanker);
            prop_assert_eq!(&fifo_a, &fifo_b);
            prop_assert_eq!(&fifo_a, &fifo_c);
            let mut fifo_multiset = fifo_a.clone();
            fifo_multiset.sort();
            prop_assert_eq!(&fifo_multiset, &expected_multiset);
            for pair in fifo_a.windows(2) {
                let ordered =
                    by_id.get(&pair[0]).zip(by_id.get(&pair[1])).is_some_and(|(lhs, rhs)| {
                        (lhs.causal_depth, lhs.job_id) < (rhs.causal_depth, rhs.job_id)
                    });
                prop_assert!(ordered);
            }

            let cap_a = rank_created_jobs(&summaries, &CapabilityPriorityRanker);
            let cap_b = rank_created_jobs(&reversed, &CapabilityPriorityRanker);
            let cap_c = rank_created_jobs(&rotated, &CapabilityPriorityRanker);
            prop_assert_eq!(&cap_a, &cap_b);
            prop_assert_eq!(&cap_a, &cap_c);
            let mut cap_multiset = cap_a.clone();
            cap_multiset.sort();
            prop_assert_eq!(&cap_multiset, &expected_multiset);
            for pair in cap_a.windows(2) {
                let ordered =
                    by_id.get(&pair[0]).zip(by_id.get(&pair[1])).is_some_and(|(lhs, rhs)| {
                        (lhs.capability, lhs.causal_depth, lhs.job_id)
                            < (rhs.capability, rhs.causal_depth, rhs.job_id)
                    });
                prop_assert!(ordered);
            }
        }

        #[test]
        fn orders_distinct_pairs_by_rank_depth_job_id_and_preserves_equal_entries(
            lhs_cap in 1u16..=3,
            lhs_depth in 0u16..=3,
            lhs_id_raw in 1u64..=4,
            rhs_cap in 1u16..=3,
            rhs_depth in 0u16..=3,
            rhs_id_delta in 1u64..=4,
        ) {
            let rhs_id_raw = lhs_id_raw + rhs_id_delta;
            let lhs_id = JobId::try_from_u64(lhs_id_raw);
            let rhs_id = JobId::try_from_u64(rhs_id_raw);
            let lhs_cap_id = CapabilityId::try_from_u16(lhs_cap);
            let rhs_cap_id = CapabilityId::try_from_u16(rhs_cap);
            let lhs_depth_val = CausalDepth::try_new(lhs_depth).ok();
            let rhs_depth_val = CausalDepth::try_new(rhs_depth).ok();
            prop_assert!(
                lhs_id.is_some()
                    && rhs_id.is_some()
                    && lhs_cap_id.is_some()
                    && rhs_cap_id.is_some()
                    && lhs_depth_val.is_some()
                    && rhs_depth_val.is_some()
            );
            if let (
                Some(lhs_id),
                Some(rhs_id),
                Some(lhs_cap_id),
                Some(rhs_cap_id),
                Some(lhs_depth_val),
                Some(rhs_depth_val),
            ) = (lhs_id, rhs_id, lhs_cap_id, rhs_cap_id, lhs_depth_val, rhs_depth_val)
            {
                let lhs = CreatedJobSummary {
                    job_id: lhs_id,
                    session_id: symbiote_kernel::SessionId::const_new::<1>(),
                    scope: ROOT_SCOPE_ID,
                    revision: INITIAL_REVISION_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: lhs_cap_id,
                    causal_depth: lhs_depth_val,
                };
                let rhs = CreatedJobSummary {
                    job_id: rhs_id,
                    session_id: symbiote_kernel::SessionId::const_new::<1>(),
                    scope: ROOT_SCOPE_ID,
                    revision: INITIAL_REVISION_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: rhs_cap_id,
                    causal_depth: rhs_depth_val,
                };
                let expected = if (lhs_cap, lhs_depth, lhs_id_raw) < (rhs_cap, rhs_depth, rhs_id_raw)
                {
                    [lhs_id, rhs_id]
                } else {
                    [rhs_id, lhs_id]
                };
                prop_assert_eq!(
                    rank_created_jobs(&[lhs, rhs], &CapabilityPriorityRanker),
                    expected.to_vec()
                );
                prop_assert_eq!(
                    rank_created_jobs(&[rhs, lhs], &CapabilityPriorityRanker),
                    expected.to_vec()
                );
                prop_assert_eq!(
                    rank_created_jobs(&[lhs, lhs], &CapabilityPriorityRanker),
                    vec![lhs_id, lhs_id]
                );
            }
        }
    }
}

mod plan_submissions {
    use super::*;

    proptest! {
        #[test]
        fn enforces_capacity_and_four_state_disposition_across_scenarios(
            branches in 1usize..=5,
            submit_count in 0usize..=5,
            cap_raw in 1usize..=6,
            use_cap_ranker in any::<bool>(),
        ) {
            let checked = build_parallel_state(branches, submit_count)
                .zip(Capacity::try_from_usize(cap_raw))
                .and_then(|(state, cap)| {
                    let view = state.view();
                    let created = view.created_jobs();
                    let admitted = view.admission_count();
                    let expected_selected = selected_count(
                        cap,
                        AdmissionCount::try_from_usize(admitted)?,
                        CreatedJobCount::try_from_usize(created.len())?,
                    );

                    let disp = if use_cap_ranker {
                        let policy = SchedulerPolicy::new(cap, CapabilityPriorityRanker);
                        let out = plan_submissions(&view, &policy);
                        if expected_selected > 0 {
                            let mut ranked =
                                rank_created_jobs(&created, &CapabilityPriorityRanker);
                            ranked.truncate(expected_selected);
                            assert_eq!(
                                Ok(&out),
                                SelectedBatch::try_new(ranked)
                                    .map(SessionDisposition::Selected)
                                    .as_ref()
                            );
                        }
                        out
                    } else {
                        let policy = SchedulerPolicy::new(cap, CausalFifoRanker);
                        let out = plan_submissions(&view, &policy);
                        if expected_selected > 0 {
                            let mut ranked = rank_created_jobs(&created, &CausalFifoRanker);
                            ranked.truncate(expected_selected);
                            assert_eq!(
                                Ok(&out),
                                SelectedBatch::try_new(ranked)
                                    .map(SessionDisposition::Selected)
                                    .as_ref()
                            );
                        }
                        out
                    };

                    if expected_selected == 0 {
                        let expected = AdmissionCount::try_from_usize(admitted)
                            .zip(CreatedJobCount::try_from_usize(created.len()))
                            .and_then(|(a, q)| BlockedCounts::try_new(a, q).ok())
                            .map(SessionDisposition::Blocked);
                        assert_eq!(Some(disp), expected);
                    }
                    Some(())
                });
            prop_assert_eq!(checked, Some(()));
        }

        #[test]
        fn distinguishes_stuck_from_waiting_with_ready_work_variants(
            mode in 0u8..6,
            cap_raw in 1usize..=8,
        ) {
            let checked = build_ready_work_state(mode)
                .zip(Capacity::try_from_usize(cap_raw))
                .map(|(state, cap)| {
                    let policy = SchedulerPolicy::new(cap, CausalFifoRanker);
                    let disp = plan_submissions(&state.view(), &policy);
                    if mode == 1 {
                        assert_eq!(disp.kind(), DispositionKind::Stuck);
                    } else {
                        assert_eq!(disp, SessionDisposition::Waiting);
                    }
                });
            prop_assert_eq!(checked, Some(()));
        }
    }
}

mod verify_ranked_prefix {
    use super::*;

    proptest! {
        #[test]
        fn accepts_every_bounded_prefix_and_rejects_violations(
            branches in 1usize..=5,
            submit_count in 0usize..=5,
            cap_raw in 1usize..=6,
            use_cap_ranker in any::<bool>(),
        ) {
            let checked = build_parallel_state(branches, submit_count)
                .zip(Capacity::try_from_usize(cap_raw))
                .and_then(|(state, cap)| {
                    let view = state.view();
                    let created = view.created_jobs();
                    let max_batch = selected_count(
                        cap,
                        AdmissionCount::try_from_usize(view.admission_count())?,
                        CreatedJobCount::try_from_usize(created.len())?,
                    );
                    let check_with = |ranked: Vec<JobId>,
                                      verify: &dyn Fn(&[JobId]) -> bool| {
                        for len in 0..=max_batch {
                            assert!(verify(&ranked[..len]));
                        }
                        if ranked.len() > max_batch {
                            assert!(!verify(&ranked[..=max_batch]));
                        }
                        if ranked.len() >= 2 && max_batch >= 1 {
                            assert!(!verify(&[ranked[1]]));
                        }
                        if max_batch >= 2 {
                            assert!(!verify(&[ranked[1], ranked[0]]));
                            assert!(!verify(&[ranked[0], ranked[0]]));
                        }
                        assert!(!verify(&[JobId::const_new::<999>()]));
                    };

                    if use_cap_ranker {
                        let policy = SchedulerPolicy::new(cap, CapabilityPriorityRanker);
                        let ranked = rank_created_jobs(&created, &CapabilityPriorityRanker);
                        check_with(ranked, &|batch| verify_ranked_prefix(&view, &policy, batch));
                    } else {
                        let policy = SchedulerPolicy::new(cap, CausalFifoRanker);
                        let ranked = rank_created_jobs(&created, &CausalFifoRanker);
                        check_with(ranked, &|batch| verify_ranked_prefix(&view, &policy, batch));
                    }
                    Some(())
                });
            prop_assert_eq!(checked, Some(()));
        }
    }
}

mod plan_session_submissions {
    use symbiote_context::ContextId;
    use symbiote_event_log::{EventId, Proposal};
    use symbiote_kernel::{Command, ExecutionState, ROOT_SCOPE_ID, SessionId};
    use symbiote_petri::{
        GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
    };

    use crate::{SessionPriorityRanker, plan_session_submissions};

    use super::*;

    proptest! {
        #[test]
        fn selects_only_target_session_jobs_when_active(
            pause_first in any::<bool>(),
            cap_raw in 1usize..=4,
        ) {
            let checked = (|| -> Option<()> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let wf = WorkflowNet::try_new(
                    PetriNet::try_new(vec![p1, p2], vec![t1]).ok()?,
                    p1,
                    p2,
                    Vec::new(),
                )
                .ok()?;
                let mut state = ExecutionState::new();
                let s1 = SessionId::const_new::<1>();
                let s2 = SessionId::const_new::<2>();
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let g = GuardTag::const_new::<1>();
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
                if pause_first {
                    drop(
                        state
                            .apply(Proposal::new(
                                EventId::try_new(1, 5).ok()?,
                                Command::PauseSessionAdmissions { session: s1 },
                            ))
                            .ok()?,
                    );
                }
                let cap = Capacity::try_from_usize(cap_raw)?;
                let policy = SchedulerPolicy::new(cap, SessionPriorityRanker);
                let view = state.view();
                if pause_first {
                    assert!(matches!(
                        plan_session_submissions(&view, &policy, s1),
                        SessionDisposition::Blocked(_)
                    ));
                } else {
                    assert!(matches!(
                        plan_session_submissions(&view, &policy, s1),
                        SessionDisposition::Selected(batch) if batch.as_slice() == [j1]
                    ));
                }
                assert!(matches!(
                    plan_session_submissions(&view, &policy, s2),
                    SessionDisposition::Selected(batch) if batch.as_slice() == [j2]
                ));
                Some(())
            })();
            prop_assert_eq!(checked, Some(()));
        }

        #[test]
        fn classifies_waiting_stuck_and_admitted_blocked_per_session(cap_raw in 1usize..=4) {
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
                let policy = SchedulerPolicy::new(Capacity::try_from_usize(cap_raw)?, SessionPriorityRanker);
                assert_eq!(
                    plan_session_submissions(&state.view(), &policy, s1),
                    SessionDisposition::Waiting
                );
                assert!(matches!(
                    plan_session_submissions(&state.view(), &policy, s2),
                    SessionDisposition::Stuck(batch) if batch.as_slice().len() == 1
                ));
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
            prop_assert_eq!(checked, Some(()));
        }
    }
}

mod plan_diagnosis_props {
    use super::*;

    proptest! {
        #[test]
        fn agrees_with_plan_submissions_across_all_four_dispositions(
            created_count in 0usize..=6,
            submitted_count in 0usize..=6,
            cap_raw in 1usize..=6,
            ready_mode in 0u8..=4,
        ) {
            let cap = Capacity::try_from_usize(cap_raw);
            prop_assert!(cap.is_some());
            if let Some(cap) = cap {
                let policy = SchedulerPolicy::new(cap, CausalFifoRanker);
                let submitted = submitted_count.min(created_count);
                let state = if created_count > 0 {
                    build_parallel_state(created_count, submitted)
                } else {
                    build_ready_work_state(ready_mode)
                };
                prop_assert!(state.is_some());
                if let Some(state) = state {
                    let view = state.view();
                    let sub = plan_submissions(&view, &policy);
                    let diag = plan_diagnosis(&view, &policy);
                    match (sub, diag) {
                        (SessionDisposition::Selected(batch), DiagnosisDisposition::Selected(counts)) => {
                            let expected_queued = created_count - submitted;
                            prop_assert_eq!(counts.admitted().as_usize(), submitted);
                            prop_assert_eq!(counts.queued().as_usize(), expected_queued);
                            prop_assert_eq!(batch.len(), expected_queued.min(cap_raw - submitted));
                        }
                        (SessionDisposition::Blocked(a), DiagnosisDisposition::Blocked(b)) => {
                            prop_assert_eq!(a, b);
                        }
                        (SessionDisposition::Stuck(a), DiagnosisDisposition::Stuck(b)) => {
                            prop_assert_eq!(a, b);
                        }
                        (SessionDisposition::Waiting, DiagnosisDisposition::Waiting) => {}
                        (s, d) => prop_assert!(false, "mismatch: submissions={s:?} diagnosis={d:?}"),
                    }
                }
            }
        }
    }
}
