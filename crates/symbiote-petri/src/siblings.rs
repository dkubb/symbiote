//! Verus-verified identifier and capacity usage of the sibling nets in one scope.

use alloc::vec::Vec;
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, int, nat};

use crate::id::{PlaceId, TransitionId};
use crate::net::{MAX_PLACES, MAX_TRANSITIONS};
use crate::proofs::{allocate_fresh_place_ids, allocate_fresh_transition_ids};

verin::verus! {
    /// How a splice treats the child net's `exit` place.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum ChildExit {
        /// The child's `exit` is replaced by the target's outputs and needs no identifier.
        Replaced,
        /// The child keeps its own `exit` under one additional fresh identifier.
        Isolated,
    }

    /// Every identifier held by a set of sibling nets, plus how many siblings there are.
    ///
    /// The capacity counts are derived from the identifier lists, so a reserved identifier
    /// that is not counted, or a counted one that is not reserved, cannot be represented.
    /// Each sibling has a distinct `entry` and `exit`, so the type invariant bounds the
    /// identifier list by twice the logical place count. That bound is what makes fresh
    /// allocation total once the logical count fits.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct SiblingUsage {
        place_ids: Vec<u16>,
        transition_ids: Vec<u16>,
        siblings: usize,
    }

    impl SiblingUsage {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            2 * self.siblings <= self.place_ids@.len()
        }

        /// Raw `Place` identifiers held by every recorded sibling.
        pub(crate) closed spec fn spec_places(self) -> Seq<u16> {
            self.place_ids@
        }

        /// Raw `Transition` identifiers held by every recorded sibling.
        pub(crate) closed spec fn spec_transitions(self) -> Seq<u16> {
            self.transition_ids@
        }

        /// Number of recorded siblings.
        pub(crate) closed spec fn spec_siblings(self) -> nat {
            self.siblings as nat
        }

        /// Logical places: every sibling's places except its `exit`, which stands for
        /// places its owner already counts.
        pub(crate) open spec fn spec_logical_places(self) -> int {
            self.spec_places().len() - self.spec_siblings()
        }

        /// Usage of a scope with no siblings.
        pub(crate) const fn empty() -> (out: Self)
            ensures
                out.spec_places().len() == 0,
                out.spec_transitions().len() == 0,
                out.spec_siblings() == 0,
        {
            Self { place_ids: Vec::new(), transition_ids: Vec::new(), siblings: 0 }
        }

        /// Record one sibling net by its two endpoints, its other places and its transitions.
        pub(crate) fn with_sibling(
            self,
            entry: u16,
            exit: u16,
            interior: &[u16],
            transitions: &[u16],
        ) -> (out: Self)
            ensures
                out.spec_places() =~= self.spec_places().push(entry).push(exit) + interior@,
                out.spec_transitions() =~= self.spec_transitions() + transitions@,
                out.spec_siblings() == self.spec_siblings() + 1,
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            let Self { mut place_ids, mut transition_ids, siblings } = self;
            place_ids.push(entry);
            place_ids.push(exit);
            place_ids.extend_from_slice(interior);
            transition_ids.extend_from_slice(transitions);
            proof {
                assert(2 * (siblings + 1) <= place_ids.len());
            }
            Self { place_ids, transition_ids, siblings: siblings + 1 }
        }

        /// Check the logical place budget and allocate the child's fresh `PlaceId`s.
        ///
        /// `child_places` counts the child's places without its `exit`. `Err` carries the
        /// logical total that exceeds `MAX_PLACES`; no other failure exists, because the
        /// type invariant leaves room in the identifier space for every admitted total.
        pub(crate) fn allocate_places(
            &self,
            owner_places: &[u16],
            child_places: usize,
            child_exit: ChildExit,
        ) -> (out: Result<Vec<PlaceId>, usize>)
            ensures
                out is Ok <==> owner_places@.len() + self.spec_logical_places() + child_places
                    <= MAX_PLACES,
                out matches Err(total) ==> total > MAX_PLACES,
                out matches Ok(ids) ==> ids@.len() == child_places
                    + (if child_exit is Isolated { 1int } else { 0int }),
                out matches Ok(ids) ==> forall|a: int, b: int|
                    0 <= a < b < ids@.len() ==> (#[trigger] ids@[a])@ < (#[trigger] ids@[b])@,
                out matches Ok(ids) ==> forall|k: int, e: int|
                    0 <= k < ids@.len() && 0 <= e < owner_places@.len()
                    ==> (#[trigger] ids@[k])@ != (#[trigger] owner_places@[e]),
                out matches Ok(ids) ==> forall|k: int, e: int|
                    0 <= k < ids@.len() && 0 <= e < self.spec_places().len()
                    ==> (#[trigger] ids@[k])@ != (#[trigger] self.spec_places()[e]),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            let logical_places = self.place_ids.len() - self.siblings;
            let total =
                owner_places.len().saturating_add(logical_places).saturating_add(child_places);
            if total > MAX_PLACES {
                return Err(total);
            }
            let count = match child_exit {
                ChildExit::Replaced => child_places,
                ChildExit::Isolated => child_places + 1,
            };
            let existing = concat_raw_ids(owner_places, &self.place_ids);
            let ids = allocate_fresh_place_ids(&existing, count);
            proof {
                assert forall|k: int, e: int|
                    0 <= k < ids@.len() && 0 <= e < owner_places@.len()
                    implies (#[trigger] ids@[k])@ != (#[trigger] owner_places@[e]) by {
                    assert(existing@[e] == owner_places@[e]);
                };
                assert forall|k: int, e: int|
                    0 <= k < ids@.len() && 0 <= e < self.place_ids@.len()
                    implies (#[trigger] ids@[k])@ != (#[trigger] self.place_ids@[e]) by {
                    assert(existing@[owner_places@.len() + e] == self.place_ids@[e]);
                };
            }
            Ok(ids)
        }

        /// Check the transition budget and allocate the child's fresh `TransitionId`s.
        ///
        /// `Err` carries the total that exceeds `MAX_TRANSITIONS`; no other failure exists.
        pub(crate) fn allocate_transitions(
            &self,
            owner_transitions: &[u16],
            child_transitions: usize,
        ) -> (out: Result<Vec<TransitionId>, usize>)
            ensures
                out is Ok <==> owner_transitions@.len() + self.spec_transitions().len()
                    + child_transitions <= MAX_TRANSITIONS,
                out matches Err(total) ==> total > MAX_TRANSITIONS,
                out matches Ok(ids) ==> ids@.len() == child_transitions,
                out matches Ok(ids) ==> forall|a: int, b: int|
                    0 <= a < b < ids@.len() ==> (#[trigger] ids@[a])@ < (#[trigger] ids@[b])@,
                out matches Ok(ids) ==> forall|k: int, e: int|
                    0 <= k < ids@.len() && 0 <= e < owner_transitions@.len()
                    ==> (#[trigger] ids@[k])@ != (#[trigger] owner_transitions@[e]),
                out matches Ok(ids) ==> forall|k: int, e: int|
                    0 <= k < ids@.len() && 0 <= e < self.spec_transitions().len()
                    ==> (#[trigger] ids@[k])@ != (#[trigger] self.spec_transitions()[e]),
        {
            let total = owner_transitions
                .len()
                .saturating_add(self.transition_ids.len())
                .saturating_add(child_transitions);
            if total > MAX_TRANSITIONS {
                return Err(total);
            }
            let existing = concat_raw_ids(owner_transitions, &self.transition_ids);
            let ids = allocate_fresh_transition_ids(&existing, child_transitions);
            proof {
                assert forall|k: int, e: int|
                    0 <= k < ids@.len() && 0 <= e < owner_transitions@.len()
                    implies (#[trigger] ids@[k])@ != (#[trigger] owner_transitions@[e]) by {
                    assert(existing@[e] == owner_transitions@[e]);
                };
                assert forall|k: int, e: int|
                    0 <= k < ids@.len() && 0 <= e < self.transition_ids@.len()
                    implies (#[trigger] ids@[k])@ != (#[trigger] self.transition_ids@[e]) by {
                    assert(existing@[owner_transitions@.len() + e] == self.transition_ids@[e]);
                };
            }
            Ok(ids)
        }
    }

    /// Concatenate two raw identifier slices.
    fn concat_raw_ids(left: &[u16], right: &[u16]) -> (out: Vec<u16>)
        ensures
            out@ =~= left@ + right@,
    {
        let mut out = Vec::new();
        out.extend_from_slice(left);
        out.extend_from_slice(right);
        out
    }
}

#[cfg(test)]
#[path = "../tests/unit/siblings.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/siblings.rs"]
mod proptests;
