use alloc::vec::Vec;

use proptest::prelude::*;

use super::allocate_fresh_u16_ids;

proptest! {
    /// The Verus contract leaves free-ID ordering open, while session replay requires exact lowest free IDs.
    #[test]
    fn allocate_fresh_u16_ids_returns_the_lowest_free_ids(
        existing in prop::collection::vec(0u16..=40, 0..=40),
        count in 0usize..=40,
        max_id in 1u16..=32,
    ) {
        let lowest: Vec<u16> =
            (1..=max_id).filter(|id| !existing.contains(id)).take(count).collect();

        prop_assert_eq!(allocate_fresh_u16_ids(&existing, count, max_id), lowest);
    }
}
