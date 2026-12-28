use alloc::vec::Vec;

use proptest::prelude::*;

use super::{RawInputArc, allocate_fresh_u16_ids, count_place_occurrences, find_conflict_arc_pair};

proptest! {
    /// The Verus contract leaves free-ID ordering open, while session replay requires exact lowest free IDs.
    #[test]
    fn allocate_fresh_u16_ids_returns_the_lowest_free_ids(
        raw_existing in prop::collection::vec(0u16..=40, 0..=40),
        count in 0usize..=40,
        max_id in 1u16..=32,
    ) {
        let existing: Vec<u16> = raw_existing.into_iter().filter(|&id| id <= max_id).collect();
        let lowest: Vec<u16> =
            (1..=max_id).filter(|id| !existing.contains(id)).take(count).collect();

        prop_assert_eq!(allocate_fresh_u16_ids(&existing, count, max_id), lowest);
    }

    #[test]
    fn find_conflict_arc_pair_and_count_place_occurrences_cover_all_divide_branches(
        place in 1u16..=16,
    ) {
        prop_assert_eq!(count_place_occurrences(&[], place), 0);
        let a0: RawInputArc = (0, place, None);
        let a1: RawInputArc = (1, place, None);
        let b: RawInputArc = (2, place + 1, None);
        let c: RawInputArc = (3, place + 2, None);
        let d: RawInputArc = (4, place + 3, None);
        prop_assert_eq!(find_conflict_arc_pair(&[a0, a1, b, c]), Some((0, 1)));
        prop_assert_eq!(find_conflict_arc_pair(&[b, c, a0, a1]), Some((2, 3)));
        prop_assert_eq!(find_conflict_arc_pair(&[a0, b, a1, c]), Some((0, 2)));
        prop_assert_eq!(find_conflict_arc_pair(&[b, a0, c, a1]), Some((1, 3)));
        prop_assert_eq!(find_conflict_arc_pair(&[a0, b, c, a1, d]), Some((0, 3)));
        prop_assert_eq!(find_conflict_arc_pair(&[a0, b, c, d, a1]), Some((0, 4)));
    }
}
