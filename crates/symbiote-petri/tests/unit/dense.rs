use alloc::vec::Vec;

use super::{DensePlaces, dense_transition_ids};
use crate::id::{PlaceId, TransitionId};

fn raws(places: &[PlaceId]) -> Vec<u16> {
    places.iter().map(|place| place.as_u16()).collect()
}

mod dense_places {
    use super::*;

    #[test]
    fn numbers_places_from_one_and_splits_off_the_endpoints() {
        for interior in [0u16, 1, 2, 1022, 4093, 4094] {
            let places = DensePlaces::with_interior(usize::from(interior));
            assert_eq!(raws(places.as_slice()), (1..=interior + 2).collect::<Vec<u16>>());
            assert_eq!(places.entry().as_u16(), 1);
            assert_eq!(raws(places.interior()), (2..interior + 2).collect::<Vec<u16>>());
            assert_eq!(places.exit().as_u16(), interior + 2);
            assert_eq!(raws(&places.into_vec()), (1..=interior + 2).collect::<Vec<u16>>());
        }
    }

    #[test]
    fn stops_at_the_identifier_space() {
        for interior in [4095, usize::MAX] {
            let places = DensePlaces::with_interior(interior);
            assert_eq!(places.as_slice().len(), 4096);
            assert_eq!(places.exit().as_u16(), 4096);
        }
    }
}

mod dense_transition_ids_tests {
    use super::*;

    #[test]
    fn numbers_transitions_from_one_up_to_the_identifier_space() {
        for (count, last) in
            [(0, 0), (1, 1), (1024, 1024), (4096, 4096), (4097, 4096), (usize::MAX, 4096)]
        {
            let ids: Vec<u16> =
                dense_transition_ids(count).into_iter().map(TransitionId::as_u16).collect();
            assert_eq!(ids, (1..=last).collect::<Vec<u16>>());
        }
    }
}
