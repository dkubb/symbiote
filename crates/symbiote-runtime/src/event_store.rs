//! Port 1 (`EventLogStore`) contract, snapshot, and pure in-memory store.

use core::fmt;
use std::collections::BTreeMap;

use symbiote_atlas::{PatternId, PatternVersion};
use symbiote_context::{Context, ContextId};
use symbiote_event_log::{Accepted, EventCapacity, EventId, EventLog, Proposal};
use symbiote_kernel::{Fact, FailureKind, JobId};
use symbiote_petri::GuardTag;

use crate::coordinator::{WORKER_PRODUCER, fact_worker_report_job};
use crate::domain::{JobReportCursor, UnsupportedFormatVersion, WorkerReportDigest};
use crate::worker::ExpansionProposal;

/// Maximum number of permanently rejected [`EventId`] entries permitted in one
/// event log store (`65_536`), derived directly from [`EventCapacity::MAX`].
pub const MAX_REJECTED_EVENTS: usize = EventCapacity::MAX.as_usize();

/// Maximum number of standalone capped-drop `ReportCursor` records permitted in
/// one event log store (`65_536`), derived directly from [`EventCapacity::MAX`].
pub const MAX_REPORT_CURSOR_RECORDS: usize = EventCapacity::MAX.as_usize();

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
    max_events: EventCapacity,
    max_bytes: usize,
) -> Result<usize, StoreError> {
    if current_count >= max_events.as_usize() {
        return Err(StoreError::Backend(format!(
            "rejected event count exceeds maximum {}",
            max_events.as_u32()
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
    /// Persisted on-disk artifact declared an unsupported future [`crate::FormatVersion`].
    UnsupportedFormatVersion(UnsupportedFormatVersion),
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
            Self::UnsupportedFormatVersion(err) => write!(f, "{err}"),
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
    /// Historically resolved `(PatternId, PatternVersion)` when a `PatternRef` expansion resolved.
    pub resolved_pattern: Option<(PatternId, PatternVersion)>,
    /// Exact output `GuardTag` for [`crate::WorkerReport::Succeeded`] reports.
    pub succeeded_outcome: Option<GuardTag>,
    /// Consumed per-job `(JobId, next_cursor)` cursor when emitted by a sequenced worker.
    pub job_report_cursor: Option<(JobId, JobReportCursor)>,
}

impl AcceptedReportMetadata {
    /// Return `true` when every optional metadata field is `None`.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.report_digest.is_none()
            && self.expansion_identity.is_none()
            && self.resolved_pattern.is_none()
            && self.succeeded_outcome.is_none()
            && self.job_report_cursor.is_none()
    }
}

fn validate_resolved_pattern_consistency(
    event_id: EventId,
    expansion_identity: Option<&ExpansionProposalIdentity>,
    resolved_pattern: Option<&(PatternId, PatternVersion)>,
) -> Result<(), String> {
    let Some((resolved_id, resolved_ver)) = resolved_pattern else {
        return Ok(());
    };
    if let Some(exp_id) = expansion_identity {
        let compatible = matches!(
            exp_id,
            ExpansionProposalIdentity::PatternRef { id, version }
                if id == resolved_id && version.is_none_or(|ver| ver == *resolved_ver)
        );
        if !compatible {
            return Err(format!(
                "accepted report resolved_pattern ({}, v{}) contradicts expansion_identity for {event_id}",
                resolved_id.as_str(),
                resolved_ver.as_inner(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_accepted_report_metadata(
    event: &Accepted<Fact>,
    metadata: &AcceptedReportMetadata,
) -> Result<(), String> {
    if metadata.is_empty() {
        return Ok(());
    }
    if *event.id().producer() != WORKER_PRODUCER.as_u16() {
        return Err(format!(
            "accepted report metadata for {} requires worker producer {}, found {}",
            event.id(),
            WORKER_PRODUCER.as_u16(),
            event.id().producer()
        ));
    }
    let Some(fact_job) = fact_worker_report_job(event.payload()) else {
        return Err(format!(
            "accepted report metadata is not permitted for non-worker fact {}",
            event.id()
        ));
    };
    if let Some((cursor_job, _)) = metadata.job_report_cursor
        && cursor_job != fact_job
    {
        return Err(format!(
            "accepted report cursor job {} does not match fact job {} for {}",
            cursor_job.as_u64(),
            fact_job.as_u64(),
            event.id()
        ));
    }
    match event.payload() {
        Fact::JobSucceeded { outcome, proposed_expansion, .. } => {
            if let Some(meta_outcome) = metadata.succeeded_outcome
                && meta_outcome != *outcome
            {
                return Err(format!(
                    "accepted report succeeded_outcome {} does not match Fact::JobSucceeded outcome {} for {}",
                    meta_outcome.as_inner(),
                    outcome.as_inner(),
                    event.id()
                ));
            }
            if let Some(exp_id) = &metadata.expansion_identity {
                let expects_expansion = !matches!(exp_id, ExpansionProposalIdentity::None);
                if expects_expansion != proposed_expansion.is_some() {
                    return Err(format!(
                        "accepted report expansion_identity does not match Fact::JobSucceeded proposed_expansion presence for {}",
                        event.id()
                    ));
                }
            }
            if metadata.resolved_pattern.is_some() && proposed_expansion.is_none() {
                return Err(format!(
                    "accepted report resolved_pattern requires Fact::JobSucceeded proposed_expansion for {}",
                    event.id()
                ));
            }
            validate_resolved_pattern_consistency(
                event.id(),
                metadata.expansion_identity.as_ref(),
                metadata.resolved_pattern.as_ref(),
            )?;
        }
        Fact::JobFailed { reason: FailureKind::ValidationRejected, .. } => {
            if metadata.expansion_identity.is_some() != metadata.succeeded_outcome.is_some() {
                return Err(format!(
                    "ValidationRejected report metadata must pair expansion_identity and succeeded_outcome for {}",
                    event.id()
                ));
            }
            if metadata.resolved_pattern.is_some() && metadata.expansion_identity.is_none() {
                return Err(format!(
                    "ValidationRejected resolved_pattern requires expansion_identity for {}",
                    event.id()
                ));
            }
            validate_resolved_pattern_consistency(
                event.id(),
                metadata.expansion_identity.as_ref(),
                metadata.resolved_pattern.as_ref(),
            )?;
        }
        _ => {
            if metadata.expansion_identity.is_some()
                || metadata.resolved_pattern.is_some()
                || metadata.succeeded_outcome.is_some()
            {
                return Err(format!(
                    "expansion_identity, resolved_pattern, and succeeded_outcome metadata are only valid on JobSucceeded or ValidationRejected for {}",
                    event.id()
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_rejected_cursor(
    id: EventId,
    cursor: Option<(JobId, JobReportCursor)>,
) -> Result<(), String> {
    if cursor.is_some() && *id.producer() != WORKER_PRODUCER.as_u16() {
        return Err(format!(
            "rejected report cursor for {id} requires worker producer {}, found {}",
            WORKER_PRODUCER.as_u16(),
            id.producer()
        ));
    }
    Ok(())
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
    /// Delegates to [`Self::persist_accepted`] only when `metadata.is_empty()`;
    /// fails closed with [`StoreError::Backend`] for non-empty metadata unless
    /// overridden by a durable implementation so report provenance and cursors
    /// are never silently discarded.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when persistence fails, metadata is unsupported or
    /// invalid, or the [`EventId`] conflicts.
    fn persist_accepted_with_metadata(
        &mut self,
        event: &Accepted<Fact>,
        metadata: &AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        if metadata.is_empty() {
            self.persist_accepted(event)
        } else {
            Err(StoreError::Backend(
                "event log store does not implement durable accepted report metadata persistence"
                    .to_owned(),
            ))
        }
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
    /// optional consumed per-job `(JobId, next_cursor)` report cursor atomically.
    ///
    /// Delegates to [`Self::persist_rejected`] only when `cursor.is_none()`;
    /// fails closed with [`StoreError::Backend`] when `cursor.is_some()` unless
    /// overridden by a durable implementation so consumed sequence cursors are
    /// never silently discarded.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when persistence fails, cursor persistence is
    /// unsupported or invalid, or the [`EventId`] is already accepted.
    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, JobReportCursor)>,
    ) -> Result<(), StoreError> {
        if cursor.is_none() {
            self.persist_rejected(id, reason)
        } else {
            Err(StoreError::Backend(
                "event log store does not implement durable rejected report cursor persistence"
                    .to_owned(),
            ))
        }
    }

    /// Durably advance the consumed per-job [`JobReportCursor`] when an
    /// intentionally dropped capped report consumes a sequence number without
    /// writing an accepted or rejected `EventId`.
    ///
    /// Fails closed by default unless overridden by a durable implementation.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when durable cursor persistence fails or is unsupported.
    fn persist_job_report_cursor(
        &mut self,
        _job: JobId,
        _cursor: JobReportCursor,
    ) -> Result<(), StoreError> {
        Err(StoreError::Backend(
            "event log store does not implement durable job report cursor persistence".to_owned(),
        ))
    }

    /// Return all durably persisted per-job `(JobId -> next_cursor)` report cursors.
    #[must_use]
    fn job_report_cursors(&self) -> BTreeMap<JobId, JobReportCursor> {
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
    max_rejected_events: EventCapacity,
    max_rejected_reason_bytes: usize,
    report_cursor_records: usize,
    max_report_cursor_records: usize,
    accepted_metadata: BTreeMap<EventId, AcceptedReportMetadata>,
    job_report_cursors: BTreeMap<JobId, JobReportCursor>,
}

impl Default for InMemoryEventLogStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryEventLogStore {
    /// Create an empty [`InMemoryEventLogStore`] using default [`EventCapacity::MAX`],
    /// [`MAX_REJECTED_REASON_TOTAL_BYTES`], and [`MAX_REPORT_CURSOR_RECORDS`] bounds.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self::with_rejected_limits(EventCapacity::MAX, MAX_REJECTED_REASON_TOTAL_BYTES)
    }

    /// Create an empty [`InMemoryEventLogStore`] with explicit rejected-event
    /// [`EventCapacity`] and cumulative reason-byte limits.
    #[inline]
    #[must_use]
    pub const fn with_rejected_limits(
        max_rejected_events: EventCapacity,
        max_rejected_reason_bytes: usize,
    ) -> Self {
        Self {
            causal_log: EventLog::with_limits(EventCapacity::MAX, max_rejected_events),
            rejected: Vec::new(),
            rejected_reason_bytes: 0,
            max_rejected_events,
            max_rejected_reason_bytes,
            report_cursor_records: 0,
            max_report_cursor_records: MAX_REPORT_CURSOR_RECORDS,
            accepted_metadata: BTreeMap::new(),
            job_report_cursors: BTreeMap::new(),
        }
    }

    /// Override the maximum number of standalone durable `ReportCursor` records permitted.
    #[inline]
    #[must_use]
    pub fn with_report_cursor_limit(mut self, max_report_cursor_records: usize) -> Self {
        self.max_report_cursor_records = max_report_cursor_records;
        self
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
        validate_accepted_report_metadata(event, metadata).map_err(StoreError::InvalidRecord)?;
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
        cursor: Option<(JobId, JobReportCursor)>,
    ) -> Result<(), StoreError> {
        validate_rejected_cursor(id, cursor).map_err(StoreError::InvalidRecord)?;
        if self.causal_log.contains_accepted(id) {
            return Err(StoreError::DuplicateEvent(id));
        }
        if self.causal_log.contains_rejected(id) {
            if let Some((job, next_expected)) = cursor {
                return self.persist_job_report_cursor(job, next_expected);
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
        cursor: JobReportCursor,
    ) -> Result<(), StoreError> {
        if self.job_report_cursors.get(&job).is_some_and(|&cur| cur >= cursor) {
            return Ok(());
        }
        if self.report_cursor_records >= self.max_report_cursor_records {
            return Err(StoreError::Backend(format!(
                "standalone report cursor record count exceeds maximum {}",
                self.max_report_cursor_records
            )));
        }
        self.report_cursor_records = self.report_cursor_records.saturating_add(1);
        advance_cursor(&mut self.job_report_cursors, job, cursor);
        Ok(())
    }

    fn job_report_cursors(&self) -> BTreeMap<JobId, JobReportCursor> {
        self.job_report_cursors.clone()
    }
}

pub(crate) fn advance_cursor(
    cursors: &mut BTreeMap<JobId, JobReportCursor>,
    job: JobId,
    cursor: JobReportCursor,
) {
    let _ = cursors.entry(job).and_modify(|cur| *cur = cur.max_cursor(cursor)).or_insert(cursor);
}

#[cfg(test)]
#[path = "../tests/unit/event_store.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/event_store.rs"]
mod proptests;
