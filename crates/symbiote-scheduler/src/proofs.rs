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
#[path = "../tests/unit/proofs.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/proofs.rs"]
mod proptests;
