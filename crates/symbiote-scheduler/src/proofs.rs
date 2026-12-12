//! Verus-verified admission capacity, disposition priority, and tie-breaking proofs
//! for `symbiote-scheduler`.

#[cfg(verus_keep_ghost)]
use vstd::prelude::{View, int};

use crate::domain::Capacity;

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
}

#[cfg(test)]
mod tests {
    use super::{remaining_capacity, selected_count};
    use crate::domain::Capacity;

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
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{remaining_capacity, selected_count};
    use crate::domain::Capacity;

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
}
