use super::{
    RawInputArc, allocate_fresh_place_ids, allocate_fresh_transition_ids, allocate_fresh_u16_ids,
    check_rewritten_output_count, count_place_occurrences, find_conflict_arc_pair,
};
use crate::id::{PlaceId, TransitionId};
use crate::net::MAX_OUTPUT_PLACES;

#[test]
fn find_conflict_arc_pair_and_count_place_occurrences_cover_divide_and_conquer_branches() {
    assert_eq!(count_place_occurrences(&[], 1), 0);
    let a0: RawInputArc = (0, 1, None);
    let a1: RawInputArc = (1, 1, None);
    let b: RawInputArc = (2, 2, None);
    let c: RawInputArc = (3, 3, None);
    let d: RawInputArc = (4, 4, None);
    // Conflict in left half: (0, 1)
    assert_eq!(find_conflict_arc_pair(&[a0, a1, b, c]), Some((0, 1)));
    // Conflict in right half: (2, 3)
    assert_eq!(find_conflict_arc_pair(&[b, c, a0, a1]), Some((2, 3)));
    // Cross-half conflict in left subrange of first half (0, 2)
    assert_eq!(find_conflict_arc_pair(&[a0, b, a1, c]), Some((0, 2)));
    // Cross-half conflict in right subrange of second half (1, 3)
    assert_eq!(find_conflict_arc_pair(&[b, a0, c, a1]), Some((1, 3)));
    // Cross-half conflict with unequal slice lengths (a_len < b_len -> split b)
    assert_eq!(find_conflict_arc_pair(&[a0, b, c, a1, d]), Some((0, 3)));
    assert_eq!(find_conflict_arc_pair(&[a0, b, c, d, a1]), Some((0, 4)));
}

#[test]
fn fresh_id_allocators_return_exact_cardinality_and_disjoint_ascending_ids() {
    let existing = [1u16, 2, 4, 4096];
    let fresh_places = allocate_fresh_place_ids(&existing, 3);
    assert_eq!(
        fresh_places,
        alloc::vec![
            PlaceId::const_new::<3>(),
            PlaceId::const_new::<5>(),
            PlaceId::const_new::<6>(),
        ]
    );

    let fresh_transitions = allocate_fresh_transition_ids(&existing, 3);
    assert_eq!(
        fresh_transitions,
        alloc::vec![
            TransitionId::const_new::<3>(),
            TransitionId::const_new::<5>(),
            TransitionId::const_new::<6>(),
        ]
    );

    // When capacity is exhausted in a small domain, allocator returns all remaining fresh IDs,
    // ignoring any existing entries above `max_id`.
    let saturated = allocate_fresh_u16_ids(&[1, 3, 99], 5, 4);
    assert_eq!(saturated, alloc::vec![2, 4]);

    // Huge requested counts clamp initial reservation to `max_id` instead of OOM panicking.
    assert_eq!(allocate_fresh_u16_ids(&[1], usize::MAX, 1), alloc::vec::Vec::<u16>::new());
    assert_eq!(allocate_fresh_u16_ids(&[], usize::MAX, 3), alloc::vec![1, 2, 3]);
}

#[test]
fn check_rewritten_output_count_enforces_exact_max_output_places_boundary() {
    assert_eq!(check_rewritten_output_count(&[], 2, 1), Ok(0));
    assert_eq!(check_rewritten_output_count(&[1, 2, 3], 2, 4), Ok(6));
    assert_eq!(check_rewritten_output_count(&[2], 2, MAX_OUTPUT_PLACES), Ok(MAX_OUTPUT_PLACES));
    assert_eq!(
        check_rewritten_output_count(&[2, 1], 2, MAX_OUTPUT_PLACES),
        Err(MAX_OUTPUT_PLACES + 1)
    );
    assert_eq!(check_rewritten_output_count(&[2, 2], 2, usize::MAX), Err(usize::MAX));
}
