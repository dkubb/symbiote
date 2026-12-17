use proptest::prelude::*;
use verin::ClosedSet;

use super::{
    AdmissionCount, AvailableCapacity, BlockedCounts, Capacity, CreatedJobCount, CreatedQueueState,
    DispositionKind, ReadyWorkState, TieBreakKey, UnmatchedTokenState,
};

mod admission_count {
    use super::*;

    proptest! {
        #[test]
        fn try_new_matches_inclusive_bound(
            raw in prop_oneof![
                0usize..=100_000,
                2_147_483_600usize..=2_147_483_700,
            ]
        ) {
            let expected = raw <= 2_147_483_647;
            let res = AdmissionCount::try_from_usize(raw);
            prop_assert_eq!(res.is_some(), expected);
            if let Some(val) = res {
                prop_assert_eq!(val.as_usize(), raw);
            }
        }
    }
}

mod created_job_count {
    use super::*;

    proptest! {
        #[test]
        fn try_new_matches_inclusive_bound(
            raw in prop_oneof![
                0usize..=100_000,
                2_147_483_600usize..=2_147_483_700,
            ]
        ) {
            let expected = raw <= 2_147_483_647;
            let res = CreatedJobCount::try_from_usize(raw);
            prop_assert_eq!(res.is_some(), expected);
            if let Some(val) = res {
                prop_assert_eq!(val.as_usize(), raw);
            }
        }
    }
}

mod available_capacity {
    use super::*;

    proptest! {
        #[test]
        fn try_new_matches_inclusive_bound(raw in 0usize..=2048) {
            let expected = raw <= 1024;
            let res = AvailableCapacity::try_from_usize(raw);
            prop_assert_eq!(res.is_some(), expected);
            if let Some(val) = res {
                prop_assert_eq!(val.as_usize(), raw);
            }
        }
    }
}

mod blocked_counts {
    use super::*;

    proptest! {
        #[test]
        fn try_new_matches_non_empty_cross_field_invariant(
            admitted_raw in 0u32..=16,
            queued_raw in 0u32..=16,
        ) {
            if let (Ok(admitted), Ok(queued)) = (
                AdmissionCount::try_new(admitted_raw),
                CreatedJobCount::try_new(queued_raw),
            ) {
                let expected = admitted_raw > 0 || queued_raw > 0;
                let built = BlockedCounts::try_new(admitted, queued);
                prop_assert_eq!(built.is_ok(), expected);
                if let Ok(counts) = built {
                    prop_assert_eq!(*counts.admitted(), admitted);
                    prop_assert_eq!(*counts.queued(), queued);
                }
            }
        }
    }
}

mod queue_and_work_states {
    use super::*;

    proptest! {
        #[test]
        fn closed_sets_round_trip(idx in 0usize..2) {
            let c = CreatedQueueState::members()[idx];
            prop_assert_eq!(CreatedQueueState::parse(c.as_str()), Ok(c));
            let u = UnmatchedTokenState::members()[idx];
            prop_assert_eq!(UnmatchedTokenState::parse(u.as_str()), Ok(u));
            let r = ReadyWorkState::members()[idx];
            prop_assert_eq!(ReadyWorkState::parse(r.as_str()), Ok(r));
        }
    }
}

mod tie_break_key {
    use super::*;

    proptest! {
        #[test]
        fn accepts_bounded_fields_and_preserves_accessors(
            rank_key in 0u64..=1000,
            causal_depth in 0u32..=65_535,
            job_id in 1u64..=1000,
        ) {
            let built = TieBreakKey::try_new(rank_key, causal_depth, job_id);
            prop_assert_eq!(
                built.map(|k| (*k.rank_key(), *k.causal_depth(), *k.job_id())),
                Ok((rank_key, causal_depth, job_id))
            );
        }
    }
}

mod capacity {
    use super::*;

    proptest! {
        #[test]
        fn try_new_matches_inclusive_bound(raw in 0usize..=4096) {
            let expected = (1..=1024).contains(&raw);
            let result = Capacity::try_from_usize(raw);
            prop_assert_eq!(result.is_some(), expected);
            if let Some(cap) = result {
                prop_assert_eq!(cap.as_usize(), raw);
            }
        }
    }

    mod as_usize {
        use super::*;

        proptest! {
            #[test]
            fn equals_validated_raw_value(raw in 1usize..=1024) {
                let cap = Capacity::try_from_usize(raw);
                prop_assert_eq!(cap.map(Capacity::as_usize), Some(raw));
            }
        }
    }
}

mod disposition_kind {
    use super::*;

    proptest! {
        #[test]
        fn index_and_wire_representation_round_trip(idx in 0usize..4) {
            let kind = DispositionKind::members()[idx];
            prop_assert_eq!(kind.index(), idx);
            prop_assert_eq!(DispositionKind::verus_from_index(idx), Some(kind));
            prop_assert_eq!(DispositionKind::parse(kind.as_str()), Ok(kind));
            prop_assert_eq!(DispositionKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
        }
    }
}
