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
}

#[cfg(test)]
mod tests {
    use super::remaining_capacity;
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
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::remaining_capacity;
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
}
