//! Per-`Job` report cursors of an event log store, with proved monotone updates.

use std::collections::BTreeMap;

use symbiote_kernel::JobId;

use crate::domain::{JobReportCursor, JobReportSeq};
#[cfg(verus_keep_ghost)]
use vstd::prelude::{FnWithRequiresEnsures, nat, old};
#[cfg(verus_keep_ghost)]
use vstd::std_specs::btree::btree_map_inv;

verin::verus! {
    /// Return `true` unless an accepted report was stored as one without a sequence number.
    ///
    /// A report is stored with its digest and, if it had a number, with the cursor after it.
    /// Legacy logs hold neither, so all of their reports are counted as fallback.
    pub(crate) const fn may_have_number(has_digest: bool, has_cursor: bool) -> (out: bool)
        ensures
            out <==> (has_cursor || !has_digest),
    {
        has_cursor || !has_digest
    }
    /// Next expected report of every `Job`, and how many records hold only a cursor.
    ///
    /// The type invariant states that each entry is stored under its own `Job`. Every update
    /// keeps all that was consumed before: a cursor can only move forward, whatever order the
    /// records arrive in.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct ReportCursors {
        // vstd specifies the order of integers, so lookups by the raw number are proved.
        by_job: BTreeMap<u64, (JobId, JobReportCursor)>,
        records: usize,
        max_records: usize,
    }

    impl ReportCursors {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            btree_map_inv(&self.by_job)
                && (forall|raw: u64| #[trigger] self.by_job@.contains_key(raw)
                    ==> self.by_job@[raw].0@ == raw)
        }

        /// Specification test that the report `seq` of `job` was consumed.
        pub closed spec fn spec_consumed(&self, job: u64, seq: JobReportSeq) -> bool {
            self.by_job@.contains_key(job) && self.by_job@[job].1.spec_is_consumed(seq)
        }

        /// Specification test that `job` has a cursor.
        pub closed spec fn spec_has_cursor(&self, job: u64) -> bool {
            self.by_job@.contains_key(job)
        }

        /// Specification number of records that hold only a cursor.
        pub closed spec fn spec_records(&self) -> nat {
            self.records as nat
        }

        /// Specification cap on these records.
        pub closed spec fn spec_max_records(&self) -> nat {
            self.max_records as nat
        }

        /// Create an empty set that permits `max_records` records with only a cursor.
        pub(crate) const fn with_max_records(max_records: usize) -> (out: Self)
            ensures
                forall|job: u64, seq: JobReportSeq| !#[trigger] out.spec_consumed(job, seq),
                forall|job: u64| !#[trigger] out.spec_has_cursor(job),
                out.spec_records() == 0,
                out.spec_max_records() == max_records,
        {
            Self { by_job: BTreeMap::new(), records: 0, max_records }
        }

        /// Permit `max_records` records with only a cursor, and keep everything else.
        pub(crate) fn capped_at(self, max_records: usize) -> (out: Self)
            ensures
                forall|job: u64, seq: JobReportSeq|
                    #[trigger] out.spec_consumed(job, seq) <==> self.spec_consumed(job, seq),
                forall|job: u64|
                    #[trigger] out.spec_has_cursor(job) <==> self.spec_has_cursor(job),
                out.spec_records() == self.spec_records(),
                out.spec_max_records() == max_records,
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            Self { by_job: self.by_job, records: self.records, max_records }
        }

        /// Return `true` when the `Job` has a cursor and it counts every report as consumed that
        /// `next` does.
        pub(crate) fn covers(&self, job: JobId, next: JobReportCursor) -> (out: bool)
            ensures
                out <==> self.spec_has_cursor(job@ as u64)
                    && forall|seq: JobReportSeq| next.spec_is_consumed(seq)
                        ==> #[trigger] self.spec_consumed(job@ as u64, seq),
        {
            proof {
                broadcast use vstd::laws_cmp::group_laws_cmp;
                broadcast use vstd::std_specs::btree::group_btree_axioms;

                vstd::prelude::use_type_invariant(self);
            }
            match self.by_job.get(&job.as_u64()) {
                Some(entry) => {
                    let covered = entry.1.covers(next);
                    proof {
                        if let JobReportCursor::Next(expected) = entry.1 {
                            // The expected report tells the two cursors apart.
                            assert(!self.spec_consumed(job@ as u64, expected));
                        }
                    }
                    covered
                }
                None => false,
            }
        }

        /// Move the cursor of `job` forward to `next`, or keep it when it is already there.
        pub(crate) fn advance(&mut self, job: JobId, next: JobReportCursor)
            ensures
                forall|other: u64, seq: JobReportSeq|
                    #[trigger] final(self).spec_consumed(other, seq) <==> (
                        old(self).spec_consumed(other, seq)
                        || (other == job@ && next.spec_is_consumed(seq))
                    ),
                forall|other: u64| #[trigger] final(self).spec_has_cursor(other)
                    <==> (old(self).spec_has_cursor(other) || other == job@),
                final(self).spec_records() == old(self).spec_records(),
                final(self).spec_max_records() == old(self).spec_max_records(),
        {
            proof {
                broadcast use vstd::laws_cmp::group_laws_cmp;
                broadcast use vstd::std_specs::btree::group_btree_axioms;

                vstd::prelude::use_type_invariant(&*self);
            }
            let raw = job.as_u64();
            let merged = match self.by_job.get(&raw) {
                Some(entry) => entry.1.max_cursor(next),
                None => next,
            };
            let mut taken = Self::with_max_records(self.max_records);
            core::mem::swap(self, &mut taken);
            let Self { mut by_job, records, max_records } = taken;
            let _previous = by_job.insert(raw, (job, merged));
            *self = Self { by_job, records, max_records };
        }

        fn has_cursor(&self, job: JobId) -> (out: bool)
            ensures
                out == self.spec_has_cursor(job@ as u64),
        {
            proof {
                broadcast use vstd::laws_cmp::group_laws_cmp;
                broadcast use vstd::std_specs::btree::group_btree_axioms;

                vstd::prelude::use_type_invariant(self);
            }
            self.by_job.contains_key(&job.as_u64())
        }

        /// Assign `job` a fallback cursor after `count` reports only when it has no stored cursor.
        ///
        /// A stored cursor is exact and stays untouched; `count` is used only as fallback for
        /// legacy logs without stored cursors.
        pub(crate) fn rebuild(&mut self, job: JobId, count: u64)
            ensures
                forall|other: u64, seq: JobReportSeq|
                    #[trigger] final(self).spec_consumed(other, seq) <==> (
                        old(self).spec_consumed(other, seq)
                        || (other == job@ && !old(self).spec_has_cursor(other)
                            && (seq@ <= count || count >= 9_223_372_036_854_775_807))
                    ),
                forall|other: u64| #[trigger] final(self).spec_has_cursor(other)
                    <==> (old(self).spec_has_cursor(other) || other == job@),
                final(self).spec_records() == old(self).spec_records(),
                final(self).spec_max_records() == old(self).spec_max_records(),
        {
            if !self.has_cursor(job) {
                let next = match JobReportSeq::try_from_u64(count.saturating_add(1)) {
                    Some(seq) => JobReportCursor::Next(seq),
                    None => JobReportCursor::Exhausted,
                };
                self.advance(job, next);
            }
        }

        fn count_record(&mut self)
            requires
                old(self).spec_records() < old(self).spec_max_records(),
            ensures
                forall|job: u64, seq: JobReportSeq|
                    #[trigger] final(self).spec_consumed(job, seq)
                        <==> old(self).spec_consumed(job, seq),
                forall|job: u64| #[trigger] final(self).spec_has_cursor(job)
                    <==> old(self).spec_has_cursor(job),
                final(self).spec_records() == old(self).spec_records() + 1,
                final(self).spec_max_records() == old(self).spec_max_records(),
        {
            proof {
                vstd::prelude::use_type_invariant(&*self);
            }
            self.records += 1;
        }

        /// Reserve one record that holds only the cursor `next` of `job`.
        ///
        /// Dropping the slot leaves the set unchanged. Returns the cap when it is used up.
        pub(crate) fn reserve_record(
            &mut self,
            job: JobId,
            next: JobReportCursor,
        ) -> (out: Result<CursorSlot<'_>, usize>)
            ensures
                match out {
                    Ok(slot) => (
                        old(self).spec_records() < old(self).spec_max_records()
                        && slot.spec_before() == *old(self)
                        && slot.spec_record() == (job, next)
                        && slot.spec_after() == *final(self)
                    ),
                    Err(max) => (
                        max == old(self).spec_max_records()
                        && old(self).spec_records() >= max
                        && *final(self) == *old(self)
                    ),
                },
        {
            if self.records >= self.max_records {
                return Err(self.max_records);
            }
            Ok(CursorSlot { cursors: self, job, next })
        }
    }

    /// Cursor that has room under the record cap and waits for its record.
    ///
    /// The caller gives the closure that writes the record, and answers for its durability.
    #[derive(Debug)]
    pub(crate) struct CursorSlot<'a> {
        cursors: &'a mut ReportCursors,
        job: JobId,
        next: JobReportCursor,
    }

    #[expect(
        clippy::elidable_lifetime_names,
        reason = "Verus #[verifier::type_invariant] requires explicit named lifetime on impl"
    )]
    impl<'a> CursorSlot<'a> {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.cursors.spec_records() < self.cursors.spec_max_records()
        }

        /// Specification set before the commit.
        pub closed spec fn spec_before(self) -> ReportCursors {
            *self.cursors
        }

        /// Specification set when the borrow ends.
        #[verifier::prophetic]
        pub closed spec fn spec_after(self) -> ReportCursors {
            *final(self.cursors)
        }

        /// Specification `Job` and cursor of the record.
        pub closed spec fn spec_record(self) -> (JobId, JobReportCursor) {
            (self.job, self.next)
        }

        /// Call `persist`, then count the record and move the cursor forward.
        ///
        /// An error of `persist` leaves the set unchanged.
        #[cfg(any(feature = "serde", test))]
        pub(crate) fn commit_after<E, F: FnOnce() -> Result<(), E>>(
            self,
            persist: F,
        ) -> (out: Result<(), E>)
            requires
                persist.requires(()),
            ensures
                persist.ensures((), out),
                out is Err ==> self.spec_after() == self.spec_before(),
                out is Ok ==> {
                    &&& forall|other: u64, seq: JobReportSeq|
                        #[trigger] self.spec_after().spec_consumed(other, seq) <==> (
                            self.spec_before().spec_consumed(other, seq)
                            || (other == self.spec_record().0@
                                && self.spec_record().1.spec_is_consumed(seq))
                        )
                    &&& forall|other: u64| #[trigger] self.spec_after().spec_has_cursor(other)
                        <==> (self.spec_before().spec_has_cursor(other)
                            || other == self.spec_record().0@)
                    &&& self.spec_after().spec_records() == self.spec_before().spec_records() + 1
                    &&& self.spec_after().spec_max_records()
                        == self.spec_before().spec_max_records()
                },
        {
            persist()?;
            self.commit();
            Ok(())
        }

        /// Count the record and move the cursor forward. A store that writes to a file uses
        /// [`Self::commit_after`], so that the record is written first.
        pub(crate) fn commit(self)
            ensures
                forall|other: u64, seq: JobReportSeq|
                    #[trigger] self.spec_after().spec_consumed(other, seq) <==> (
                        self.spec_before().spec_consumed(other, seq)
                        || (other == self.spec_record().0@
                            && self.spec_record().1.spec_is_consumed(seq))
                    ),
                forall|other: u64| #[trigger] self.spec_after().spec_has_cursor(other)
                    <==> (self.spec_before().spec_has_cursor(other)
                        || other == self.spec_record().0@),
                self.spec_after().spec_records() == self.spec_before().spec_records() + 1,
                self.spec_after().spec_max_records() == self.spec_before().spec_max_records(),
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            let CursorSlot { cursors, job, next } = self;
            cursors.advance(job, next);
            cursors.count_record();
        }
    }
}

impl ReportCursors {
    /// Copy the cursor of every `Job`.
    pub(crate) fn to_map(&self) -> BTreeMap<JobId, JobReportCursor> {
        self.by_job.values().copied().collect()
    }

    /// Copy the cursor of one `Job`.
    pub(crate) fn get(&self, job: JobId) -> Option<JobReportCursor> {
        self.by_job.get(&job.as_u64()).map(|(_, cursor)| *cursor)
    }
}

impl Clone for ReportCursors {
    fn clone(&self) -> Self {
        Self { by_job: self.by_job.clone(), records: self.records, max_records: self.max_records }
    }
}

#[cfg(test)]
#[path = "../tests/unit/report_cursors.rs"]
mod tests;
