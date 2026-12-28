//! Verus-verified identifier and capacity usage of the sibling nets in one scope.

use alloc::vec::Vec;
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, int, nat, old};

use crate::id::{PlaceId, TransitionId, WorkflowEndpoints};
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
                && (forall|i: int|
                    0 <= i < self.place_ids@.len() ==> (#[trigger] self.place_ids@[i]) <= 4096)
                && (forall|i: int|
                    0 <= i < self.transition_ids@.len()
                        ==> (#[trigger] self.transition_ids@[i]) <= 4096)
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
            entry: PlaceId,
            exit: PlaceId,
            interior: &[PlaceId],
            transitions: &[TransitionId],
        ) -> (out: Self)
            ensures
                out.spec_places() =~= self.spec_places().push(entry@ as u16).push(exit@ as u16)
                    + Seq::new(interior@.len(), |i: int| interior@[i]@ as u16),
                out.spec_transitions() =~= self.spec_transitions()
                    + Seq::new(transitions@.len(), |i: int| transitions@[i]@ as u16),
                out.spec_siblings() == self.spec_siblings() + 1,
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            let Self { mut place_ids, mut transition_ids, siblings } = self;
            let ghost old_places_len = place_ids@.len();
            let ghost old_transitions_len = transition_ids@.len();
            place_ids.push(entry.as_u16());
            place_ids.push(exit.as_u16());
            push_place_raws(interior, &mut place_ids);
            push_transition_raws(transitions, &mut transition_ids);
            proof {
                assert(2 * (siblings + 1) <= place_ids.len());
                assert forall|i: int| 0 <= i < place_ids@.len() implies (#[trigger] place_ids@[i])
                    <= 4096 by {
                    if i < old_places_len {
                        assert(self.place_ids@[i] <= 4096);
                    } else if i == old_places_len || i == old_places_len + 1 {
                        assert(place_ids@[i] <= 4096);
                    } else {
                        let k = i - (old_places_len + 2);
                        assert(place_ids@[old_places_len + 2 + k] <= 4096);
                    }
                };
                assert forall|i: int|
                    0 <= i < transition_ids@.len() implies (#[trigger] transition_ids@[i])
                    <= 4096 by {
                    if i < old_transitions_len {
                        assert(self.transition_ids@[i] <= 4096);
                    } else {
                        let k = i - old_transitions_len;
                        assert(transition_ids@[old_transitions_len + k] <= 4096);
                    }
                };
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
            owner_places: &[PlaceId],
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
                    ==> (#[trigger] ids@[k])@ != (#[trigger] owner_places@[e])@,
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
            let mut existing = Vec::with_capacity(owner_places.len() + self.place_ids.len());
            push_place_raws(owner_places, &mut existing);
            let ghost owner_len = owner_places@.len();
            let ghost existing_owner = existing@;
            existing.extend_from_slice(&self.place_ids);
            proof {
                assert forall|i: int| 0 <= i < existing@.len() implies (#[trigger] existing@[i])
                    <= 4096 by {
                    if i < owner_len {
                        assert(existing_owner[0 + i] <= 4096);
                        assert(existing@[i] == existing_owner[i]);
                    } else {
                        assert(existing@[i] == self.place_ids@[i - owner_len]);
                    }
                };
            }
            let ids = allocate_fresh_place_ids(&existing, count);
            proof {
                assert forall|k: int, e: int|
                    0 <= k < ids@.len() && 0 <= e < owner_places@.len()
                    implies (#[trigger] ids@[k])@ != (#[trigger] owner_places@[e])@ by {
                    assert(existing_owner[0 + e] as int == owner_places@[e]@);
                    assert(existing@[e] == existing_owner[e]);
                };
                assert forall|k: int, e: int|
                    0 <= k < ids@.len() && 0 <= e < self.place_ids@.len()
                    implies (#[trigger] ids@[k])@ != (#[trigger] self.place_ids@[e]) by {
                    assert(existing@[owner_places@.len() + e] == self.place_ids@[e]);
                };
            }
            Ok(ids)
        }

        /// Check the logical place budget and allocate fresh `PlaceId`s plus checked
        /// remapped [`WorkflowEndpoints`] for an isolated splice of `child_places`.
        pub(crate) fn allocate_isolated_places(
            &self,
            owner_places: &[PlaceId],
            child_places: &[PlaceId],
            child_endpoints: WorkflowEndpoints,
        ) -> (out: Result<(Vec<PlaceId>, WorkflowEndpoints), usize>)
            requires
                child_places@.len() >= 2,
                child_endpoints.spec_entry()@ != child_endpoints.spec_exit()@,
                exists|i: int|
                    0 <= i < child_places@.len()
                    && (#[trigger] child_places@[i])@ == child_endpoints.spec_entry()@,
                exists|j: int|
                    0 <= j < child_places@.len()
                    && (#[trigger] child_places@[j])@ == child_endpoints.spec_exit()@,
            ensures
                out is Ok <==> owner_places@.len() + self.spec_logical_places()
                    + (child_places@.len() - 1) <= MAX_PLACES,
                out matches Err(total) ==> total > MAX_PLACES,
                out matches Ok((ids, endpoints)) ==> ids@.len() == child_places@.len()
                    && (forall|a: int, b: int|
                        0 <= a < b < ids@.len() ==> (#[trigger] ids@[a])@ < (#[trigger] ids@[b])@)
                    && (forall|k: int, e: int|
                        0 <= k < ids@.len() && 0 <= e < owner_places@.len()
                        ==> (#[trigger] ids@[k])@ != (#[trigger] owner_places@[e])@)
                    && (forall|k: int, e: int|
                        0 <= k < ids@.len() && 0 <= e < self.spec_places().len()
                        ==> (#[trigger] ids@[k])@ != (#[trigger] self.spec_places()[e]))
                    && endpoints.spec_entry()@ != endpoints.spec_exit()@
                    && exists|i: int, j: int|
                        0 <= i < child_places@.len()
                        && 0 <= j < child_places@.len()
                        && (#[trigger] child_places@[i])@ == child_endpoints.spec_entry()@
                        && (#[trigger] child_places@[j])@ == child_endpoints.spec_exit()@
                        && endpoints.spec_entry()@ == ids@[i]@
                        && endpoints.spec_exit()@ == ids@[j]@,
        {
            let ids =
                self.allocate_places(owner_places, child_places.len() - 1, ChildExit::Isolated)?;
            let mut entry_idx: usize = 0;
            let mut exit_idx: usize = 0;
            let ghost mut saw_entry = false;
            let ghost mut saw_exit = false;
            let mut idx: usize = 0;
            while idx < child_places.len()
                invariant
                    idx <= child_places@.len(),
                    ids@.len() == child_places@.len(),
                    entry_idx < child_places@.len(),
                    exit_idx < child_places@.len(),
                    saw_entry ==> child_places@[entry_idx as int]@ == child_endpoints.spec_entry()@,
                    saw_exit ==> child_places@[exit_idx as int]@ == child_endpoints.spec_exit()@,
                    forall|k: int|
                        0 <= k < idx && (#[trigger] child_places@[k])@ == child_endpoints.spec_entry()@
                        ==> saw_entry,
                    forall|k: int|
                        0 <= k < idx && (#[trigger] child_places@[k])@ == child_endpoints.spec_exit()@
                        ==> saw_exit,
                decreases child_places@.len() - idx,
            {
                if child_places[idx].as_u16() == child_endpoints.entry().as_u16() {
                    entry_idx = idx;
                    proof {
                        saw_entry = true;
                    }
                }
                if child_places[idx].as_u16() == child_endpoints.exit().as_u16() {
                    exit_idx = idx;
                    proof {
                        saw_exit = true;
                    }
                }
                idx += 1;
            }
            proof {
                assert(saw_entry && saw_exit);
                assert(entry_idx != exit_idx);
                if entry_idx < exit_idx {
                    assert(ids@[entry_idx as int]@ < ids@[exit_idx as int]@);
                } else {
                    assert(ids@[exit_idx as int]@ < ids@[entry_idx as int]@);
                }
            }
            #[expect(
                clippy::unwrap_used,
                reason = "Verus proves entry_idx != exit_idx and ids is strictly increasing so remapped endpoints are distinct"
            )]
            let endpoints = WorkflowEndpoints::try_new(ids[entry_idx], ids[exit_idx]).unwrap();
            Ok((ids, endpoints))
        }

        /// Check the transition budget and allocate the child's fresh `TransitionId`s.
        ///
        /// `Err` carries the total that exceeds `MAX_TRANSITIONS`; no other failure exists.
        pub(crate) fn allocate_transitions(
            &self,
            owner_transitions: &[TransitionId],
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
                    ==> (#[trigger] ids@[k])@ != (#[trigger] owner_transitions@[e])@,
                out matches Ok(ids) ==> forall|k: int, e: int|
                    0 <= k < ids@.len() && 0 <= e < self.spec_transitions().len()
                    ==> (#[trigger] ids@[k])@ != (#[trigger] self.spec_transitions()[e]),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            let total = owner_transitions
                .len()
                .saturating_add(self.transition_ids.len())
                .saturating_add(child_transitions);
            if total > MAX_TRANSITIONS {
                return Err(total);
            }
            let mut existing =
                Vec::with_capacity(owner_transitions.len() + self.transition_ids.len());
            push_transition_raws(owner_transitions, &mut existing);
            let ghost owner_len = owner_transitions@.len();
            let ghost existing_owner = existing@;
            existing.extend_from_slice(&self.transition_ids);
            proof {
                assert forall|i: int| 0 <= i < existing@.len() implies (#[trigger] existing@[i])
                    <= 4096 by {
                    if i < owner_len {
                        assert(existing_owner[0 + i] <= 4096);
                        assert(existing@[i] == existing_owner[i]);
                    } else {
                        assert(existing@[i] == self.transition_ids@[i - owner_len]);
                    }
                };
            }
            let ids = allocate_fresh_transition_ids(&existing, child_transitions);
            proof {
                assert forall|k: int, e: int|
                    0 <= k < ids@.len() && 0 <= e < owner_transitions@.len()
                    implies (#[trigger] ids@[k])@ != (#[trigger] owner_transitions@[e])@ by {
                    assert(existing_owner[0 + e] as int == owner_transitions@[e]@);
                    assert(existing@[e] == existing_owner[e]);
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

    /// Append the bounded `1..=4096` raw values of `places` onto `out`.
    fn push_place_raws(places: &[PlaceId], out: &mut Vec<u16>)
        ensures
            final(out)@ =~= old(out)@ + Seq::new(places@.len(), |i: int| places@[i]@ as u16),
            forall|i: int|
                0 <= i < places@.len() ==> (#[trigger] final(out)@[old(out)@.len() + i]) <= 4096
                    && final(out)@[old(out)@.len() + i] as int == places@[i]@,
    {
        let mut idx = 0;
        while idx < places.len()
            invariant
                idx <= places@.len(),
                out@ =~= old(out)@ + Seq::new(idx as nat, |i: int| places@[i]@ as u16),
                forall|i: int|
                    0 <= i < idx ==> (#[trigger] out@[old(out)@.len() + i]) <= 4096
                        && out@[old(out)@.len() + i] as int == places@[i]@,
            decreases places@.len() - idx,
        {
            out.push(places[idx].as_u16());
            idx += 1;
        }
    }

    /// Append the bounded `1..=4096` raw values of `transitions` onto `out`.
    fn push_transition_raws(transitions: &[TransitionId], out: &mut Vec<u16>)
        ensures
            final(out)@
                =~= old(out)@ + Seq::new(transitions@.len(), |i: int| transitions@[i]@ as u16),
            forall|i: int|
                0 <= i < transitions@.len()
                    ==> (#[trigger] final(out)@[old(out)@.len() + i]) <= 4096
                    && final(out)@[old(out)@.len() + i] as int == transitions@[i]@,
    {
        let mut idx = 0;
        while idx < transitions.len()
            invariant
                idx <= transitions@.len(),
                out@ =~= old(out)@ + Seq::new(idx as nat, |i: int| transitions@[i]@ as u16),
                forall|i: int|
                    0 <= i < idx ==> (#[trigger] out@[old(out)@.len() + i]) <= 4096
                        && out@[old(out)@.len() + i] as int == transitions@[i]@,
            decreases transitions@.len() - idx,
        {
            out.push(transitions[idx].as_u16());
            idx += 1;
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/siblings.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/siblings.rs"]
mod proptests;
