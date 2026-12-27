use proptest::prelude::*;

use super::{
    classify_disposition, compare_tie_break, remaining_capacity, selected_batch_limit,
    selected_count,
};
use crate::domain::{
    AdmissionCount, AvailableCapacity, Capacity, CreatedJobCount, CreatedQueueState,
    DispositionKind, ReadyWorkState, TieBreakKey, UnmatchedTokenState,
};

mod remaining_capacity {
    use super::*;

    proptest! {
        #[test]
        fn matches_saturating_subtraction_and_bounds(
            cap_raw in 1usize..=1024,
            admitted_raw in 0usize..=2048,
        ) {
            if let (Some(cap), Some(admitted)) =
                (Capacity::try_from_usize(cap_raw), AdmissionCount::try_from_usize(admitted_raw))
            {
                let rem = remaining_capacity(cap, admitted);
                prop_assert_eq!(rem, cap_raw.saturating_sub(admitted_raw));
                prop_assert!(rem <= cap_raw);
                if admitted_raw <= cap_raw {
                    prop_assert_eq!(rem + admitted_raw, cap_raw);
                } else {
                    prop_assert_eq!(rem, 0);
                }
            }
        }
    }
}

mod selected_count {
    use super::*;

    proptest! {
        #[test]
        fn never_exceeds_remaining_capacity_or_created_count(
            cap_raw in 1usize..=1024,
            admitted_raw in 0usize..=2048,
            created_raw in 0usize..=2048,
        ) {
            if let (Some(cap), Some(admitted), Some(created)) = (
                Capacity::try_from_usize(cap_raw),
                AdmissionCount::try_from_usize(admitted_raw),
                CreatedJobCount::try_from_usize(created_raw),
            ) {
                let rem = remaining_capacity(cap, admitted);
                let chosen = selected_count(cap, admitted, created);
                prop_assert_eq!(chosen, created_raw.min(rem));
                prop_assert!(chosen <= rem);
                prop_assert!(chosen <= created_raw);
                if admitted_raw <= cap_raw {
                    prop_assert!(chosen + admitted_raw <= cap_raw);
                }
            }
        }
    }
}

mod selected_batch_limit {
    use super::*;

    proptest! {
        #[test]
        fn matches_positive_selected_count_exact_value(
            cap_raw in 1usize..=1024,
            admitted_raw in 0usize..=2048,
            created_raw in 0usize..=2048,
        ) {
            if let (Some(cap), Some(admitted), Some(created)) = (
                Capacity::try_from_usize(cap_raw),
                AdmissionCount::try_from_usize(admitted_raw),
                CreatedJobCount::try_from_usize(created_raw),
            ) {
                let count = selected_count(cap, admitted, created);
                let limit = selected_batch_limit(cap, admitted, created);
                prop_assert_eq!(limit.map(Capacity::as_usize), (count > 0).then_some(count));
            }
        }
    }
}

mod classify_disposition {
    use super::*;

    proptest! {
        #[test]
        fn obeys_exact_four_state_priority_biconditionals(
            created_idx in 0usize..2,
            available_raw in 0usize..=8,
            admitted_raw in 0usize..=8,
            unmatched_idx in 0usize..2,
            ready_idx in 0usize..2,
        ) {
            if let (Some(available), Some(admitted)) = (
                AvailableCapacity::try_from_usize(available_raw),
                AdmissionCount::try_from_usize(admitted_raw),
            ) {
                let created_queue = CreatedQueueState::members()[created_idx];
                let unmatched_tokens = UnmatchedTokenState::members()[unmatched_idx];
                let ready_work = ReadyWorkState::members()[ready_idx];

                let kind = classify_disposition(
                    created_queue,
                    available,
                    admitted,
                    unmatched_tokens,
                    ready_work,
                );
                let has_created = created_queue == CreatedQueueState::NonEmpty;
                let has_unmatched = unmatched_tokens == UnmatchedTokenState::Present;
                let has_ready = ready_work == ReadyWorkState::Available;

                let is_selected = has_created && available_raw > 0;
                let is_blocked = !is_selected && (has_created || admitted_raw > 0);
                let is_stuck = !has_created && admitted_raw == 0 && has_unmatched && !has_ready;
                let is_waiting =
                    !has_created && admitted_raw == 0 && (!has_unmatched || has_ready);

                prop_assert_eq!(kind == DispositionKind::Selected, is_selected);
                prop_assert_eq!(kind == DispositionKind::Blocked, is_blocked);
                prop_assert_eq!(kind == DispositionKind::Stuck, is_stuck);
                prop_assert_eq!(kind == DispositionKind::Waiting, is_waiting);
            }
        }
    }
}

mod compare_tie_break {
    use super::*;

    proptest! {
        #[test]
        fn satisfies_strict_total_order_laws(
            a_raw in (0u64..=4, 0u32..=4, 1u64..=4),
            b_raw in (0u64..=4, 0u32..=4, 1u64..=4),
            c_raw in (0u64..=4, 0u32..=4, 1u64..=4),
        ) {
            if let (Ok(a), Ok(b), Ok(c)) = (
                TieBreakKey::try_new(a_raw.0, a_raw.1, a_raw.2),
                TieBreakKey::try_new(b_raw.0, b_raw.1, b_raw.2),
                TieBreakKey::try_new(c_raw.0, c_raw.1, c_raw.2),
            ) {
                prop_assert_eq!(compare_tie_break(a, b), a_raw < b_raw);
                prop_assert!(!compare_tie_break(a, a));
                if compare_tie_break(a, b) {
                    prop_assert!(!compare_tie_break(b, a));
                }
                if compare_tie_break(a, b) && compare_tie_break(b, c) {
                    prop_assert!(compare_tie_break(a, c));
                }
                if a != b {
                    prop_assert!(compare_tie_break(a, b) ^ compare_tie_break(b, a));
                }
            }
        }
    }
}

mod compare_job_order {
    use symbiote_kernel::JobId;

    use super::super::compare_job_order;
    use super::*;

    proptest! {
        #[test]
        fn matches_tuple_order_of_rank_depth_and_job_id(
            lhs in (0u8..=2, 0u16..=2, 1u64..=3),
            rhs in (0u8..=2, 0u16..=2, 1u64..=3),
        ) {
            let order = JobId::try_from_u64(lhs.2).zip(JobId::try_from_u64(rhs.2)).map(
                |(lhs_id, rhs_id)| {
                    compare_job_order(lhs.0.cmp(&rhs.0), (lhs.1, lhs_id), (rhs.1, rhs_id))
                },
            );
            prop_assert_eq!(order, Some(lhs.cmp(&rhs)));
        }
    }
}

fn created_job_count_strategy() -> impl Strategy<Value = usize> {
    prop_oneof![
        3 => 0usize..=16,
        3 => 1020usize..=1030,
        2 => 2_147_483_640usize..=2_147_483_647,
        2 => 0usize..=2_147_483_647,
    ]
}

fn non_zero_created_job_count_strategy() -> impl Strategy<Value = usize> {
    prop_oneof![
        3 => 1usize..=16,
        3 => 1020usize..=1030,
        2 => 2_147_483_640usize..=2_147_483_647,
        2 => 1usize..=2_147_483_647,
    ]
}

mod eligible_queue_counts {
    use super::super::EligibleQueueCounts;
    use super::*;

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn accepts_iff_eligible_does_not_exceed_total(
                total_raw in created_job_count_strategy(),
                eligible_raw in created_job_count_strategy(),
            ) {
                let pair = CreatedJobCount::try_from_usize(total_raw)
                    .zip(CreatedJobCount::try_from_usize(eligible_raw));
                prop_assert!(pair.is_some());
                if let Some((total, eligible)) = pair {
                    let out = EligibleQueueCounts::try_new(total, eligible);
                    prop_assert_eq!(out.is_some(), eligible_raw <= total_raw);
                    if let Some(queue) = out {
                        prop_assert_eq!(queue.total(), total);
                        prop_assert_eq!(queue.eligible(), eligible);
                    }
                }
            }
        }
    }

    mod all_eligible {
        use super::*;

        proptest! {
            #[test]
            fn sets_both_total_and_eligible_to_input(
                total_raw in created_job_count_strategy(),
            ) {
                let total = CreatedJobCount::try_from_usize(total_raw);
                prop_assert!(total.is_some());
                if let Some(total) = total {
                    let queue = EligibleQueueCounts::all_eligible(total);
                    prop_assert_eq!(queue.total(), total);
                    prop_assert_eq!(queue.eligible(), total);
                    prop_assert_eq!(EligibleQueueCounts::try_new(total, total), Some(queue));
                }
            }
        }
    }

    mod total {
        use super::*;

        proptest! {
            #[test]
            fn preserves_total_count_greater_than_or_equal_to_eligible(
                total_raw in created_job_count_strategy(),
                eligible_raw in created_job_count_strategy(),
            ) {
                let bounded = eligible_raw.min(total_raw);
                let pair = CreatedJobCount::try_from_usize(total_raw)
                    .zip(CreatedJobCount::try_from_usize(bounded));
                prop_assert!(pair.is_some());
                if let Some((total, eligible)) = pair {
                    let queue = EligibleQueueCounts::try_new(total, eligible);
                    prop_assert!(queue.is_some());
                    if let Some(queue) = queue {
                        prop_assert_eq!(queue.total(), total);
                        prop_assert!(queue.eligible().as_usize() <= queue.total().as_usize());
                    }
                }
            }
        }
    }

    mod eligible {
        use super::*;

        proptest! {
            #[test]
            fn preserves_eligible_count_bounded_by_total(
                total_raw in created_job_count_strategy(),
                eligible_raw in created_job_count_strategy(),
            ) {
                let bounded = eligible_raw.min(total_raw);
                let pair = CreatedJobCount::try_from_usize(total_raw)
                    .zip(CreatedJobCount::try_from_usize(bounded));
                prop_assert!(pair.is_some());
                if let Some((total, eligible)) = pair {
                    let queue = EligibleQueueCounts::try_new(total, eligible);
                    prop_assert!(queue.is_some());
                    if let Some(queue) = queue {
                        prop_assert_eq!(queue.eligible(), eligible);
                        prop_assert!(queue.eligible().as_usize() <= queue.total().as_usize());
                    }
                }
            }
        }
    }
}

mod selected_disposition {
    use super::super::{
        EligibleQueueCounts, PlannedDisposition, plan_disposition_action_with_eligible,
    };
    use super::*;

    mod batch_len {
        use super::*;

        proptest! {
            #[test]
            fn stays_within_one_to_capacity_and_queued_count(
                cap_raw in 1usize..=1024,
                admitted_raw in 0usize..=1024,
                total_raw in non_zero_created_job_count_strategy(),
                eligible_raw in non_zero_created_job_count_strategy(),
            ) {
                let admitted_bounded = admitted_raw.min(cap_raw - 1);
                let eligible_bounded = eligible_raw.min(total_raw);
                let built = Capacity::try_from_usize(cap_raw)
                    .zip(AdmissionCount::try_from_usize(admitted_bounded))
                    .zip(CreatedJobCount::try_from_usize(total_raw))
                    .zip(CreatedJobCount::try_from_usize(eligible_bounded));
                prop_assert!(built.is_some());
                if let Some((((cap, admitted), total), eligible)) = built {
                    let queue = EligibleQueueCounts::try_new(total, eligible);
                    prop_assert!(queue.is_some());
                    if let Some(queue) = queue {
                        let out = plan_disposition_action_with_eligible(
                            cap,
                            admitted,
                            queue,
                            UnmatchedTokenState::None,
                            ReadyWorkState::None,
                        );
                        let expected_len = (cap_raw - admitted_bounded).min(eligible_bounded);
                        prop_assert!(matches!(
                            out,
                            PlannedDisposition::Selected(selected)
                                if selected.batch_len() == expected_len
                                    && selected.batch_len() >= 1
                                    && selected.batch_len() <= 1024
                                    && selected.batch_len() <= selected.counts().queued().as_usize()
                        ));
                    }
                }
            }
        }
    }

    mod counts {
        use super::*;

        proptest! {
            #[test]
            fn preserves_exact_admitted_and_total_queued_counts(
                cap_raw in 1usize..=1024,
                admitted_raw in 0usize..=1024,
                total_raw in non_zero_created_job_count_strategy(),
                eligible_raw in non_zero_created_job_count_strategy(),
            ) {
                let admitted_bounded = admitted_raw.min(cap_raw - 1);
                let eligible_bounded = eligible_raw.min(total_raw);
                let built = Capacity::try_from_usize(cap_raw)
                    .zip(AdmissionCount::try_from_usize(admitted_bounded))
                    .zip(CreatedJobCount::try_from_usize(total_raw))
                    .zip(CreatedJobCount::try_from_usize(eligible_bounded));
                prop_assert!(built.is_some());
                if let Some((((cap, admitted), total), eligible)) = built {
                    let queue = EligibleQueueCounts::try_new(total, eligible);
                    prop_assert!(queue.is_some());
                    if let Some(queue) = queue {
                        let out = plan_disposition_action_with_eligible(
                            cap,
                            admitted,
                            queue,
                            UnmatchedTokenState::None,
                            ReadyWorkState::None,
                        );
                        prop_assert!(matches!(
                            out,
                            PlannedDisposition::Selected(selected)
                                if *selected.counts().admitted() == admitted
                                    && *selected.counts().queued() == total
                        ));
                    }
                }
            }
        }
    }
}

mod plan_disposition_action_with_eligible {
    use super::super::{
        EligibleQueueCounts, PlannedDisposition, plan_disposition_action_with_eligible,
    };
    use super::*;

    proptest! {
        #[test]
        fn selects_min_remaining_eligible_and_blocks_paused_created_jobs(
            cap_raw in prop_oneof![
                3 => 1usize..=16,
                3 => 1020usize..=1024,
                2 => 1usize..=1024,
            ],
            admitted_raw in prop_oneof![
                3 => Just(0usize),
                7 => created_job_count_strategy(),
            ],
            total_raw in prop_oneof![
                3 => Just(0usize),
                7 => created_job_count_strategy(),
            ],
            eligible_raw in prop_oneof![
                3 => Just(0usize),
                7 => created_job_count_strategy(),
            ],
            unmatched_flag in any::<bool>(),
            ready_flag in any::<bool>(),
        ) {
            let eligible_bounded = eligible_raw.min(total_raw);
            let built = Capacity::try_from_usize(cap_raw)
                .zip(AdmissionCount::try_from_usize(admitted_raw))
                .zip(CreatedJobCount::try_from_usize(total_raw))
                .zip(CreatedJobCount::try_from_usize(eligible_bounded));
            prop_assert!(built.is_some());
            if let Some((((cap, admitted), total), eligible)) = built {
                let queue = EligibleQueueCounts::try_new(total, eligible);
                prop_assert!(queue.is_some());
                if let Some(queue) = queue {
                    let unmatched = if unmatched_flag {
                        UnmatchedTokenState::Present
                    } else {
                        UnmatchedTokenState::None
                    };
                    let ready =
                        if ready_flag { ReadyWorkState::Available } else { ReadyWorkState::None };
                    let out = plan_disposition_action_with_eligible(
                        cap, admitted, queue, unmatched, ready,
                    );
                    let rem = cap_raw.saturating_sub(admitted_raw);
                    if rem > 0 && eligible_bounded > 0 {
                        let ok = matches!(
                            out,
                            PlannedDisposition::Selected(selected)
                                if selected.batch_len() == rem.min(eligible_bounded)
                                    && *selected.counts().admitted() == admitted
                                    && *selected.counts().queued() == total
                        );
                        prop_assert!(ok);
                    } else if admitted_raw > 0 || total_raw > 0 {
                        let ok = matches!(
                            out,
                            PlannedDisposition::Blocked(counts)
                                if *counts.admitted() == admitted && *counts.queued() == total
                        );
                        prop_assert!(ok);
                    } else if unmatched_flag && !ready_flag {
                        prop_assert_eq!(out, PlannedDisposition::Stuck);
                    } else {
                        prop_assert_eq!(out, PlannedDisposition::Waiting);
                    }
                    if eligible_bounded == total_raw {
                        let avail = AvailableCapacity::remaining(cap, admitted);
                        let queue_state = if total_raw > 0 {
                            CreatedQueueState::NonEmpty
                        } else {
                            CreatedQueueState::Empty
                        };
                        let expected_kind =
                            classify_disposition(queue_state, avail, admitted, unmatched, ready);
                        let actual_kind = match out {
                            PlannedDisposition::Selected(_) => DispositionKind::Selected,
                            PlannedDisposition::Blocked(_) => DispositionKind::Blocked,
                            PlannedDisposition::Stuck => DispositionKind::Stuck,
                            PlannedDisposition::Waiting => DispositionKind::Waiting,
                        };
                        prop_assert_eq!(actual_kind, expected_kind);
                    }
                }
            }
        }
    }
}
