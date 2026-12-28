use alloc::vec::Vec;

use proptest::prelude::*;

use symbiote_petri::{DensePlaces, dense_transition_ids};

proptest! {
    #[test]
    fn dense_places_preserves_strict_order_endpoints_and_cap(
        interior in prop_oneof![0usize..=64, 4092usize..=4105],
    ) {
        let places = DensePlaces::with_interior(interior);
        let expected_len = interior.saturating_add(2).min(4096);
        let slice = places.as_slice();
        prop_assert_eq!(slice.len(), expected_len);
        prop_assert_eq!(places.entry(), slice[0]);
        prop_assert_eq!(places.exit(), slice[expected_len - 1]);
        prop_assert_eq!(places.interior(), &slice[1..expected_len - 1]);
        for pair in slice.windows(2) {
            prop_assert!(pair[0] < pair[1]);
        }
        let cloned: Vec<_> = slice.to_vec();
        prop_assert_eq!(places.into_vec(), cloned);
    }

    #[test]
    fn dense_transition_ids_preserves_strict_order_and_cap(
        count in prop_oneof![0usize..=64, 4094usize..=4105],
    ) {
        let ids = dense_transition_ids(count);
        prop_assert_eq!(ids.len(), count.min(4096));
        for pair in ids.windows(2) {
            prop_assert!(pair[0] < pair[1]);
        }
    }
}
