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
    MAX_SELECTED_BATCH, SelectedBatch, SelectedBatchError, SessionDisposition, UnmatchedTokenBatch,
    UnmatchedTokenBatchError, plan_submissions, rank_created_jobs, verify_ranked_prefix,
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
                raw_ids.iter().filter_map(|&id| JobId::try_new(id).ok()).collect();
            let mut seen = BTreeSet::new();
            let all_unique = jobs.iter().all(|&id| seen.insert(id));
            let res = SelectedBatch::try_new(jobs.clone());
            if jobs.is_empty() {
                prop_assert_eq!(res, Err(SelectedBatchError::Empty));
            } else if !all_unique {
                prop_assert!(matches!(res, Err(SelectedBatchError::DuplicateJobId(_))));
            } else {
                prop_assert_eq!(res.as_ref().map(SelectedBatch::as_slice), Ok(jobs.as_slice()));
            }
        }

        #[test]
        fn rejects_counts_above_max_selected_batch(extra in 1usize..=8) {
            let jobs: Vec<JobId> = (1u64..=(MAX_SELECTED_BATCH + extra) as u64)
                .filter_map(|id| JobId::try_new(id).ok())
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
                let counts = AdmissionCount::try_new(admitted)
                    .ok()
                    .zip(CreatedJobCount::try_new(queued).ok())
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
            entries in prop::collection::vec((1u16..=4, 0u32..=4), 0..=12),
            rotation in 0usize..=12,
        ) {
            let mut summaries = Vec::with_capacity(entries.len());
            let mut by_id = BTreeMap::new();
            for (idx, (cap_raw, depth_raw)) in entries.into_iter().enumerate() {
                let job_raw = (idx as u64) + 1;
                let built = JobId::try_new(job_raw)
                    .ok()
                    .zip(CapabilityId::try_new(cap_raw).ok())
                    .zip(CausalDepth::try_new(depth_raw).ok())
                    .map(|((job_id, capability), causal_depth)| CreatedJobSummary {
                        job_id,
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
                .zip(Capacity::try_new(cap_raw).ok())
                .map(|(state, cap)| {
                    let view = state.view();
                    let created = view.created_jobs();
                    let admitted = view.admission_count();
                    let expected_selected = selected_count(
                        cap,
                        AdmissionCount::try_new(admitted)
                            .unwrap_or(AdmissionCount::const_new::<2_147_483_647>()),
                        CreatedJobCount::try_new(created.len())
                            .unwrap_or(CreatedJobCount::const_new::<2_147_483_647>()),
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
                        let expected = AdmissionCount::try_new(admitted)
                            .ok()
                            .zip(CreatedJobCount::try_new(created.len()).ok())
                            .and_then(|(a, q)| BlockedCounts::try_new(a, q).ok())
                            .map(SessionDisposition::Blocked);
                        assert_eq!(Some(disp), expected);
                    }
                });
            prop_assert_eq!(checked, Some(()));
        }

        #[test]
        fn distinguishes_stuck_from_waiting_with_ready_work_variants(
            mode in 0u8..6,
            cap_raw in 1usize..=8,
        ) {
            let checked = build_ready_work_state(mode)
                .zip(Capacity::try_new(cap_raw).ok())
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
                .zip(Capacity::try_new(cap_raw).ok())
                .map(|(state, cap)| {
                    let view = state.view();
                    let created = view.created_jobs();
                    let max_batch = selected_count(
                        cap,
                        AdmissionCount::try_new(view.admission_count())
                            .unwrap_or(AdmissionCount::const_new::<2_147_483_647>()),
                        CreatedJobCount::try_new(created.len())
                            .unwrap_or(CreatedJobCount::const_new::<2_147_483_647>()),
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
                });
            prop_assert_eq!(checked, Some(()));
        }
    }
}
