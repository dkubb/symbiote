//! Append-only causal `EventLog` and sealed `Accepted` wrapper.

use std::collections::{BTreeMap, BTreeSet};

#[cfg(verus_keep_ghost)]
use vstd::prelude::{View, int};

use crate::{CausalDepth, CausalRecord, EventId, Proposal, Refusal};

/// Default maximum number of accepted events held in one [`EventLog`].
pub const DEFAULT_MAX_EVENTS: usize = 65_536;

/// Default maximum number of permanently rejected [`EventId`]s held in one [`EventLog`].
pub const DEFAULT_MAX_REJECTED: usize = DEFAULT_MAX_EVENTS;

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
}

/// Append-only causal history of [`Accepted`] facts and permanently consumed
/// rejected [`EventId`]s, with zero semantic wall clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventLog<E> {
    accepted: Vec<Accepted<E>>,
    accepted_index: BTreeMap<EventId, usize>,
    causal_clocks: Vec<BTreeMap<u16, EventId>>,
    rejected: BTreeSet<EventId>,
    max_events: usize,
    max_rejected: usize,
}

impl<E> Default for EventLog<E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<E> EventLog<E> {
    /// Create an empty `EventLog` with [`DEFAULT_MAX_EVENTS`] accepted and
    /// [`DEFAULT_MAX_REJECTED`] rejected capacity.
    #[must_use]
    pub const fn new() -> Self {
        Self::with_limits(DEFAULT_MAX_EVENTS, DEFAULT_MAX_REJECTED)
    }

    /// Create an empty `EventLog` with an explicit maximum event count applied
    /// symmetrically to both accepted events and rejected identifiers.
    #[must_use]
    pub const fn with_max_events(max_events: usize) -> Self {
        Self::with_limits(max_events, max_events)
    }

    /// Create an empty `EventLog` with explicit maximum accepted-event and
    /// rejected-identifier capacities.
    #[must_use]
    pub const fn with_limits(max_events: usize, max_rejected: usize) -> Self {
        Self {
            accepted: Vec::new(),
            accepted_index: BTreeMap::new(),
            causal_clocks: Vec::new(),
            rejected: BTreeSet::new(),
            max_events,
            max_rejected,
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
        self.rejected.contains(&id)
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

    /// Return the configured maximum number of accepted events.
    #[inline]
    #[must_use]
    pub const fn max_events(&self) -> usize {
        self.max_events
    }

    /// Return the configured maximum number of permanently rejected [`EventId`]s.
    #[inline]
    #[must_use]
    pub const fn max_rejected(&self) -> usize {
        self.max_rejected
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
                    if !can_record_rejected(self.rejected.len(), self.max_rejected) {
                        return Ok(Err(Refusal::CapacityExceeded));
                    }
                    let refusal = Refusal::DomainRejected(domain_err);
                    persist(Err((id, &refusal)))?;
                    self.rejected.insert(id);
                    return Ok(Err(refusal));
                }

                let accepted = Accepted::new(id, payload, depth);
                persist(Ok(&accepted))?;
                self.commit_prepared_accepted(accepted.clone(), &cause_indices);
                Ok(Ok(accepted))
            }
            Err(refusal) => {
                if is_fresh_refusal(&refusal) {
                    if !can_record_rejected(self.rejected.len(), self.max_rejected) {
                        return Ok(Err(Refusal::CapacityExceeded));
                    }
                    persist(Err((id, &refusal)))?;
                    self.rejected.insert(id);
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
                if is_fresh_refusal(&refusal)
                    && !can_record_rejected(self.rejected.len(), self.max_rejected)
                {
                    return Err(Refusal::CapacityExceeded);
                }
                self.record_fresh_refusal(id, &refusal);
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
    /// [`Refusal::CapacityExceeded`] when `rejected().len() >= max_rejected()`.
    pub fn record_rejected(
        &mut self,
        id: EventId,
    ) -> Result<(), Refusal<core::convert::Infallible>> {
        if self.accepted_index.contains_key(&id) {
            return Err(Refusal::RepeatedAcceptedId(id));
        }
        if self.rejected.contains(&id) {
            return Ok(());
        }
        if !can_record_rejected(self.rejected.len(), self.max_rejected) {
            return Err(Refusal::CapacityExceeded);
        }
        self.rejected.insert(id);
        Ok(())
    }

    /// Return a snapshot of accepted and rejected [`EventId`]s.
    #[must_use]
    pub fn snapshot_ids(&self) -> EventLogIdSnapshot {
        EventLogIdSnapshot {
            accepted: self.accepted.iter().map(Accepted::id).collect(),
            rejected: self.rejected.clone(),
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
        if self.rejected.contains(&id) {
            return Err(Refusal::RepeatedRejectedId(id));
        }
        if self.accepted.len() >= self.max_events {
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

        let Some(depth) = compute_next_depth(&cause_depths) else {
            return Err(Refusal::CapacityExceeded);
        };

        Ok((cause_indices, depth))
    }

    fn record_fresh_refusal<D>(&mut self, id: EventId, refusal: &Refusal<D>) {
        if is_fresh_refusal(refusal) {
            self.rejected.insert(id);
        }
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
mod tests {
    use super::{can_record_rejected, compute_next_depth};
    use crate::CausalDepth;

    #[test]
    fn can_record_rejected_checks_strict_capacity_bound() {
        assert!(can_record_rejected(0, 1));
        assert!(!can_record_rejected(0, 0));
        assert!(!can_record_rejected(1, 1));
        assert!(!can_record_rejected(5, 4));
    }

    #[test]
    fn compute_next_depth_handles_empty_ordered_and_max_slices() {
        const D0: CausalDepth = CausalDepth::ZERO;
        const D1: CausalDepth = CausalDepth::const_new::<1>();
        const D2: CausalDepth = CausalDepth::const_new::<2>();
        const D3: CausalDepth = CausalDepth::const_new::<3>();

        assert_eq!(compute_next_depth(&[]), Some(D0));
        assert_eq!(compute_next_depth(&[D0]), Some(D1));
        assert_eq!(compute_next_depth(&[D1, D2]), Some(D3));
        assert_eq!(compute_next_depth(&[D2, D1]), Some(D3));
        assert_eq!(compute_next_depth(&[D1, CausalDepth::MAX]), None);
    }

    #[test]
    fn compute_next_depth_handles_wide_fan_in_without_stack_overflow() {
        let mut wide = vec![CausalDepth::const_new::<2>(); 62_000];
        wide[31_000] = CausalDepth::const_new::<42>();
        assert_eq!(compute_next_depth(&wide), Some(CausalDepth::const_new::<43>()));

        wide[61_999] = CausalDepth::MAX;
        assert_eq!(compute_next_depth(&wide), None);
    }

    #[cfg(feature = "serde")]
    mod event_log_id_snapshot {
        mod deserialize {
            #[expect(
                clippy::module_inception,
                reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
            )]
            mod deserialize {
                use super::super::super::super::{
                    DEFAULT_MAX_EVENTS, DEFAULT_MAX_REJECTED, EventLogIdSnapshot,
                };
                use crate::EventId;

                fn json_array_of_ids(producer: u16, count: usize) -> String {
                    let ids: Vec<EventId> = (1..=u64::try_from(count).unwrap_or(0))
                        .filter_map(|seq| EventId::try_new(producer, seq).ok())
                        .collect();
                    assert_eq!(ids.len(), count);
                    serde_json::to_string(&ids).unwrap_or_default()
                }

                #[test]
                fn deserialize_accepts_exact_caps_and_rejects_duplicates_overlap_or_bad_shape() {
                    let valid_json = r#"{"accepted":[{"producer":1,"seq":1},{"producer":1,"seq":2}],"rejected":[{"producer":2,"seq":1}]}"#;
                    let valid = serde_json::from_str::<EventLogIdSnapshot>(valid_json).ok();
                    assert_eq!(valid.as_ref().map(|s| s.accepted().len()), Some(2));
                    assert_eq!(valid.as_ref().map(|s| s.rejected().len()), Some(1));

                    let exact_accepted = format!(
                        r#"{{"accepted":{},"rejected":[]}}"#,
                        json_array_of_ids(1, DEFAULT_MAX_EVENTS)
                    );
                    let snap_acc = serde_json::from_str::<EventLogIdSnapshot>(&exact_accepted).ok();
                    assert_eq!(
                        snap_acc.as_ref().map(|s| s.accepted().len()),
                        Some(DEFAULT_MAX_EVENTS)
                    );

                    let exact_rejected = format!(
                        r#"{{"accepted":[],"rejected":{}}}"#,
                        json_array_of_ids(2, DEFAULT_MAX_REJECTED)
                    );
                    let snap_rej = serde_json::from_str::<EventLogIdSnapshot>(&exact_rejected).ok();
                    assert_eq!(
                        snap_rej.as_ref().map(|s| s.rejected().len()),
                        Some(DEFAULT_MAX_REJECTED)
                    );

                    let dup_acc = r#"{"accepted":[{"producer":1,"seq":1},{"producer":1,"seq":1}],"rejected":[]}"#;
                    assert!(
                        serde_json::from_str::<EventLogIdSnapshot>(dup_acc)
                            .err()
                            .is_some_and(|e| e.to_string().contains("duplicate accepted"))
                    );

                    let dup_rej = r#"{"accepted":[],"rejected":[{"producer":2,"seq":1},{"producer":2,"seq":1}]}"#;
                    assert!(
                        serde_json::from_str::<EventLogIdSnapshot>(dup_rej)
                            .err()
                            .is_some_and(|e| e.to_string().contains("duplicate rejected"))
                    );

                    let overlap = r#"{"accepted":[{"producer":1,"seq":1}],"rejected":[{"producer":1,"seq":1}]}"#;
                    assert!(
                        serde_json::from_str::<EventLogIdSnapshot>(overlap)
                            .err()
                            .is_some_and(|e| e.to_string().contains("both accepted and rejected"))
                    );

                    let non_seq = r#"{"accepted":"not-a-seq","rejected":[]}"#;
                    assert!(
                        serde_json::from_str::<EventLogIdSnapshot>(non_seq)
                            .err()
                            .is_some_and(|e| e.to_string().contains("a sequence of at most"))
                    );
                }

                #[test]
                fn deserialize_rejects_excess_element_before_parsing_incomplete_value_at_cap_plus_one()
                 {
                    let accepted_prefix = json_array_of_ids(1, DEFAULT_MAX_EVENTS);
                    let accepted_prefix_inner =
                        accepted_prefix.strip_suffix(']').unwrap_or(&accepted_prefix);
                    let accepted_truncated =
                        format!(r#"{{"accepted":{accepted_prefix_inner},[[[[[[[["#);
                    let err = serde_json::from_str::<EventLogIdSnapshot>(&accepted_truncated).err();
                    assert!(
                        err.as_ref()
                            .is_some_and(|e| e.to_string().contains("accepted event count")),
                        "expected immediate accepted capacity error before EOF, got {err:?}"
                    );

                    let rejected_prefix = json_array_of_ids(2, DEFAULT_MAX_REJECTED);
                    let rejected_prefix_inner =
                        rejected_prefix.strip_suffix(']').unwrap_or(&rejected_prefix);
                    let rejected_truncated =
                        format!(r#"{{"accepted":[],"rejected":{rejected_prefix_inner},[[[[[[[["#);
                    let err = serde_json::from_str::<EventLogIdSnapshot>(&rejected_truncated).err();
                    assert!(
                        err.as_ref()
                            .is_some_and(|e| e.to_string().contains("rejected event count")),
                        "expected immediate rejected capacity error before EOF, got {err:?}"
                    );
                }
            }
        }
    }
}

#[cfg(all(test, feature = "serde"))]
mod proptests {
    mod event_log_id_snapshot {
        mod deserialize {
            #[expect(
                clippy::module_inception,
                reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
            )]
            mod deserialize {
                use std::collections::BTreeSet;

                use proptest::prelude::*;

                use super::super::super::super::{
                    DEFAULT_MAX_EVENTS, DEFAULT_MAX_REJECTED, EventLogIdSnapshot,
                };
                use crate::EventId;

                proptest! {
                    #[test]
                    fn round_trips_valid_disjoint_snapshots_and_rejects_duplicates_or_overlap(
                        acc_seqs in prop::collection::btree_set(1u64..=100, 0..=16),
                        rej_seqs in prop::collection::btree_set(101u64..=200, 0..=16),
                    ) {
                        let accepted: Vec<EventId> = acc_seqs
                            .iter()
                            .filter_map(|&s| EventId::try_new(1, s).ok())
                            .collect();
                        let rejected: Vec<EventId> = rej_seqs
                            .iter()
                            .filter_map(|&s| EventId::try_new(1, s).ok())
                            .collect();
                        let json = serde_json::json!({
                            "accepted": accepted,
                            "rejected": rejected,
                        })
                        .to_string();
                        let parsed = serde_json::from_str::<EventLogIdSnapshot>(&json);
                        prop_assert!(parsed.is_ok());
                        if let Ok(snap) = parsed {
                            prop_assert_eq!(snap.accepted(), accepted.as_slice());
                            let expected_rej: BTreeSet<EventId> =
                                rejected.iter().copied().collect();
                            prop_assert_eq!(snap.rejected(), &expected_rej);
                            let reencoded = serde_json::to_string(&snap);
                            prop_assert!(reencoded.is_ok());
                            if let Ok(re_json) = reencoded {
                                prop_assert_eq!(
                                    serde_json::from_str::<EventLogIdSnapshot>(&re_json).ok(),
                                    Some(snap)
                                );
                            }
                        }

                        if let Some(&first_acc) = accepted.first() {
                            let dup_acc_json = serde_json::json!({
                                "accepted": [first_acc, first_acc],
                                "rejected": [],
                            })
                            .to_string();
                            prop_assert!(
                                serde_json::from_str::<EventLogIdSnapshot>(&dup_acc_json).is_err()
                            );

                            let overlap_json = serde_json::json!({
                                "accepted": [first_acc],
                                "rejected": [first_acc],
                            })
                            .to_string();
                            prop_assert!(
                                serde_json::from_str::<EventLogIdSnapshot>(&overlap_json).is_err()
                            );
                        }
                        if let Some(&first_rej) = rejected.first() {
                            let dup_rej_json = serde_json::json!({
                                "accepted": [],
                                "rejected": [first_rej, first_rej],
                            })
                            .to_string();
                            prop_assert!(
                                serde_json::from_str::<EventLogIdSnapshot>(&dup_rej_json).is_err()
                            );
                        }
                    }
                }

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(4))]

                    #[test]
                    fn rejects_cap_plus_one_malformed_token_before_eof(
                        is_rejected in any::<bool>(),
                        tail in prop_oneof![
                            Just("[[[["),
                            Just("{\"broken\":"),
                            Just("\"unterminated"),
                            Just("null"),
                        ],
                    ) {
                        let (max, label) = if is_rejected {
                            (DEFAULT_MAX_REJECTED, "rejected event count")
                        } else {
                            (DEFAULT_MAX_EVENTS, "accepted event count")
                        };
                        let ids: Vec<EventId> = (1..=u64::try_from(max).unwrap_or(0))
                            .filter_map(|seq| EventId::try_new(1, seq).ok())
                            .collect();
                        let arr = serde_json::to_string(&ids).unwrap_or_default();
                        let exact_raw = if is_rejected {
                            format!(r#"{{"accepted":[],"rejected":{arr}}}"#)
                        } else {
                            format!(r#"{{"accepted":{arr},"rejected":[]}}"#)
                        };
                        let exact_parsed = serde_json::from_str::<EventLogIdSnapshot>(&exact_raw);
                        prop_assert!(exact_parsed.is_ok());

                        let bad_type_raw = if is_rejected {
                            r#"{"accepted":[],"rejected":"bad"}"#
                        } else {
                            r#"{"accepted":"bad","rejected":[]}"#
                        };
                        prop_assert!(
                            serde_json::from_str::<EventLogIdSnapshot>(bad_type_raw)
                                .err()
                                .is_some_and(|e| e.to_string().contains("a sequence of at most"))
                        );

                        let prefix = arr.strip_suffix(']').unwrap_or(&arr);
                        let raw = if is_rejected {
                            format!(r#"{{"accepted":[],"rejected":{prefix},{tail}"#)
                        } else {
                            format!(r#"{{"accepted":{prefix},{tail}"#)
                        };
                        let err = serde_json::from_str::<EventLogIdSnapshot>(&raw).err();
                        prop_assert!(
                            err.as_ref().is_some_and(|e| e.to_string().contains(label)),
                            "expected {label} error, got {err:?}"
                        );
                    }
                }
            }
        }
    }
}
