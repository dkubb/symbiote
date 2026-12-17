//! Append-only causal `EventLog` and sealed `Accepted` wrapper.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};

#[cfg(verus_keep_ghost)]
use vstd::prelude::{View, int};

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
    causal_clocks: Vec<BTreeMap<u16, EventId>>,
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

            if let Some(&ancestor) = self.causal_clocks[cause_idx].get(id.producer())
                && *ancestor.seq() >= *id.seq()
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

fn merge_causal_clock(
    causal_clocks: &[BTreeMap<u16, EventId>],
    cause_indices: &[usize],
    id: EventId,
) -> BTreeMap<u16, EventId> {
    let mut clock: BTreeMap<u16, EventId> = BTreeMap::new();
    for &cause_idx in cause_indices {
        for (&producer, &ancestor) in &causal_clocks[cause_idx] {
            match clock.get_mut(&producer) {
                Some(existing) => {
                    if *ancestor.seq() > *existing.seq() {
                        *existing = ancestor;
                    }
                }
                None => {
                    clock.insert(producer, ancestor);
                }
            }
        }
    }
    clock.insert(*id.producer(), id);
    clock
}

#[cfg(test)]
#[path = "../tests/unit/log.rs"]
mod tests;

#[cfg(test)]
#[cfg(feature = "serde")]
#[path = "../tests/property/log.rs"]
mod proptests;
