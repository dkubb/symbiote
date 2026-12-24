//! Which revision a scope is at, which is the newest of the session, and what a change cites.
//!
//! Both are a `RevisionId`, and a scope that was not the last one to change is behind the
//! session. They are separate types here, so one cannot stand in for the other.

use std::collections::BTreeSet;

use symbiote_event_log::EventId;
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, SpecAdd, int, seq};

use crate::domain::{INITIAL_REVISION_ID, RevisionId};
use crate::proofs::check_revision_strictly_increasing;

verin::verus! {
    /// A revision together with the splice that made it. Only [`SessionRevision::advance`]
    /// makes one, from the event that its caller names.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct AdmittedRevision {
        revision: RevisionId,
        splice: EventId,
    }

    impl AdmittedRevision {
        /// Specification of the revision.
        pub(crate) closed spec fn spec_id(self) -> RevisionId {
            self.revision
        }

        /// Specification of the splice that made it.
        pub(crate) closed spec fn spec_splice(self) -> EventId {
            self.splice
        }

        /// Return the revision.
        pub(crate) const fn id(self) -> (out: RevisionId)
            ensures
                out == self.spec_id(),
        {
            self.revision
        }

        /// Return the splice that made it.
        pub(crate) const fn splice(self) -> (out: EventId)
            ensures
                out == self.spec_splice(),
        {
            self.splice
        }
    }

    /// The newest revision of a session.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum SessionRevision {
        /// There was no splice yet.
        Start(RevisionId),
        /// The last splice made it.
        Spliced(AdmittedRevision),
    }

    impl SessionRevision {
        /// Specification of the newest revision.
        pub(crate) open spec fn spec_newest(self) -> RevisionId {
            match self {
                Self::Start(revision) => revision,
                Self::Spliced(admitted) => admitted.spec_id(),
            }
        }

        /// Specification of `causes` followed by the last splice, if there was one.
        pub(crate) open spec fn spec_cite(self, causes: Seq<EventId>) -> Seq<EventId> {
            match self {
                Self::Start(_) => causes,
                Self::Spliced(admitted) => causes.push(admitted.spec_splice()),
            }
        }

        /// Return the newest revision.
        pub(crate) const fn newest(self) -> (out: RevisionId)
            ensures
                out == self.spec_newest(),
        {
            match self {
                Self::Start(revision) => revision,
                Self::Spliced(admitted) => admitted.id(),
            }
        }

        /// Admit `proposed`, made by `splice`. `None` unless it is newer than every other.
        pub(crate) const fn advance(
            self,
            proposed: RevisionId,
            splice: EventId,
        ) -> (out: Option<AdmittedRevision>)
            ensures
                out is Some <==> proposed@ > self.spec_newest()@,
                out matches Some(next) ==> next.spec_id() == proposed
                    && next.spec_splice() == splice,
        {
            if check_revision_strictly_increasing(self.newest(), proposed) {
                Some(AdmittedRevision { revision: proposed, splice })
            } else {
                None
            }
        }

        /// Add the last splice to `causes`, if there was one.
        pub(crate) fn cite(self, causes: Vec<EventId>) -> (out: Vec<EventId>)
            ensures
                out@ == self.spec_cite(causes@),
        {
            let mut causes = causes;
            if let Self::Spliced(admitted) = self {
                causes.push(admitted.splice());
            }
            causes
        }
    }

    /// List what a splice into a scope cites, before duplicates are removed: the result it
    /// expands, the last change of the scope, the last splice of the session, and every
    /// event that read the scope since that change.
    pub(crate) fn splice_causes(
        source: EventId,
        changed_by: EventId,
        session: SessionRevision,
        readers: &[EventId],
    ) -> (out: Vec<EventId>)
        ensures
            out@ == session.spec_cite(seq![source, changed_by]) + readers@,
    {
        let mut causes = session.cite(vec![source, changed_by]);
        let mut idx: usize = 0;
        while idx < readers.len()
            invariant
                idx <= readers@.len(),
                causes@ == session.spec_cite(seq![source, changed_by]) + readers@.subrange(0, idx as int),
            decreases readers@.len() - idx,
        {
            causes.push(readers[idx]);
            idx += 1;
        }
        proof { assert(readers@.subrange(0, readers@.len() as int) == readers@); }
        causes
    }
}

/// The revision of one scope, the event that made it, and the events that relied on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopeRevision {
    revision: RevisionId,
    changed_by: EventId,
    readers: BTreeSet<EventId>,
}

impl ScopeRevision {
    /// The first revision of a scope that `event` started.
    pub(crate) const fn start(event: EventId) -> Self {
        Self { revision: INITIAL_REVISION_ID, changed_by: event, readers: BTreeSet::new() }
    }

    /// The revision that a splice made. Nothing relies on it yet.
    pub(crate) const fn spliced(admitted: AdmittedRevision) -> Self {
        Self { revision: admitted.id(), changed_by: admitted.splice(), readers: BTreeSet::new() }
    }

    pub(crate) const fn id(&self) -> RevisionId {
        self.revision
    }

    /// The event that made this revision. Every step of the scope cites it.
    pub(crate) const fn changed_by(&self) -> EventId {
        self.changed_by
    }

    /// Record that `event` relied on this revision, so the next splice must cite it.
    pub(crate) fn add_reader(&mut self, event: EventId) {
        let _ = self.readers.insert(event);
    }

    /// List what a splice into this scope cites, see [`splice_causes`].
    pub(crate) fn splice_causes(&self, source: EventId, session: SessionRevision) -> Vec<EventId> {
        let readers: Vec<EventId> = self.readers.iter().copied().collect();
        splice_causes(source, self.changed_by, session, &readers)
    }
}

#[cfg(test)]
#[path = "../tests/unit/revisions.rs"]
mod tests;
