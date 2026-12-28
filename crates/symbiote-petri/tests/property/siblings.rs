use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use proptest::prelude::*;

use super::{ChildExit, SiblingUsage};
use crate::id::{PlaceId, TransitionId};
use crate::net::{MAX_PLACES, MAX_TRANSITIONS};

/// Interior place count and transition count of each sibling.
fn sibling_shapes() -> impl Strategy<Value = Vec<(u16, u16)>> {
    prop::collection::vec((0u16..=300, 0u16..=300), 0..=5)
}

proptest! {
    #[test]
    fn allocation_is_total_and_disjoint_within_the_budget(
        shapes in sibling_shapes(),
        child_places in 1usize..=600,
        child_transitions in 1usize..=600,
        isolated in any::<bool>(),
    ) {
        let owner = [PlaceId::const_new::<1>(), PlaceId::const_new::<2>()];
        let mut next_place = 3u16;
        let mut next_transition = 2u16;
        let mut places: BTreeSet<u16> = owner.iter().map(|id| id.as_u16()).collect();
        let mut transitions = BTreeSet::from([1u16]);
        let mut logical = owner.len();
        let mut usage = SiblingUsage::empty();
        for (interior_len, transition_len) in shapes {
            let entry = PlaceId::try_from_u16(next_place).expect("valid entry");
            let exit = PlaceId::try_from_u16(next_place + 1).expect("valid exit");
            let interior: Vec<PlaceId> = (next_place + 2..next_place + 2 + interior_len)
                .map(|raw| PlaceId::try_from_u16(raw).expect("valid interior place"))
                .collect();
            let trs: Vec<TransitionId> = (next_transition..next_transition + transition_len)
                .map(|raw| TransitionId::try_from_u16(raw).expect("valid transition"))
                .collect();
            next_place += 2 + interior_len;
            next_transition += transition_len;
            logical += 1 + interior.len();
            places.extend([entry.as_u16(), exit.as_u16()]);
            places.extend(interior.iter().map(|id| id.as_u16()));
            transitions.extend(trs.iter().map(|id| id.as_u16()));
            usage = usage.with_sibling(entry, exit, &interior, &trs);
        }

        let child_exit = if isolated { ChildExit::Isolated } else { ChildExit::Replaced };
        let total = logical + child_places;
        match usage.allocate_places(&owner, child_places, child_exit) {
            Ok(ids) => {
                prop_assert!(total <= MAX_PLACES);
                let fresh: BTreeSet<u16> = ids.iter().map(|id| id.as_u16()).collect();
                prop_assert_eq!(fresh.len(), child_places + usize::from(isolated));
                prop_assert!(fresh.is_disjoint(&places));
            }
            Err(reported) => {
                prop_assert!(total > MAX_PLACES);
                prop_assert_eq!(reported, total);
            }
        }

        let total = transitions.len() + child_transitions;
        match usage.allocate_transitions(&[TransitionId::const_new::<1>()], child_transitions) {
            Ok(ids) => {
                prop_assert!(total <= MAX_TRANSITIONS);
                let fresh: BTreeSet<u16> = ids.iter().map(|id| id.as_u16()).collect();
                prop_assert_eq!(fresh.len(), child_transitions);
                prop_assert!(fresh.is_disjoint(&transitions));
            }
            Err(reported) => {
                prop_assert!(total > MAX_TRANSITIONS);
                prop_assert_eq!(reported, total);
            }
        }
    }
}
