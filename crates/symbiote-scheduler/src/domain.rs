//! Bounded `verin` domain types for `symbiote-scheduler`.

#[cfg(verus_keep_ghost)]
use vstd::prelude::View;

/// Maximum admitted in-flight `Job` count per `Session` in `1..=1024`.
///
/// Zero is invalid because a `Session` must admit at least one `Job` to make
/// progress. Values above `1024` are rejected to keep admission bounded.
#[verin::domain(1..=1024)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Capacity(usize);

/// Bounded count of currently admitted in-flight `Job`s in `0..=2_147_483_647`.
#[verin::domain(0..=2_147_483_647)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AdmissionCount(usize);

/// Bounded count of queued `Created` `Job`s awaiting submission in `0..=2_147_483_647`.
#[verin::domain(0..=2_147_483_647)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CreatedJobCount(usize);

/// Bounded remaining submission capacity in `0..=1024`.
#[verin::domain(0..=1024)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AvailableCapacity(usize);

/// Validated non-zero pair of admitted and queued `Job` counts for a `Blocked` disposition.
///
/// Cross-field invariant enforces `admitted > 0 || queued > 0`, making
/// `Blocked(0, 0)` unrepresentable by construction.
#[verin::model]
#[verin::check(
    NoBlockedWork,
    "blocked disposition requires at least one admitted or queued job",
    exec = Self::check_non_empty,
    spec = Self::spec_non_empty
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockedCounts {
    /// Count of admitted in-flight `Job`s (`Submitted`, `Running`, `InDoubt`, `CancelObserved`).
    admitted: AdmissionCount,
    /// Count of queued `Created` `Job`s awaiting submission.
    queued: CreatedJobCount,
}

/// Closed state indicating whether any `Created` `Job`s are queued for submission.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CreatedQueueState {
    /// Zero `Created` `Job`s are currently queued.
    #[verin(wire = "empty")]
    Empty,
    /// At least one `Created` `Job` is queued for submission.
    #[verin(wire = "non_empty")]
    NonEmpty,
}

/// Closed state indicating whether any unmatched guarded data `Token`s exist.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UnmatchedTokenState {
    /// Zero unmatched guarded data `Token`s exist.
    #[verin(wire = "none")]
    None,
    /// At least one unmatched guarded data `Token` exists.
    #[verin(wire = "present")]
    Present,
}

/// Closed state indicating whether any non-submission transition or expansion work is ready.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReadyWorkState {
    /// No ready atomic transition, composite entry/exit, or pending expansion exists.
    #[verin(wire = "none")]
    None,
    /// At least one ready transition or pending expansion can make progress.
    #[verin(wire = "available")]
    Available,
}

/// Named total-order tie-breaking key `(rank_key, causal_depth, job_id)` for `Scheduler` ranking.
#[verin::model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TieBreakKey {
    /// Policy-assigned numeric priority rank (`0..=9223372036854775807`).
    #[verin(0..=9223372036854775807)]
    rank_key: u64,
    /// View-independent causal depth (`0..=65535`).
    #[verin(0..=65535)]
    causal_depth: u32,
    /// Unique `Job` identifier (`1..=9223372036854775807`).
    #[verin(1..=9223372036854775807)]
    job_id: u64,
}

/// Closed four-state classification of `SessionDisposition` priority.
///
/// Priority strictly follows declaration order: `Selected` outranks `Blocked`,
/// `Blocked` outranks `Stuck`, and `Stuck` outranks `Waiting`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DispositionKind {
    /// Ready `Created` `Job`s selected for submission within remaining capacity.
    #[verin(wire = "selected")]
    Selected,
    /// Active admitted `Job`s or exhausted capacity block new submissions.
    #[verin(wire = "blocked")]
    Blocked,
    /// Unmatched guarded `Token`s exist with zero ready transitions or pending expansions.
    #[verin(wire = "stuck")]
    Stuck,
    /// Quiescent `Session` awaiting materialization, expansion, or continuation.
    #[verin(wire = "waiting")]
    Waiting,
}

verin::verus! {
    impl Capacity {
        /// Return the underlying raw `usize` capacity bound in `1..=1024`.
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                1 <= out && out <= 1024,
        {
            *self.as_inner()
        }
    }

    impl AdmissionCount {
        /// Return the underlying raw `usize` admitted count in `0..=2_147_483_647`.
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                out <= 2_147_483_647,
        {
            *self.as_inner()
        }
    }

    impl CreatedJobCount {
        /// Return the underlying raw `usize` created-job count in `0..=2_147_483_647`.
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                out <= 2_147_483_647,
        {
            *self.as_inner()
        }
    }

    impl AvailableCapacity {
        /// Return the underlying raw `usize` available capacity in `0..=1024`.
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                out <= 1024,
        {
            *self.as_inner()
        }
    }

    impl BlockedCounts {
        /// Specification predicate enforcing `admitted@ > 0 || queued@ > 0`.
        pub open spec fn spec_non_empty(admitted: AdmissionCount, queued: CreatedJobCount) -> bool {
            admitted@ > 0 || queued@ > 0
        }

        /// Executable predicate matching [`Self::spec_non_empty`].
        #[inline]
        fn check_non_empty(admitted: &AdmissionCount, queued: &CreatedJobCount) -> (out: bool)
            ensures
                out == Self::spec_non_empty(*admitted, *queued),
        {
            admitted.as_usize() > 0 || queued.as_usize() > 0
        }
    }
}

#[cfg(test)]
mod tests {
    use core::str::FromStr;

    use verin::ClosedSet;

    use super::{
        AdmissionCount, AvailableCapacity, BlockedCounts, BlockedCountsError, Capacity,
        CreatedJobCount, CreatedQueueState, DispositionKind, ReadyWorkState, TieBreakKey,
        UnmatchedTokenState,
    };

    mod admission_count {
        use super::*;

        #[test]
        fn enforces_bounds_0_to_2_147_483_647() {
            let zero = AdmissionCount::const_new::<0>();
            let above_legacy = AdmissionCount::const_new::<100_000>();
            let max = AdmissionCount::const_new::<2_147_483_647>();
            assert_eq!(zero.as_usize(), 0);
            assert_eq!(above_legacy.as_usize(), 100_000);
            assert_eq!(max.as_usize(), 2_147_483_647);
            assert_eq!(AdmissionCount::try_new(4).map(AdmissionCount::as_usize), Ok(4));
            assert!(AdmissionCount::try_new(2_147_483_648).is_err());
        }
    }

    mod created_job_count {
        use super::*;

        #[test]
        fn enforces_bounds_0_to_2_147_483_647() {
            let zero = CreatedJobCount::const_new::<0>();
            let above_legacy = CreatedJobCount::const_new::<100_000>();
            let max = CreatedJobCount::const_new::<2_147_483_647>();
            assert_eq!(zero.as_usize(), 0);
            assert_eq!(above_legacy.as_usize(), 100_000);
            assert_eq!(max.as_usize(), 2_147_483_647);
            assert_eq!(CreatedJobCount::try_new(7).map(CreatedJobCount::as_usize), Ok(7));
            assert!(CreatedJobCount::try_new(2_147_483_648).is_err());
        }
    }

    mod available_capacity {
        use super::*;

        #[test]
        fn enforces_bounds_0_to_1024() {
            let zero = AvailableCapacity::const_new::<0>();
            let max = AvailableCapacity::const_new::<1024>();
            assert_eq!(zero.as_usize(), 0);
            assert_eq!(max.as_usize(), 1024);
            assert_eq!(AvailableCapacity::try_new(16).map(AvailableCapacity::as_usize), Ok(16));
            assert!(AvailableCapacity::try_new(1025).is_err());
        }
    }

    mod blocked_counts {
        use super::*;

        #[test]
        fn accepts_non_empty_counts_and_rejects_zero_zero() {
            let c1 = BlockedCounts::try_new(
                AdmissionCount::const_new::<1>(),
                CreatedJobCount::const_new::<0>(),
            );
            let c2 = BlockedCounts::try_new(
                AdmissionCount::const_new::<0>(),
                CreatedJobCount::const_new::<2>(),
            );
            let c3 = BlockedCounts::try_new(
                AdmissionCount::const_new::<3>(),
                CreatedJobCount::const_new::<4>(),
            );
            assert_eq!(c1.map(|c| (c.admitted().as_usize(), c.queued().as_usize())), Ok((1, 0)));
            assert_eq!(c2.map(|c| (c.admitted().as_usize(), c.queued().as_usize())), Ok((0, 2)));
            assert_eq!(
                c3.map(BlockedCounts::into_parts),
                Ok((AdmissionCount::const_new::<3>(), CreatedJobCount::const_new::<4>()))
            );
            assert_eq!(
                BlockedCounts::try_new(
                    AdmissionCount::const_new::<0>(),
                    CreatedJobCount::const_new::<0>()
                ),
                Err(BlockedCountsError::NoBlockedWork)
            );
            assert!(
                BlockedCounts::try_new_all(
                    AdmissionCount::const_new::<1>(),
                    CreatedJobCount::const_new::<0>()
                )
                .is_ok()
            );
            assert!(
                BlockedCounts::try_new_all(
                    AdmissionCount::const_new::<0>(),
                    CreatedJobCount::const_new::<0>()
                )
                .is_err()
            );
            assert!(
                BlockedCounts::try_new_all_capped(
                    4,
                    AdmissionCount::const_new::<0>(),
                    CreatedJobCount::const_new::<1>()
                )
                .is_ok()
            );
            assert!(
                BlockedCounts::try_new_all_capped(
                    4,
                    AdmissionCount::const_new::<0>(),
                    CreatedJobCount::const_new::<0>()
                )
                .is_err()
            );
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_zero_zero_wire_value() {
            let counts = BlockedCounts::try_new(
                AdmissionCount::const_new::<2>(),
                CreatedJobCount::const_new::<3>(),
            );
            assert!(counts.is_ok());
            if let Ok(counts) = counts {
                let encoded = serde_json::to_string(&counts);
                assert!(encoded.is_ok());
                if let Ok(json) = encoded {
                    assert_eq!(serde_json::from_str::<BlockedCounts>(&json).ok(), Some(counts));
                }
            }
            assert!(serde_json::from_str::<BlockedCounts>(r#"{"admitted":0,"queued":0}"#).is_err());
            assert!(
                serde_json::from_str::<BlockedCounts>(r#"{"admitted":2147483648,"queued":0}"#)
                    .is_err()
            );
        }
    }

    mod queue_and_work_states {
        use super::*;

        #[test]
        fn round_trips_closed_set_wire_values() {
            assert_eq!(
                CreatedQueueState::members(),
                &[CreatedQueueState::Empty, CreatedQueueState::NonEmpty]
            );
            for (idx, &state) in CreatedQueueState::members().iter().enumerate() {
                assert_eq!(state.index(), idx);
                assert_eq!(CreatedQueueState::parse(state.as_str()), Ok(state));
                assert_eq!(CreatedQueueState::from_str(state.as_str()), Ok(state));
                assert_eq!(state.to_string(), state.as_str());
            }
            assert!(CreatedQueueState::parse("bad").is_err());

            assert_eq!(
                UnmatchedTokenState::members(),
                &[UnmatchedTokenState::None, UnmatchedTokenState::Present]
            );
            for (idx, &state) in UnmatchedTokenState::members().iter().enumerate() {
                assert_eq!(state.index(), idx);
                assert_eq!(UnmatchedTokenState::parse(state.as_str()), Ok(state));
                assert_eq!(UnmatchedTokenState::from_str(state.as_str()), Ok(state));
                assert_eq!(state.to_string(), state.as_str());
            }
            assert!(UnmatchedTokenState::parse("bad").is_err());

            assert_eq!(
                ReadyWorkState::members(),
                &[ReadyWorkState::None, ReadyWorkState::Available]
            );
            for (idx, &state) in ReadyWorkState::members().iter().enumerate() {
                assert_eq!(state.index(), idx);
                assert_eq!(ReadyWorkState::parse(state.as_str()), Ok(state));
                assert_eq!(ReadyWorkState::from_str(state.as_str()), Ok(state));
                assert_eq!(state.to_string(), state.as_str());
            }
            assert!(ReadyWorkState::parse("bad").is_err());
        }
    }

    mod tie_break_key {
        use super::*;

        #[test]
        fn validates_field_bounds_and_exposes_named_accessors() {
            let valid = TieBreakKey::try_new(3, 5, 9);
            assert_eq!(
                valid.map(|k| (*k.rank_key(), *k.causal_depth(), *k.job_id())),
                Ok((3, 5, 9))
            );
            assert!(TieBreakKey::try_new(0, 0, 0).is_err());
            assert!(TieBreakKey::try_new(0, 65_536, 1).is_err());
            assert!(TieBreakKey::try_new(u64::MAX, 0, 1).is_err());
            assert!(TieBreakKey::try_new(0, 0, u64::MAX).is_err());
        }
    }

    mod capacity {
        use super::*;

        #[test]
        fn accepts_valid_bounds_and_rejects_out_of_range() {
            let min = Capacity::const_new::<1>();
            let max = Capacity::const_new::<1024>();
            assert_eq!(*min.as_inner(), 1);
            assert_eq!(max.into_inner(), 1024);
            assert_eq!(Capacity::try_new(1), Ok(min));
            assert_eq!(Capacity::try_new(1024), Ok(max));
            assert_eq!(Capacity::try_from(1usize), Ok(min));
            assert_eq!(Capacity::from_str("64").ok(), Capacity::try_new(64).ok());
            assert_eq!(min.to_string(), "1");
            assert!(Capacity::try_new(0).is_err());
            assert!(Capacity::try_new(1025).is_err());
            assert!(Capacity::from_str("0").is_err());
            assert!(Capacity::from_str("1025").is_err());
            assert!(Capacity::from_str("invalid").is_err());
            assert!(min < max);
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_out_of_range() {
            let cap = Capacity::const_new::<8>();
            assert_eq!(serde_json::to_string(&cap).ok().as_deref(), Some("8"));
            assert_eq!(serde_json::from_str::<Capacity>("8").ok(), Some(cap));
            assert!(serde_json::from_str::<Capacity>("0").is_err());
            assert!(serde_json::from_str::<Capacity>("1025").is_err());
            assert!(serde_json::from_str::<Capacity>("\"8\"").is_err());
        }

        mod as_usize {
            use super::*;

            #[test]
            fn returns_underlying_capacity_bound() {
                assert_eq!(Capacity::const_new::<1>().as_usize(), 1);
                assert_eq!(Capacity::const_new::<32>().as_usize(), 32);
                assert_eq!(Capacity::const_new::<1024>().as_usize(), 1024);
            }
        }
    }

    mod disposition_kind {
        use super::*;

        #[test]
        fn enforces_four_state_closed_set_and_priority_order() {
            assert_eq!(
                DispositionKind::members(),
                &[
                    DispositionKind::Selected,
                    DispositionKind::Blocked,
                    DispositionKind::Stuck,
                    DispositionKind::Waiting,
                ]
            );
            for (idx, &kind) in DispositionKind::members().iter().enumerate() {
                assert_eq!(kind.index(), idx);
                assert_eq!(*kind.refined_index().as_inner(), idx);
                assert_eq!(DispositionKind::verus_from_index(idx), Some(kind));
                assert_eq!(DispositionKind::parse(kind.as_str()), Ok(kind));
                assert_eq!(DispositionKind::from_str(kind.as_str()), Ok(kind));
                assert_eq!(
                    DispositionKind::verus_parse_bytes(kind.as_str().as_bytes()),
                    Some(kind)
                );
                assert_eq!(kind.to_string(), kind.as_str());
            }
            assert_eq!(DispositionKind::verus_from_index(4), None);
            assert_eq!(DispositionKind::verus_parse_bytes(b"unknown"), None);
            assert!(DispositionKind::parse("unknown").is_err());
            assert!(DispositionKind::from_str("unknown").is_err());
            assert!(DispositionKind::Selected < DispositionKind::Blocked);
            assert!(DispositionKind::Blocked < DispositionKind::Stuck);
            assert!(DispositionKind::Stuck < DispositionKind::Waiting);
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_unknown_wire_values() {
            for &kind in DispositionKind::members() {
                let encoded = serde_json::to_string(&kind);
                assert!(encoded.is_ok());
                if let Ok(json) = encoded {
                    assert_eq!(serde_json::from_str::<DispositionKind>(&json).ok(), Some(kind));
                }
            }
            assert!(serde_json::from_str::<DispositionKind>("\"unknown\"").is_err());
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use verin::ClosedSet;

    use super::{
        AdmissionCount, AvailableCapacity, BlockedCounts, Capacity, CreatedJobCount,
        CreatedQueueState, DispositionKind, ReadyWorkState, TieBreakKey, UnmatchedTokenState,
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
                let res = AdmissionCount::try_new(raw);
                prop_assert_eq!(res.is_ok(), expected);
                if let Ok(val) = res {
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
                let res = CreatedJobCount::try_new(raw);
                prop_assert_eq!(res.is_ok(), expected);
                if let Ok(val) = res {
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
                let res = AvailableCapacity::try_new(raw);
                prop_assert_eq!(res.is_ok(), expected);
                if let Ok(val) = res {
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
                admitted_raw in 0usize..=16,
                queued_raw in 0usize..=16,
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
                let result = Capacity::try_new(raw);
                prop_assert_eq!(result.is_ok(), expected);
                if let Ok(cap) = result {
                    prop_assert_eq!(cap.into_inner(), raw);
                }
            }
        }

        mod as_usize {
            use super::*;

            proptest! {
                #[test]
                fn equals_validated_raw_value(raw in 1usize..=1024) {
                    let cap = Capacity::try_new(raw);
                    prop_assert_eq!(cap.map(Capacity::as_usize), Ok(raw));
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
}
