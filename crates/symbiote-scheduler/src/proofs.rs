//! Verus-verified admission capacity, disposition priority, and tie-breaking proofs
//! for `symbiote-scheduler`.

#[cfg(verus_keep_ghost)]
use vstd::prelude::{View, int};

#[cfg(verus_keep_ghost)]
use crate::domain::BlockedCounts;
use crate::domain::{
    AdmissionCount, AvailableCapacity, Capacity, CreatedJobCount, CreatedQueueState,
    DispositionKind, ReadyWorkState, TieBreakKey, UnmatchedTokenState,
};

verin::verus! {

    /// Specification of saturating remaining admission capacity.
    pub open spec fn spec_remaining_capacity(cap: int, admitted: int) -> int {
        if admitted >= cap {
            0
        } else {
            cap - admitted
        }
    }

    /// Compute the verified remaining admission capacity for `capacity` and `admitted`.
    ///
    /// Returns `capacity - admitted` when `admitted <= capacity`,
    /// or `0` when `admitted >= capacity`.
    #[inline]
    #[must_use]
    pub const fn remaining_capacity(capacity: Capacity, admitted: AdmissionCount) -> (out: usize)
        ensures
            out == spec_remaining_capacity(capacity@ as int, admitted@ as int),
            admitted@ <= capacity@ ==> out == capacity@ - admitted@,
            admitted@ >= capacity@ ==> out == 0,
            out <= capacity@,
            out <= 1024,
    {
        capacity.as_usize().saturating_sub(admitted.as_usize())
    }

    /// Prove that `spec_remaining_capacity` is exact below capacity and zero at or above capacity.
    pub proof fn remaining_capacity_exact(cap: int, admitted: int)
        requires
            1 <= cap && cap <= 1024,
            0 <= admitted,
        ensures
            admitted <= cap ==> spec_remaining_capacity(cap, admitted) == cap - admitted,
            admitted >= cap ==> spec_remaining_capacity(cap, admitted) == 0,
            0 <= spec_remaining_capacity(cap, admitted) && spec_remaining_capacity(cap, admitted) <= cap,
    {
    }

    /// Specification of the exact count of `Created` `Job`s selected for submission.
    pub open spec fn spec_selected_count(cap: int, admitted: int, created: int) -> int {
        let available = spec_remaining_capacity(cap, admitted);
        if created <= available {
            created
        } else {
            available
        }
    }

    /// Compute the verified number of `Created` `Job`s that fit within remaining capacity.
    ///
    /// Guarantees `out <= remaining_capacity(capacity, admitted)`,
    /// `out <= created`, and `out + admitted <= capacity` whenever
    /// `admitted <= capacity`.
    #[inline]
    #[must_use]
    pub const fn selected_count(
        capacity: Capacity,
        admitted: AdmissionCount,
        created: CreatedJobCount,
    ) -> (out: usize)
        ensures
            out == spec_selected_count(
                capacity@ as int,
                admitted@ as int,
                created@ as int,
            ),
            out <= spec_remaining_capacity(capacity@ as int, admitted@ as int),
            out <= created@,
            out <= capacity@,
            out <= 1024,
            admitted@ <= capacity@ ==> out + admitted@ <= capacity@,
    {
        let available = remaining_capacity(capacity, admitted);
        let created_raw = created.as_usize();
        if created_raw <= available {
            created_raw
        } else {
            available
        }
    }

    /// Compute the verified non-zero [`Capacity`] batch size for selecting `Created` `Job`s,
    /// or `None` when either `created` is zero or remaining capacity is zero.
    #[inline]
    #[must_use]
    pub fn selected_batch_limit(
        capacity: Capacity,
        admitted: AdmissionCount,
        created: CreatedJobCount,
    ) -> (out: Option<Capacity>)
        ensures
            out.is_some() <==> (
                created@ > 0
                && spec_remaining_capacity(capacity@ as int, admitted@ as int) > 0
            ),
            out matches Some(limit) ==> (
                limit@ == spec_selected_count(
                    capacity@ as int,
                    admitted@ as int,
                    created@ as int,
                )
                && 1 <= limit@ && limit@ <= 1024
                && limit@ <= created@
            ),
    {
        let count = selected_count(capacity, admitted, created);
        if count == 0 {
            None
        } else {
            Capacity::try_new(count).ok()
        }
    }

    /// Prove that selecting up to remaining capacity never exceeds `cap`.
    pub proof fn selected_count_preserves_capacity_bound(cap: int, admitted: int, created: int)
        requires
            1 <= cap && cap <= 1024,
            0 <= admitted,
            0 <= created,
        ensures
            spec_selected_count(cap, admitted, created) <= spec_remaining_capacity(cap, admitted),
            spec_selected_count(cap, admitted, created) <= created,
            admitted <= cap ==> spec_selected_count(cap, admitted, created) + admitted <= cap,
            admitted >= cap ==> spec_selected_count(cap, admitted, created) == 0,
    {
    }

    /// Specification of four-state `DispositionKind` priority (`Selected` > `Blocked` > `Stuck` > `Waiting`).
    pub open spec fn spec_classify_disposition(
        created_queue: CreatedQueueState,
        available_capacity: int,
        admitted: int,
        unmatched_tokens: UnmatchedTokenState,
        ready_work: ReadyWorkState,
    ) -> DispositionKind {
        let has_created = created_queue == CreatedQueueState::NonEmpty;
        let has_unmatched = unmatched_tokens == UnmatchedTokenState::Present;
        let has_ready = ready_work == ReadyWorkState::Available;
        if has_created && available_capacity > 0 {
            DispositionKind::Selected
        } else if has_created || admitted > 0 {
            DispositionKind::Blocked
        } else if has_unmatched && !has_ready {
            DispositionKind::Stuck
        } else {
            DispositionKind::Waiting
        }
    }

    /// Classify a `Session` into its four-state [`DispositionKind`] in strict priority order.
    ///
    /// Priority strictly enforces `Selected` > `Blocked` > `Stuck` > `Waiting`:
    /// - `Selected` iff `created_queue == NonEmpty && available_capacity > 0`.
    /// - `Blocked` iff not `Selected` and `(created_queue == NonEmpty || admitted > 0)`.
    /// - `Stuck` iff `created_queue == Empty && admitted == 0 && unmatched_tokens == Present && ready_work == None`.
    /// - `Waiting` otherwise.
    #[inline]
    #[must_use]
    pub const fn classify_disposition(
        created_queue: CreatedQueueState,
        available_capacity: AvailableCapacity,
        admitted: AdmissionCount,
        unmatched_tokens: UnmatchedTokenState,
        ready_work: ReadyWorkState,
    ) -> (out: DispositionKind)
        ensures
            out == spec_classify_disposition(
                created_queue,
                available_capacity@ as int,
                admitted@ as int,
                unmatched_tokens,
                ready_work,
            ),
            (created_queue == CreatedQueueState::NonEmpty && available_capacity@ > 0)
                <==> (out == DispositionKind::Selected),
            (!(created_queue == CreatedQueueState::NonEmpty && available_capacity@ > 0)
                && (created_queue == CreatedQueueState::NonEmpty || admitted@ > 0))
                <==> (out == DispositionKind::Blocked),
            (created_queue == CreatedQueueState::Empty
                && admitted@ == 0
                && unmatched_tokens == UnmatchedTokenState::Present
                && ready_work == ReadyWorkState::None)
                <==> (out == DispositionKind::Stuck),
            (created_queue == CreatedQueueState::Empty
                && admitted@ == 0
                && (unmatched_tokens == UnmatchedTokenState::None
                    || ready_work == ReadyWorkState::Available))
                <==> (out == DispositionKind::Waiting),
    {
        match created_queue {
            CreatedQueueState::NonEmpty => {
                if available_capacity.as_usize() > 0 {
                    DispositionKind::Selected
                } else {
                    DispositionKind::Blocked
                }
            }
            CreatedQueueState::Empty => {
                if admitted.as_usize() > 0 {
                    DispositionKind::Blocked
                } else {
                    match (unmatched_tokens, ready_work) {
                        (UnmatchedTokenState::Present, ReadyWorkState::None) => {
                            DispositionKind::Stuck
                        }
                        _ => DispositionKind::Waiting,
                    }
                }
            }
        }
    }

    /// Prove that `spec_classify_disposition` enforces exact four-state priority preconditions.
    pub proof fn disposition_priority_exact(
        created_queue: CreatedQueueState,
        available_capacity: int,
        admitted: int,
        unmatched_tokens: UnmatchedTokenState,
        ready_work: ReadyWorkState,
    )
        requires
            0 <= available_capacity,
            0 <= admitted,
        ensures
            (created_queue == CreatedQueueState::NonEmpty && available_capacity > 0) ==> (
                spec_classify_disposition(
                    created_queue,
                    available_capacity,
                    admitted,
                    unmatched_tokens,
                    ready_work,
                ) == DispositionKind::Selected
            ),
            (!(created_queue == CreatedQueueState::NonEmpty && available_capacity > 0)
                && (created_queue == CreatedQueueState::NonEmpty || admitted > 0)) ==> (
                spec_classify_disposition(
                    created_queue,
                    available_capacity,
                    admitted,
                    unmatched_tokens,
                    ready_work,
                ) == DispositionKind::Blocked
            ),
            (created_queue == CreatedQueueState::Empty
                && admitted == 0
                && unmatched_tokens == UnmatchedTokenState::Present
                && ready_work == ReadyWorkState::None) ==> (
                spec_classify_disposition(
                    created_queue,
                    available_capacity,
                    admitted,
                    unmatched_tokens,
                    ready_work,
                ) == DispositionKind::Stuck
            ),
            (created_queue == CreatedQueueState::Empty
                && admitted == 0
                && (unmatched_tokens == UnmatchedTokenState::None
                    || ready_work == ReadyWorkState::Available))
                ==> (
                    spec_classify_disposition(
                        created_queue,
                        available_capacity,
                        admitted,
                        unmatched_tokens,
                        ready_work,
                    ) == DispositionKind::Waiting
                ),
    {
    }

    /// Prove that `DispositionKind::Blocked` guarantees non-empty [`BlockedCounts`] preconditions.
    pub proof fn blocked_disposition_guarantees_non_empty_counts(
        created_queue: CreatedQueueState,
        available_capacity: int,
        admitted: AdmissionCount,
        created: CreatedJobCount,
        unmatched_tokens: UnmatchedTokenState,
        ready_work: ReadyWorkState,
    )
        requires
            0 <= available_capacity,
            (created_queue == CreatedQueueState::NonEmpty) <==> (created@ > 0),
            spec_classify_disposition(
                created_queue,
                available_capacity,
                admitted@ as int,
                unmatched_tokens,
                ready_work,
            ) == DispositionKind::Blocked,
        ensures
            BlockedCounts::spec_non_empty(admitted, created),
    {
    }

    /// Specification of field equality on [`TieBreakKey`].
    pub open spec fn spec_tie_break_eq(lhs: TieBreakKey, rhs: TieBreakKey) -> bool {
        lhs.spec_rank_key() == rhs.spec_rank_key()
            && lhs.spec_causal_depth() == rhs.spec_causal_depth()
            && lhs.spec_job_id() == rhs.spec_job_id()
    }

    /// Specification of strict lexicographic ordering on [`TieBreakKey`].
    pub open spec fn spec_tie_break_lt(lhs: TieBreakKey, rhs: TieBreakKey) -> bool {
        lhs.spec_rank_key() < rhs.spec_rank_key()
            || (lhs.spec_rank_key() == rhs.spec_rank_key()
                && lhs.spec_causal_depth() < rhs.spec_causal_depth())
            || (lhs.spec_rank_key() == rhs.spec_rank_key()
                && lhs.spec_causal_depth() == rhs.spec_causal_depth()
                && lhs.spec_job_id() < rhs.spec_job_id())
    }

    /// Compare two [`TieBreakKey`] values in strict lexicographic `(rank_key, causal_depth, job_id)` order.
    ///
    /// Returns `true` if and only if `lhs` strictly precedes `rhs`.
    #[inline]
    #[must_use]
    pub fn compare_tie_break(lhs: TieBreakKey, rhs: TieBreakKey) -> (out: bool)
        ensures
            out == spec_tie_break_lt(lhs, rhs),
    {
        if lhs.rank_key() != rhs.rank_key() {
            lhs.rank_key() < rhs.rank_key()
        } else if lhs.causal_depth() != rhs.causal_depth() {
            lhs.causal_depth() < rhs.causal_depth()
        } else {
            lhs.job_id() < rhs.job_id()
        }
    }

    /// Prove that `spec_tie_break_lt` is irreflexive.
    pub proof fn tie_break_irreflexive(key: TieBreakKey)
        ensures
            !spec_tie_break_lt(key, key),
    {
    }

    /// Prove that `spec_tie_break_lt` is asymmetric.
    pub proof fn tie_break_asymmetric(lhs: TieBreakKey, rhs: TieBreakKey)
        requires
            spec_tie_break_lt(lhs, rhs),
        ensures
            !spec_tie_break_lt(rhs, lhs),
    {
    }

    /// Prove that `spec_tie_break_lt` is transitive.
    pub proof fn tie_break_transitive(
        first: TieBreakKey,
        second: TieBreakKey,
        third: TieBreakKey,
    )
        requires
            spec_tie_break_lt(first, second),
            spec_tie_break_lt(second, third),
        ensures
            spec_tie_break_lt(first, third),
    {
    }

    /// Prove that `spec_tie_break_lt` strictly orders every pair of distinct keys.
    pub proof fn tie_break_total(lhs: TieBreakKey, rhs: TieBreakKey)
        requires
            !spec_tie_break_eq(lhs, rhs),
        ensures
            spec_tie_break_lt(lhs, rhs) || spec_tie_break_lt(rhs, lhs),
    {
    }
}

#[cfg(test)]
mod tests {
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
}

#[cfg(test)]
mod proptests {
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
                if let (Ok(cap), Ok(admitted)) =
                    (Capacity::try_new(cap_raw), AdmissionCount::try_new(admitted_raw))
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
                if let (Ok(cap), Ok(admitted), Ok(created)) = (
                    Capacity::try_new(cap_raw),
                    AdmissionCount::try_new(admitted_raw),
                    CreatedJobCount::try_new(created_raw),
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
                if let (Ok(cap), Ok(admitted), Ok(created)) = (
                    Capacity::try_new(cap_raw),
                    AdmissionCount::try_new(admitted_raw),
                    CreatedJobCount::try_new(created_raw),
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
                if let (Ok(available), Ok(admitted)) = (
                    AvailableCapacity::try_new(available_raw),
                    AdmissionCount::try_new(admitted_raw),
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
}
