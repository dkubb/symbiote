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

    #[test]
    fn computes_exact_difference_and_saturates_at_zero() {
        let cap = Capacity::const_new::<4>();
        assert_eq!(remaining_capacity(cap, AdmissionCount::const_new::<0>()), 4);
        assert_eq!(remaining_capacity(cap, AdmissionCount::const_new::<1>()), 3);
        assert_eq!(remaining_capacity(cap, AdmissionCount::const_new::<3>()), 1);
        assert_eq!(remaining_capacity(cap, AdmissionCount::const_new::<4>()), 0);
        assert_eq!(remaining_capacity(cap, AdmissionCount::const_new::<5>()), 0);
        assert_eq!(remaining_capacity(cap, AdmissionCount::const_new::<100_000>()), 0);
        assert_eq!(remaining_capacity(cap, AdmissionCount::const_new::<2_147_483_647>()), 0);
    }
}

mod selected_count {
    use super::*;

    #[test]
    fn caps_created_count_to_remaining_capacity() {
        let cap = Capacity::const_new::<4>();
        assert_eq!(
            selected_count(
                cap,
                AdmissionCount::const_new::<0>(),
                CreatedJobCount::const_new::<0>()
            ),
            0
        );
        assert_eq!(
            selected_count(
                cap,
                AdmissionCount::const_new::<0>(),
                CreatedJobCount::const_new::<2>()
            ),
            2
        );
        assert_eq!(
            selected_count(
                cap,
                AdmissionCount::const_new::<0>(),
                CreatedJobCount::const_new::<4>()
            ),
            4
        );
        assert_eq!(
            selected_count(
                cap,
                AdmissionCount::const_new::<0>(),
                CreatedJobCount::const_new::<9>()
            ),
            4
        );
        assert_eq!(
            selected_count(
                cap,
                AdmissionCount::const_new::<3>(),
                CreatedJobCount::const_new::<5>()
            ),
            1
        );
        assert_eq!(
            selected_count(
                cap,
                AdmissionCount::const_new::<4>(),
                CreatedJobCount::const_new::<5>()
            ),
            0
        );
        assert_eq!(
            selected_count(
                cap,
                AdmissionCount::const_new::<7>(),
                CreatedJobCount::const_new::<5>()
            ),
            0
        );
    }
}

mod selected_batch_limit {
    use super::*;

    #[test]
    fn returns_verified_capacity_iff_created_and_remaining_capacity_are_positive() {
        let cap = Capacity::const_new::<4>();
        assert_eq!(
            selected_batch_limit(
                cap,
                AdmissionCount::const_new::<0>(),
                CreatedJobCount::const_new::<0>()
            ),
            None
        );
        assert_eq!(
            selected_batch_limit(
                cap,
                AdmissionCount::const_new::<4>(),
                CreatedJobCount::const_new::<3>()
            ),
            None
        );
        assert_eq!(
            selected_batch_limit(
                cap,
                AdmissionCount::const_new::<0>(),
                CreatedJobCount::const_new::<2>()
            ),
            Some(Capacity::const_new::<2>())
        );
        assert_eq!(
            selected_batch_limit(
                cap,
                AdmissionCount::const_new::<1>(),
                CreatedJobCount::const_new::<9>()
            ),
            Some(Capacity::const_new::<3>())
        );
    }
}

mod classify_disposition {
    use super::*;

    #[test]
    fn enforces_selected_blocked_stuck_waiting_priority() {
        assert_eq!(
            classify_disposition(
                CreatedQueueState::NonEmpty,
                AvailableCapacity::const_new::<1>(),
                AdmissionCount::const_new::<0>(),
                UnmatchedTokenState::Present,
                ReadyWorkState::None,
            ),
            DispositionKind::Selected
        );
        assert_eq!(
            classify_disposition(
                CreatedQueueState::NonEmpty,
                AvailableCapacity::const_new::<2>(),
                AdmissionCount::const_new::<3>(),
                UnmatchedTokenState::Present,
                ReadyWorkState::Available,
            ),
            DispositionKind::Selected
        );
        assert_eq!(
            classify_disposition(
                CreatedQueueState::NonEmpty,
                AvailableCapacity::const_new::<0>(),
                AdmissionCount::const_new::<0>(),
                UnmatchedTokenState::Present,
                ReadyWorkState::None,
            ),
            DispositionKind::Blocked
        );
        assert_eq!(
            classify_disposition(
                CreatedQueueState::NonEmpty,
                AvailableCapacity::const_new::<0>(),
                AdmissionCount::const_new::<2>(),
                UnmatchedTokenState::Present,
                ReadyWorkState::None,
            ),
            DispositionKind::Blocked
        );
        assert_eq!(
            classify_disposition(
                CreatedQueueState::Empty,
                AvailableCapacity::const_new::<4>(),
                AdmissionCount::const_new::<1>(),
                UnmatchedTokenState::Present,
                ReadyWorkState::None,
            ),
            DispositionKind::Blocked
        );
        assert_eq!(
            classify_disposition(
                CreatedQueueState::Empty,
                AvailableCapacity::const_new::<4>(),
                AdmissionCount::const_new::<0>(),
                UnmatchedTokenState::Present,
                ReadyWorkState::None,
            ),
            DispositionKind::Stuck
        );
        assert_eq!(
            classify_disposition(
                CreatedQueueState::Empty,
                AvailableCapacity::const_new::<4>(),
                AdmissionCount::const_new::<0>(),
                UnmatchedTokenState::Present,
                ReadyWorkState::Available,
            ),
            DispositionKind::Waiting
        );
        assert_eq!(
            classify_disposition(
                CreatedQueueState::Empty,
                AvailableCapacity::const_new::<4>(),
                AdmissionCount::const_new::<0>(),
                UnmatchedTokenState::None,
                ReadyWorkState::None,
            ),
            DispositionKind::Waiting
        );
        assert_eq!(
            classify_disposition(
                CreatedQueueState::Empty,
                AvailableCapacity::const_new::<4>(),
                AdmissionCount::const_new::<0>(),
                UnmatchedTokenState::None,
                ReadyWorkState::Available,
            ),
            DispositionKind::Waiting
        );
    }
}

mod compare_tie_break {
    use super::*;

    #[test]
    fn orders_by_rank_then_causal_depth_then_job_id() {
        let keys = (
            TieBreakKey::try_new(1, 9, 9).ok(),
            TieBreakKey::try_new(2, 0, 1).ok(),
            TieBreakKey::try_new(1, 2, 9).ok(),
            TieBreakKey::try_new(1, 3, 1).ok(),
            TieBreakKey::try_new(1, 2, 3).ok(),
            TieBreakKey::try_new(1, 2, 4).ok(),
        );
        assert!(matches!(keys, (Some(_), Some(_), Some(_), Some(_), Some(_), Some(_))));
        if let (Some(k199), Some(k201), Some(k129), Some(k131), Some(k123), Some(k124)) = keys {
            assert!(compare_tie_break(k199, k201));
            assert!(!compare_tie_break(k201, k199));
            assert!(compare_tie_break(k129, k131));
            assert!(!compare_tie_break(k131, k129));
            assert!(compare_tie_break(k123, k124));
            assert!(!compare_tie_break(k124, k123));
            assert!(!compare_tie_break(k123, k123));
        }
    }
}

mod compare_job_order {
    use core::cmp::Ordering;

    use symbiote_kernel::JobId;

    use super::super::compare_job_order;

    #[test]
    fn orders_by_rank_then_causal_depth_then_job_id() {
        let (low, high) = (JobId::const_new::<1>(), JobId::const_new::<2>());

        assert_eq!(compare_job_order(Ordering::Less, (1, high), (0, low)), Ordering::Less);
        assert_eq!(compare_job_order(Ordering::Greater, (0, low), (1, high)), Ordering::Greater);
        assert_eq!(compare_job_order(Ordering::Equal, (0, high), (1, low)), Ordering::Less);
        assert_eq!(compare_job_order(Ordering::Equal, (1, low), (0, high)), Ordering::Greater);
        assert_eq!(compare_job_order(Ordering::Equal, (1, low), (1, high)), Ordering::Less);
        assert_eq!(compare_job_order(Ordering::Equal, (1, high), (1, low)), Ordering::Greater);
        assert_eq!(compare_job_order(Ordering::Equal, (1, low), (1, low)), Ordering::Equal);
    }
}

mod eligible_queue_counts {
    use super::super::EligibleQueueCounts;
    use super::*;

    mod try_new {
        use super::*;

        #[test]
        fn accepts_eligible_within_total_and_rejects_malformed_pairs() {
            assert_eq!(
                EligibleQueueCounts::try_new(
                    CreatedJobCount::const_new::<0>(),
                    CreatedJobCount::const_new::<1>(),
                ),
                None
            );
            assert_eq!(
                EligibleQueueCounts::try_new(
                    CreatedJobCount::const_new::<1>(),
                    CreatedJobCount::const_new::<2>(),
                ),
                None
            );
            assert_eq!(
                EligibleQueueCounts::try_new(
                    CreatedJobCount::const_new::<1024>(),
                    CreatedJobCount::const_new::<1025>(),
                ),
                None
            );

            for (total, eligible) in [
                (CreatedJobCount::const_new::<0>(), CreatedJobCount::const_new::<0>()),
                (CreatedJobCount::const_new::<2>(), CreatedJobCount::const_new::<1>()),
                (CreatedJobCount::const_new::<1024>(), CreatedJobCount::const_new::<1024>()),
                (
                    CreatedJobCount::const_new::<2_147_483_647>(),
                    CreatedJobCount::const_new::<1024>(),
                ),
                (
                    CreatedJobCount::const_new::<2_147_483_647>(),
                    CreatedJobCount::const_new::<2_147_483_647>(),
                ),
            ] {
                let constructed = EligibleQueueCounts::try_new(total, eligible);
                assert!(constructed.is_some());
                if let Some(queue) = constructed {
                    assert_eq!(queue.total(), total);
                    assert_eq!(queue.eligible(), eligible);
                }
            }
        }
    }

    mod all_eligible {
        use super::*;

        #[test]
        fn matches_total_and_eligible_counts() {
            for total in [
                CreatedJobCount::const_new::<0>(),
                CreatedJobCount::const_new::<5>(),
                CreatedJobCount::const_new::<1024>(),
            ] {
                let queue = EligibleQueueCounts::all_eligible(total);
                assert_eq!(queue.total(), total);
                assert_eq!(queue.eligible(), total);
                assert_eq!(EligibleQueueCounts::try_new(total, total), Some(queue));
            }
        }
    }

    mod total {
        use super::*;

        #[test]
        fn returns_validated_total_created_count() {
            let queue = EligibleQueueCounts::try_new(
                CreatedJobCount::const_new::<1024>(),
                CreatedJobCount::const_new::<3>(),
            );
            assert_eq!(
                queue.map(EligibleQueueCounts::total),
                Some(CreatedJobCount::const_new::<1024>())
            );
        }
    }

    mod eligible {
        use super::*;

        #[test]
        fn returns_validated_eligible_created_count() {
            let queue = EligibleQueueCounts::try_new(
                CreatedJobCount::const_new::<1024>(),
                CreatedJobCount::const_new::<3>(),
            );
            assert_eq!(
                queue.map(EligibleQueueCounts::eligible),
                Some(CreatedJobCount::const_new::<3>())
            );
        }
    }
}

mod selected_disposition {
    use super::super::{
        EligibleQueueCounts, PlannedDisposition, SelectedDisposition,
        plan_disposition_action_with_eligible,
    };
    use super::*;
    use crate::BlockedCounts;

    mod batch_len {
        use super::*;

        #[test]
        fn returns_verified_batch_length_bounded_by_capacity_and_queued() {
            let queue = EligibleQueueCounts::try_new(
                CreatedJobCount::const_new::<5>(),
                CreatedJobCount::const_new::<2>(),
            );
            assert!(queue.is_some());
            if let Some(queue) = queue {
                let planned = plan_disposition_action_with_eligible(
                    Capacity::const_new::<4>(),
                    AdmissionCount::const_new::<1>(),
                    queue,
                    UnmatchedTokenState::None,
                    ReadyWorkState::None,
                );
                assert!(matches!(planned, PlannedDisposition::Selected(_)));
                if let PlannedDisposition::Selected(selected) = planned {
                    let _: SelectedDisposition = selected;
                    assert_eq!(selected.batch_len(), 2);
                    assert!(selected.batch_len() <= selected.counts().queued().as_usize());
                }
            }
        }
    }

    mod counts {
        use super::*;

        #[test]
        fn returns_total_queued_and_admitted_blocked_counts() {
            let expected = BlockedCounts::try_new(
                AdmissionCount::const_new::<1>(),
                CreatedJobCount::const_new::<5>(),
            );
            let queue = EligibleQueueCounts::try_new(
                CreatedJobCount::const_new::<5>(),
                CreatedJobCount::const_new::<2>(),
            );
            assert!(expected.is_ok() && queue.is_some());
            if let (Ok(expected), Some(queue)) = (expected, queue) {
                let planned = plan_disposition_action_with_eligible(
                    Capacity::const_new::<4>(),
                    AdmissionCount::const_new::<1>(),
                    queue,
                    UnmatchedTokenState::None,
                    ReadyWorkState::None,
                );
                assert!(matches!(planned, PlannedDisposition::Selected(_)));
                if let PlannedDisposition::Selected(selected) = planned {
                    assert_eq!(selected.counts(), expected);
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
    use crate::BlockedCounts;

    #[test]
    fn dispatches_all_four_dispositions_when_all_created_are_eligible() {
        let cap = Capacity::const_new::<4>();
        let selected_counts = BlockedCounts::try_new(
            AdmissionCount::const_new::<1>(),
            CreatedJobCount::const_new::<5>(),
        );
        let blocked_counts = BlockedCounts::try_new(
            AdmissionCount::const_new::<4>(),
            CreatedJobCount::const_new::<2>(),
        );
        let admitted_only = BlockedCounts::try_new(
            AdmissionCount::const_new::<1>(),
            CreatedJobCount::const_new::<0>(),
        );
        assert!(selected_counts.is_ok() && blocked_counts.is_ok() && admitted_only.is_ok());
        if let (Ok(selected_counts), Ok(blocked_counts), Ok(admitted_only)) =
            (selected_counts, blocked_counts, admitted_only)
        {
            assert!(matches!(
                plan_disposition_action_with_eligible(
                    cap,
                    AdmissionCount::const_new::<1>(),
                    EligibleQueueCounts::all_eligible(CreatedJobCount::const_new::<5>()),
                    UnmatchedTokenState::Present,
                    ReadyWorkState::None,
                ),
                PlannedDisposition::Selected(selected)
                    if selected.batch_len() == 3 && selected.counts() == selected_counts
            ));
            assert_eq!(
                plan_disposition_action_with_eligible(
                    cap,
                    AdmissionCount::const_new::<4>(),
                    EligibleQueueCounts::all_eligible(CreatedJobCount::const_new::<2>()),
                    UnmatchedTokenState::Present,
                    ReadyWorkState::None,
                ),
                PlannedDisposition::Blocked(blocked_counts)
            );
            assert_eq!(
                plan_disposition_action_with_eligible(
                    cap,
                    AdmissionCount::const_new::<1>(),
                    EligibleQueueCounts::all_eligible(CreatedJobCount::const_new::<0>()),
                    UnmatchedTokenState::Present,
                    ReadyWorkState::None,
                ),
                PlannedDisposition::Blocked(admitted_only)
            );
        }
        let empty_queue = EligibleQueueCounts::all_eligible(CreatedJobCount::const_new::<0>());
        assert_eq!(
            plan_disposition_action_with_eligible(
                cap,
                AdmissionCount::const_new::<0>(),
                empty_queue,
                UnmatchedTokenState::Present,
                ReadyWorkState::None,
            ),
            PlannedDisposition::Stuck
        );
        assert_eq!(
            plan_disposition_action_with_eligible(
                cap,
                AdmissionCount::const_new::<0>(),
                empty_queue,
                UnmatchedTokenState::Present,
                ReadyWorkState::Available,
            ),
            PlannedDisposition::Waiting
        );
        assert_eq!(
            plan_disposition_action_with_eligible(
                cap,
                AdmissionCount::const_new::<0>(),
                empty_queue,
                UnmatchedTokenState::None,
                ReadyWorkState::None,
            ),
            PlannedDisposition::Waiting
        );
    }

    #[test]
    fn selects_eligible_subset_and_blocks_paused_only_queues() {
        let cap = Capacity::const_new::<2>();
        let counts = BlockedCounts::try_new(
            AdmissionCount::const_new::<0>(),
            CreatedJobCount::const_new::<2>(),
        );
        let one_of_two = EligibleQueueCounts::try_new(
            CreatedJobCount::const_new::<2>(),
            CreatedJobCount::const_new::<1>(),
        );
        let zero_of_two = EligibleQueueCounts::try_new(
            CreatedJobCount::const_new::<2>(),
            CreatedJobCount::const_new::<0>(),
        );
        assert!(counts.is_ok() && one_of_two.is_some() && zero_of_two.is_some());
        if let (Ok(counts), Some(one_of_two), Some(zero_of_two)) = (counts, one_of_two, zero_of_two)
        {
            assert!(matches!(
                plan_disposition_action_with_eligible(
                    cap,
                    AdmissionCount::const_new::<0>(),
                    one_of_two,
                    UnmatchedTokenState::None,
                    ReadyWorkState::None,
                ),
                PlannedDisposition::Selected(selected)
                    if selected.batch_len() == 1 && selected.counts() == counts
            ));
            assert_eq!(
                plan_disposition_action_with_eligible(
                    cap,
                    AdmissionCount::const_new::<0>(),
                    zero_of_two,
                    UnmatchedTokenState::None,
                    ReadyWorkState::None,
                ),
                PlannedDisposition::Blocked(counts)
            );
        }
    }
}
