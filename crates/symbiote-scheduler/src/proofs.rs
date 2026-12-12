//! Verus-verified admission capacity, disposition priority, and tie-breaking proofs
//! for `symbiote-scheduler`.

#[cfg(verus_keep_ghost)]
use vstd::prelude::{View, int};

use crate::domain::{Capacity, DispositionKind};

verin::verus! {

    /// Specification of saturating remaining admission capacity.
    pub open spec fn spec_remaining_capacity(cap: int, admitted: int) -> int {
        if admitted >= cap {
            0
        } else {
            cap - admitted
        }
    }

    /// Compute the verified remaining admission capacity for `capacity` and `admission_count`.
    ///
    /// Returns `capacity - admission_count` when `admission_count <= capacity`,
    /// or `0` when `admission_count >= capacity`.
    #[inline]
    #[must_use]
    pub const fn remaining_capacity(capacity: Capacity, admission_count: usize) -> (out: usize)
        ensures
            out == spec_remaining_capacity(capacity@ as int, admission_count as int),
            admission_count <= capacity@ ==> out == capacity@ - admission_count,
            admission_count >= capacity@ ==> out == 0,
            out <= capacity@,
    {
        capacity.as_usize().saturating_sub(admission_count)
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
    /// Guarantees `out <= remaining_capacity(capacity, admission_count)`,
    /// `out <= created_count`, and `out + admission_count <= capacity` whenever
    /// `admission_count <= capacity`.
    #[inline]
    #[must_use]
    pub const fn selected_count(
        capacity: Capacity,
        admission_count: usize,
        created_count: usize,
    ) -> (out: usize)
        ensures
            out == spec_selected_count(
                capacity@ as int,
                admission_count as int,
                created_count as int,
            ),
            out <= spec_remaining_capacity(capacity@ as int, admission_count as int),
            out <= created_count,
            admission_count <= capacity@ ==> out + admission_count <= capacity@,
    {
        let available = remaining_capacity(capacity, admission_count);
        if created_count <= available {
            created_count
        } else {
            available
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
        has_created: bool,
        available_capacity: int,
        admission_count: int,
        has_unmatched_tokens: bool,
        has_ready_work: bool,
    ) -> DispositionKind {
        if has_created && available_capacity > 0 {
            DispositionKind::Selected
        } else if has_created || admission_count > 0 {
            DispositionKind::Blocked
        } else if has_unmatched_tokens && !has_ready_work {
            DispositionKind::Stuck
        } else {
            DispositionKind::Waiting
        }
    }

    /// Classify a `Session` into its four-state [`DispositionKind`] in strict priority order.
    ///
    /// Priority strictly enforces `Selected` > `Blocked` > `Stuck` > `Waiting`:
    /// - `Selected` iff `has_created && available_capacity > 0`.
    /// - `Blocked` iff not `Selected` and `(has_created || admission_count > 0)`.
    /// - `Stuck` iff `!has_created && admission_count == 0 && has_unmatched_tokens && !has_ready_work`.
    /// - `Waiting` otherwise.
    #[inline]
    #[must_use]
    pub const fn classify_disposition(
        has_created: bool,
        available_capacity: usize,
        admission_count: usize,
        has_unmatched_tokens: bool,
        has_ready_work: bool,
    ) -> (out: DispositionKind)
        ensures
            out == spec_classify_disposition(
                has_created,
                available_capacity as int,
                admission_count as int,
                has_unmatched_tokens,
                has_ready_work,
            ),
            (has_created && available_capacity > 0) <==> (out == DispositionKind::Selected),
            (!(has_created && available_capacity > 0) && (has_created || admission_count > 0))
                <==> (out == DispositionKind::Blocked),
            (!has_created && admission_count == 0 && has_unmatched_tokens && !has_ready_work)
                <==> (out == DispositionKind::Stuck),
            (!has_created && admission_count == 0 && (!has_unmatched_tokens || has_ready_work))
                <==> (out == DispositionKind::Waiting),
    {
        if has_created && available_capacity > 0 {
            DispositionKind::Selected
        } else if has_created || admission_count > 0 {
            DispositionKind::Blocked
        } else if has_unmatched_tokens && !has_ready_work {
            DispositionKind::Stuck
        } else {
            DispositionKind::Waiting
        }
    }

    /// Prove that `spec_classify_disposition` enforces exact four-state priority preconditions.
    pub proof fn disposition_priority_exact(
        has_created: bool,
        available_capacity: int,
        admission_count: int,
        has_unmatched_tokens: bool,
        has_ready_work: bool,
    )
        requires
            0 <= available_capacity,
            0 <= admission_count,
        ensures
            (has_created && available_capacity > 0) ==> (
                spec_classify_disposition(
                    has_created,
                    available_capacity,
                    admission_count,
                    has_unmatched_tokens,
                    has_ready_work,
                ) == DispositionKind::Selected
            ),
            (!(has_created && available_capacity > 0) && (has_created || admission_count > 0)) ==> (
                spec_classify_disposition(
                    has_created,
                    available_capacity,
                    admission_count,
                    has_unmatched_tokens,
                    has_ready_work,
                ) == DispositionKind::Blocked
            ),
            (!has_created && admission_count == 0 && has_unmatched_tokens && !has_ready_work) ==> (
                spec_classify_disposition(
                    has_created,
                    available_capacity,
                    admission_count,
                    has_unmatched_tokens,
                    has_ready_work,
                ) == DispositionKind::Stuck
            ),
            (!has_created && admission_count == 0 && (!has_unmatched_tokens || has_ready_work))
                ==> (
                    spec_classify_disposition(
                        has_created,
                        available_capacity,
                        admission_count,
                        has_unmatched_tokens,
                        has_ready_work,
                    ) == DispositionKind::Waiting
                ),
    {
    }

    /// Specification of strict lexicographic ordering on `(rank_key, causal_depth, job_id)`.
    pub open spec fn spec_tie_break_lt(lhs: (u64, u64, u64), rhs: (u64, u64, u64)) -> bool {
        lhs.0 < rhs.0
            || (lhs.0 == rhs.0 && lhs.1 < rhs.1)
            || (lhs.0 == rhs.0 && lhs.1 == rhs.1 && lhs.2 < rhs.2)
    }

    /// Compare two `(rank_key, causal_depth, job_id)` triples in strict lexicographic order.
    ///
    /// Returns `true` if and only if `lhs` strictly precedes `rhs`.
    #[inline]
    #[must_use]
    pub const fn compare_tie_break(lhs: (u64, u64, u64), rhs: (u64, u64, u64)) -> (out: bool)
        ensures
            out == spec_tie_break_lt(lhs, rhs),
    {
        if lhs.0 != rhs.0 {
            lhs.0 < rhs.0
        } else if lhs.1 != rhs.1 {
            lhs.1 < rhs.1
        } else {
            lhs.2 < rhs.2
        }
    }

    /// Prove that `spec_tie_break_lt` is irreflexive.
    pub proof fn tie_break_irreflexive(triple: (u64, u64, u64))
        ensures
            !spec_tie_break_lt(triple, triple),
    {
    }

    /// Prove that `spec_tie_break_lt` is asymmetric.
    pub proof fn tie_break_asymmetric(lhs: (u64, u64, u64), rhs: (u64, u64, u64))
        requires
            spec_tie_break_lt(lhs, rhs),
        ensures
            !spec_tie_break_lt(rhs, lhs),
    {
    }

    /// Prove that `spec_tie_break_lt` is transitive.
    pub proof fn tie_break_transitive(
        first: (u64, u64, u64),
        second: (u64, u64, u64),
        third: (u64, u64, u64),
    )
        requires
            spec_tie_break_lt(first, second),
            spec_tie_break_lt(second, third),
        ensures
            spec_tie_break_lt(first, third),
    {
    }

    /// Prove that `spec_tie_break_lt` strictly orders every pair of distinct triples.
    pub proof fn tie_break_total(lhs: (u64, u64, u64), rhs: (u64, u64, u64))
        requires
            lhs != rhs,
        ensures
            spec_tie_break_lt(lhs, rhs) || spec_tie_break_lt(rhs, lhs),
    {
    }
}

#[cfg(test)]
mod tests {
    use super::{classify_disposition, compare_tie_break, remaining_capacity, selected_count};
    use crate::domain::{Capacity, DispositionKind};

    mod remaining_capacity {
        use super::*;

        #[test]
        fn computes_exact_difference_and_saturates_at_zero() {
            let cap = Capacity::const_new::<4>();
            assert_eq!(remaining_capacity(cap, 0), 4);
            assert_eq!(remaining_capacity(cap, 1), 3);
            assert_eq!(remaining_capacity(cap, 3), 1);
            assert_eq!(remaining_capacity(cap, 4), 0);
            assert_eq!(remaining_capacity(cap, 5), 0);
            assert_eq!(remaining_capacity(cap, usize::MAX), 0);
        }
    }

    mod selected_count {
        use super::*;

        #[test]
        fn caps_created_count_to_remaining_capacity() {
            let cap = Capacity::const_new::<4>();
            assert_eq!(selected_count(cap, 0, 0), 0);
            assert_eq!(selected_count(cap, 0, 2), 2);
            assert_eq!(selected_count(cap, 0, 4), 4);
            assert_eq!(selected_count(cap, 0, 9), 4);
            assert_eq!(selected_count(cap, 3, 5), 1);
            assert_eq!(selected_count(cap, 4, 5), 0);
            assert_eq!(selected_count(cap, 7, 5), 0);
        }
    }

    mod classify_disposition {
        use super::*;

        #[test]
        fn enforces_selected_blocked_stuck_waiting_priority() {
            assert_eq!(classify_disposition(true, 1, 0, true, false), DispositionKind::Selected);
            assert_eq!(classify_disposition(true, 2, 3, true, true), DispositionKind::Selected);
            assert_eq!(classify_disposition(true, 0, 0, true, false), DispositionKind::Blocked);
            assert_eq!(classify_disposition(true, 0, 2, true, false), DispositionKind::Blocked);
            assert_eq!(classify_disposition(false, 4, 1, true, false), DispositionKind::Blocked);
            assert_eq!(classify_disposition(false, 4, 0, true, false), DispositionKind::Stuck);
            assert_eq!(classify_disposition(false, 4, 0, true, true), DispositionKind::Waiting);
            assert_eq!(classify_disposition(false, 4, 0, false, false), DispositionKind::Waiting);
            assert_eq!(classify_disposition(false, 4, 0, false, true), DispositionKind::Waiting);
        }
    }

    mod compare_tie_break {
        use super::*;

        #[test]
        fn orders_by_rank_then_causal_depth_then_job_id() {
            assert!(compare_tie_break((1, 9, 9), (2, 0, 0)));
            assert!(!compare_tie_break((2, 0, 0), (1, 9, 9)));
            assert!(compare_tie_break((1, 2, 9), (1, 3, 0)));
            assert!(!compare_tie_break((1, 3, 0), (1, 2, 9)));
            assert!(compare_tie_break((1, 2, 3), (1, 2, 4)));
            assert!(!compare_tie_break((1, 2, 4), (1, 2, 3)));
            assert!(!compare_tie_break((1, 2, 3), (1, 2, 3)));
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{classify_disposition, compare_tie_break, remaining_capacity, selected_count};
    use crate::domain::{Capacity, DispositionKind};

    mod remaining_capacity {
        use super::*;

        proptest! {
            #[test]
            fn matches_saturating_subtraction_and_bounds(
                cap_raw in 1usize..=1024,
                admitted in 0usize..=2048,
            ) {
                if let Ok(cap) = Capacity::try_new(cap_raw) {
                    let rem = remaining_capacity(cap, admitted);
                    prop_assert_eq!(rem, cap_raw.saturating_sub(admitted));
                    prop_assert!(rem <= cap_raw);
                    if admitted <= cap_raw {
                        prop_assert_eq!(rem + admitted, cap_raw);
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
                admitted in 0usize..=2048,
                created in 0usize..=2048,
            ) {
                if let Ok(cap) = Capacity::try_new(cap_raw) {
                    let rem = remaining_capacity(cap, admitted);
                    let chosen = selected_count(cap, admitted, created);
                    prop_assert_eq!(chosen, created.min(rem));
                    prop_assert!(chosen <= rem);
                    prop_assert!(chosen <= created);
                    if admitted <= cap_raw {
                        prop_assert!(chosen + admitted <= cap_raw);
                    }
                }
            }
        }
    }

    mod classify_disposition {
        use super::*;

        proptest! {
            #[test]
            fn obeys_exact_four_state_priority_biconditionals(
                has_created in any::<bool>(),
                available in 0usize..=8,
                admitted in 0usize..=8,
                has_unmatched in any::<bool>(),
                has_ready in any::<bool>(),
            ) {
                let kind = classify_disposition(
                    has_created,
                    available,
                    admitted,
                    has_unmatched,
                    has_ready,
                );
                let is_selected = has_created && available > 0;
                let is_blocked = !is_selected && (has_created || admitted > 0);
                let is_stuck = !has_created && admitted == 0 && has_unmatched && !has_ready;
                let is_waiting = !has_created && admitted == 0 && (!has_unmatched || has_ready);

                prop_assert_eq!(kind == DispositionKind::Selected, is_selected);
                prop_assert_eq!(kind == DispositionKind::Blocked, is_blocked);
                prop_assert_eq!(kind == DispositionKind::Stuck, is_stuck);
                prop_assert_eq!(kind == DispositionKind::Waiting, is_waiting);
            }
        }
    }

    mod compare_tie_break {
        use super::*;

        proptest! {
            #[test]
            fn satisfies_strict_total_order_laws(
                a in (0u64..=4, 0u64..=4, 0u64..=4),
                b in (0u64..=4, 0u64..=4, 0u64..=4),
                c in (0u64..=4, 0u64..=4, 0u64..=4),
            ) {
                prop_assert_eq!(compare_tie_break(a, b), a < b);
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
