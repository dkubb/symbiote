//! Rejected events and their reasons, with proved identifiers and byte total.

use std::collections::BTreeSet;

use symbiote_event_log::{EventCapacity, EventId};

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, int, nat, old};
#[cfg(verus_keep_ghost)]
use vstd::std_specs::btree::btree_set_inv;

verin::verus! {
    /// Index key of `id`: vstd specifies the order of integer pairs, so lookups are proved.
    pub open spec fn spec_key(id: EventId) -> (u16, u64) {
        (id.spec_producer(), id.spec_seq())
    }

    const fn key(id: EventId) -> (out: (u16, u64))
        ensures
            out == spec_key(id),
    {
        (*id.producer(), *id.seq())
    }

    /// Specification test that `entries` holds a reason for `id`.
    pub open spec fn spec_lists(entries: Seq<(EventId, String)>, id: EventId) -> bool {
        exists|i: int| 0 <= i < entries.len() && spec_key((#[trigger] entries[i]).0) == spec_key(id)
    }

    /// Specification sum of the UTF-8 byte lengths of every reason in `entries`.
    pub open spec fn spec_reason_bytes(entries: Seq<(EventId, String)>) -> nat
        decreases entries.len(),
    {
        if entries.len() == 0 {
            0
        } else {
            spec_reason_bytes(entries.drop_last())
                + vstd::utf8::encode_utf8(entries.last().1@).len()
        }
    }

    /// Lemma: appending `entry` adds exactly the byte length of its reason.
    proof fn lemma_push_adds_reason_bytes(entries: Seq<(EventId, String)>, entry: (EventId, String))
        ensures
            spec_reason_bytes(entries.push(entry))
                == spec_reason_bytes(entries) + vstd::utf8::encode_utf8(entry.1@).len(),
    {
        assert(entries.push(entry).drop_last() =~= entries);
    }

    /// Append-only list of rejected events and their reasons under a count and a byte cap.
    ///
    /// The list is the only record of which events were rejected. The type invariant
    /// states that `index` holds exactly the identifiers in the list, that no identifier
    /// is listed twice, that `total_bytes` is the sum of the reason lengths, and that
    /// both caps hold. [`ReasonSlot::commit`] is the only way to add an entry.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct RejectedReasons {
        entries: Vec<(EventId, String)>,
        index: BTreeSet<(u16, u64)>,
        total_bytes: usize,
        max_entries: EventCapacity,
        max_bytes: usize,
    }

    /// Reason why a [`RejectedReasons`] has no place for an identifier.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum NoFreshPlace {
        /// The identifier is already in the list.
        Listed,
        /// The list is at its count cap.
        Full,
    }

    impl RejectedReasons {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            btree_set_inv(&self.index)
                && (forall|i: int|
                    0 <= i < self.entries@.len()
                        ==> self.index@.contains(spec_key((#[trigger] self.entries@[i]).0)))
                && (forall|k: (u16, u64)| #[trigger] self.index@.contains(k)
                    ==> exists|i: int|
                        0 <= i < self.entries@.len()
                            && spec_key((#[trigger] self.entries@[i]).0) == k)
                && (forall|i: int, j: int|
                    0 <= i < j < self.entries@.len()
                        ==> spec_key((#[trigger] self.entries@[i]).0)
                            != spec_key((#[trigger] self.entries@[j]).0))
                && self.entries@.len() <= self.spec_max_entries()
                && self.total_bytes == spec_reason_bytes(self.entries@)
                && self.total_bytes <= self.max_bytes
        }

        /// Specification list of the stored entries.
        pub closed spec fn spec_entries(&self) -> Seq<(EventId, String)> {
            self.entries@
        }

        /// Specification count cap.
        pub closed spec fn spec_max_entries(&self) -> usize {
            self.max_entries@ as usize
        }

        /// Specification byte cap.
        pub closed spec fn spec_max_bytes(&self) -> usize {
            self.max_bytes
        }

        /// Create an empty list with the given count and byte caps.
        pub(crate) const fn with_limits(max_entries: EventCapacity, max_bytes: usize) -> (out: Self)
            ensures
                out.spec_entries().len() == 0,
                out.spec_max_entries() == max_entries@ as usize,
                out.spec_max_bytes() == max_bytes,
        {
            Self {
                entries: Vec::new(),
                index: BTreeSet::new(),
                total_bytes: 0,
                max_entries,
                max_bytes,
            }
        }

        /// Borrow the stored entries in append order.
        pub(crate) const fn entries(&self) -> (out: &Vec<(EventId, String)>)
            ensures
                out@ == self.spec_entries(),
        {
            &self.entries
        }

        /// Return the cap on the number of entries.
        pub(crate) const fn max_entries(&self) -> (out: EventCapacity)
            ensures
                out@ as usize == self.spec_max_entries(),
        {
            self.max_entries
        }

        /// Return `true` when the list holds a reason for `id`.
        pub(crate) fn contains(&self, id: EventId) -> (out: bool)
            ensures
                out <==> spec_lists(self.spec_entries(), id),
        {
            proof {
                broadcast use vstd::laws_cmp::group_laws_cmp;
                broadcast use vstd::std_specs::btree::group_btree_axioms;

                vstd::prelude::use_type_invariant(self);
            }
            self.index.contains(&key(id))
        }

        /// Reserve a place for `id` when it is new and the count cap leaves room.
        ///
        /// Dropping the place leaves the list unchanged.
        pub(crate) fn fresh(&mut self, id: EventId) -> (out: Result<FreshPlace<'_>, NoFreshPlace>)
            ensures
                match out {
                    Ok(place) => (
                        !spec_lists(old(self).spec_entries(), id)
                        && old(self).spec_entries().len() < old(self).spec_max_entries()
                        && place.spec_before() == *old(self)
                        && place.spec_id() == id
                        && place.spec_after() == *final(self)
                    ),
                    Err(NoFreshPlace::Listed) => (
                        spec_lists(old(self).spec_entries(), id) && *final(self) == *old(self)
                    ),
                    Err(NoFreshPlace::Full) => (
                        !spec_lists(old(self).spec_entries(), id)
                        && old(self).spec_entries().len() == old(self).spec_max_entries()
                        && *final(self) == *old(self)
                    ),
                },
        {
            if self.contains(id) {
                return Err(NoFreshPlace::Listed);
            }
            proof {
                vstd::prelude::use_type_invariant(&*self);
            }
            if self.entries.len() >= self.max_entries.as_usize() {
                return Err(NoFreshPlace::Full);
            }
            Ok(FreshPlace { reasons: self, id })
        }
    }

    /// Place for a new identifier under the count cap of the list it borrows.
    #[derive(Debug)]
    pub(crate) struct FreshPlace<'a> {
        reasons: &'a mut RejectedReasons,
        id: EventId,
    }

    impl<'a> FreshPlace<'a> {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            !spec_lists(self.reasons.spec_entries(), self.id)
                && self.reasons.spec_entries().len() < self.reasons.spec_max_entries()
        }

        /// Specification list before the commit.
        pub closed spec fn spec_before(self) -> RejectedReasons {
            *self.reasons
        }

        /// Specification list when the borrow ends.
        #[verifier::prophetic]
        pub closed spec fn spec_after(self) -> RejectedReasons {
            *final(self.reasons)
        }

        /// Specification identifier that the place is for.
        pub closed spec fn spec_id(self) -> EventId {
            self.id
        }

        /// Reserve room for `reason`, or return the byte cap when it does not fit.
        ///
        /// Dropping the slot leaves the list unchanged.
        pub(crate) fn reserve(self, reason: String) -> (out: Result<ReasonSlot<'a>, usize>)
            ensures
                out is Ok <==> spec_reason_bytes(self.spec_before().spec_entries())
                    + vstd::utf8::encode_utf8(reason@).len() <= self.spec_before().spec_max_bytes(),
                match out {
                    Ok(slot) => (
                        slot.spec_before() == self.spec_before()
                        && slot.spec_entry() == (self.spec_id(), reason)
                        && slot.spec_after() == self.spec_after()
                    ),
                    Err(max_bytes) => (
                        max_bytes == self.spec_before().spec_max_bytes()
                        && self.spec_after() == self.spec_before()
                    ),
                },
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
                vstd::prelude::use_type_invariant(&*self.reasons);
            }
            let FreshPlace { reasons, id } = self;
            #[expect(
                clippy::redundant_as_str,
                reason = "Verus vstd specifies str::as_bytes rather than String::as_bytes"
            )]
            let reason_bytes = reason.as_str().as_bytes();
            if reason_bytes.len() > reasons.max_bytes - reasons.total_bytes {
                return Err(reasons.max_bytes);
            }
            let next_total_bytes = reasons.total_bytes + reason_bytes.len();
            Ok(ReasonSlot { reasons, id, reason, next_total_bytes })
        }
    }

    /// New identifier and reason that fit both caps of the list they borrow.
    #[derive(Debug)]
    pub(crate) struct ReasonSlot<'a> {
        reasons: &'a mut RejectedReasons,
        id: EventId,
        reason: String,
        next_total_bytes: usize,
    }

    #[expect(
        clippy::elidable_lifetime_names,
        reason = "Verus #[verifier::type_invariant] requires explicit named lifetime on impl"
    )]
    impl<'a> ReasonSlot<'a> {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            !spec_lists(self.reasons.spec_entries(), self.id)
                && self.reasons.spec_entries().len() < self.reasons.spec_max_entries()
                && self.next_total_bytes == spec_reason_bytes(self.reasons.spec_entries())
                    + vstd::utf8::encode_utf8(self.reason@).len()
                && self.next_total_bytes <= self.reasons.spec_max_bytes()
        }

        /// Specification list before the commit.
        pub closed spec fn spec_before(self) -> RejectedReasons {
            *self.reasons
        }

        /// Specification list when the borrow ends.
        #[verifier::prophetic]
        pub closed spec fn spec_after(self) -> RejectedReasons {
            *final(self.reasons)
        }

        /// Specification entry that the commit appends.
        pub closed spec fn spec_entry(self) -> (EventId, String) {
            (self.id, self.reason)
        }

        /// Append the entry, its identifier and its bytes.
        pub(crate) fn commit(self)
            ensures
                self.spec_after().spec_entries()
                    == self.spec_before().spec_entries().push(self.spec_entry()),
                self.spec_after().spec_max_entries() == self.spec_before().spec_max_entries(),
                self.spec_after().spec_max_bytes() == self.spec_before().spec_max_bytes(),
        {
            proof {
                broadcast use vstd::laws_cmp::group_laws_cmp;
                broadcast use vstd::std_specs::btree::group_btree_axioms;

                vstd::prelude::use_type_invariant(&self);
                vstd::prelude::use_type_invariant(&*self.reasons);
            }
            let ReasonSlot { reasons, id, reason, next_total_bytes } = self;
            let (max_entries, max_bytes) = (reasons.max_entries, reasons.max_bytes);
            let mut taken = RejectedReasons::with_limits(max_entries, max_bytes);
            core::mem::swap(reasons, &mut taken);
            let RejectedReasons { mut entries, mut index, .. } = taken;
            proof {
                lemma_push_adds_reason_bytes(entries@, (id, reason));
                let before = entries@;
                let after = entries@.push((id, reason));
                assert(forall|i: int| 0 <= i < before.len() ==> #[trigger] after[i] == before[i]);
                assert(!spec_lists(before, id));
                assert(spec_key(after[before.len() as int].0) == spec_key(id));
                assert forall|k: (u16, u64)| #[trigger] index@.contains(k) implies exists|i: int|
                    0 <= i < after.len() && spec_key((#[trigger] after[i]).0) == k by {
                    let i = choose|i: int|
                        0 <= i < before.len() && spec_key((#[trigger] before[i]).0) == k;
                    assert(after[i] == before[i]);
                };
            }
            let _is_new = index.insert(key(id));
            entries.push((id, reason));
            *reasons = RejectedReasons {
                entries,
                index,
                total_bytes: next_total_bytes,
                max_entries,
                max_bytes,
            };
        }
    }
}

impl Clone for RejectedReasons {
    fn clone(&self) -> Self {
        Self {
            entries: self.entries.clone(),
            index: self.index.clone(),
            total_bytes: self.total_bytes,
            max_entries: self.max_entries,
            max_bytes: self.max_bytes,
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/rejected_reasons.rs"]
mod tests;
