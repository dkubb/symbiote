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

mod plan_disposition_action {
    use super::super::{PlannedDisposition, available_capacity, plan_disposition_action};
    use super::*;

    proptest! {
        #[test]
        fn agrees_with_classify_disposition_and_selected_count(
            cap_raw in 1usize..=16,
            admitted_raw in prop_oneof![Just(0usize), 0usize..=20],
            created_raw in prop_oneof![Just(0usize), 0usize..=20],
            unmatched_idx in 0usize..2,
            ready_idx in 0usize..2,
        ) {
            if let (Some(cap), Some(admitted), Some(created)) = (
                Capacity::try_from_usize(cap_raw),
                AdmissionCount::try_from_usize(admitted_raw),
                CreatedJobCount::try_from_usize(created_raw),
            ) {
                let unmatched = UnmatchedTokenState::members()[unmatched_idx];
                let ready = ReadyWorkState::members()[ready_idx];
                let avail = available_capacity(cap, admitted);
                let created_queue = if created_raw > 0 {
                    CreatedQueueState::NonEmpty
                } else {
                    CreatedQueueState::Empty
                };
                let expected_kind =
                    classify_disposition(created_queue, avail, admitted, unmatched, ready);
                let planned = plan_disposition_action(cap, admitted, created, unmatched, ready);
                match planned {
                    PlannedDisposition::Selected { batch_len, counts } => {
                        prop_assert_eq!(expected_kind, DispositionKind::Selected);
                        prop_assert_eq!(batch_len, selected_count(cap, admitted, created));
                        prop_assert_eq!(*counts.admitted(), admitted);
                        prop_assert_eq!(*counts.queued(), created);
                    }
                    PlannedDisposition::Blocked(counts) => {
                        prop_assert_eq!(expected_kind, DispositionKind::Blocked);
                        prop_assert_eq!(*counts.admitted(), admitted);
                        prop_assert_eq!(*counts.queued(), created);
                    }
                    PlannedDisposition::Stuck => {
                        prop_assert_eq!(expected_kind, DispositionKind::Stuck);
                    }
                    PlannedDisposition::Waiting => {
                        prop_assert_eq!(expected_kind, DispositionKind::Waiting);
                    }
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

mod plan_disposition_action_with_eligible {
    use super::super::{PlannedDisposition, plan_disposition_action_with_eligible};
    use super::*;

    proptest! {
        #[test]
        fn selects_min_remaining_eligible_and_blocks_paused_created_jobs(
            cap_raw in 1usize..=8,
            admitted_raw in 0usize..=8,
            total_raw in 0usize..=8,
            eligible_raw in 0usize..=8,
            unmatched_flag in any::<bool>(),
            ready_flag in any::<bool>(),
        ) {
            let eligible_bounded = eligible_raw.min(total_raw);
            if let (Some(cap), Some(admitted), Some(total), Some(eligible)) = (
                Capacity::try_from_usize(cap_raw),
                AdmissionCount::try_from_usize(admitted_raw),
                CreatedJobCount::try_from_usize(total_raw),
                CreatedJobCount::try_from_usize(eligible_bounded),
            ) {
                let unmatched = if unmatched_flag {
                    UnmatchedTokenState::Present
                } else {
                    UnmatchedTokenState::None
                };
                let ready = if ready_flag { ReadyWorkState::Available } else { ReadyWorkState::None };
                let out = plan_disposition_action_with_eligible(
                    cap, admitted, total, eligible, unmatched, ready,
                );
                let rem = cap_raw.saturating_sub(admitted_raw);
                if rem > 0 && eligible_bounded > 0 {
                    let ok = matches!(
                        out,
                        PlannedDisposition::Selected { batch_len, counts }
                            if batch_len == rem.min(eligible_bounded)
                                && counts.admitted().as_usize() == admitted_raw
                                && counts.queued().as_usize() == total_raw
                    );
                    prop_assert!(ok);
                } else if admitted_raw > 0 || total_raw > 0 {
                    prop_assert!(matches!(out, PlannedDisposition::Blocked(_)));
                } else if unmatched_flag && !ready_flag {
                    prop_assert_eq!(out, PlannedDisposition::Stuck);
                } else {
                    prop_assert_eq!(out, PlannedDisposition::Waiting);
                }
            }
        }
    }
}
