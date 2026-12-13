//! Port 1 (`EventLogStore`) contract, snapshot, and pure in-memory store.

use core::fmt;
use std::collections::BTreeSet;

use symbiote_context::{Context, ContextId};
use symbiote_event_log::{Accepted, DEFAULT_MAX_REJECTED, EventId};
use symbiote_kernel::Fact;

/// Maximum number of permanently rejected [`EventId`] entries permitted in one event log store.
pub const MAX_REJECTED_EVENTS: usize = DEFAULT_MAX_REJECTED;

/// Maximum permitted raw UTF-8 byte length of one persisted rejected refusal reason.
pub const MAX_REJECTED_REASON_BYTES: usize = 1024 * 1024;

/// Maximum cumulative byte length of all rejected refusal reasons permitted in one event log store.
pub const MAX_REJECTED_REASON_TOTAL_BYTES: usize = 16 * 1024 * 1024;

const MAX_REJECTED_REASON_JSON_BYTES: usize = (4 * 1024 * 1024) - 256;

const fn json_escaped_char_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\u{08}' | '\u{0c}' | '\n' | '\r' | '\t' => 2,
        '\u{00}'..='\u{1f}' => 6,
        _ => ch.len_utf8(),
    }
}

pub(crate) fn bound_rejected_reason(reason: &str) -> &str {
    let raw_capped = if reason.len() <= MAX_REJECTED_REASON_BYTES {
        reason
    } else {
        &reason[..reason.floor_char_boundary(MAX_REJECTED_REASON_BYTES)]
    };
    if raw_capped.len().saturating_mul(6) <= MAX_REJECTED_REASON_JSON_BYTES {
        return raw_capped;
    }
    let mut json_bytes = 0_usize;
    let mut end = 0_usize;
    for (idx, ch) in raw_capped.char_indices() {
        let escaped = json_escaped_char_len(ch);
        if json_bytes + escaped > MAX_REJECTED_REASON_JSON_BYTES {
            return &raw_capped[..end];
        }
        json_bytes += escaped;
        end = idx + ch.len_utf8();
    }
    raw_capped
}

pub(crate) fn check_rejected_bounds(
    current_count: usize,
    current_bytes: usize,
    reason_len: usize,
    max_events: usize,
    max_bytes: usize,
) -> Result<usize, StoreError> {
    if current_count >= max_events {
        return Err(StoreError::Backend(format!(
            "rejected event count exceeds maximum {max_events}"
        )));
    }
    let next_bytes = current_bytes.saturating_add(reason_len);
    if next_bytes > max_bytes {
        return Err(StoreError::Backend(format!(
            "rejected reason byte total exceeds maximum {max_bytes}"
        )));
    }
    Ok(next_bytes)
}

/// Durable snapshot of accepted [`Fact`]s and permanently rejected [`EventId`]s.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventLogSnapshot {
    /// Accepted domain [`Fact`]s in durable append order.
    pub accepted: Vec<Accepted<Fact>>,
    /// Permanently consumed rejected [`EventId`]s.
    pub rejected: Vec<EventId>,
}

impl EventLogSnapshot {
    /// Create an empty [`EventLogSnapshot`].
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { accepted: Vec::new(), rejected: Vec::new() }
    }

    /// Return `true` when both `accepted` and `rejected` lists are empty.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.accepted.is_empty() && self.rejected.is_empty()
    }
}

/// Typed persistence error returned by an [`EventLogStore`] implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// Attempted to persist an [`EventId`] that conflicts with an already persisted event.
    DuplicateEvent(EventId),
    /// Serialized record permanently exceeds the durable store's byte budget.
    RecordTooLarge {
        /// Actual serialized record byte length.
        actual: usize,
        /// Maximum permitted record byte length.
        limit: usize,
    },
    /// Record permanently violates durable encoding, nesting-depth, or round-trip contracts.
    InvalidRecord(String),
    /// Underlying persistence adapter failed with a descriptive diagnostic message.
    Backend(String),
}

impl StoreError {
    /// Return `true` when this error is a permanent record-level rejection that
    /// cannot succeed by retrying the identical payload.
    #[inline]
    #[must_use]
    pub const fn is_permanent_record_error(&self) -> bool {
        matches!(self, Self::RecordTooLarge { .. } | Self::InvalidRecord(_))
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateEvent(id) => write!(f, "event id {id} is already persisted"),
            Self::RecordTooLarge { actual, limit } => {
                write!(f, "serialized record of {actual} bytes exceeds maximum {limit} bytes")
            }
            Self::InvalidRecord(message) => {
                write!(f, "record permanently failed store encoding validation: {message}")
            }
            Self::Backend(message) => write!(f, "event log store backend error: {message}"),
        }
    }
}

impl core::error::Error for StoreError {}

/// Injectable persistence boundary for accepted [`Fact`]s and rejected [`EventId`]s.
pub trait EventLogStore {
    /// Load the full durable [`EventLogSnapshot`] for replay recovery.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the backing store cannot be read.
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError>;

    /// Durably append one sealed [`Accepted`] [`Fact`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when persistence fails or the [`EventId`] conflicts.
    fn persist_accepted(&mut self, event: &Accepted<Fact>) -> Result<(), StoreError>;

    /// Durably record one permanently rejected [`EventId`] and its refusal reason.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when persistence fails or the [`EventId`] is already accepted.
    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError>;
}

/// Injectable durable sink invoked whenever a new [`Context`] is interned,
/// strictly before any referencing [`Fact`] is persisted to [`EventLogStore`].
pub trait ContextStoreSink<Item> {
    /// Durably persist one newly interned `(id, context)` entry.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when durable context persistence fails.
    fn persist_context(&mut self, id: ContextId, context: &Context<Item>)
    -> Result<(), StoreError>;

    /// Verify that an already-interned `(id, context)` binding is durably
    /// recorded in this sink before any referencing [`Fact`] is persisted.
    ///
    /// Pure in-memory sinks such as [`NoopContextSink`] accept all bindings by
    /// default; durable sinks such as [`crate::FileContextLog`] fail closed if
    /// an in-memory entry was pre-interned without durable persistence.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `(id, context)` is missing from or conflicts
    /// with durable storage.
    fn ensure_persisted(
        &mut self,
        _id: ContextId,
        _context: &Context<Item>,
    ) -> Result<(), StoreError> {
        Ok(())
    }
}

/// Pure no-op [`ContextStoreSink`] used by default for in-memory [`crate::Coordinator`] sessions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NoopContextSink;

impl<Item> ContextStoreSink<Item> for NoopContextSink {
    fn persist_context(
        &mut self,
        _id: ContextId,
        _context: &Context<Item>,
    ) -> Result<(), StoreError> {
        Ok(())
    }
}

/// Pure, deterministic in-memory [`EventLogStore`] for tests and simulation.
///
/// Enforces the exact same [`MAX_REJECTED_EVENTS`] and
/// [`MAX_REJECTED_REASON_TOTAL_BYTES`] rejection bounds as durable file storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InMemoryEventLogStore {
    accepted: Vec<Accepted<Fact>>,
    accepted_ids: BTreeSet<EventId>,
    rejected: Vec<(EventId, String)>,
    rejected_ids: BTreeSet<EventId>,
    rejected_reason_bytes: usize,
    max_rejected_events: usize,
    max_rejected_reason_bytes: usize,
}

impl Default for InMemoryEventLogStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryEventLogStore {
    /// Create an empty [`InMemoryEventLogStore`] using default [`MAX_REJECTED_EVENTS`]
    /// and [`MAX_REJECTED_REASON_TOTAL_BYTES`] rejection bounds.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self::with_rejected_limits(MAX_REJECTED_EVENTS, MAX_REJECTED_REASON_TOTAL_BYTES)
    }

    /// Create an empty [`InMemoryEventLogStore`] with explicit rejected-event count
    /// and cumulative reason-byte limits.
    #[inline]
    #[must_use]
    pub const fn with_rejected_limits(
        max_rejected_events: usize,
        max_rejected_reason_bytes: usize,
    ) -> Self {
        Self {
            accepted: Vec::new(),
            accepted_ids: BTreeSet::new(),
            rejected: Vec::new(),
            rejected_ids: BTreeSet::new(),
            rejected_reason_bytes: 0,
            max_rejected_events,
            max_rejected_reason_bytes,
        }
    }

    /// Borrow all persisted [`Accepted`] [`Fact`]s in append order.
    #[inline]
    #[must_use]
    pub fn accepted(&self) -> &[Accepted<Fact>] {
        &self.accepted
    }

    /// Borrow all persisted `(EventId, reason)` refusal pairs in append order.
    #[inline]
    #[must_use]
    pub fn rejected_reasons(&self) -> &[(EventId, String)] {
        &self.rejected
    }

    /// Return `true` when zero accepted or rejected events have been persisted.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.accepted.is_empty() && self.rejected.is_empty()
    }
}

impl EventLogStore for InMemoryEventLogStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        Ok(EventLogSnapshot {
            accepted: self.accepted.clone(),
            rejected: self.rejected.iter().map(|(id, _)| *id).collect(),
        })
    }

    fn persist_accepted(&mut self, event: &Accepted<Fact>) -> Result<(), StoreError> {
        let id = event.id();
        if self.accepted_ids.contains(&id) || self.rejected_ids.contains(&id) {
            return Err(StoreError::DuplicateEvent(id));
        }
        let _ = self.accepted_ids.insert(id);
        self.accepted.push(event.clone());
        Ok(())
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        if self.accepted_ids.contains(&id) {
            return Err(StoreError::DuplicateEvent(id));
        }
        if self.rejected_ids.contains(&id) {
            return Ok(());
        }
        let bounded_reason = bound_rejected_reason(reason);
        let next_reason_bytes = check_rejected_bounds(
            self.rejected.len(),
            self.rejected_reason_bytes,
            bounded_reason.len(),
            self.max_rejected_events,
            self.max_rejected_reason_bytes,
        )?;
        let _ = self.rejected_ids.insert(id);
        self.rejected.push((id, bounded_reason.to_owned()));
        self.rejected_reason_bytes = next_reason_bytes;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use symbiote_context::ContextId;
    use symbiote_event_log::{Accepted, EventId, Proposal};
    use symbiote_kernel::{CapabilityId, Command, ExecutionState, Fact, SessionId};
    use symbiote_petri::{
        GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
    };

    use super::{EventLogSnapshot, EventLogStore, InMemoryEventLogStore, StoreError};

    fn sample_accepted(seq: u64) -> Option<Accepted<Fact>> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let t1 = TransitionId::const_new::<1>();
        Transition::try_atomic(
            t1,
            vec![InputPort::dependency(p1, None)],
            vec![p2],
            CapabilityId::const_new::<1>(),
        )
        .ok()
        .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
        .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
        .zip(EventId::try_new(1, seq).ok())
        .and_then(|(workflow, id)| {
            let mut state = ExecutionState::new();
            state
                .apply(Proposal::new(
                    id,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow,
                        initial_context_id: ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                ))
                .ok()
        })
    }

    mod event_log_snapshot {
        use super::*;

        #[test]
        fn starts_empty_and_reports_non_empty_after_insert() {
            let mut snap = EventLogSnapshot::new();
            assert!(snap.is_empty());
            assert_eq!(snap, EventLogSnapshot::default());
            let checked = EventId::try_new(1, 1).ok().zip(sample_accepted(2)).map(|(eid, ev)| {
                snap.rejected.push(eid);
                assert!(!snap.is_empty());
                let with_acc = EventLogSnapshot { accepted: vec![ev], rejected: Vec::new() };
                assert!(!with_acc.is_empty());
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod store_error {
        use super::*;

        #[test]
        fn displays_all_variants() {
            let checked = EventId::try_new(1, 7).ok().map(|id| {
                let dup = StoreError::DuplicateEvent(id);
                assert!(dup.to_string().contains("1:7"));
                let too_large = StoreError::RecordTooLarge { actual: 5_000_000, limit: 4_194_304 };
                assert!(too_large.is_permanent_record_error());
                assert!(too_large.to_string().contains("5000000"));
                let invalid = StoreError::InvalidRecord("nesting depth exceeded".to_owned());
                assert!(invalid.is_permanent_record_error());
                assert!(invalid.to_string().contains("nesting depth exceeded"));
                assert!(!StoreError::Backend("io".to_owned()).is_permanent_record_error());
                assert!(too_large.to_string().contains("4194304"));
                let backend = StoreError::Backend("disk full".to_owned());
                assert!(backend.to_string().contains("disk full"));
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod in_memory_event_log_store {
        use super::*;

        #[test]
        fn persists_accepted_and_rejected_and_detects_conflicts() {
            let mut store = InMemoryEventLogStore::new();
            assert!(store.is_empty());
            assert_eq!(store, InMemoryEventLogStore::default());
            assert_eq!(store.accepted(), &[]);
            assert_eq!(store.rejected_reasons(), &[]);
            assert_eq!(store.load_snapshot(), Ok(EventLogSnapshot::new()));

            let checked = sample_accepted(1)
                .zip(EventId::try_new(2, 1).ok())
                .zip(sample_accepted(2))
                .map(|((ev1, rej_id), ev2)| {
                    assert_eq!(store.persist_accepted(&ev1), Ok(()));
                    assert!(!store.is_empty());
                    assert_eq!(store.accepted(), core::slice::from_ref(&ev1));
                    assert_eq!(
                        store.persist_accepted(&ev1),
                        Err(StoreError::DuplicateEvent(ev1.id()))
                    );
                    assert_eq!(
                        store.persist_rejected(ev1.id(), "conflict"),
                        Err(StoreError::DuplicateEvent(ev1.id()))
                    );

                    assert_eq!(store.persist_rejected(rej_id, "stale report"), Ok(()));
                    assert_eq!(store.persist_rejected(rej_id, "duplicate ignore"), Ok(()));
                    assert_eq!(store.rejected_reasons(), &[(rej_id, "stale report".to_owned())]);

                    let mut conflict_store = InMemoryEventLogStore::new();
                    assert_eq!(conflict_store.persist_rejected(ev2.id(), "rejected first"), Ok(()));
                    assert!(!conflict_store.is_empty());
                    assert_eq!(
                        conflict_store.persist_accepted(&ev2),
                        Err(StoreError::DuplicateEvent(ev2.id()))
                    );

                    let snap = store.load_snapshot();
                    assert_eq!(
                        snap,
                        Ok(EventLogSnapshot { accepted: vec![ev1], rejected: vec![rej_id] })
                    );
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn enforces_rejected_event_count_and_reason_byte_caps() {
            let mut count_capped = InMemoryEventLogStore::with_rejected_limits(2, 1024);
            let checked = EventId::try_new(3, 1)
                .ok()
                .zip(EventId::try_new(3, 2).ok())
                .zip(EventId::try_new(3, 3).ok())
                .map(|((e1, e2), e3)| {
                    assert_eq!(count_capped.persist_rejected(e1, "one"), Ok(()));
                    assert_eq!(count_capped.persist_rejected(e2, "two"), Ok(()));
                    // Duplicate rejected ID stays idempotent even at the count limit.
                    assert_eq!(count_capped.persist_rejected(e1, "ignored"), Ok(()));
                    assert_eq!(
                        count_capped.persist_rejected(e3, "three"),
                        Err(StoreError::Backend(
                            "rejected event count exceeds maximum 2".to_owned()
                        ))
                    );
                    assert_eq!(count_capped.rejected_reasons().len(), 2);

                    let mut byte_capped = InMemoryEventLogStore::with_rejected_limits(10, 6);
                    assert_eq!(byte_capped.persist_rejected(e1, "abcd"), Ok(()));
                    assert_eq!(byte_capped.persist_rejected(e1, "ignored-big"), Ok(()));
                    assert_eq!(
                        byte_capped.persist_rejected(e2, "efg"),
                        Err(StoreError::Backend(
                            "rejected reason byte total exceeds maximum 6".to_owned()
                        ))
                    );
                    assert_eq!(byte_capped.persist_rejected(e2, "ef"), Ok(()));
                    assert_eq!(byte_capped.rejected_reasons().len(), 2);
                });
            assert_eq!(checked, Some(()));
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_event_log::EventId;

    use super::{EventLogStore, InMemoryEventLogStore};

    mod in_memory_event_log_store {
        use super::*;

        proptest! {
            #[test]
            fn persists_distinct_rejected_ids_idempotently_in_first_seen_order(
                seqs in prop::collection::vec(1u64..=32, 0..=24)
            ) {
                let mut store = InMemoryEventLogStore::new();
                let mut expected = Vec::new();
                for seq in seqs {
                    if let Ok(id) = EventId::try_new(1, seq) {
                        prop_assert_eq!(store.persist_rejected(id, "refused"), Ok(()));
                        if !expected.contains(&id) {
                            expected.push(id);
                        }
                    }
                }
                let snap = store.load_snapshot();
                prop_assert!(snap.is_ok());
                if let Ok(snapshot) = snap {
                    prop_assert_eq!(snapshot.rejected, expected);
                    prop_assert!(snapshot.accepted.is_empty());
                }
            }

            #[test]
            fn never_exceeds_configured_rejected_count_or_reason_byte_limits(
                max_events in 0usize..=8,
                max_bytes in 0usize..=32,
                ops in prop::collection::vec((1u64..=20, 0usize..=10), 0..=30),
            ) {
                let mut store = InMemoryEventLogStore::with_rejected_limits(max_events, max_bytes);
                for (seq, reason_len) in ops {
                    if let Ok(id) = EventId::try_new(4, seq) {
                        let reason = "x".repeat(reason_len);
                        drop(store.persist_rejected(id, &reason));
                        let total_bytes: usize =
                            store.rejected_reasons().iter().map(|(_, r)| r.len()).sum();
                        prop_assert!(store.rejected_reasons().len() <= max_events);
                        prop_assert!(total_bytes <= max_bytes);
                    }
                }
            }
        }
    }
}
