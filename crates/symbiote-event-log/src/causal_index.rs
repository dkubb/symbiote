//! Causal clock and depth of every accepted event, stored under its identifier.

use std::collections::BTreeMap;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, int, old};
#[cfg(verus_keep_ghost)]
use vstd::std_specs::btree::btree_map_inv;

use crate::log::{
    CausalClock, check_causal_clock_monotonic, compute_next_depth_bounded, merge_causal_clock,
};
#[cfg(verus_keep_ghost)]
use crate::log::{spec_is_merged_clock, spec_is_next_depth, spec_precedes};
use crate::{CausalDepth, EventId};

verin::verus! {
    /// Map key of `id`: vstd specifies the order of integer pairs, so lookups are proved.
    pub open spec fn spec_key(id: EventId) -> (u16, u64) {
        (id.spec_producer(), id.spec_seq())
    }

    const fn key(id: EventId) -> (out: (u16, u64))
        ensures
            out == spec_key(id),
    {
        (*id.producer(), *id.seq())
    }

    /// Specification test that the newest event of its producer in `clock` has the key `k`.
    pub open spec fn spec_includes(clock: CausalClock, k: (u16, u64)) -> bool {
        match clock.spec_lookup(k.0) {
            Some(event) => event.spec_seq() == k.1,
            None => false,
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    struct CausalEntry {
        position: usize,
        depth: CausalDepth,
        clock: CausalClock,
    }

    /// Append position, [`CausalDepth`] and [`CausalClock`] of every accepted event.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct CausalIndex {
        entries: BTreeMap<(u16, u64), CausalEntry>,
    }

    /// Clock and depth that [`CausalIndex::resolve`] computed for a proposed event.
    #[derive(Debug)]
    pub(crate) struct ResolvedCauses {
        id: EventId,
        depth: CausalDepth,
        clock: CausalClock,
    }

    /// Reason why the declared causes of a proposed event do not support it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum CauseRefusal {
        /// The declared cause was never accepted.
        Missing(EventId),
        /// This ancestor has the producer of the proposal and no smaller sequence number.
        NonMonotonic(EventId),
    }

    impl ResolvedCauses {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.clock.spec_lookup(self.id.spec_producer()) == Some(self.id)
        }

        /// Specification identifier of the proposed event.
        pub closed spec fn spec_id(&self) -> EventId {
            self.id
        }

        /// Specification depth of the proposed event.
        pub closed spec fn spec_depth(&self) -> CausalDepth {
            self.depth
        }

        /// Specification clock of the proposed event.
        pub closed spec fn spec_clock(&self) -> CausalClock {
            self.clock
        }

        /// Return the depth of the proposed event.
        pub(crate) const fn depth(&self) -> (out: CausalDepth)
            ensures
                out == self.spec_depth(),
        {
            self.depth
        }
    }

    impl CausalIndex {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            btree_map_inv(&self.entries)
                && forall|k: (u16, u64)| #[trigger]
                    self.entries@.contains_key(k) ==> spec_includes(self.entries@[k].clock, k)
        }

        /// Specification test for an accepted event.
        pub closed spec fn spec_contains(&self, id: EventId) -> bool {
            self.entries@.contains_key(spec_key(id))
        }

        /// Specification append position of an accepted event.
        pub closed spec fn spec_position(&self, id: EventId) -> usize {
            self.entries@[spec_key(id)].position
        }

        /// Specification depth of an accepted event.
        pub closed spec fn spec_depth(&self, id: EventId) -> CausalDepth {
            self.entries@[spec_key(id)].depth
        }

        /// Specification clock of an accepted event.
        pub closed spec fn spec_clock(&self, id: EventId) -> CausalClock {
            self.entries@[spec_key(id)].clock
        }

        /// Specification depths of `causes`, in declared order.
        pub open spec fn spec_depths(&self, causes: Seq<EventId>) -> Seq<CausalDepth> {
            causes.map_values(|cause: EventId| self.spec_depth(cause))
        }

        /// Specification clocks of `causes`, in declared order.
        pub open spec fn spec_clocks(&self, causes: Seq<EventId>) -> Seq<&CausalClock> {
            causes.map_values(|cause: EventId| &self.spec_clock(cause))
        }

        /// Create an empty index.
        pub(crate) const fn new() -> (out: Self)
            ensures
                forall|id: EventId| !#[trigger] out.spec_contains(id),
        {
            Self { entries: BTreeMap::new() }
        }

        fn entry(&self, id: EventId) -> (out: Option<&CausalEntry>)
            ensures
                out is Some <==> self.spec_contains(id),
                out matches Some(entry) ==> (
                    *entry == self.entries@[spec_key(id)]
                    && spec_includes(entry.clock, spec_key(id))
                ),
        {
            proof {
                broadcast use vstd::laws_cmp::group_laws_cmp;
                broadcast use vstd::std_specs::btree::group_btree_axioms;

                vstd::prelude::use_type_invariant(self);
                assert(self.entries@.contains_key(spec_key(id))
                    ==> spec_includes(self.entries@[spec_key(id)].clock, spec_key(id)));
            }
            self.entries.get(&key(id))
        }

        /// Return the append position of `id`, or `None` when it was never accepted.
        pub(crate) fn position(&self, id: EventId) -> (out: Option<usize>)
            ensures
                out is Some <==> self.spec_contains(id),
                out matches Some(position) ==> position == self.spec_position(id),
        {
            let entry = self.entry(id)?;
            Some(entry.position)
        }

        /// Compute the clock and depth of `id` from all of its declared `causes`.
        ///
        /// Success is proved to cover every cause: each is in the index, and neither it nor
        /// an event in its stored clock breaks the order of the producer of `id`. The result is
        /// the merge of exactly their stored clocks and the next depth of exactly their stored
        /// depths.
        pub(crate) fn resolve(
            &self,
            id: EventId,
            causes: &[EventId],
        ) -> (out: Result<ResolvedCauses, CauseRefusal>)
            ensures
                match out {
                    Ok(resolved) => (
                        resolved.spec_id() == id
                        && (forall|i: int|
                            0 <= i < causes@.len() ==> (
                                self.spec_contains(#[trigger] causes@[i])
                                && (causes@[i].spec_producer() == id.spec_producer()
                                    ==> causes@[i].spec_seq() < id.spec_seq())
                                && spec_precedes(self.spec_clock(causes@[i]), id)
                            ))
                        && spec_is_merged_clock(
                            resolved.spec_clock(),
                            self.spec_clocks(causes@),
                            id,
                        )
                        && spec_is_next_depth(resolved.spec_depth(), self.spec_depths(causes@))
                    ),
                    Err(CauseRefusal::Missing(cause)) => (
                        causes@.contains(cause) && !self.spec_contains(cause)
                    ),
                    Err(CauseRefusal::NonMonotonic(ancestor)) => (
                        ancestor.spec_producer() == id.spec_producer()
                        && ancestor.spec_seq() >= id.spec_seq()
                        && exists|i: int|
                            0 <= i < causes@.len()
                            && self.spec_contains(#[trigger] causes@[i])
                            && self.spec_clock(causes@[i]).spec_lookup(id.spec_producer())
                                == Some(ancestor)
                    ),
                },
        {
            let mut clocks: Vec<&CausalClock> = Vec::with_capacity(causes.len());
            let mut depths: Vec<CausalDepth> = Vec::with_capacity(causes.len());
            let mut idx: usize = 0;
            while idx < causes.len()
                invariant
                    idx <= causes@.len(),
                    clocks@.len() == idx,
                    depths@.len() == idx,
                    forall|i: int|
                        0 <= i < idx ==> (
                            self.spec_contains(#[trigger] causes@[i])
                            && (causes@[i].spec_producer() == id.spec_producer()
                                ==> causes@[i].spec_seq() < id.spec_seq())
                            && spec_precedes(self.spec_clock(causes@[i]), id)
                            && *clocks@[i] == self.spec_clock(causes@[i])
                            && depths@[i] == self.spec_depth(causes@[i])
                        ),
                decreases causes@.len() - idx,
            {
                let cause = causes[idx];
                let Some(entry) = self.entry(cause) else {
                    return Err(CauseRefusal::Missing(cause));
                };
                if let Err(ancestor) = check_causal_clock_monotonic(&entry.clock, id) {
                    return Err(CauseRefusal::NonMonotonic(ancestor));
                }
                clocks.push(&entry.clock);
                depths.push(entry.depth);
                idx += 1;
            }
            proof {
                assert(clocks@ =~= self.spec_clocks(causes@));
                assert(depths@ =~= self.spec_depths(causes@));
            }
            let clock = merge_causal_clock(clocks.as_slice(), id);
            let depth = compute_next_depth_bounded(depths.as_slice());
            Ok(ResolvedCauses { id, depth, clock })
        }

        /// Store `resolved` under its own identifier.
        ///
        /// An entry with that identifier is replaced, so the caller checks first that it is new.
        pub(crate) fn insert(&mut self, position: usize, resolved: ResolvedCauses)
            ensures
                forall|id: EventId| #[trigger]
                    final(self).spec_contains(id)
                        <==> (spec_key(id) == spec_key(resolved.spec_id()) || old(self).spec_contains(id)),
                final(self).spec_position(resolved.spec_id()) == position,
                final(self).spec_depth(resolved.spec_id()) == resolved.spec_depth(),
                final(self).spec_clock(resolved.spec_id()) == resolved.spec_clock(),
                forall|id: EventId| spec_key(id) != spec_key(resolved.spec_id()) ==> (
                    #[trigger] final(self).spec_position(id) == old(self).spec_position(id)
                    && final(self).spec_depth(id) == old(self).spec_depth(id)
                    && final(self).spec_clock(id) == old(self).spec_clock(id)
                ),
        {
            proof {
                broadcast use vstd::laws_cmp::group_laws_cmp;
                broadcast use vstd::std_specs::btree::group_btree_axioms;

                vstd::prelude::use_type_invariant(&*self);
                vstd::prelude::use_type_invariant(&resolved);
            }
            let ResolvedCauses { id, depth, clock } = resolved;
            let mut entries = BTreeMap::new();
            core::mem::swap(&mut self.entries, &mut entries);
            let _replaced = entries.insert(key(id), CausalEntry { position, depth, clock });
            self.entries = entries;
        }
    }
}

impl Clone for CausalEntry {
    fn clone(&self) -> Self {
        Self { position: self.position, depth: self.depth, clock: self.clock.clone() }
    }
}

impl Clone for CausalIndex {
    fn clone(&self) -> Self {
        Self { entries: self.entries.clone() }
    }
}

#[cfg(test)]
#[path = "../tests/unit/causal_index.rs"]
mod tests;
