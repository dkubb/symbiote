//! Port 1 (`EventLogStore`) contract, snapshot, and pure in-memory store.

use core::fmt;
use std::collections::BTreeMap;

use symbiote_atlas::{PatternId, PatternVersion};
use symbiote_context::{Context, ContextId};
use symbiote_event_log::{Accepted, CausalDepth, EventCapacity, EventId, Refusal};
use symbiote_kernel::{Fact, FailureKind, JobId};
use symbiote_petri::GuardTag;

use crate::coordinator::{WORKER_PRODUCER, fact_worker_report_job};
use crate::domain::{
    CorruptLogReason, InvalidRecordReason, JobReportCursor, PersistedArtifactKind,
    StoreCapacityResource, StoreCausalRefusalKind, StoreErrorKind, StoreFailureClass,
    StoreIdentityTarget, StoreIoErrorKind, StoreIoOp, StoreKind, StorePathError,
    StoreRollbackPhase, StoreUnsupportedOperation, UnsupportedFormatVersion, WorkerReportDigest,
};
use crate::event_ledger::{AdmitMode, EventLedger, RejectedEntry};
use crate::report_cursors::ReportCursors;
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

pub(crate) const fn causal_refusal_kind(
    refusal: &Refusal<core::convert::Infallible>,
) -> StoreCausalRefusalKind {
    match refusal {
        Refusal::RepeatedAcceptedId(_) => StoreCausalRefusalKind::RepeatedAcceptedId,
        Refusal::RepeatedRejectedId(_) => StoreCausalRefusalKind::RepeatedRejectedId,
        Refusal::MissingCause(_) => StoreCausalRefusalKind::MissingCause,
        Refusal::NonMonotonicProducerCause { .. } => {
            StoreCausalRefusalKind::NonMonotonicProducerCause
        }
        Refusal::CapacityExceeded => StoreCausalRefusalKind::CapacityExceeded,
        Refusal::DomainRejected(never) => match *never {},
    }
}

/// Closed causal-consistency error reported by an [`EventLogStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum StoreCausalViolation {
    /// Persisted event's [`CausalDepth`] disagreed with the replayed causal depth.
    #[error("causal depth mismatch for {id}: expected {expected}, got {actual}")]
    CausalDepthMismatch {
        /// Event identifier whose depth disagreed.
        id: EventId,
        /// Expected causal depth computed by `EventLog`.
        expected: CausalDepth,
        /// Observed causal depth on the supplied event.
        actual: CausalDepth,
    },
    /// Supplied event failed causal admission rules.
    #[error("invalid causal event {id}: {}", .kind.as_str())]
    InvalidCausalEvent {
        /// Rejected event identifier.
        id: EventId,
        /// Closed causal refusal classification.
        kind: StoreCausalRefusalKind,
    },
}

/// Closed context-bijection integrity error reported by a [`ContextStoreSink`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum StoreContextIntegrityError {
    /// Target [`ContextId`] is already persisted in the durable context log.
    #[error("context id {0} is already persisted")]
    DuplicateContextId(ContextId),
    /// Equal [`Context`] value is already persisted under another [`ContextId`].
    #[error("duplicate context value already persisted under id {existing}")]
    DuplicateContextValue {
        /// Existing [`ContextId`] that already owns this [`Context`] value.
        existing: ContextId,
    },
    /// In-memory [`Context`] value for [`ContextId`] does not match the durable value.
    #[error("context id {0} in memory does not match durable entry")]
    ContextMismatch(ContextId),
    /// Target [`ContextId`] is missing from durable storage.
    #[error("context id {0} is not durably persisted")]
    MissingDurableContext(ContextId),
}

struct CorruptLogLineSuffix(Option<usize>);

impl fmt::Display for CorruptLogLineSuffix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(line) => write!(f, " line {line}"),
            None => Ok(()),
        }
    }
}

struct RollbackPrimaryDisplay(Option<StoreErrorKind>);

impl fmt::Display for RollbackPrimaryDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(primary) => write!(f, "store {}", primary.as_str()),
            None => f.write_str("commit"),
        }
    }
}

/// Closed typed persistence error returned by [`EventLogStore`] and [`ContextStoreSink`].
///
/// Partitioned into [`StoreFailureClass::Permanent`] vs
/// [`StoreFailureClass::Transient`] by the Verus-verified total function
/// [`StoreErrorKind::failure_class`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum StoreError {
    /// Attempted to persist an [`EventId`] that conflicts with an already persisted event.
    #[error("event id {0} is already persisted")]
    DuplicateEvent(EventId),
    /// Serialized payload permanently exceeds the durable store's byte budget.
    #[error("serialized record of {actual} bytes exceeds maximum {limit} bytes")]
    RecordTooLarge {
        /// Actual serialized payload byte length.
        actual: usize,
        /// Maximum permitted payload byte length.
        limit: usize,
    },
    /// Payload permanently violates durable encoding, metadata, nesting-depth, or round-trip contracts.
    #[error("record permanently failed store encoding validation: {}", .0.as_str())]
    InvalidRecord(InvalidRecordReason),
    /// Persisted on-disk artifact declared an unsupported future [`crate::FormatVersion`].
    #[error("{0}")]
    UnsupportedFormatVersion(UnsupportedFormatVersion),
    /// Bounded persistence capacity limit was reached.
    #[error("store capacity exceeded for {} (limit {limit})", .resource.as_str())]
    CapacityExceeded {
        /// Closed bounded store resource whose cap was reached.
        resource: StoreCapacityResource,
        /// Maximum permitted count or byte budget.
        limit: usize,
    },
    /// Store implementation does not support a required durable operation.
    #[error("store does not implement durable operation {}", .0.as_str())]
    UnsupportedOperation(StoreUnsupportedOperation),
    /// Event violated causal log admission or depth invariants.
    #[error("{0}")]
    CausalViolation(StoreCausalViolation),
    /// Context bijection or durability check failed.
    #[error("{0}")]
    ContextIntegrity(StoreContextIntegrityError),
    /// Persisted on-disk log or snapshot failed structural, format, or replay validation.
    #[error(
        "corrupt `{}`{}: {}",
        .artifact.as_str(),
        CorruptLogLineSuffix(*.line),
        .reason.as_str()
    )]
    CorruptLog {
        /// Persisted artifact that failed validation.
        artifact: PersistedArtifactKind,
        /// Closed corruption or replay failure classification.
        reason: CorruptLogReason,
        /// 1-based line number for JSONL logs, or `None` for whole-file errors.
        line: Option<usize>,
    },
    /// Supplied directory or file path failed pre-open validation.
    #[error("invalid store path: {}", .0.as_str())]
    InvalidPath(StorePathError),
    /// Store was poisoned after an append and its rollback both failed.
    #[error("{} store is poisoned after failed write rollback", .0.as_str())]
    Poisoned(StoreKind),
    /// Locked directory or file identity was unlinked or replaced beneath the handle.
    #[error("store filesystem identity lost for {}", .0.as_str())]
    IdentityLost(StoreIdentityTarget),
    /// A primary failure triggered rollback or cleanup which also failed.
    #[error(
        "{} failed and rollback phase {} also failed",
        RollbackPrimaryDisplay(*.primary),
        .phase.as_str()
    )]
    RollbackFailed {
        /// Primary [`StoreErrorKind`] that triggered rollback, or `None` for caller commit errors.
        primary: Option<StoreErrorKind>,
        /// Closed rollback or cleanup phase that failed.
        phase: StoreRollbackPhase,
    },
    /// Another active writer currently holds the exclusive OS file lock.
    #[error("exclusive store file lock is held by another writer")]
    LockHeld,
    /// Underlying OS filesystem or simulated transient I/O operation failed.
    #[error("store I/O {} failed ({})", .op.as_str(), .kind.as_str())]
    Io {
        /// Closed I/O operation that failed.
        op: StoreIoOp,
        /// Closed OS I/O error classification.
        kind: StoreIoErrorKind,
    },
}

impl StoreError {
    /// Return the closed [`StoreErrorKind`] classification of this error.
    #[inline]
    #[must_use]
    pub const fn kind(&self) -> StoreErrorKind {
        match self {
            Self::DuplicateEvent(_) => StoreErrorKind::DuplicateEvent,
            Self::RecordTooLarge { .. } => StoreErrorKind::RecordTooLarge,
            Self::InvalidRecord(_) => StoreErrorKind::InvalidRecord,
            Self::UnsupportedFormatVersion(_) => StoreErrorKind::UnsupportedFormatVersion,
            Self::CapacityExceeded { .. } => StoreErrorKind::CapacityExceeded,
            Self::UnsupportedOperation(_) => StoreErrorKind::UnsupportedOperation,
            Self::CausalViolation(_) => StoreErrorKind::CausalViolation,
            Self::ContextIntegrity(_) => StoreErrorKind::ContextIntegrity,
            Self::CorruptLog { .. } => StoreErrorKind::CorruptLog,
            Self::InvalidPath(_) => StoreErrorKind::InvalidPath,
            Self::Poisoned(_) => StoreErrorKind::Poisoned,
            Self::IdentityLost(_) => StoreErrorKind::IdentityLost,
            Self::RollbackFailed { .. } => StoreErrorKind::RollbackFailed,
            Self::LockHeld => StoreErrorKind::LockHeld,
            Self::Io { .. } => StoreErrorKind::Io,
        }
    }

    /// Return the Verus-verified [`StoreFailureClass`] (`Permanent` vs `Transient`).
    #[inline]
    #[must_use]
    pub const fn failure_class(&self) -> StoreFailureClass {
        self.kind().failure_class()
    }

    /// Return `true` when this error is transient and retrying may succeed.
    #[inline]
    #[must_use]
    pub const fn is_transient(&self) -> bool {
        self.kind().is_transient()
    }

    /// Return `true` when this error is permanent.
    #[inline]
    #[must_use]
    pub const fn is_permanent(&self) -> bool {
        self.kind().is_permanent()
    }

    /// Return `true` when this error is a permanent payload-level rejection that
    /// cannot succeed by retrying the identical payload.
    #[inline]
    #[must_use]
    pub const fn is_permanent_record_error(&self) -> bool {
        self.kind().is_permanent_record_error()
    }

    /// Return `true` when this error indicates refusal storage in the store
    /// reached its bounded rejected-event count or rejected-reason byte ceiling.
    #[inline]
    #[must_use]
    pub const fn is_refusals_full(&self) -> bool {
        matches!(
            self,
            Self::CapacityExceeded {
                resource: StoreCapacityResource::RejectedEvents
                    | StoreCapacityResource::RejectedReasonBytes,
                ..
            }
        )
    }
}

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
    expansion_identity: Option<&ExpansionProposalIdentity>,
    resolved_pattern: Option<&(PatternId, PatternVersion)>,
) -> Result<(), InvalidRecordReason> {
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
            return Err(InvalidRecordReason::ResolvedPatternContradictsIdentity);
        }
    }
    Ok(())
}

pub(crate) fn validate_accepted_report_metadata(
    event: &Accepted<Fact>,
    metadata: &AcceptedReportMetadata,
) -> Result<(), InvalidRecordReason> {
    if metadata.is_empty() {
        return Ok(());
    }
    if *event.id().producer() != WORKER_PRODUCER.as_u16() {
        return Err(InvalidRecordReason::MetadataRequiresWorkerProducer);
    }
    let Some(fact_job) = fact_worker_report_job(event.payload()) else {
        return Err(InvalidRecordReason::MetadataOnNonWorkerFact);
    };
    if let Some((cursor_job, _)) = metadata.job_report_cursor
        && cursor_job != fact_job
    {
        return Err(InvalidRecordReason::CursorJobMismatch);
    }
    match event.payload() {
        Fact::JobSucceeded { outcome, proposed_expansion, .. } => {
            if let Some(meta_outcome) = metadata.succeeded_outcome
                && meta_outcome != *outcome
            {
                return Err(InvalidRecordReason::OutcomeMismatch);
            }
            if let Some(exp_id) = &metadata.expansion_identity {
                let expects_expansion = !matches!(exp_id, ExpansionProposalIdentity::None);
                if expects_expansion != proposed_expansion.is_some() {
                    return Err(InvalidRecordReason::ExpansionPresenceMismatch);
                }
            }
            if metadata.resolved_pattern.is_some() && proposed_expansion.is_none() {
                return Err(InvalidRecordReason::ResolvedPatternWithoutExpansion);
            }
            validate_resolved_pattern_consistency(
                metadata.expansion_identity.as_ref(),
                metadata.resolved_pattern.as_ref(),
            )?;
        }
        Fact::JobFailed { reason: FailureKind::ValidationRejected, .. } => {
            if metadata.expansion_identity.is_some() != metadata.succeeded_outcome.is_some() {
                return Err(InvalidRecordReason::UnpairedValidationRejectedMetadata);
            }
            if metadata.resolved_pattern.is_some() && metadata.expansion_identity.is_none() {
                return Err(InvalidRecordReason::ResolvedPatternWithoutExpansion);
            }
            validate_resolved_pattern_consistency(
                metadata.expansion_identity.as_ref(),
                metadata.resolved_pattern.as_ref(),
            )?;
        }
        _ => {
            if metadata.expansion_identity.is_some()
                || metadata.resolved_pattern.is_some()
                || metadata.succeeded_outcome.is_some()
            {
                return Err(InvalidRecordReason::SuccessMetadataOnOtherFact);
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_rejected_cursor(
    id: EventId,
    cursor: Option<(JobId, JobReportCursor)>,
) -> Result<(), InvalidRecordReason> {
    if cursor.is_some() && *id.producer() != WORKER_PRODUCER.as_u16() {
        return Err(InvalidRecordReason::RejectedCursorRequiresWorkerProducer);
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
    /// fails closed with [`StoreError::UnsupportedOperation`] for non-empty metadata unless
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
            Err(StoreError::UnsupportedOperation(StoreUnsupportedOperation::AcceptedReportMetadata))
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
    /// fails closed with [`StoreError::UnsupportedOperation`] when `cursor.is_some()` unless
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
            Err(StoreError::UnsupportedOperation(StoreUnsupportedOperation::RejectedReportCursor))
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
        Err(StoreError::UnsupportedOperation(StoreUnsupportedOperation::JobReportCursor))
    }

    /// Return all durably persisted per-job `(JobId -> next_cursor)` report cursors.
    ///
    /// A store that accepts cursors via [`Self::persist_accepted_with_metadata`],
    /// [`Self::persist_rejected_with_cursor`], or [`Self::persist_job_report_cursor`] must
    /// return them here so consumed sequence numbers are never processed twice.
    #[must_use]
    fn job_report_cursors(&self) -> BTreeMap<JobId, JobReportCursor> {
        BTreeMap::new()
    }

    /// Return the durably persisted report cursor of `job`, if present.
    ///
    /// Must agree with [`Self::job_report_cursors`], which the default queries.
    #[must_use]
    fn job_report_cursor(&self, job: JobId) -> Option<JobReportCursor> {
        self.job_report_cursors().get(&job).copied()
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
    events: EventLedger,
    accepted_metadata: BTreeMap<EventId, AcceptedReportMetadata>,
    report_cursors: ReportCursors,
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
            events: EventLedger::with_limits(max_rejected_events, max_rejected_reason_bytes),
            accepted_metadata: BTreeMap::new(),
            report_cursors: ReportCursors::with_max_records(MAX_REPORT_CURSOR_RECORDS),
        }
    }

    /// Override the maximum number of standalone durable `ReportCursor` records permitted.
    #[inline]
    #[must_use]
    pub fn with_report_cursor_limit(mut self, max_report_cursor_records: usize) -> Self {
        self.report_cursors = self.report_cursors.capped_at(max_report_cursor_records);
        self
    }

    /// Borrow all persisted [`Accepted`] [`Fact`]s in append order.
    #[inline]
    #[must_use]
    pub fn accepted(&self) -> &[Accepted<Fact>] {
        self.events.accepted()
    }

    /// Borrow all persisted `(EventId, reason)` refusal pairs in append order.
    #[inline]
    #[must_use]
    pub fn rejected_reasons(&self) -> &[(EventId, String)] {
        self.events.rejected_reasons()
    }

    /// Return `true` when zero accepted or rejected events have been persisted.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

impl EventLogStore for InMemoryEventLogStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        Ok(self.events.snapshot())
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
        if self.events.contains(id) {
            return Err(StoreError::DuplicateEvent(id));
        }
        drop(self.events.admit(
            id,
            event.payload().clone(),
            event.depth(),
            AdmitMode::Live,
            &mut || Ok(()),
        )?);
        if !metadata.is_empty() {
            drop(self.accepted_metadata.insert(id, metadata.clone()));
        }
        if let Some((job, next_expected)) = metadata.job_report_cursor {
            self.report_cursors.advance(job, next_expected);
        }
        Ok(())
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
        match self.events.rejected_entry(id)? {
            RejectedEntry::AlreadyAccepted => return Err(StoreError::DuplicateEvent(id)),
            RejectedEntry::AlreadyRejected => {
                return cursor.map_or(Ok(()), |(job, next_expected)| {
                    self.persist_job_report_cursor(job, next_expected)
                });
            }
            RejectedEntry::Fresh(fresh) => {
                fresh.reserve(bound_rejected_reason(reason).to_owned())?.commit();
            }
        }
        if let Some((job, next_expected)) = cursor {
            self.report_cursors.advance(job, next_expected);
        }
        Ok(())
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        cursor: JobReportCursor,
    ) -> Result<(), StoreError> {
        if self.report_cursors.covers(job, cursor) {
            return Ok(());
        }
        self.report_cursors
            .reserve_record(job, cursor)
            .map_err(|limit| StoreError::CapacityExceeded {
                resource: StoreCapacityResource::ReportCursorRecords,
                limit,
            })?
            .commit();
        Ok(())
    }

    fn job_report_cursors(&self) -> BTreeMap<JobId, JobReportCursor> {
        self.report_cursors.to_map()
    }

    fn job_report_cursor(&self, job: JobId) -> Option<JobReportCursor> {
        self.report_cursors.get(job)
    }
}

#[cfg(test)]
#[path = "../tests/unit/event_store.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/event_store.rs"]
mod proptests;
