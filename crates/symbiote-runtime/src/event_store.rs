//! Port 1 (`EventLogStore`) contract, snapshot, and pure in-memory store.

use core::fmt;
use std::collections::BTreeMap;

use symbiote_atlas::{PatternId, PatternVersion};
use symbiote_context::{Context, ContextId};
use symbiote_event_log::{
    Accepted, DEFAULT_MAX_EVENTS, DEFAULT_MAX_REJECTED, EventId, EventLog, Proposal,
};
use symbiote_kernel::{Fact, JobId};
use symbiote_petri::GuardTag;

use crate::domain::{JobReportSeq, WorkerReportDigest};
use crate::worker::ExpansionProposal;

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

/// Exact expansion provenance of a [`crate::WorkerReport::Succeeded`].
///
/// Preserves whether an expansion came from an inline `WorkflowNet` or a
/// specific [`PatternId`] and optional [`PatternVersion`] without duplicating
/// the resolved `WorkflowNet` already stored in `Fact::JobSucceeded`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields))]
pub enum ExpansionProposalIdentity {
    /// Report proposed no dynamic `Splice` expansion.
    None,
    /// Report proposed an inline `WorkflowNet`.
    Inline,
    /// Report referenced a named catalog pattern and optional pinned version.
    PatternRef {
        /// Catalog [`PatternId`].
        id: PatternId,
        /// Exact [`PatternVersion`], or `None` for latest-version resolution.
        version: Option<PatternVersion>,
    },
}

impl ExpansionProposalIdentity {
    /// Extract exact expansion provenance from an optional [`ExpansionProposal`].
    #[must_use]
    pub fn from_proposal(proposal: Option<&ExpansionProposal>) -> Self {
        match proposal {
            None => Self::None,
            Some(ExpansionProposal::Inline(_)) => Self::Inline,
            Some(ExpansionProposal::PatternRef { id, version }) => {
                Self::PatternRef { id: id.clone(), version: *version }
            }
        }
    }
}

/// Durable worker-report provenance persisted atomically alongside an accepted `Fact`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AcceptedReportMetadata {
    /// Content-addressed digest of the original [`crate::WorkerReport`].
    pub report_digest: Option<WorkerReportDigest>,
    /// Exact expansion provenance for [`crate::WorkerReport::Succeeded`] reports.
    pub expansion_identity: Option<ExpansionProposalIdentity>,
    /// Exact output `GuardTag` for [`crate::WorkerReport::Succeeded`] reports.
    pub succeeded_outcome: Option<GuardTag>,
    /// Consumed per-job `(JobId, next_expected)` cursor when emitted by a sequenced worker.
    pub job_report_cursor: Option<(JobId, JobReportSeq)>,
}

impl AcceptedReportMetadata {
    /// Return `true` when every optional metadata field is `None`.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.report_digest.is_none()
            && self.expansion_identity.is_none()
            && self.succeeded_outcome.is_none()
            && self.job_report_cursor.is_none()
    }
}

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

    /// Durably append one sealed [`Accepted`] [`Fact`] atomically with any
    /// originating [`AcceptedReportMetadata`].
    ///
    /// Defaults to delegating to [`Self::persist_accepted`] for lightweight mocks;
    /// durable stores override this to persist `event` and `metadata` atomically
    /// in a single write with zero crash window.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when persistence fails or the [`EventId`] conflicts.
    fn persist_accepted_with_metadata(
        &mut self,
        event: &Accepted<Fact>,
        _metadata: &AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        self.persist_accepted(event)
    }

    /// Return any [`AcceptedReportMetadata`] durably recorded alongside `event_id`.
    #[must_use]
    fn accepted_report_metadata(&self, _event_id: EventId) -> Option<AcceptedReportMetadata> {
        None
    }

    /// Durably record one permanently rejected [`EventId`] and its refusal reason.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when persistence fails or the [`EventId`] is already accepted.
    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError>;

    /// Durably record one permanently rejected [`EventId`], refusal reason, and
    /// optional consumed per-job `(JobId, next_expected)` report cursor atomically.
    ///
    /// Defaults to delegating to [`Self::persist_rejected`] for lightweight mocks;
    /// durable stores override this to persist the refusal and cursor in one write.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when persistence fails or the [`EventId`] is already accepted.
    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        _cursor: Option<(JobId, JobReportSeq)>,
    ) -> Result<(), StoreError> {
        self.persist_rejected(id, reason)
    }

    /// Durably advance the consumed per-job [`JobReportSeq`] cursor when an
    /// intentionally dropped capped report consumes a sequence number without
    /// writing an accepted or rejected `EventId`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when durable cursor persistence fails.
    fn persist_job_report_cursor(
        &mut self,
        _job: JobId,
        _next_expected: JobReportSeq,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    /// Return all durably persisted per-job `(JobId -> next_expected)` report cursors.
    #[must_use]
    fn job_report_cursors(&self) -> BTreeMap<JobId, JobReportSeq> {
        BTreeMap::new()
    }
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
/// Enforces the exact same causal admission, [`MAX_REJECTED_EVENTS`], and
/// [`MAX_REJECTED_REASON_TOTAL_BYTES`] bounds as durable file storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InMemoryEventLogStore {
    causal_log: EventLog<Fact>,
    rejected: Vec<(EventId, String)>,
    rejected_reason_bytes: usize,
    max_rejected_events: usize,
    max_rejected_reason_bytes: usize,
    accepted_metadata: BTreeMap<EventId, AcceptedReportMetadata>,
    job_report_cursors: BTreeMap<JobId, JobReportSeq>,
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
            causal_log: EventLog::with_limits(DEFAULT_MAX_EVENTS, max_rejected_events),
            rejected: Vec::new(),
            rejected_reason_bytes: 0,
            max_rejected_events,
            max_rejected_reason_bytes,
            accepted_metadata: BTreeMap::new(),
            job_report_cursors: BTreeMap::new(),
        }
    }

    /// Borrow all persisted [`Accepted`] [`Fact`]s in append order.
    #[inline]
    #[must_use]
    pub fn accepted(&self) -> &[Accepted<Fact>] {
        self.causal_log.accepted()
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
        self.causal_log.is_empty() && self.rejected.is_empty()
    }
}

impl EventLogStore for InMemoryEventLogStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        Ok(EventLogSnapshot {
            accepted: self.causal_log.accepted().to_vec(),
            rejected: self.rejected.iter().map(|(id, _)| *id).collect(),
        })
    }

    fn persist_accepted(&mut self, event: &Accepted<Fact>) -> Result<(), StoreError> {
        self.persist_accepted_with_metadata(event, &AcceptedReportMetadata::default())
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &Accepted<Fact>,
        metadata: &AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        let id = event.id();
        if self.causal_log.contains_accepted(id) || self.causal_log.contains_rejected(id) {
            return Err(StoreError::DuplicateEvent(id));
        }
        let expected_depth = event.depth();
        match self.causal_log.admit_with_persist(
            Proposal::new(id, event.payload().clone()),
            |_, _| Ok::<(), core::convert::Infallible>(()),
            |decision| match decision {
                Ok(validated) => {
                    if validated.depth() != expected_depth {
                        return Err(StoreError::Backend(format!(
                            "causal depth mismatch for {id} in in-memory event log store: expected {}, got {expected_depth}",
                            validated.depth(),
                        )));
                    }
                    Ok(())
                }
                Err((_, refusal)) => Err(StoreError::Backend(format!(
                    "invalid causal event {id} in in-memory event log store: {refusal}",
                ))),
            },
        )? {
            Ok(_) => {
                if !metadata.is_empty() {
                    drop(self.accepted_metadata.insert(id, metadata.clone()));
                }
                if let Some((job, next_expected)) = metadata.job_report_cursor {
                    advance_cursor(&mut self.job_report_cursors, job, next_expected);
                }
                Ok(())
            }
            Err(refusal) => Err(StoreError::Backend(format!(
                "invalid causal event {id} in in-memory event log store: {refusal}",
            ))),
        }
    }

    fn accepted_report_metadata(&self, event_id: EventId) -> Option<AcceptedReportMetadata> {
        self.accepted_metadata.get(&event_id).cloned()
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.persist_rejected_with_cursor(id, reason, None)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, JobReportSeq)>,
    ) -> Result<(), StoreError> {
        if self.causal_log.contains_accepted(id) {
            return Err(StoreError::DuplicateEvent(id));
        }
        if self.causal_log.contains_rejected(id) {
            if let Some((job, next_expected)) = cursor {
                advance_cursor(&mut self.job_report_cursors, job, next_expected);
            }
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
        let _ = self.causal_log.record_rejected(id);
        self.rejected.push((id, bounded_reason.to_owned()));
        self.rejected_reason_bytes = next_reason_bytes;
        if let Some((job, next_expected)) = cursor {
            advance_cursor(&mut self.job_report_cursors, job, next_expected);
        }
        Ok(())
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        next_expected: JobReportSeq,
    ) -> Result<(), StoreError> {
        advance_cursor(&mut self.job_report_cursors, job, next_expected);
        Ok(())
    }

    fn job_report_cursors(&self) -> BTreeMap<JobId, JobReportSeq> {
        self.job_report_cursors.clone()
    }
}

pub(crate) fn advance_cursor(
    cursors: &mut BTreeMap<JobId, JobReportSeq>,
    job: JobId,
    next_expected: JobReportSeq,
) {
    let _ = cursors
        .entry(job)
        .and_modify(|cur| *cur = (*cur).max(next_expected))
        .or_insert(next_expected);
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use symbiote_context::ContextId;
    use symbiote_event_log::{Accepted, EventId, Proposal};
    use symbiote_kernel::{CapabilityId, Command, ExecutionState, Fact, JobId, SessionId};
    use symbiote_petri::{
        GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
    };

    use super::{
        AcceptedReportMetadata, EventLogSnapshot, EventLogStore, ExpansionProposalIdentity,
        InMemoryEventLogStore, StoreError,
    };
    use crate::domain::{JobReportSeq, WorkerReportDigest};
    use crate::worker::ExpansionProposal;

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

    mod event_log_store {
        use super::*;

        struct MinimalStore {
            accepted: Vec<EventId>,
            rejected: Vec<(EventId, String)>,
        }

        impl EventLogStore for MinimalStore {
            fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                Ok(EventLogSnapshot::new())
            }

            fn persist_accepted(&mut self, event: &Accepted<Fact>) -> Result<(), StoreError> {
                self.accepted.push(event.id());
                Ok(())
            }

            fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
                self.rejected.push((id, reason.to_owned()));
                Ok(())
            }
        }

        #[test]
        fn default_methods_delegate_cleanly_on_minimal_store() {
            let checked = (|| -> Option<()> {
                let ev = sample_accepted(1)?;
                let rej = EventId::try_new(2, 1).ok()?;
                let j1 = JobId::const_new::<1>();
                let s2 = JobReportSeq::const_new::<2>();
                let mut store = MinimalStore { accepted: Vec::new(), rejected: Vec::new() };
                assert_eq!(
                    store.persist_accepted_with_metadata(&ev, &AcceptedReportMetadata::default()),
                    Ok(())
                );
                assert_eq!(store.accepted_report_metadata(ev.id()), None);
                assert_eq!(
                    store.persist_rejected_with_cursor(rej, "refused", Some((j1, s2))),
                    Ok(())
                );
                assert_eq!(store.persist_job_report_cursor(j1, s2), Ok(()));
                assert!(store.job_report_cursors().is_empty());
                assert_eq!(store.accepted, vec![ev.id()]);
                assert_eq!(store.rejected, vec![(rej, "refused".to_owned())]);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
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

    mod expansion_proposal_identity {
        use symbiote_atlas::{PatternId, PatternVersion, sequence};

        use super::*;

        mod from_proposal {
            use super::*;

            #[test]
            fn preserves_none_inline_and_pattern_ref_provenance() {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                    let pid = PatternId::try_new("pat/a".to_owned()).ok()?;
                    let ver = PatternVersion::const_new::<2>();
                    assert_eq!(
                        ExpansionProposalIdentity::from_proposal(None),
                        ExpansionProposalIdentity::None
                    );
                    assert_eq!(
                        ExpansionProposalIdentity::from_proposal(Some(&ExpansionProposal::Inline(
                            wf
                        ))),
                        ExpansionProposalIdentity::Inline
                    );
                    assert_eq!(
                        ExpansionProposalIdentity::from_proposal(Some(
                            &ExpansionProposal::PatternRef { id: pid.clone(), version: Some(ver) }
                        )),
                        ExpansionProposalIdentity::PatternRef { id: pid, version: Some(ver) }
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }
    }

    mod accepted_report_metadata {
        use super::*;

        mod is_empty {
            use super::*;

            #[test]
            fn returns_true_only_when_every_field_is_none() {
                let empty = AcceptedReportMetadata::default();
                assert!(empty.is_empty());
                assert!(
                    !AcceptedReportMetadata {
                        report_digest: Some(WorkerReportDigest::from_u128(1)),
                        ..AcceptedReportMetadata::default()
                    }
                    .is_empty()
                );
                assert!(
                    !AcceptedReportMetadata {
                        expansion_identity: Some(ExpansionProposalIdentity::None),
                        ..AcceptedReportMetadata::default()
                    }
                    .is_empty()
                );
                assert!(
                    !AcceptedReportMetadata {
                        succeeded_outcome: Some(GuardTag::const_new::<1>()),
                        ..AcceptedReportMetadata::default()
                    }
                    .is_empty()
                );
                assert!(
                    !AcceptedReportMetadata {
                        job_report_cursor: Some((JobId::const_new::<1>(), JobReportSeq::INITIAL)),
                        ..AcceptedReportMetadata::default()
                    }
                    .is_empty()
                );
            }
        }
    }

    mod in_memory_event_log_store {
        use super::*;

        mod event_log_store {
            use symbiote_atlas::{PatternId, PatternVersion};

            use super::*;

            mod persist_accepted {
                use super::*;

                #[test]
                fn persists_valid_causal_events_and_rejects_duplicates_or_missing_causes() {
                    let checked = sample_accepted(1).map(|ev| {
                        let mut store = InMemoryEventLogStore::new();
                        assert_eq!(store.persist_accepted(&ev), Ok(()));
                        assert_eq!(store.accepted_report_metadata(ev.id()), None);
                        assert_eq!(
                            store.persist_accepted(&ev),
                            Err(StoreError::DuplicateEvent(ev.id()))
                        );
                    });
                    assert_eq!(checked, Some(()));
                }
            }

            mod persist_accepted_with_metadata {
                use super::*;

                #[test]
                fn stores_metadata_atomically_on_success_and_rejects_duplicates() {
                    let checked = (|| -> Option<()> {
                        let ev = sample_accepted(1)?;
                        let pid = PatternId::try_new("pat/a".to_owned()).ok()?;
                        let j1 = JobId::const_new::<1>();
                        let s2 = JobReportSeq::const_new::<2>();
                        let meta = AcceptedReportMetadata {
                            report_digest: Some(WorkerReportDigest::from_parts(7, 9)),
                            expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
                                id: pid,
                                version: Some(PatternVersion::const_new::<1>()),
                            }),
                            succeeded_outcome: Some(GuardTag::const_new::<2>()),
                            job_report_cursor: Some((j1, s2)),
                        };
                        let mut store = InMemoryEventLogStore::new();
                        assert_eq!(store.persist_accepted_with_metadata(&ev, &meta), Ok(()));
                        assert_eq!(store.accepted_report_metadata(ev.id()), Some(meta.clone()));
                        assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, s2)]));
                        assert_eq!(
                            store.persist_accepted_with_metadata(&ev, &meta),
                            Err(StoreError::DuplicateEvent(ev.id()))
                        );
                        Some(())
                    })();
                    assert_eq!(checked, Some(()));
                }
            }

            mod accepted_report_metadata {
                use super::*;

                #[test]
                fn returns_none_for_unknown_or_empty_metadata_and_some_when_recorded() {
                    let checked = (|| -> Option<()> {
                        let ev1 = sample_accepted(1)?;
                        let ev2 = sample_accepted(2)?;
                        let mut store = InMemoryEventLogStore::new();
                        assert_eq!(store.accepted_report_metadata(ev1.id()), None);
                        assert_eq!(store.persist_accepted(&ev1), Ok(()));
                        assert_eq!(store.accepted_report_metadata(ev1.id()), None);

                        let mut store2 = InMemoryEventLogStore::new();
                        let meta = AcceptedReportMetadata {
                            report_digest: Some(WorkerReportDigest::from_u128(42)),
                            expansion_identity: Some(ExpansionProposalIdentity::Inline),
                            succeeded_outcome: Some(GuardTag::const_new::<1>()),
                            job_report_cursor: None,
                        };
                        assert_eq!(store2.persist_accepted_with_metadata(&ev2, &meta), Ok(()));
                        assert_eq!(store2.accepted_report_metadata(ev2.id()), Some(meta));
                        Some(())
                    })();
                    assert_eq!(checked, Some(()));
                }
            }

            mod persist_rejected_with_cursor {
                use super::*;

                #[test]
                fn advances_cursor_atomically_on_new_and_duplicate_rejections() {
                    let checked = (|| -> Option<()> {
                        let j1 = JobId::const_new::<1>();
                        let s2 = JobReportSeq::const_new::<2>();
                        let s3 = JobReportSeq::const_new::<3>();
                        let e1 = EventId::try_new(2, 1).ok()?;
                        let mut store = InMemoryEventLogStore::new();

                        assert_eq!(
                            store.persist_rejected_with_cursor(e1, "stale", Some((j1, s2))),
                            Ok(())
                        );
                        assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, s2)]));

                        // Duplicate rejected ID still advances cursor monotonically.
                        assert_eq!(
                            store.persist_rejected_with_cursor(e1, "stale", Some((j1, s3))),
                            Ok(())
                        );
                        assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, s3)]));
                        Some(())
                    })();
                    assert_eq!(checked, Some(()));
                }
            }

            mod persist_job_report_cursor {
                use super::*;

                #[test]
                fn advances_per_job_cursor_monotonically_without_regression() {
                    let j1 = JobId::const_new::<1>();
                    let s2 = JobReportSeq::const_new::<2>();
                    let s5 = JobReportSeq::const_new::<5>();
                    let mut store = InMemoryEventLogStore::new();

                    assert_eq!(store.persist_job_report_cursor(j1, s5), Ok(()));
                    assert_eq!(store.persist_job_report_cursor(j1, s2), Ok(()));
                    assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, s5)]));
                }
            }

            mod job_report_cursors {
                use super::*;

                #[test]
                fn defaults_empty_and_merges_accepted_rejected_and_standalone_cursors() {
                    let checked = (|| -> Option<()> {
                        let j1 = JobId::const_new::<1>();
                        let j2 = JobId::const_new::<2>();
                        let s2 = JobReportSeq::const_new::<2>();
                        let s3 = JobReportSeq::const_new::<3>();
                        let s4 = JobReportSeq::const_new::<4>();
                        let ev = sample_accepted(1)?;
                        let rej = EventId::try_new(2, 1).ok()?;
                        let mut store = InMemoryEventLogStore::new();
                        assert!(store.job_report_cursors().is_empty());

                        let meta = AcceptedReportMetadata {
                            job_report_cursor: Some((j1, s2)),
                            ..AcceptedReportMetadata::default()
                        };
                        assert_eq!(store.persist_accepted_with_metadata(&ev, &meta), Ok(()));
                        assert_eq!(
                            store.persist_rejected_with_cursor(rej, "refused", Some((j1, s3))),
                            Ok(())
                        );
                        assert_eq!(store.persist_job_report_cursor(j2, s4), Ok(()));
                        assert_eq!(
                            store.job_report_cursors(),
                            BTreeMap::from([(j1, s3), (j2, s4)])
                        );
                        Some(())
                    })();
                    assert_eq!(checked, Some(()));
                }
            }
        }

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

        #[test]
        fn persist_accepted_fails_closed_on_missing_cause_even_at_rejected_cap() {
            let checked = (|| -> Option<()> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                let wf = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())?;
                let mut state = ExecutionState::new();
                let start = state
                    .apply(Proposal::new(
                        EventId::try_new(1, 1).ok()?,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    ))
                    .ok()?;
                let created = state
                    .apply(Proposal::new(
                        EventId::try_new(1, 2).ok()?,
                        Command::CreateJob {
                            scope: symbiote_kernel::ROOT_SCOPE_ID,
                            job: symbiote_kernel::JobId::const_new::<1>(),
                            transition: t1,
                            selected_indices: vec![0],
                        },
                    ))
                    .ok()?;
                assert_eq!(start.id(), EventId::try_new(1, 1).ok()?);

                // Exhaust rejection capacity (0 slots), then attempt to persist `created`
                // without first persisting its causal parent `start`.
                let mut store = InMemoryEventLogStore::with_rejected_limits(0, 0);
                assert!(matches!(store.persist_accepted(&created), Err(StoreError::Backend(_))));
                assert_eq!(store.accepted(), []);

                // With open rejection slots, missing cause still fails closed without persisting.
                let mut open_store = InMemoryEventLogStore::new();
                assert!(matches!(
                    open_store.persist_accepted(&created),
                    Err(StoreError::Backend(_))
                ));
                assert_eq!(open_store.accepted(), []);
                assert_eq!(open_store.rejected_reasons(), []);

                // Persisting in valid causal order succeeds cleanly.
                assert_eq!(open_store.persist_accepted(&start), Ok(()));
                assert_eq!(open_store.persist_accepted(&created), Ok(()));
                assert_eq!(open_store.accepted().len(), 2);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

#[cfg(test)]
mod proptests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;
    use symbiote_atlas::{PatternId, PatternVersion, sequence};
    use symbiote_context::ContextId;
    use symbiote_event_log::{Accepted, EventId, Proposal};
    use symbiote_kernel::{CapabilityId, Command, ExecutionState, Fact, JobId, SessionId};
    use symbiote_petri::GuardTag;

    use super::{
        AcceptedReportMetadata, EventLogStore, ExpansionProposalIdentity, InMemoryEventLogStore,
        StoreError,
    };
    use crate::domain::{JobReportSeq, WorkerReportDigest};
    use crate::worker::ExpansionProposal;

    fn sample_accepted(seq: u64) -> Option<Accepted<Fact>> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let id = EventId::try_new(1, seq).ok()?;
        let mut state = ExecutionState::new();
        state
            .apply(Proposal::new(
                id,
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: ContextId::const_new::<1>(),
                    entry_outcome: GuardTag::const_new::<1>(),
                    run_salt: None,
                },
            ))
            .ok()
    }

    mod expansion_proposal_identity {
        use super::*;

        mod from_proposal {
            use super::*;

            proptest! {
                #[test]
                fn classifies_none_inline_and_any_pattern_ref_distinctly(
                    suffix in "[a-z0-9]{1,8}",
                    ver_raw in prop::option::of(1u16..=64),
                ) {
                    if let (Ok(wf), Ok(pid)) = (
                        sequence(vec![CapabilityId::const_new::<1>()]),
                        PatternId::try_new(format!("pat/{suffix}")),
                    ) {
                        let version = ver_raw.and_then(|v| PatternVersion::try_new(v).ok());
                        prop_assert_eq!(
                            ExpansionProposalIdentity::from_proposal(None),
                            ExpansionProposalIdentity::None
                        );
                        prop_assert_eq!(
                            ExpansionProposalIdentity::from_proposal(Some(
                                &ExpansionProposal::Inline(wf)
                            )),
                            ExpansionProposalIdentity::Inline
                        );
                        prop_assert_eq!(
                            ExpansionProposalIdentity::from_proposal(Some(
                                &ExpansionProposal::PatternRef { id: pid.clone(), version }
                            )),
                            ExpansionProposalIdentity::PatternRef { id: pid, version }
                        );
                    }
                }
            }
        }
    }

    mod accepted_report_metadata {
        use super::*;

        mod is_empty {
            use super::*;

            proptest! {
                #[test]
                fn matches_all_fields_none(
                    has_digest in any::<bool>(),
                    has_exp in any::<bool>(),
                    has_outcome in any::<bool>(),
                    has_cursor in any::<bool>(),
                ) {
                    let meta = AcceptedReportMetadata {
                        report_digest: has_digest.then(|| WorkerReportDigest::from_u128(1)),
                        expansion_identity: has_exp.then_some(ExpansionProposalIdentity::None),
                        succeeded_outcome: has_outcome.then_some(GuardTag::const_new::<1>()),
                        job_report_cursor: has_cursor
                            .then_some((JobId::const_new::<1>(), JobReportSeq::INITIAL)),
                    };
                    prop_assert_eq!(
                        meta.is_empty(),
                        !has_digest && !has_exp && !has_outcome && !has_cursor
                    );
                }
            }
        }
    }

    mod in_memory_event_log_store {
        use super::*;

        mod event_log_store {
            use super::*;

            mod persist_accepted {
                use super::*;

                proptest! {
                    #[test]
                    fn persists_accepted_once_and_rejects_duplicate_event_id(seq in 1u64..=1_000) {
                        if let Some(ev) = sample_accepted(seq) {
                            let mut store = InMemoryEventLogStore::new();
                            prop_assert_eq!(store.persist_accepted(&ev), Ok(()));
                            prop_assert_eq!(store.accepted(), core::slice::from_ref(&ev));
                            prop_assert_eq!(
                                store.persist_accepted(&ev),
                                Err(StoreError::DuplicateEvent(ev.id()))
                            );
                        }
                    }
                }
            }

            mod persist_accepted_with_metadata {
                use super::*;

                proptest! {
                    #[test]
                    fn round_trips_any_non_empty_metadata_atomically(
                        seq in 1u64..=1_000,
                        high in any::<u64>(),
                        low in any::<u64>(),
                        outcome_raw in 1u16..=16,
                        cursor_raw in 1u64..=100,
                    ) {
                        if let (Some(ev), Ok(outcome), Ok(cursor_seq)) = (
                            sample_accepted(seq),
                            GuardTag::try_new(outcome_raw),
                            JobReportSeq::try_new(cursor_raw),
                        ) {
                            let j1 = JobId::const_new::<1>();
                            let meta = AcceptedReportMetadata {
                                report_digest: Some(WorkerReportDigest::from_parts(high, low)),
                                expansion_identity: Some(ExpansionProposalIdentity::Inline),
                                succeeded_outcome: Some(outcome),
                                job_report_cursor: Some((j1, cursor_seq)),
                            };
                            let mut store = InMemoryEventLogStore::new();
                            prop_assert_eq!(store.persist_accepted_with_metadata(&ev, &meta), Ok(()));
                            prop_assert_eq!(store.accepted_report_metadata(ev.id()), Some(meta.clone()));
                            prop_assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, cursor_seq)]));
                            prop_assert_eq!(
                                store.persist_accepted_with_metadata(&ev, &meta),
                                Err(StoreError::DuplicateEvent(ev.id()))
                            );
                        }
                    }
                }
            }

            mod accepted_report_metadata {
                use super::*;

                proptest! {
                    #[test]
                    fn returns_only_metadata_for_persisted_events(
                        seq_a in 1u64..=500,
                        seq_b in 501u64..=1_000,
                        raw_digest in any::<u128>(),
                    ) {
                        if let (Some(ev_a), Ok(id_b)) =
                            (sample_accepted(seq_a), EventId::try_new(1, seq_b))
                        {
                            let meta = AcceptedReportMetadata {
                                report_digest: Some(WorkerReportDigest::from_u128(raw_digest)),
                                expansion_identity: Some(ExpansionProposalIdentity::None),
                                succeeded_outcome: Some(GuardTag::const_new::<1>()),
                                job_report_cursor: None,
                            };
                            let mut store = InMemoryEventLogStore::new();
                            prop_assert_eq!(store.accepted_report_metadata(ev_a.id()), None);
                            prop_assert_eq!(
                                store.persist_accepted_with_metadata(&ev_a, &meta),
                                Ok(())
                            );
                            prop_assert_eq!(store.accepted_report_metadata(ev_a.id()), Some(meta));
                            prop_assert_eq!(store.accepted_report_metadata(id_b), None);
                        }
                    }
                }
            }

            mod persist_rejected_with_cursor {
                use super::*;

                proptest! {
                    #[test]
                    fn advances_cursor_to_maximum_across_rejected_events(
                        seqs in prop::collection::vec((1u64..=16, 1u64..=64), 1..=16)
                    ) {
                        let j1 = JobId::const_new::<1>();
                        let mut store = InMemoryEventLogStore::new();
                        let mut max_cursor = None::<JobReportSeq>;
                        for (ev_seq, cursor_raw) in seqs {
                            if let (Ok(id), Ok(cursor_seq)) =
                                (EventId::try_new(2, ev_seq), JobReportSeq::try_new(cursor_raw))
                            {
                                prop_assert_eq!(
                                    store.persist_rejected_with_cursor(
                                        id,
                                        "refused",
                                        Some((j1, cursor_seq)),
                                    ),
                                    Ok(())
                                );
                                max_cursor = Some(match max_cursor {
                                    Some(prev) => prev.max(cursor_seq),
                                    None => cursor_seq,
                                });
                            }
                        }
                        if let Some(expected) = max_cursor {
                            prop_assert_eq!(
                                store.job_report_cursors().get(&j1).copied(),
                                Some(expected)
                            );
                        }
                    }
                }
            }

            mod persist_job_report_cursor {
                use super::*;

                proptest! {
                    #[test]
                    fn monotonic_maximum_per_job(
                        updates in prop::collection::vec((1u64..=4, 1u64..=64), 1..=20)
                    ) {
                        let mut store = InMemoryEventLogStore::new();
                        let mut expected: BTreeMap<JobId, JobReportSeq> = BTreeMap::new();
                        for (job_raw, seq_raw) in updates {
                            if let (Ok(job), Ok(seq)) =
                                (JobId::try_new(job_raw), JobReportSeq::try_new(seq_raw))
                            {
                                prop_assert_eq!(store.persist_job_report_cursor(job, seq), Ok(()));
                                let _ = expected
                                    .entry(job)
                                    .and_modify(|cur| *cur = (*cur).max(seq))
                                    .or_insert(seq);
                            }
                        }
                        prop_assert_eq!(store.job_report_cursors(), expected);
                    }
                }
            }

            mod job_report_cursors {
                use super::*;

                proptest! {
                    #[test]
                    fn returns_exact_persisted_cursor_map(
                        pairs in prop::collection::vec((1u64..=4, 1u64..=64), 0..=16)
                    ) {
                        let mut store = InMemoryEventLogStore::new();
                        let mut expected: BTreeMap<JobId, JobReportSeq> = BTreeMap::new();
                        for (job_raw, seq_raw) in pairs {
                            if let (Ok(job), Ok(seq)) =
                                (JobId::try_new(job_raw), JobReportSeq::try_new(seq_raw))
                            {
                                prop_assert_eq!(store.persist_job_report_cursor(job, seq), Ok(()));
                                let _ = expected
                                    .entry(job)
                                    .and_modify(|cur| *cur = (*cur).max(seq))
                                    .or_insert(seq);
                            }
                        }
                        prop_assert_eq!(store.job_report_cursors(), expected);
                    }
                }
            }
        }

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
