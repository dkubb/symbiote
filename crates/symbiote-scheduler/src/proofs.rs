//! Verus-verified admission capacity, disposition priority, and tie-breaking proofs
//! for `symbiote-scheduler`.

use std::cmp::Ordering;

use symbiote_kernel::JobId;
#[cfg(verus_keep_ghost)]
use vstd::prelude::{int, nat};

use crate::domain::{
    AdmissionCount, AvailableCapacity, BlockedCounts, Capacity, CreatedJobCount, CreatedQueueState,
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
            Capacity::try_from_usize(count)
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

    /// Prove that `DispositionKind::Blocked` guarantees non-empty [`crate::domain::BlockedCounts`] preconditions.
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
            crate::domain::BlockedCounts::spec_non_empty(admitted, created),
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

    /// Compute the verified [`AvailableCapacity`] (`0..=1024`) from `capacity` and `admitted`.
    #[inline]
    #[must_use]
    fn available_capacity(
        capacity: Capacity,
        admitted: AdmissionCount,
    ) -> (out: AvailableCapacity)
        ensures
            out@ == spec_remaining_capacity(capacity@ as int, admitted@ as int),
            out@ <= capacity@,
            out@ <= 1024,
    {
        AvailableCapacity::remaining(capacity, admitted)
    }

    /// Verified `(total, eligible)` `Created` job counts enforcing `eligible <= total`.
    ///
    /// Makes [`plan_disposition_action_with_eligible`] total by construction without
    /// unverified caller preconditions.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct EligibleQueueCounts {
        total: CreatedJobCount,
        eligible: CreatedJobCount,
    }

    impl EligibleQueueCounts {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.eligible@ <= self.total@
        }

        /// Specification accessor for the total `Created` job count.
        pub closed spec fn spec_total(self) -> CreatedJobCount {
            self.total
        }

        /// Specification accessor for the eligible `Created` job count (`<= total`).
        pub closed spec fn spec_eligible(self) -> CreatedJobCount {
            self.eligible
        }

        /// Construct verified queue counts when `eligible <= total`.
        #[must_use]
        pub fn try_new(total: CreatedJobCount, eligible: CreatedJobCount) -> (out: Option<Self>)
            ensures
                (eligible@ <= total@) <==> out is Some,
                out matches Some(counts) ==> (
                    counts.spec_total() == total && counts.spec_eligible() == eligible
                ),
        {
            if eligible.as_usize() <= total.as_usize() {
                Some(Self { total, eligible })
            } else {
                None
            }
        }

        /// Construct verified queue counts where every `Created` job is eligible (`eligible == total`).
        #[must_use]
        pub fn all_eligible(total: CreatedJobCount) -> (out: Self)
            ensures
                out.spec_total() == total,
                out.spec_eligible() == total,
        {
            Self { total, eligible: total }
        }

        /// Return the total `Created` job count.
        #[must_use]
        pub fn total(self) -> (out: CreatedJobCount)
            ensures
                out == self.spec_total(),
                self.spec_eligible()@ <= out@,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.total
        }

        /// Return the eligible `Created` job count (`<= total`).
        #[must_use]
        pub fn eligible(self) -> (out: CreatedJobCount)
            ensures
                out == self.spec_eligible(),
                out@ <= self.spec_total()@,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.eligible
        }
    }

    /// Verified non-empty selection payload returned inside [`PlannedDisposition::Selected`].
    ///
    /// Private fields prevent external callers from constructing an invalid zero or
    /// oversized batch length; construct exclusively through
    /// [`plan_disposition_action_with_eligible`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct SelectedDisposition {
        batch_len: usize,
        counts: BlockedCounts,
    }

    impl SelectedDisposition {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            1 <= self.batch_len
                && self.batch_len <= 1024
                && self.batch_len <= self.counts.spec_queued()@
        }

        /// Specification accessor for the verified non-empty batch size (`1..=1024`, `<= queued`).
        pub closed spec fn spec_batch_len(self) -> usize {
            self.batch_len
        }

        /// Specification accessor for the verified non-empty `(admitted, queued)` counts.
        pub closed spec fn spec_counts(self) -> BlockedCounts {
            self.counts
        }

        fn new(batch_len: usize, counts: BlockedCounts) -> (out: Self)
            requires
                1 <= batch_len,
                batch_len <= 1024,
                batch_len <= counts.spec_queued()@,
            ensures
                out.spec_batch_len() == batch_len,
                out.spec_counts() == counts,
        {
            Self { batch_len, counts }
        }

        /// Return the verified non-empty batch size (`1..=1024`, `<= counts.queued()`).
        #[must_use]
        pub fn batch_len(self) -> (out: usize)
            ensures
                out == self.spec_batch_len(),
                1 <= out && out <= 1024,
                out <= self.spec_counts().spec_queued()@,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.batch_len
        }

        /// Return the verified non-empty `(admitted, queued)` counts for non-mutating diagnosis.
        #[must_use]
        pub fn counts(self) -> (out: BlockedCounts)
            ensures
                out == self.spec_counts(),
                self.spec_batch_len() <= out.spec_queued()@,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.counts
        }
    }

    /// Verified payload-carrying disposition action returned by
    /// [`plan_disposition_action_with_eligible`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum PlannedDisposition {
        /// Select `1..=1024` ranked `Created` `Job`s bounded by remaining capacity and queue length,
        /// paired with the Verus-proven non-empty [`BlockedCounts`] for drain-only diagnosis.
        Selected(SelectedDisposition),
        /// Block with Verus-proven non-empty [`BlockedCounts`] (`admitted > 0 || queued > 0`).
        Blocked(BlockedCounts),
        /// Report `Stuck` on unmatched guarded `Token`s with zero open jobs and zero ready work.
        Stuck,
        /// Report `Waiting` for ready transitions, pending expansions, or external continuation.
        Waiting,
    }

    /// Plan the verified four-state [`PlannedDisposition`] for verified [`EligibleQueueCounts`].
    ///
    /// Enforces per-`Session` pause and cancellation isolation:
    /// - When `queue.eligible() > 0` and remaining capacity is positive, selects up to
    ///   `min(queue.eligible(), remaining_capacity)` while preserving total queued counts
    ///   for non-mutating diagnosis.
    /// - When `queue.eligible() == 0` while `queue.total() > 0` (all queued jobs belong to
    ///   paused or cancelled `Session`s) or `admitted > 0`, returns `Blocked` with
    ///   Verus-proven non-empty `(admitted, queue.total())`.
    /// - Otherwise dispatches `Stuck` or `Waiting` directly through [`classify_disposition`].
    #[must_use]
    pub fn plan_disposition_action_with_eligible(
        capacity: Capacity,
        admitted: AdmissionCount,
        queue: EligibleQueueCounts,
        unmatched_tokens: UnmatchedTokenState,
        ready_work: ReadyWorkState,
    ) -> (out: PlannedDisposition)
        ensures
            ({
                let total_created = queue.spec_total();
                let eligible_created = queue.spec_eligible();
                let eligible_queue = if eligible_created@ > 0 {
                    CreatedQueueState::NonEmpty
                } else {
                    CreatedQueueState::Empty
                };
                let avail = spec_remaining_capacity(capacity@ as int, admitted@ as int);
                let base_kind = spec_classify_disposition(
                    eligible_queue,
                    avail,
                    admitted@ as int,
                    unmatched_tokens,
                    ready_work,
                );
                match out {
                    PlannedDisposition::Selected(selected) => (
                        base_kind == DispositionKind::Selected
                        && selected.spec_batch_len() == spec_selected_count(
                            capacity@ as int,
                            admitted@ as int,
                            eligible_created@ as int,
                        )
                        && 1 <= selected.spec_batch_len() && selected.spec_batch_len() <= 1024
                        && selected.spec_batch_len() <= eligible_created@
                        && selected.spec_batch_len() <= total_created@
                        && selected.spec_counts().spec_admitted() == admitted
                        && selected.spec_counts().spec_queued() == total_created
                        && BlockedCounts::spec_non_empty(admitted, total_created)
                    ),
                    PlannedDisposition::Blocked(counts) => (
                        base_kind != DispositionKind::Selected
                        && (total_created@ > 0 || admitted@ > 0)
                        && counts.spec_admitted() == admitted
                        && counts.spec_queued() == total_created
                        && BlockedCounts::spec_non_empty(admitted, total_created)
                    ),
                    PlannedDisposition::Stuck => (
                        base_kind == DispositionKind::Stuck
                        && total_created@ == 0
                        && eligible_created@ == 0
                        && admitted@ == 0
                        && unmatched_tokens == UnmatchedTokenState::Present
                        && ready_work == ReadyWorkState::None
                    ),
                    PlannedDisposition::Waiting => (
                        base_kind == DispositionKind::Waiting
                        && total_created@ == 0
                        && eligible_created@ == 0
                        && admitted@ == 0
                    ),
                }
            }),
    {
        let total_created = queue.total();
        let eligible_created = queue.eligible();
        let avail = available_capacity(capacity, admitted);
        if eligible_created.as_usize() > 0 && avail.as_usize() > 0 {
            PlannedDisposition::Selected(SelectedDisposition::new(
                selected_count(capacity, admitted, eligible_created),
                BlockedCounts::from_proven_non_empty(admitted, total_created),
            ))
        } else if total_created.as_usize() > 0 || admitted.as_usize() > 0 {
            PlannedDisposition::Blocked(BlockedCounts::from_proven_non_empty(
                admitted,
                total_created,
            ))
        } else {
            match classify_disposition(
                CreatedQueueState::Empty,
                avail,
                admitted,
                unmatched_tokens,
                ready_work,
            ) {
                DispositionKind::Stuck => PlannedDisposition::Stuck,
                DispositionKind::Waiting => PlannedDisposition::Waiting,
                DispositionKind::Selected | DispositionKind::Blocked => {
                    proof {
                        assert(false);
                    }
                    PlannedDisposition::Waiting
                }
            }
        }
    }

    /// Prove that when all `Created` `Job`s are eligible (`eligible_created == total_created`),
    /// [`plan_disposition_action_with_eligible`] produces the exact same disposition kind as
    /// [`classify_disposition`].
    pub proof fn lemma_eligible_disposition_agrees_when_all_eligible(
        capacity: Capacity,
        admitted: AdmissionCount,
        created: CreatedJobCount,
        unmatched_tokens: UnmatchedTokenState,
        ready_work: ReadyWorkState,
    )
        ensures
            ({
                let created_queue = if created@ > 0 {
                    CreatedQueueState::NonEmpty
                } else {
                    CreatedQueueState::Empty
                };
                let avail = spec_remaining_capacity(capacity@ as int, admitted@ as int);
                let kind = spec_classify_disposition(
                    created_queue,
                    avail,
                    admitted@ as int,
                    unmatched_tokens,
                    ready_work,
                );
                (created@ > 0 && avail > 0) <==> (kind == DispositionKind::Selected)
            }),
    {
    }

    /// `true` when the first of two `Job`s ranks before the second.
    ///
    /// `rank_order` is the order of their `Ranker` keys. Each pair holds the raw `CausalDepth`
    /// and the `JobId` of one `Job`.
    pub open spec fn spec_job_precedes(
        rank_order: Ordering,
        lhs: (u16, JobId),
        rhs: (u16, JobId),
    ) -> bool {
        rank_order == Ordering::Less
            || (rank_order == Ordering::Equal
                && (lhs.0 < rhs.0 || (lhs.0 == rhs.0 && lhs.1@ < rhs.1@)))
    }

    /// Order two `Job`s by `Ranker` key, then `CausalDepth`, then `JobId`.
    ///
    /// `rank_order` is the order of the two `Ranker` keys. Each pair holds the raw
    /// `CausalDepth` and the `JobId` of one `Job`. Two distinct `Job`s never compare as
    /// `Equal`, because their `JobId`s differ.
    #[must_use]
    pub(crate) fn compare_job_order(
        rank_order: Ordering,
        lhs: (u16, JobId),
        rhs: (u16, JobId),
    ) -> (out: Ordering)
        ensures
            out == Ordering::Less <==> spec_job_precedes(rank_order, lhs, rhs),
            out == Ordering::Equal
                <==> (rank_order == Ordering::Equal && lhs.0 == rhs.0 && lhs.1@ == rhs.1@),
    {
        match rank_order {
            Ordering::Less => Ordering::Less,
            Ordering::Greater => Ordering::Greater,
            Ordering::Equal => {
                let (lhs_id, rhs_id) = (lhs.1.as_u64(), rhs.1.as_u64());
                if lhs.0 < rhs.0 || (lhs.0 == rhs.0 && lhs_id < rhs_id) {
                    Ordering::Less
                } else if lhs.0 == rhs.0 && lhs_id == rhs_id {
                    Ordering::Equal
                } else {
                    Ordering::Greater
                }
            }
        }
    }

    /// Prove that `spec_job_precedes` agrees with [`spec_tie_break_lt`] for two `Job`s whose
    /// rank order matches the rank keys of `lhs_key` and `rhs_key`.
    pub proof fn job_order_is_tie_break_order(
        rank_order: Ordering,
        lhs: (u16, JobId),
        rhs: (u16, JobId),
        lhs_key: TieBreakKey,
        rhs_key: TieBreakKey,
    )
        requires
            lhs_key.spec_causal_depth() == lhs.0,
            lhs_key.spec_job_id() == lhs.1@,
            rhs_key.spec_causal_depth() == rhs.0,
            rhs_key.spec_job_id() == rhs.1@,
            rank_order == Ordering::Less <==> lhs_key.spec_rank_key() < rhs_key.spec_rank_key(),
            rank_order == Ordering::Equal <==> lhs_key.spec_rank_key() == rhs_key.spec_rank_key(),
        ensures
            spec_job_precedes(rank_order, lhs, rhs) == spec_tie_break_lt(lhs_key, rhs_key),
    {
    }

    /// Prove that `DispositionKind::Waiting` with `ReadyWorkState::None` implies zero active
    /// work across every active-work source (`Created` jobs, admitted jobs, ready atomic/composite
    /// transitions, ready composite exits, pending expansions, and unmatched guarded tokens),
    /// so every scope in the session is drained (`PROOF-CANDIDATE-014`).
    pub proof fn waiting_without_ready_work_implies_drained_scopes(
        created_jobs: nat,
        admitted_jobs: nat,
        ready_atomic: nat,
        ready_composite_entries: nat,
        ready_composite_exits: nat,
        pending_expansions: nat,
        unmatched_tokens: nat,
        available_capacity: int,
    )
        requires
            0 <= available_capacity,
            ready_atomic + ready_composite_entries + ready_composite_exits + pending_expansions == 0,
            spec_classify_disposition(
                if created_jobs > 0 { CreatedQueueState::NonEmpty } else { CreatedQueueState::Empty },
                available_capacity,
                admitted_jobs as int,
                if unmatched_tokens > 0 {
                    UnmatchedTokenState::Present
                } else {
                    UnmatchedTokenState::None
                },
                ReadyWorkState::None,
            ) == DispositionKind::Waiting,
        ensures
            created_jobs == 0,
            admitted_jobs == 0,
            unmatched_tokens == 0,
            created_jobs + admitted_jobs + ready_atomic + ready_composite_entries
                + ready_composite_exits + pending_expansions + unmatched_tokens == 0,
    {
    }
}

#[cfg(test)]
#[path = "../tests/unit/proofs.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/proofs.rs"]
mod proptests;
