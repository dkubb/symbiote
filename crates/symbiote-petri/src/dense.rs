//! Verus-verified identifiers for a net that is built from scratch.

use alloc::vec::Vec;
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, int};

use crate::id::{PlaceId, TransitionId};
use crate::proofs::{allocate_fresh_place_ids, allocate_fresh_transition_ids};

verin::verus! {
    /// Number of identifiers in `1..=4096`, the range of `PlaceId` and `TransitionId`.
    const ID_SPACE: usize = 4096;

    /// Pairwise distinct places of a new net: `entry`, then the interior, then `exit`.
    ///
    /// The type invariant holds at least the two endpoints, in strictly increasing order.
    #[derive(Debug, PartialEq, Eq)]
    pub struct DensePlaces {
        ids: Vec<PlaceId>,
    }

    impl DensePlaces {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            2 <= self.ids@.len()
                && forall|a: int, b: int|
                    0 <= a < b < self.ids@.len()
                        ==> (#[trigger] self.ids@[a])@ < (#[trigger] self.ids@[b])@
        }

        /// Every place, from `entry` to `exit`.
        pub closed spec fn spec_ids(self) -> Seq<PlaceId> {
            self.ids@
        }

        /// Allocate two endpoints and `interior` places between them.
        ///
        /// Total: there is no identifier to fall back to and no error to handle. Only a
        /// net beyond the identifier space is cut short, to 4096 places. That is four
        /// times `MAX_PLACES`, so `PetriNet::try_new` rejects the result.
        #[must_use]
        pub fn with_interior(interior: usize) -> (out: Self)
            ensures
                out.spec_ids().len() == (if interior + 2 <= 4096 { interior + 2 } else { 4096 }),
                forall|a: int, b: int|
                    0 <= a < b < out.spec_ids().len()
                        ==> (#[trigger] out.spec_ids()[a])@ < (#[trigger] out.spec_ids()[b])@,
        {
            let count = if interior > ID_SPACE - 2 { ID_SPACE } else { interior + 2 };
            Self { ids: allocate_fresh_place_ids(&[], count) }
        }

        /// Return the first place.
        #[must_use]
        pub fn entry(&self) -> (out: PlaceId)
            ensures
                out == self.spec_ids()[0],
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.ids[0]
        }

        /// Return the last place, which is never the entry.
        #[must_use]
        pub fn exit(&self) -> (out: PlaceId)
            ensures
                out == self.spec_ids().last(),
                out@ != self.spec_ids()[0]@,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.ids[self.ids.len() - 1]
        }
    }

    /// Allocate the `TransitionId`s of a new net with `count` transitions.
    ///
    /// Total, like [`DensePlaces::with_interior`]: only a count beyond the identifier space
    /// is cut short, to 4096 identifiers, which `PetriNet::try_new` rejects.
    #[must_use]
    pub fn dense_transition_ids(count: usize) -> (out: Vec<TransitionId>)
        ensures
            out@.len() == (if count <= 4096 { count } else { 4096 }),
            forall|a: int, b: int|
                0 <= a < b < out@.len() ==> (#[trigger] out@[a])@ < (#[trigger] out@[b])@,
    {
        let count = if count > ID_SPACE { ID_SPACE } else { count };
        allocate_fresh_transition_ids(&[], count)
    }
}

impl DensePlaces {
    /// Return the places strictly between `entry` and `exit`.
    #[must_use]
    pub fn interior(&self) -> &[PlaceId] {
        &self.ids[1..self.ids.len() - 1]
    }

    /// Return every place, from `entry` to `exit`.
    #[must_use]
    pub fn as_slice(&self) -> &[PlaceId] {
        &self.ids
    }

    /// Consume this allocation and return every place, from `entry` to `exit`.
    #[must_use]
    pub fn into_vec(self) -> Vec<PlaceId> {
        self.ids
    }
}

#[cfg(test)]
#[path = "../tests/unit/dense.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/dense.rs"]
mod proptests;
