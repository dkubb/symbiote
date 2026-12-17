use super::{
    allocate_fresh_place_ids, allocate_fresh_transition_ids, allocate_fresh_u16_ids,
    check_rewritten_output_count,
};
use crate::id::{PlaceId, TransitionId};
use crate::net::MAX_OUTPUT_PLACES;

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

    // When capacity is exhausted in a small domain, allocator returns all remaining fresh IDs.
    let saturated = allocate_fresh_u16_ids(&[1, 3], 5, 4);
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
