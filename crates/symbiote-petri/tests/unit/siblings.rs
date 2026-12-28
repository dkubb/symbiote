use alloc::vec;
use alloc::vec::Vec;

use super::{ChildExit, SiblingUsage};
use crate::id::{PlaceId, TransitionId};
use crate::net::{MAX_PLACES, MAX_TRANSITIONS};

fn pid(raw: u16) -> PlaceId {
    PlaceId::try_from_u16(raw).expect("valid place id")
}

fn tid(raw: u16) -> TransitionId {
    TransitionId::try_from_u16(raw).expect("valid transition id")
}

fn raws(ids: &[PlaceId]) -> Vec<u16> {
    ids.iter().map(|id| id.as_u16()).collect()
}

mod allocate_places {
    use super::*;

    #[test]
    fn skips_owner_and_sibling_identifiers() {
        let usage = SiblingUsage::empty().with_sibling(pid(3), pid(4), &[pid(6)], &[]);
        assert_eq!(
            usage.allocate_places(&[pid(1), pid(2)], 2, ChildExit::Replaced).map(|ids| raws(&ids)),
            Ok(vec![5, 7])
        );
        assert_eq!(
            usage.allocate_places(&[pid(1), pid(2)], 2, ChildExit::Isolated).map(|ids| raws(&ids)),
            Ok(vec![5, 7, 8])
        );
    }

    #[test]
    fn counts_every_sibling_place_except_its_exit() {
        // Two owner places + two siblings of two places each = four logical places.
        let usage = SiblingUsage::empty().with_sibling(pid(3), pid(4), &[], &[]).with_sibling(
            pid(5),
            pid(6),
            &[],
            &[],
        );
        let room = MAX_PLACES - 4;
        for child_exit in [ChildExit::Replaced, ChildExit::Isolated] {
            assert!(usage.allocate_places(&[pid(1), pid(2)], room, child_exit).is_ok());
            assert_eq!(
                usage.allocate_places(&[pid(1), pid(2)], room + 1, child_exit),
                Err(MAX_PLACES + 1)
            );
        }
    }

    #[test]
    fn never_runs_out_of_identifiers_at_the_worst_sibling_shape() {
        // Two-place siblings hold the most identifiers per logical place.
        let usage = (0..1021u16).fold(SiblingUsage::empty(), |usage, idx| {
            usage.with_sibling(pid(3 + 2 * idx), pid(4 + 2 * idx), &[], &[])
        });
        assert_eq!(
            usage.allocate_places(&[pid(1), pid(2)], 1, ChildExit::Isolated).map(|ids| raws(&ids)),
            Ok(vec![2045, 2046])
        );
    }
}

mod allocate_transitions {
    use super::*;

    #[test]
    fn skips_owner_and_sibling_identifiers_and_enforces_the_budget() {
        let usage = SiblingUsage::empty().with_sibling(pid(3), pid(4), &[], &[tid(2), tid(4)]);
        assert_eq!(
            usage
                .allocate_transitions(&[tid(1)], 2)
                .map(|ids| ids.into_iter().map(TransitionId::as_u16).collect()),
            Ok(vec![3u16, 5])
        );
        assert!(usage.allocate_transitions(&[tid(1)], MAX_TRANSITIONS - 3).is_ok());
        assert_eq!(
            usage.allocate_transitions(&[tid(1)], MAX_TRANSITIONS - 2),
            Err(MAX_TRANSITIONS + 1)
        );
    }
}
