//! Append-only causal `EventLog` and sealed `Accepted` wrapper.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, View, int};

use crate::{CausalDepth, CausalRecord, EventCapacity, EventId, Proposal, Refusal};

/// Default maximum number of accepted events held in one [`EventLog`] (`65_536`),
/// derived directly from [`EventCapacity::MAX`] (`2x` expected worst case
/// [`EventCapacity::EXPECTED_WORST_CASE`] = `32_768`).
pub const DEFAULT_MAX_EVENTS: usize = EventCapacity::MAX.as_usize();

/// Default maximum number of permanently rejected [`EventId`]s held in one
/// [`EventLog`] (`65_536`), derived directly from [`EventCapacity::MAX`].
pub const DEFAULT_MAX_REJECTED: usize = EventCapacity::MAX.as_usize();

/// Sealed fact wrapper minted only by [`EventLog::admit`].
///
/// Wall-clock diagnostic metadata is stripped before construction.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct Accepted<E> {
    id: EventId,
    payload: E,
    depth: CausalDepth,
}

impl<E> Accepted<E> {
    /// Construct a sealed `Accepted` value inside the crate.
    #[inline]
    #[must_use]
    pub(crate) const fn new(id: EventId, payload: E, depth: CausalDepth) -> Self {
        Self { id, payload, depth }
    }

    /// Return the unique [`EventId`] of this accepted fact.
    #[inline]
    #[must_use]
    pub const fn id(&self) -> EventId {
        self.id
    }

    /// Borrow the accepted domain payload.
    #[inline]
    #[must_use]
    pub const fn payload(&self) -> &E {
        &self.payload
    }

    /// Return the view-independent [`CausalDepth`] of this accepted fact.
    #[inline]
    #[must_use]
    pub const fn depth(&self) -> CausalDepth {
        self.depth
    }

    /// Consume this wrapper and return the accepted domain payload.
    #[inline]
    #[must_use]
    pub fn into_payload(self) -> E {
        self.payload
    }
}

/// Snapshot of accepted and rejected [`EventId`]s for durable recovery checks.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct EventLogIdSnapshot {
    accepted: Vec<EventId>,
    rejected: BTreeSet<EventId>,
}

#[cfg(feature = "serde")]
fn deserialize_bounded_event_ids<'de, D>(
    deserializer: D,
    max: usize,
    label: &'static str,
) -> Result<Vec<EventId>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct RejectExcessElement {
        max: usize,
        label: &'static str,
    }

    impl<'de> serde::de::DeserializeSeed<'de> for RejectExcessElement {
        type Value = ();

        fn deserialize<D>(self, _deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            Err(serde::de::Error::custom(format!(
                "{} event count exceeds maximum {} in EventLogIdSnapshot",
                self.label, self.max
            )))
        }
    }

    struct BoundedEventIdSeqVisitor {
        max: usize,
        label: &'static str,
    }

    impl<'de> serde::de::Visitor<'de> for BoundedEventIdSeqVisitor {
        type Value = Vec<EventId>;

        fn expecting(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            write!(formatter, "a sequence of at most {} {} event ids", self.max, self.label)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let initial_cap = seq.size_hint().unwrap_or(0).min(self.max).min(1024);
            let mut ids = Vec::with_capacity(initial_cap);
            loop {
                if ids.len() >= self.max {
                    let _ = seq.next_element_seed(RejectExcessElement {
                        max: self.max,
                        label: self.label,
                    })?;
                    break;
                }
                let Some(id) = seq.next_element::<EventId>()? else {
                    break;
                };
                ids.push(id);
            }
            Ok(ids)
        }
    }

    deserializer.deserialize_seq(BoundedEventIdSeqVisitor { max, label })
}

#[cfg(feature = "serde")]
fn deserialize_bounded_accepted_ids<'de, D>(deserializer: D) -> Result<Vec<EventId>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_bounded_event_ids(deserializer, DEFAULT_MAX_EVENTS, "accepted")
}

#[cfg(feature = "serde")]
fn deserialize_bounded_rejected_ids<'de, D>(deserializer: D) -> Result<Vec<EventId>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_bounded_event_ids(deserializer, DEFAULT_MAX_REJECTED, "rejected")
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEventLogIdSnapshot {
    #[serde(deserialize_with = "deserialize_bounded_accepted_ids")]
    accepted: Vec<EventId>,
    #[serde(deserialize_with = "deserialize_bounded_rejected_ids")]
    rejected: Vec<EventId>,
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for EventLogIdSnapshot {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawEventLogIdSnapshot::deserialize(deserializer)?;
        let mut rejected = BTreeSet::new();
        for id in raw.rejected {
            if !rejected.insert(id) {
                return Err(serde::de::Error::custom(format!(
                    "duplicate rejected event id {id} in EventLogIdSnapshot"
                )));
            }
        }
        let mut seen = BTreeSet::new();
        for &id in &raw.accepted {
            if !seen.insert(id) {
                return Err(serde::de::Error::custom(format!(
                    "duplicate accepted event id {id} in EventLogIdSnapshot"
                )));
            }
            if rejected.contains(&id) {
                return Err(serde::de::Error::custom(format!(
                    "event id {id} appears in both accepted and rejected sets of EventLogIdSnapshot"
                )));
            }
        }
        Ok(Self { accepted: raw.accepted, rejected })
    }
}

impl EventLogIdSnapshot {
    /// Return accepted [`EventId`]s in append order.
    #[inline]
    #[must_use]
    pub fn accepted(&self) -> &[EventId] {
        &self.accepted
    }

    /// Return permanently consumed rejected [`EventId`]s.
    #[inline]
    #[must_use]
    pub const fn rejected(&self) -> &BTreeSet<EventId> {
        &self.rejected
    }
}

verin::verus! {
    /// Compute the next [`CausalDepth`] from direct cause depths.
    ///
    /// Returns `Some(CausalDepth::ZERO)` when `cause_depths` is empty,
    /// `Some(1 + max(cause_depths))` when all causes are below `65535`, and
    /// `None` when any cause already has depth `65535`.
    #[must_use]
    pub(crate) fn compute_next_depth(cause_depths: &[CausalDepth]) -> (out: Option<CausalDepth>)
        ensures
            cause_depths@.len() == 0 ==> (out matches Some(d) && d@ == 0),
            cause_depths@.len() > 0 ==> match out {
                Some(d) =>
                    (forall|i: int|
                        0 <= i < cause_depths@.len() ==> (#[trigger] cause_depths@[i])@ < d@)
                    && (exists|i: int|
                        0 <= i < cause_depths@.len() && d@ == (#[trigger] cause_depths@[i])@ + 1),
                None =>
                    exists|i: int|
                        0 <= i < cause_depths@.len() && (#[trigger] cause_depths@[i])@ == 65_535,
            },
    {
        if cause_depths.is_empty() {
            return Some(CausalDepth::const_new::<0>());
        }

        let mut best = cause_depths[0];
        let mut idx: usize = 1;
        proof {
            assert(cause_depths@[0]@ == best@);
        }

        while idx < cause_depths.len()
            invariant
                1 <= idx <= cause_depths@.len(),
                forall|j: int| 0 <= j < idx ==> (#[trigger] cause_depths@[j])@ <= best@,
                exists|j: int| 0 <= j < idx && (#[trigger] cause_depths@[j])@ == best@,
            decreases cause_depths@.len() - idx,
        {
            let candidate = cause_depths[idx];
            if candidate.as_u32() > best.as_u32() {
                best = candidate;
                proof {
                    assert(cause_depths@[idx as int]@ == best@);
                }
            } else {
                proof {
                    let w = choose|j: int|
                        0 <= j < idx && (#[trigger] cause_depths@[j])@ == best@;
                    assert(0 <= w < idx + 1 && cause_depths@[w]@ == best@);
                }
            }
            idx += 1;
        }

        best.increment()
    }
    /// Check whether one additional rejected [`EventId`] fits below `max_rejected`.
    #[inline]
    #[must_use]
    pub(crate) const fn can_record_rejected(
        rejected_len: usize,
        max_rejected: usize,
    ) -> (out: bool)
        ensures
            out <==> (rejected_len < max_rejected),
    {
        rejected_len < max_rejected
    }

    /// Compute the next [`CausalDepth`] for a proposal admitted while
    /// `accepted.len() < EventCapacity::MAX`, saturating at [`CausalDepth::MAX`]
    /// only if a caller supplies a cause already at `65_535` (proven impossible
    /// inside a bounded [`EventLog`] by `lemma_depth_bounded_by_index`).
    #[inline]
    #[must_use]
    pub(crate) fn compute_next_depth_bounded(cause_depths: &[CausalDepth]) -> (out: CausalDepth)
        ensures
            cause_depths@.len() == 0 ==> out@ == 0,
            (cause_depths@.len() > 0
                && forall|i: int|
                    0 <= i < cause_depths@.len() ==> (#[trigger] cause_depths@[i])@ < 65_535)
                ==> (
                    (forall|i: int|
                        0 <= i < cause_depths@.len() ==> (#[trigger] cause_depths@[i])@ < out@)
                    && (exists|i: int|
                        0 <= i < cause_depths@.len() && out@ == (#[trigger] cause_depths@[i])@ + 1)
                ),
            (exists|i: int|
                0 <= i < cause_depths@.len() && (#[trigger] cause_depths@[i])@ == 65_535)
                ==> out@ == 65_535,
    {
        match compute_next_depth(cause_depths) {
            Some(depth) => depth,
            None => CausalDepth::const_new::<65_535>(),
        }
    }

    /// Specification predicate: `entries` is strictly ascending by producer identifier.
    pub open spec fn spec_clock_sorted(entries: Seq<EventId>) -> bool {
        forall|a: int, b: int|
            0 <= a && a < b && b < entries.len()
                ==> (#[trigger] entries[a]).spec_producer()
                    < (#[trigger] entries[b]).spec_producer()
    }

    /// Specification lookup of the highest-sequence ancestor entry for `producer` in `entries`.
    pub open spec fn spec_clock_lookup(entries: Seq<EventId>, producer: u16) -> Option<EventId>
        decreases entries.len(),
    {
        if entries.len() == 0 {
            None
        } else if entries.last().spec_producer() == producer {
            Some(entries.last())
        } else {
            spec_clock_lookup(entries.drop_last(), producer)
        }
    }

    /// Lemma: in a producer-sorted sequence, `spec_clock_lookup` returns `Some(ev)` iff
    /// `ev` appears in `entries` with `ev.spec_producer() == producer`.
    proof fn lemma_clock_lookup_iff_exists(entries: Seq<EventId>, producer: u16)
        requires
            spec_clock_sorted(entries),
        ensures
            spec_clock_lookup(entries, producer) matches Some(ev) ==> (
                ev.spec_producer() == producer
                && exists|i: int|
                    0 <= i && i < entries.len() && (#[trigger] entries[i]) == ev
            ),
            forall|i: int|
                0 <= i && i < entries.len()
                    && (#[trigger] entries[i]).spec_producer() == producer
                    ==> spec_clock_lookup(entries, producer) == Some(entries[i]),
        decreases entries.len(),
    {
        if entries.len() > 0 {
            let prefix = entries.drop_last();
            let last_idx = entries.len() - 1;
            let last = entries.last();
            assert(entries[last_idx] == last);
            assert(spec_clock_sorted(prefix)) by {
                assert forall|a: int, b: int|
                    0 <= a && a < b && b < prefix.len()
                    implies (#[trigger] prefix[a]).spec_producer()
                        < (#[trigger] prefix[b]).spec_producer() by {
                    assert(prefix[a] == entries[a]);
                    assert(prefix[b] == entries[b]);
                };
            };
            lemma_clock_lookup_iff_exists(prefix, producer);
            if last.spec_producer() == producer {
                assert(0 <= last_idx && last_idx < entries.len() && entries[last_idx] == last);
                assert forall|i: int|
                    0 <= i && i < entries.len()
                        && (#[trigger] entries[i]).spec_producer() == producer
                    implies spec_clock_lookup(entries, producer) == Some(entries[i]) by {
                    if i < last_idx {
                        assert(entries[i].spec_producer() < entries[last_idx].spec_producer());
                    }
                };
            } else {
                if let Some(ev) = spec_clock_lookup(prefix, producer) {
                    let i = choose|i: int|
                        0 <= i && i < prefix.len() && (#[trigger] prefix[i]) == ev;
                    assert(entries[i] == prefix[i]);
                }
                assert forall|i: int|
                    0 <= i && i < entries.len()
                        && (#[trigger] entries[i]).spec_producer() == producer
                    implies spec_clock_lookup(entries, producer) == Some(entries[i]) by {
                    assert(i < last_idx);
                    assert(prefix[i] == entries[i]);
                };
            }
        }
    }

    /// Lemma: any sorted sequence whose entries all have producer `< bound` has `None` for `p >= bound`.
    proof fn lemma_clock_lookup_above_max_none(entries: Seq<EventId>, bound: u16, p: u16)
        requires
            spec_clock_sorted(entries),
            p >= bound,
            forall|i: int|
                0 <= i && i < entries.len() ==> (#[trigger] entries[i]).spec_producer() < bound,
        ensures
            spec_clock_lookup(entries, p) is None,
    {
        lemma_clock_lookup_iff_exists(entries, p);
        if let Some(ev) = spec_clock_lookup(entries, p) {
            let i = choose|i: int| 0 <= i && i < entries.len() && (#[trigger] entries[i]) == ev;
            assert(entries[i].spec_producer() < bound);
        }
    }

    /// Specification of taking the higher-sequence entry between two optional same-producer entries.
    pub open spec fn spec_merge_option_entry(a: Option<EventId>, b: Option<EventId>) -> Option<EventId> {
        match (a, b) {
            (Some(ea), Some(eb)) => if eb.spec_seq() > ea.spec_seq() { Some(eb) } else { Some(ea) },
            (Some(ea), None) => Some(ea),
            (None, Some(eb)) => Some(eb),
            (None, None) => None,
        }
    }

    /// Strictly producer-sorted vector clock mapping each ancestor producer to its
    /// highest-sequence [`EventId`] in an accepted event's causal cone.
    ///
    /// Storing sorted `EventId` entries makes producer-key mismatches unrepresentable
    /// by construction and enables Verus-verified lookup, monotonicity admission, and
    /// causal-clock merging directly on shipped code.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct CausalClock {
        entries: Vec<EventId>,
    }

    #[cfg(verus_keep_ghost)]
    impl View for CausalClock {
        type V = Seq<EventId>;

        closed spec fn view(&self) -> Seq<EventId> {
            self.entries@
        }
    }

    impl CausalClock {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            spec_clock_sorted(self.entries@)
        }

        /// Specification lookup of `producer` in this [`CausalClock`].
        pub open spec fn spec_lookup(self, producer: u16) -> Option<EventId> {
            spec_clock_lookup(self@, producer)
        }

        /// Create an empty [`CausalClock`].
        #[inline]
        #[must_use]
        pub(crate) const fn empty() -> (out: Self)
            ensures
                out@.len() == 0,
                forall|p: u16| #[trigger] out.spec_lookup(p) is None,
        {
            Self { entries: Vec::new() }
        }

        /// Look up the highest-sequence ancestor [`EventId`] for `producer` via binary search.
        #[must_use]
        pub(crate) fn get(&self, producer: u16) -> (out: Option<EventId>)
            ensures
                out == self.spec_lookup(producer),
                out matches Some(ev) ==> ev.spec_producer() == producer,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
                lemma_clock_lookup_iff_exists(self.entries@, producer);
            }
            let mut lo: usize = 0;
            let mut hi: usize = self.entries.len();
            while lo < hi
                invariant
                    lo <= hi && hi <= self.entries@.len(),
                    spec_clock_sorted(self.entries@),
                    forall|i: int|
                        0 <= i && i < lo ==> (#[trigger] self.entries@[i]).spec_producer() < producer,
                    forall|i: int|
                        hi <= i && i < self.entries@.len()
                            ==> (#[trigger] self.entries@[i]).spec_producer() > producer,
                decreases hi - lo,
            {
                let mid = lo + (hi - lo) / 2;
                let entry = self.entries[mid];
                let mid_prod = *entry.producer();
                if mid_prod < producer {
                    proof {
                        assert forall|i: int|
                            0 <= i && i < (mid + 1) as int
                            implies (#[trigger] self.entries@[i]).spec_producer() < producer by {
                            if i < mid as int {
                                assert(self.entries@[i].spec_producer()
                                    < self.entries@[mid as int].spec_producer());
                            }
                        };
                    }
                    lo = mid + 1;
                } else if mid_prod > producer {
                    proof {
                        assert forall|i: int|
                            mid as int <= i && i < self.entries@.len()
                            implies (#[trigger] self.entries@[i]).spec_producer() > producer by {
                            if i > mid as int {
                                assert(self.entries@[mid as int].spec_producer()
                                    < self.entries@[i].spec_producer());
                            }
                        };
                    }
                    hi = mid;
                } else {
                    proof {
                        lemma_clock_lookup_iff_exists(self.entries@, producer);
                        assert(self.entries@[mid as int] == entry);
                        assert(entry.spec_producer() == producer);
                    }
                    return Some(entry);
                }
            }
            proof {
                if let Some(ev) = spec_clock_lookup(self.entries@, producer) {
                    let i = choose|i: int|
                        0 <= i && i < self.entries@.len() && (#[trigger] self.entries@[i]) == ev;
                    if i < lo as int {
                        assert(self.entries@[i].spec_producer() < producer);
                    } else {
                        assert(self.entries@[i].spec_producer() > producer);
                    }
                }
            }
            None
        }
    }

    /// Verify same-producer causal monotonicity for `proposed` against one cause's
    /// [`CausalClock`].
    ///
    /// Returns `Ok(())` when no ancestor from `proposed.producer()` has sequence
    /// `>= proposed.seq()`, or `Err(ancestor)` naming the violating ancestor.
    #[inline]
    pub(crate) fn check_causal_clock_monotonic(
        clock: &CausalClock,
        proposed: EventId,
    ) -> (out: Result<(), EventId>)
        ensures
            out is Ok <==> match clock.spec_lookup(proposed.spec_producer()) {
                Some(anc) => anc.spec_seq() < proposed.spec_seq(),
                None => true,
            },
            out matches Err(anc) ==> (
                clock.spec_lookup(proposed.spec_producer()) == Some(anc)
                && anc.spec_producer() == proposed.spec_producer()
                && anc.spec_seq() >= proposed.spec_seq()
            ),
    {
        match clock.get(*proposed.producer()) {
            Some(ancestor) => {
                if *ancestor.seq() >= *proposed.seq() {
                    Err(ancestor)
                } else {
                    Ok(())
                }
            }
            None => Ok(()),
        }
    }

    /// Merge two producer-sorted [`CausalClock`] values, retaining per producer the
    /// entry with the maximum sequence number.
    pub(crate) fn merge_two_clocks(lhs: &CausalClock, rhs: &CausalClock) -> (out: CausalClock)
        ensures
            forall|p: u16|
                #[trigger] out.spec_lookup(p)
                    == spec_merge_option_entry(lhs.spec_lookup(p), rhs.spec_lookup(p)),
    {
        proof {
            vstd::prelude::use_type_invariant(lhs);
            vstd::prelude::use_type_invariant(rhs);
        }
        let mut merged: Vec<EventId> =
            Vec::with_capacity(lhs.entries.len().saturating_add(rhs.entries.len()));
        let mut i: usize = 0;
        let mut j: usize = 0;
        while i < lhs.entries.len() || j < rhs.entries.len()
            invariant
                i <= lhs.entries@.len(),
                j <= rhs.entries@.len(),
                spec_clock_sorted(lhs.entries@),
                spec_clock_sorted(rhs.entries@),
                spec_clock_sorted(merged@),
                i < lhs.entries@.len() ==> forall|k: int|
                    0 <= k && k < merged@.len()
                        ==> (#[trigger] merged@[k]).spec_producer()
                            < lhs.entries@[i as int].spec_producer(),
                j < rhs.entries@.len() ==> forall|k: int|
                    0 <= k && k < merged@.len()
                        ==> (#[trigger] merged@[k]).spec_producer()
                            < rhs.entries@[j as int].spec_producer(),
                forall|p: u16|
                    #[trigger] spec_clock_lookup(merged@, p) == spec_merge_option_entry(
                        spec_clock_lookup(lhs.entries@.subrange(0, i as int), p),
                        spec_clock_lookup(rhs.entries@.subrange(0, j as int), p),
                    ),
            decreases (lhs.entries@.len() - i) + (rhs.entries@.len() - j),
        {
            let take_lhs = if i < lhs.entries.len() && j < rhs.entries.len() {
                let l_prod = *lhs.entries[i].producer();
                let r_prod = *rhs.entries[j].producer();
                #[expect(
                    clippy::comparison_chain,
                    reason = "Verus verifies integer inequality directly without Ord::cmp"
                )]
                if l_prod < r_prod {
                    1u8
                } else if r_prod < l_prod {
                    2u8
                } else {
                    0u8
                }
            } else if i < lhs.entries.len() {
                1u8
            } else {
                2u8
            };

            let next_entry = if take_lhs == 1 {
                let ev = lhs.entries[i];
                i += 1;
                ev
            } else if take_lhs == 2 {
                let ev = rhs.entries[j];
                j += 1;
                ev
            } else {
                let l_ev = lhs.entries[i];
                let r_ev = rhs.entries[j];
                i += 1;
                j += 1;
                if *r_ev.seq() > *l_ev.seq() { r_ev } else { l_ev }
            };

            proof {
                let prev_merged = merged@;
                let prev_i = if take_lhs == 2 { i as int } else { (i - 1) as int };
                let prev_j = if take_lhs == 1 { j as int } else { (j - 1) as int };
                let next_merged = prev_merged.push(next_entry);
                assert(spec_clock_sorted(next_merged)) by {
                    assert forall|a: int, b: int|
                        0 <= a && a < b && b < next_merged.len()
                        implies (#[trigger] next_merged[a]).spec_producer()
                            < (#[trigger] next_merged[b]).spec_producer() by {
                        if b < prev_merged.len() {
                            assert(next_merged[a] == prev_merged[a]);
                            assert(next_merged[b] == prev_merged[b]);
                        } else {
                            assert(next_merged[a] == prev_merged[a]);
                            assert(next_merged[b] == next_entry);
                        }
                    };
                };
                let lhs_prev = lhs.entries@.subrange(0, prev_i);
                let rhs_prev = rhs.entries@.subrange(0, prev_j);
                let lhs_cur = lhs.entries@.subrange(0, i as int);
                let rhs_cur = rhs.entries@.subrange(0, j as int);
                assert(spec_clock_sorted(lhs_prev)) by {
                    assert forall|a: int, b: int|
                        0 <= a && a < b && b < lhs_prev.len()
                        implies (#[trigger] lhs_prev[a]).spec_producer()
                            < (#[trigger] lhs_prev[b]).spec_producer() by {
                        assert(lhs_prev[a] == lhs.entries@[a]);
                        assert(lhs_prev[b] == lhs.entries@[b]);
                    };
                };
                assert(spec_clock_sorted(rhs_prev)) by {
                    assert forall|a: int, b: int|
                        0 <= a && a < b && b < rhs_prev.len()
                        implies (#[trigger] rhs_prev[a]).spec_producer()
                            < (#[trigger] rhs_prev[b]).spec_producer() by {
                        assert(rhs_prev[a] == rhs.entries@[a]);
                        assert(rhs_prev[b] == rhs.entries@[b]);
                    };
                };
                if take_lhs != 2 {
                    assert(lhs_cur.drop_last() =~= lhs_prev);
                    assert(lhs_cur.last() == lhs.entries@[prev_i]);
                }
                if take_lhs != 1 {
                    assert(rhs_cur.drop_last() =~= rhs_prev);
                    assert(rhs_cur.last() == rhs.entries@[prev_j]);
                }
                assert(next_merged.drop_last() =~= prev_merged);
                assert(next_merged.last() == next_entry);
                let p_new = next_entry.spec_producer();
                assert forall|k: int|
                    0 <= k && k < lhs_prev.len()
                    implies (#[trigger] lhs_prev[k]).spec_producer() < p_new by {
                    assert(lhs_prev[k] == lhs.entries@[k]);
                    if take_lhs == 2 {
                        if i < lhs.entries@.len() {
                            assert(lhs.entries@[k].spec_producer()
                                < lhs.entries@[i as int].spec_producer());
                        }
                        assert(spec_clock_lookup(lhs_prev, lhs_prev[k].spec_producer())
                            == Some(lhs_prev[k])) by {
                            lemma_clock_lookup_iff_exists(lhs_prev, lhs_prev[k].spec_producer());
                        };
                        assert(spec_clock_lookup(prev_merged, lhs_prev[k].spec_producer()) is Some);
                        lemma_clock_lookup_iff_exists(prev_merged, lhs_prev[k].spec_producer());
                        let w = choose|w: int|
                            0 <= w && w < prev_merged.len()
                                && (#[trigger] prev_merged[w]).spec_producer()
                                    == lhs_prev[k].spec_producer();
                        assert(prev_merged[w].spec_producer() < p_new);
                    } else {
                        assert(lhs.entries@[k].spec_producer()
                            < lhs.entries@[prev_i].spec_producer());
                    }
                };
                assert forall|k: int|
                    0 <= k && k < rhs_prev.len()
                    implies (#[trigger] rhs_prev[k]).spec_producer() < p_new by {
                    assert(rhs_prev[k] == rhs.entries@[k]);
                    if take_lhs == 1 {
                        assert(spec_clock_lookup(rhs_prev, rhs_prev[k].spec_producer())
                            == Some(rhs_prev[k])) by {
                            lemma_clock_lookup_iff_exists(rhs_prev, rhs_prev[k].spec_producer());
                        };
                        assert(spec_clock_lookup(prev_merged, rhs_prev[k].spec_producer()) is Some);
                        lemma_clock_lookup_iff_exists(prev_merged, rhs_prev[k].spec_producer());
                        let w = choose|w: int|
                            0 <= w && w < prev_merged.len()
                                && (#[trigger] prev_merged[w]).spec_producer()
                                    == rhs_prev[k].spec_producer();
                        assert(prev_merged[w].spec_producer() < p_new);
                    } else {
                        assert(rhs.entries@[k].spec_producer()
                            < rhs.entries@[prev_j].spec_producer());
                    }
                };
                assert forall|p: u16|
                    #[trigger] spec_clock_lookup(next_merged, p) == spec_merge_option_entry(
                        spec_clock_lookup(lhs_cur, p),
                        spec_clock_lookup(rhs_cur, p),
                    ) by {
                    if p == p_new {
                        lemma_clock_lookup_above_max_none(lhs_prev, p_new, p_new);
                        lemma_clock_lookup_above_max_none(rhs_prev, p_new, p_new);
                    } else {
                        assert(spec_clock_lookup(next_merged, p) == spec_clock_lookup(prev_merged, p));
                        assert(spec_clock_lookup(lhs_cur, p) == spec_clock_lookup(lhs_prev, p));
                        assert(spec_clock_lookup(rhs_cur, p) == spec_clock_lookup(rhs_prev, p));
                    }
                };
            }
            merged.push(next_entry);
        }
        proof {
            assert(lhs.entries@.subrange(0, lhs.entries@.len() as int) =~= lhs.entries@);
            assert(rhs.entries@.subrange(0, rhs.entries@.len() as int) =~= rhs.entries@);
        }
        CausalClock { entries: merged }
    }

    /// Insert or replace `id` in `clock`, preserving strict producer order.
    pub(crate) fn insert_clock_entry(clock: &CausalClock, id: EventId) -> (out: CausalClock)
        ensures
            out.spec_lookup(id.spec_producer()) == Some(id),
            forall|p: u16|
                p != id.spec_producer() ==> #[trigger] out.spec_lookup(p) == clock.spec_lookup(p),
    {
        proof {
            vstd::prelude::use_type_invariant(clock);
        }
        let target_prod = *id.producer();
        let mut out: Vec<EventId> = Vec::with_capacity(clock.entries.len().saturating_add(1));
        let mut idx: usize = 0;
        let mut inserted = false;
        while idx < clock.entries.len()
            invariant
                idx <= clock.entries@.len(),
                target_prod == id.spec_producer(),
                spec_clock_sorted(clock.entries@),
                spec_clock_sorted(out@),
                idx < clock.entries@.len() ==> forall|k: int|
                    0 <= k && k < out@.len()
                        ==> (#[trigger] out@[k]).spec_producer()
                            < clock.entries@[idx as int].spec_producer(),
                !inserted ==> forall|k: int|
                    0 <= k && k < out@.len()
                        ==> (#[trigger] out@[k]).spec_producer() < target_prod,
                !inserted ==> spec_clock_lookup(out@, target_prod) is None,
                inserted ==> spec_clock_lookup(out@, target_prod) == Some(id),
                inserted && idx < clock.entries@.len()
                    ==> target_prod < clock.entries@[idx as int].spec_producer(),
                forall|p: u16|
                    p != target_prod ==> #[trigger] spec_clock_lookup(out@, p)
                        == spec_clock_lookup(clock.entries@.subrange(0, idx as int), p),
            decreases clock.entries@.len() - idx,
        {
            let entry = clock.entries[idx];
            let entry_prod = *entry.producer();
            if !inserted && entry_prod >= target_prod {
                proof {
                    let prev_out = out@;
                    let next_out = prev_out.push(id);
                    assert(next_out.drop_last() =~= prev_out);
                    assert(next_out.last() == id);
                    assert(spec_clock_sorted(next_out)) by {
                        assert forall|a: int, b: int|
                            0 <= a && a < b && b < next_out.len()
                            implies (#[trigger] next_out[a]).spec_producer()
                                < (#[trigger] next_out[b]).spec_producer() by {
                            if b < prev_out.len() {
                                assert(next_out[a] == prev_out[a]);
                                assert(next_out[b] == prev_out[b]);
                            } else {
                                assert(next_out[a] == prev_out[a]);
                                assert(next_out[b] == id);
                            }
                        };
                    };
                    assert forall|p: u16|
                        p != target_prod
                        implies #[trigger] spec_clock_lookup(next_out, p)
                            == spec_clock_lookup(prev_out, p) by {};
                }
                out.push(id);
                inserted = true;
                if entry_prod == target_prod {
                    proof {
                        let sub_prev = clock.entries@.subrange(0, idx as int);
                        let sub_next = clock.entries@.subrange(0, (idx + 1) as int);
                        assert(sub_next.drop_last() =~= sub_prev);
                        assert(sub_next.last() == entry);
                        assert forall|p: u16|
                            p != target_prod
                            implies #[trigger] spec_clock_lookup(sub_next, p)
                                == spec_clock_lookup(sub_prev, p) by {};
                        if idx + 1 < clock.entries@.len() {
                            assert(clock.entries@[idx as int].spec_producer()
                                < clock.entries@[(idx + 1) as int].spec_producer());
                        }
                    }
                    idx += 1;
                    continue;
                }
            }
            proof {
                let prev_out = out@;
                let next_out = prev_out.push(entry);
                let sub_prev = clock.entries@.subrange(0, idx as int);
                let sub_next = clock.entries@.subrange(0, (idx + 1) as int);
                assert(sub_next.drop_last() =~= sub_prev);
                assert(sub_next.last() == entry);
                assert(next_out.drop_last() =~= prev_out);
                assert(next_out.last() == entry);
                assert(entry_prod != target_prod);
                assert forall|p: u16|
                    p != target_prod
                    implies #[trigger] spec_clock_lookup(next_out, p)
                        == spec_clock_lookup(sub_next, p) by {
                    if p == entry_prod {
                        assert(spec_clock_lookup(next_out, p) == Some(entry));
                        assert(spec_clock_lookup(sub_next, p) == Some(entry));
                    } else {
                        assert(spec_clock_lookup(next_out, p) == spec_clock_lookup(prev_out, p));
                        assert(spec_clock_lookup(sub_next, p) == spec_clock_lookup(sub_prev, p));
                    }
                };
                if inserted && idx + 1 < clock.entries@.len() {
                    assert(clock.entries@[idx as int].spec_producer()
                        < clock.entries@[(idx + 1) as int].spec_producer());
                }
                assert(spec_clock_sorted(next_out)) by {
                    assert forall|a: int, b: int|
                        0 <= a && a < b && b < next_out.len()
                        implies (#[trigger] next_out[a]).spec_producer()
                            < (#[trigger] next_out[b]).spec_producer() by {
                        if b < prev_out.len() {
                            assert(next_out[a] == prev_out[a]);
                            assert(next_out[b] == prev_out[b]);
                        } else {
                            assert(next_out[a] == prev_out[a]);
                            assert(next_out[b] == entry);
                        }
                    };
                };
            }
            out.push(entry);
            idx += 1;
        }
        if !inserted {
            proof {
                let prev_out = out@;
                let next_out = prev_out.push(id);
                assert(next_out.drop_last() =~= prev_out);
                assert(next_out.last() == id);
                assert forall|p: u16|
                    p != target_prod
                    implies #[trigger] spec_clock_lookup(next_out, p)
                        == spec_clock_lookup(prev_out, p) by {};
                assert(spec_clock_sorted(next_out)) by {
                    assert forall|a: int, b: int|
                        0 <= a && a < b && b < next_out.len()
                        implies (#[trigger] next_out[a]).spec_producer()
                            < (#[trigger] next_out[b]).spec_producer() by {
                        if b < prev_out.len() {
                            assert(next_out[a] == prev_out[a]);
                            assert(next_out[b] == prev_out[b]);
                        } else {
                            assert(next_out[a] == prev_out[a]);
                            assert(next_out[b] == id);
                        }
                    };
                };
            }
            out.push(id);
        }
        proof {
            assert(clock.entries@.subrange(0, clock.entries@.len() as int) =~= clock.entries@);
            assert forall|p: u16|
                p != id.spec_producer()
                implies #[trigger] spec_clock_lookup(out@, p) == clock.spec_lookup(p) by {};
        }
        CausalClock { entries: out }
    }

    /// Merge all direct-cause [`CausalClock`]s in `cause_indices` and insert `id`,
    /// proving that every non-`id` producer maps to the exact maximum-sequence ancestor
    /// across the direct causes and `id.producer()` maps to `id`.
    pub(crate) fn merge_causal_clock(
        causal_clocks: &[CausalClock],
        cause_indices: &[usize],
        id: EventId,
    ) -> (out: CausalClock)
        requires
            forall|c: int|
                0 <= c && c < cause_indices@.len()
                    ==> (#[trigger] cause_indices@[c]) < causal_clocks@.len(),
        ensures
            out.spec_lookup(id.spec_producer()) == Some(id),
            forall|p: u16|
                p != id.spec_producer() ==> (
                    ((#[trigger] out.spec_lookup(p)) is Some
                        <==> exists|c: int|
                            0 <= c && c < cause_indices@.len()
                                && causal_clocks@[#[trigger] cause_indices@[c] as int]
                                    .spec_lookup(p) is Some)
                    && (match out.spec_lookup(p) {
                        Some(best) => (
                            best.spec_producer() == p
                            && (forall|c: int|
                                0 <= c && c < cause_indices@.len()
                                    ==> match causal_clocks@[#[trigger] cause_indices@[c] as int]
                                        .spec_lookup(p)
                                    {
                                        Some(ev) => ev.spec_seq() <= best.spec_seq(),
                                        None => true,
                                    })
                            && (exists|c: int|
                                0 <= c && c < cause_indices@.len()
                                    && causal_clocks@[#[trigger] cause_indices@[c] as int]
                                        .spec_lookup(p) == Some(best))
                        ),
                        None => true,
                    })
                ),
    {
        let mut acc = CausalClock::empty();
        let mut idx: usize = 0;
        while idx < cause_indices.len()
            invariant
                idx <= cause_indices@.len(),
                forall|c: int|
                    0 <= c && c < cause_indices@.len()
                        ==> (#[trigger] cause_indices@[c]) < causal_clocks@.len(),
                forall|p: u16|
                    ((#[trigger] acc.spec_lookup(p)) is Some
                        <==> exists|c: int|
                            0 <= c && c < idx
                                && causal_clocks@[#[trigger] cause_indices@[c] as int]
                                    .spec_lookup(p) is Some)
                    && (match acc.spec_lookup(p) {
                        Some(best) => (
                            best.spec_producer() == p
                            && (forall|c: int|
                                0 <= c && c < idx
                                    ==> match causal_clocks@[#[trigger] cause_indices@[c] as int]
                                        .spec_lookup(p)
                                    {
                                        Some(ev) => ev.spec_seq() <= best.spec_seq(),
                                        None => true,
                                    })
                            && (exists|c: int|
                                0 <= c && c < idx
                                    && causal_clocks@[#[trigger] cause_indices@[c] as int]
                                        .spec_lookup(p) == Some(best))
                        ),
                        None => true,
                    }),
            decreases cause_indices@.len() - idx,
        {
            let cause_idx = cause_indices[idx];
            let cause_clock = &causal_clocks[cause_idx];
            let next_acc = merge_two_clocks(&acc, cause_clock);
            proof {
                vstd::prelude::use_type_invariant(cause_clock);
                assert forall|p: u16|
                    ((#[trigger] next_acc.spec_lookup(p)) is Some
                        <==> exists|c: int|
                            0 <= c && c < (idx + 1) as int
                                && causal_clocks@[#[trigger] cause_indices@[c] as int]
                                    .spec_lookup(p) is Some)
                    && (match next_acc.spec_lookup(p) {
                        Some(best) => (
                            best.spec_producer() == p
                            && (forall|c: int|
                                0 <= c && c < (idx + 1) as int
                                    ==> match causal_clocks@[#[trigger] cause_indices@[c] as int]
                                        .spec_lookup(p)
                                    {
                                        Some(ev) => ev.spec_seq() <= best.spec_seq(),
                                        None => true,
                                    })
                            && (exists|c: int|
                                0 <= c && c < (idx + 1) as int
                                    && causal_clocks@[#[trigger] cause_indices@[c] as int]
                                        .spec_lookup(p) == Some(best))
                        ),
                        None => true,
                    }) by {
                    let cur_entry = causal_clocks@[cause_idx as int].spec_lookup(p);
                    lemma_clock_lookup_iff_exists(causal_clocks@[cause_idx as int]@, p);
                    let prev_entry = acc.spec_lookup(p);
                    assert(next_acc.spec_lookup(p) == spec_merge_option_entry(prev_entry, cur_entry));
                    match (prev_entry, cur_entry) {
                        (Some(pa), Some(ca)) => {
                            if ca.spec_seq() > pa.spec_seq() {
                                assert(cause_indices@[idx as int] == cause_idx);
                                assert(0 <= idx as int && (idx as int) < (idx + 1) as int);
                            } else {
                                let w = choose|c: int|
                                    0 <= c && c < idx
                                        && causal_clocks@[#[trigger] cause_indices@[c] as int]
                                            .spec_lookup(p) == Some(pa);
                                assert(0 <= w && w < (idx + 1) as int);
                            }
                        }
                        (Some(pa), None) => {
                            let w = choose|c: int|
                                0 <= c && c < idx
                                    && causal_clocks@[#[trigger] cause_indices@[c] as int]
                                        .spec_lookup(p) == Some(pa);
                            assert(0 <= w && w < (idx + 1) as int);
                        }
                        (None, Some(ca)) => {
                            assert(cause_indices@[idx as int] == cause_idx);
                            assert(0 <= idx as int && (idx as int) < (idx + 1) as int);
                        }
                        (None, None) => {}
                    }
                };
            }
            acc = next_acc;
            idx += 1;
        }
        insert_clock_entry(&acc, id)
    }
}

impl Clone for CausalClock {
    #[inline]
    fn clone(&self) -> Self {
        Self { entries: self.entries.clone() }
    }
}

/// Typed full-capacity refusal returned when inserting a fresh [`EventId`]
/// would exceed a [`RejectedIdSet`]'s configured [`EventCapacity`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RejectedIdSetFull {
    capacity: EventCapacity,
}

impl RejectedIdSetFull {
    /// Return the configured [`EventCapacity`] that rejected insertion.
    #[inline]
    #[must_use]
    pub const fn capacity(self) -> EventCapacity {
        self.capacity
    }
}

impl fmt::Display for RejectedIdSetFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "rejected event identifier set reached capacity {}", self.capacity.as_u32())
    }
}

impl core::error::Error for RejectedIdSetFull {}

/// Reserved slot authorizing atomic commit of one fresh [`EventId`] into a
/// [`RejectedIdSet`] after durable persistence succeeds.
///
/// Dropping the slot without calling [`Self::commit`] leaves the set untouched.
#[derive(Debug)]
pub struct RejectedIdSlot<'a> {
    set: &'a mut RejectedIdSet,
    id: EventId,
}

impl RejectedIdSlot<'_> {
    /// Commit the reserved [`EventId`] into the owning [`RejectedIdSet`].
    #[inline]
    pub fn commit(self) {
        let _ = self.set.ids.insert(self.id);
    }
}

/// Bounded set of permanently consumed rejected [`EventId`]s capped by an
/// [`EventCapacity`].
///
/// Inserting an already-present identifier is idempotent and always succeeds.
/// Inserting a new identifier once `len() == capacity().as_usize()` returns
/// [`RejectedIdSetFull`] without modifying the set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedIdSet {
    ids: BTreeSet<EventId>,
    capacity: EventCapacity,
}

impl RejectedIdSet {
    /// Create an empty [`RejectedIdSet`] bounded by `capacity`.
    #[inline]
    #[must_use]
    pub const fn new(capacity: EventCapacity) -> Self {
        Self { ids: BTreeSet::new(), capacity }
    }

    /// Return the configured [`EventCapacity`] of this set.
    #[inline]
    #[must_use]
    pub const fn capacity(&self) -> EventCapacity {
        self.capacity
    }

    /// Return the number of permanently consumed rejected [`EventId`]s stored.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// Return `true` when zero rejected identifiers are stored.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// Return `true` when `id` is present in this set.
    #[inline]
    #[must_use]
    pub fn contains(&self, id: EventId) -> bool {
        self.ids.contains(&id)
    }

    /// Borrow the underlying ordered [`BTreeSet`] of rejected [`EventId`]s.
    #[inline]
    #[must_use]
    pub const fn as_btree_set(&self) -> &BTreeSet<EventId> {
        &self.ids
    }

    /// Insert `id` into this set, preserving idempotency for existing entries.
    ///
    /// Returns `Ok(true)` when `id` was newly inserted, `Ok(false)` when `id`
    /// was already present, or `Err(RejectedIdSetFull)` when `id` is absent and
    /// `self.len() == self.capacity().as_usize()`.
    ///
    /// # Errors
    ///
    /// Returns [`RejectedIdSetFull`] when inserting a fresh identifier would
    /// exceed [`Self::capacity`].
    pub fn try_insert(&mut self, id: EventId) -> Result<bool, RejectedIdSetFull> {
        if self.ids.contains(&id) {
            return Ok(false);
        }
        if !can_record_rejected(self.ids.len(), self.capacity.as_usize()) {
            return Err(RejectedIdSetFull { capacity: self.capacity });
        }
        let _ = self.ids.insert(id);
        Ok(true)
    }

    /// Reserve capacity to commit one fresh `id` after an external persistence
    /// step succeeds.
    ///
    /// # Errors
    ///
    /// Returns [`RejectedIdSetFull`] when the set is already at [`Self::capacity`].
    pub fn try_reserve_fresh(
        &mut self,
        id: EventId,
    ) -> Result<RejectedIdSlot<'_>, RejectedIdSetFull> {
        if !can_record_rejected(self.ids.len(), self.capacity.as_usize()) {
            return Err(RejectedIdSetFull { capacity: self.capacity });
        }
        Ok(RejectedIdSlot { set: self, id })
    }
}

/// Append-only causal history of [`Accepted`] facts and permanently consumed
/// rejected [`EventId`]s, with zero semantic wall clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventLog<E> {
    accepted: Vec<Accepted<E>>,
    accepted_index: BTreeMap<EventId, usize>,
    causal_clocks: Vec<CausalClock>,
    rejected: RejectedIdSet,
    max_events: EventCapacity,
}

impl<E> Default for EventLog<E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<E> EventLog<E> {
    /// Create an empty `EventLog` with [`EventCapacity::MAX`] accepted and
    /// rejected capacity (`65_536`).
    #[must_use]
    pub const fn new() -> Self {
        Self::with_limits(EventCapacity::MAX, EventCapacity::MAX)
    }

    /// Create an empty `EventLog` with an explicit maximum [`EventCapacity`]
    /// applied symmetrically to both accepted events and rejected identifiers.
    #[must_use]
    pub const fn with_max_events(max_events: EventCapacity) -> Self {
        Self::with_limits(max_events, max_events)
    }

    /// Create an empty `EventLog` with explicit maximum accepted-event and
    /// rejected-identifier [`EventCapacity`] bounds.
    #[must_use]
    pub const fn with_limits(max_events: EventCapacity, max_rejected: EventCapacity) -> Self {
        Self {
            accepted: Vec::new(),
            accepted_index: BTreeMap::new(),
            causal_clocks: Vec::new(),
            rejected: RejectedIdSet::new(max_rejected),
            max_events,
        }
    }

    /// Return the slice of accepted facts in append order.
    #[inline]
    #[must_use]
    pub fn accepted(&self) -> &[Accepted<E>] {
        &self.accepted
    }

    /// Return the set of permanently consumed rejected [`EventId`]s.
    #[inline]
    #[must_use]
    pub const fn rejected(&self) -> &BTreeSet<EventId> {
        self.rejected.as_btree_set()
    }

    /// Return the bounded [`RejectedIdSet`] holding permanently consumed
    /// rejected [`EventId`]s.
    #[inline]
    #[must_use]
    pub const fn rejected_set(&self) -> &RejectedIdSet {
        &self.rejected
    }

    /// Look up an accepted fact by its [`EventId`].
    #[inline]
    #[must_use]
    pub fn get(&self, id: EventId) -> Option<&Accepted<E>> {
        self.accepted_index.get(&id).and_then(|&idx| self.accepted.get(idx))
    }

    /// Return `true` when `id` exists in the accepted history.
    #[inline]
    #[must_use]
    pub fn contains_accepted(&self, id: EventId) -> bool {
        self.accepted_index.contains_key(&id)
    }

    /// Return `true` when `id` was permanently consumed by a refusal.
    #[inline]
    #[must_use]
    pub fn contains_rejected(&self, id: EventId) -> bool {
        self.rejected.contains(id)
    }

    /// Return the number of accepted facts in this log.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.accepted.len()
    }

    /// Return `true` when no facts have been accepted.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.accepted.is_empty()
    }

    /// Return the configured maximum [`EventCapacity`] for accepted events.
    #[inline]
    #[must_use]
    pub const fn max_events(&self) -> EventCapacity {
        self.max_events
    }

    /// Return the configured maximum [`EventCapacity`] for permanently rejected [`EventId`]s.
    #[inline]
    #[must_use]
    pub const fn max_rejected(&self) -> EventCapacity {
        self.rejected.capacity()
    }

    /// Return the view-independent [`CausalDepth`] of an accepted event.
    #[inline]
    #[must_use]
    pub fn causal_depth(&self, id: EventId) -> Option<CausalDepth> {
        self.get(id).map(Accepted::depth)
    }

    /// Return `true` when `ids` is a permutation of all accepted [`EventId`]s
    /// in which every declared cause precedes its effect.
    #[must_use]
    pub fn is_valid_causal_order(&self, ids: &[EventId]) -> bool
    where
        E: CausalRecord,
    {
        if ids.len() != self.accepted.len() {
            return false;
        }
        let mut seen = BTreeSet::new();
        for &id in ids {
            let Some(&idx) = self.accepted_index.get(&id) else {
                return false;
            };
            if seen.contains(&id) {
                return false;
            }
            for &cause in self.accepted[idx].payload().causes() {
                if !seen.contains(&cause) {
                    return false;
                }
            }
            let _ = seen.insert(id);
        }
        true
    }

    /// Validate a [`Proposal`] and append a sealed [`Accepted`] fact.
    ///
    /// Diagnostic metadata on `proposal` is stripped before admission.
    ///
    /// # Errors
    ///
    /// Returns [`Refusal::RepeatedAcceptedId`] or [`Refusal::RepeatedRejectedId`]
    /// if `proposal.id` is not fresh. Any subsequent failure (capacity limit,
    /// missing cause, same-producer monotonicity violation, depth overflow, or
    /// domain rejection) permanently consumes `proposal.id` in the rejected set
    /// and leaves accepted history unchanged.
    pub fn admit<Diag, D>(
        &mut self,
        proposal: Proposal<E, Diag>,
        domain_check: impl FnOnce(&Self, &E) -> Result<(), D>,
    ) -> Result<Accepted<E>, Refusal<D>>
    where
        E: CausalRecord + Clone,
    {
        let Ok(outcome) = self.admit_with_persist(proposal, domain_check, |_| {
            Ok::<(), core::convert::Infallible>(())
        });
        outcome
    }

    /// Validate a [`Proposal`], invoke `persist` with the sealed [`Accepted`]
    /// fact or fresh `(EventId, &Refusal)` before mutating this [`EventLog`],
    /// and finalize the admission or refusal only when `persist` returns
    /// `Ok(())`.
    ///
    /// Non-mutating repeat refusals ([`Refusal::RepeatedAcceptedId`] and
    /// [`Refusal::RepeatedRejectedId`]) return `Ok(Err(refusal))` without
    /// invoking `persist`. Diagnostic metadata on `proposal` is stripped before
    /// minting an [`Accepted`] fact. If `persist` returns `Err(err)`, this
    /// [`EventLog`] remains unchanged.
    ///
    /// # Errors
    ///
    /// Returns `Err(err)` when `persist` fails.
    /// Returns `Ok(Err(refusal))` when causal or domain checks reject the
    /// proposal and `persist` succeeds (or is skipped for a repeat refusal).
    pub fn admit_with_persist<Diag, D, PErr>(
        &mut self,
        proposal: Proposal<E, Diag>,
        domain_check: impl FnOnce(&Self, &E) -> Result<(), D>,
        persist: impl FnOnce(Result<&Accepted<E>, (EventId, &Refusal<D>)>) -> Result<(), PErr>,
    ) -> Result<Result<Accepted<E>, Refusal<D>>, PErr>
    where
        E: CausalRecord + Clone,
    {
        let Proposal { id, payload, diagnostic: _ } = proposal;
        match self.check_causal(id, &payload) {
            Ok((cause_indices, depth)) => {
                if let Err(domain_err) = domain_check(self, &payload) {
                    let Ok(slot) = self.rejected.try_reserve_fresh(id) else {
                        return Ok(Err(Refusal::CapacityExceeded));
                    };
                    let refusal = Refusal::DomainRejected(domain_err);
                    persist(Err((id, &refusal)))?;
                    slot.commit();
                    return Ok(Err(refusal));
                }

                let accepted = Accepted::new(id, payload, depth);
                persist(Ok(&accepted))?;
                self.commit_prepared_accepted(accepted.clone(), &cause_indices);
                Ok(Ok(accepted))
            }
            Err(refusal) => {
                if is_fresh_refusal(&refusal) {
                    let Ok(slot) = self.rejected.try_reserve_fresh(id) else {
                        return Ok(Err(Refusal::CapacityExceeded));
                    };
                    persist(Err((id, &refusal)))?;
                    slot.commit();
                }
                Ok(Err(refusal))
            }
        }
    }

    /// Re-verify causal invariants and mint a sealed [`Accepted`] fact during
    /// durable replay recovery.
    ///
    /// # Errors
    ///
    /// Returns [`Refusal`] if `id` is not fresh, capacity or maximum depth is
    /// exceeded, a declared cause is missing, or same-producer causal
    /// monotonicity is violated.
    pub fn restore_accepted(
        &mut self,
        id: EventId,
        payload: E,
    ) -> Result<Accepted<E>, Refusal<core::convert::Infallible>>
    where
        E: CausalRecord + Clone,
    {
        match self.check_causal(id, &payload) {
            Ok((cause_indices, depth)) => {
                let accepted = Accepted::new(id, payload, depth);
                self.commit_prepared_accepted(accepted.clone(), &cause_indices);
                Ok(accepted)
            }
            Err(refusal) => {
                if is_fresh_refusal(&refusal) && self.rejected.try_insert(id).is_err() {
                    return Err(Refusal::CapacityExceeded);
                }
                Err(refusal)
            }
        }
    }

    /// Permanently mark `id` as rejected during durable store recovery.
    ///
    /// Recording an already rejected [`EventId`] is idempotent.
    ///
    /// # Errors
    ///
    /// Returns [`Refusal::RepeatedAcceptedId`] if `id` already exists in the
    /// accepted history, preserving accepted-rejected disjointness, or
    /// [`Refusal::CapacityExceeded`] when `rejected().len() >= max_rejected().as_usize()`.
    pub fn record_rejected(
        &mut self,
        id: EventId,
    ) -> Result<(), Refusal<core::convert::Infallible>> {
        if self.accepted_index.contains_key(&id) {
            return Err(Refusal::RepeatedAcceptedId(id));
        }
        self.rejected.try_insert(id).map(|_| ()).map_err(|_| Refusal::CapacityExceeded)
    }

    /// Reserve capacity to permanently record a fresh rejected [`EventId`] after
    /// external persistence succeeds.
    ///
    /// Dropping the returned [`RejectedIdSlot`] without calling
    /// [`RejectedIdSlot::commit`] leaves the log unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`Refusal::RepeatedAcceptedId`] when `id` is already accepted,
    /// [`Refusal::RepeatedRejectedId`] when `id` is already rejected, or
    /// [`Refusal::CapacityExceeded`] when the rejected set is already at
    /// [`Self::max_rejected`].
    pub fn try_reserve_rejected(
        &mut self,
        id: EventId,
    ) -> Result<RejectedIdSlot<'_>, Refusal<core::convert::Infallible>> {
        if self.accepted_index.contains_key(&id) {
            return Err(Refusal::RepeatedAcceptedId(id));
        }
        if self.rejected.contains(id) {
            return Err(Refusal::RepeatedRejectedId(id));
        }
        self.rejected.try_reserve_fresh(id).map_err(|_| Refusal::CapacityExceeded)
    }

    /// Return a snapshot of accepted and rejected [`EventId`]s.
    #[must_use]
    pub fn snapshot_ids(&self) -> EventLogIdSnapshot {
        EventLogIdSnapshot {
            accepted: self.accepted.iter().map(Accepted::id).collect(),
            rejected: self.rejected.as_btree_set().clone(),
        }
    }

    fn check_causal<D>(
        &self,
        id: EventId,
        payload: &E,
    ) -> Result<(Vec<usize>, CausalDepth), Refusal<D>>
    where
        E: CausalRecord,
    {
        if self.accepted_index.contains_key(&id) {
            return Err(Refusal::RepeatedAcceptedId(id));
        }
        if self.rejected.contains(id) {
            return Err(Refusal::RepeatedRejectedId(id));
        }
        if self.accepted.len() >= self.max_events.as_usize() {
            return Err(Refusal::CapacityExceeded);
        }

        let causes = payload.causes();
        let mut cause_indices = Vec::with_capacity(causes.len());
        let mut cause_depths = Vec::with_capacity(causes.len());

        for &cause_id in causes {
            let Some(&cause_idx) = self.accepted_index.get(&cause_id) else {
                return Err(Refusal::MissingCause(cause_id));
            };

            if let Err(ancestor) = check_causal_clock_monotonic(&self.causal_clocks[cause_idx], id)
            {
                return Err(Refusal::NonMonotonicProducerCause { proposed: id, cause: ancestor });
            }

            cause_indices.push(cause_idx);
            cause_depths.push(self.accepted[cause_idx].depth());
        }

        let depth = compute_next_depth_bounded(&cause_depths);

        Ok((cause_indices, depth))
    }

    fn commit_prepared_accepted(&mut self, accepted: Accepted<E>, cause_indices: &[usize]) {
        let id = accepted.id();
        let clock = merge_causal_clock(&self.causal_clocks, cause_indices, id);
        let next_idx = self.accepted.len();
        self.accepted.push(accepted);
        self.accepted_index.insert(id, next_idx);
        self.causal_clocks.push(clock);
    }
}

fn is_fresh_refusal<D>(refusal: &Refusal<D>) -> bool {
    !matches!(refusal, Refusal::RepeatedAcceptedId(_) | Refusal::RepeatedRejectedId(_))
}

#[cfg(test)]
#[path = "../tests/unit/log.rs"]
mod tests;

#[cfg(test)]
#[cfg(feature = "serde")]
#[path = "../tests/property/log.rs"]
mod proptests;
