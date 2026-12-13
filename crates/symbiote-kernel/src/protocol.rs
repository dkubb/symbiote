//! Untrusted `Command` inputs, minimal `Fact` outputs, `KernelError` rejections, and read-only view structs.

use core::fmt;

use symbiote_context::{Context, ContextError, ContextId};
use symbiote_event_log::{CausalDepth, CausalRecord, EventId};
use symbiote_petri::{
    FireError, GuardTag, PlaceId, PortKind, SpliceError, TransitionId, WorkflowNet,
};

use crate::domain::{
    CapabilityId, CompositeEntryRejectionReason, EpochMillis, FailureKind, JobId, JobPhase,
    KernelToken, RetrySafetyEvidence, RevisionId, ScopeDrainState, ScopeInstanceId,
    ScopeOutputState, SessionId, SessionRunSalt, SpliceRejectionReason,
};

/// Untrusted runtime or executor `Command` submitted to the kernel for validation.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub enum Command {
    /// Start a new `Session` with an initial `WorkflowNet` and entry `Token`.
    StartSession {
        /// Identifier of the new `Session`.
        session: SessionId,
        /// Initial validated `WorkflowNet` installed at [`crate::ROOT_SCOPE_ID`].
        workflow: WorkflowNet<CapabilityId, GuardTag>,
        /// Initial `ContextId` carried by the entry `Token`.
        initial_context_id: ContextId,
        /// Initial outcome `GuardTag` carried by the entry `Token`.
        entry_outcome: GuardTag,
        /// Optional explicit [`SessionRunSalt`] disambiguating identical independent runs.
        #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
        run_salt: Option<SessionRunSalt>,
    },
    /// Materialize an atomic `Transition` as a `Created` `Job` by consuming enabled input tokens.
    CreateJob {
        /// Target `ScopeInstanceId`.
        scope: ScopeInstanceId,
        /// Fresh `JobId` for the materialized `Job`.
        job: JobId,
        /// Atomic `TransitionId` to materialize.
        transition: TransitionId,
        /// Non-FIFO token indices matching each declared input port.
        selected_indices: Vec<usize>,
    },
    /// Enter a composite `Transition`, consuming outer tokens and opening an isolated child `ScopeInstance`.
    EnterComposite {
        /// Enclosing parent `ScopeInstanceId`.
        parent_scope: ScopeInstanceId,
        /// Fresh child `ScopeInstanceId`.
        child_scope: ScopeInstanceId,
        /// Composite `TransitionId` inside `parent_scope`.
        transition: TransitionId,
        /// Non-FIFO token indices matching each declared input port in `parent_scope`.
        selected_indices: Vec<usize>,
        /// Initial `ContextId` placed on the child `WorkflowNet` entry place.
        entry_context_id: ContextId,
    },
    /// Reject entering a composite `Transition`, consuming matched outer tokens without opening a child `ScopeInstance`.
    RejectCompositeEntry {
        /// Enclosing parent `ScopeInstanceId`.
        parent_scope: ScopeInstanceId,
        /// Composite `TransitionId` inside `parent_scope`.
        transition: TransitionId,
        /// Non-FIFO token indices matching each declared input port in `parent_scope`.
        selected_indices: Vec<usize>,
        /// Closed classification of why composite entry was rejected.
        reason: CompositeEntryRejectionReason,
    },
    /// Forward one `exit` `Token` from a child `ScopeInstance` to its parent outputs.
    ExitComposite {
        /// Target child `ScopeInstanceId`.
        child_scope: ScopeInstanceId,
        /// Index of the token on the child `WorkflowNet`'s `exit` place.
        exit_token_index: usize,
    },
    /// Move a `Created` `Job` to `Submitted`.
    SubmitJob {
        /// Target `JobId`.
        job: JobId,
        /// Optional durable wall-clock deadline recorded for crash recovery.
        #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
        deadline_epoch_ms: Option<EpochMillis>,
    },
    /// Move a `Submitted` `Job` to `Running`.
    MarkRunning {
        /// Target `JobId`.
        job: JobId,
    },
    /// Move a `Submitted` or `Running` `Job` to `InDoubt` when worker ownership or progress is uncertain.
    MarkInDoubt {
        /// Target `JobId`.
        job: JobId,
    },
    /// Reconcile an `InDoubt` `Job` back to `Running`.
    ReconcileRunning {
        /// Target `JobId`.
        job: JobId,
    },
    /// Record accepted [`RetrySafetyEvidence`] authorizing retry of an `InDoubt` `Job`.
    RecordRetryEvidence {
        /// Target `InDoubt` `JobId`.
        job: JobId,
        /// Typed retry-authorization attestation.
        evidence: RetrySafetyEvidence,
    },
    /// Supersede an `InDoubt` `Job` into `Retried` and materialize a fresh replacement `Job`.
    RetryJob {
        /// Superseded `InDoubt` `JobId`.
        superseded: JobId,
        /// Fresh replacement `JobId` created in `JobPhase::Created`.
        replacement: JobId,
        /// Accepted `EventId` of the prior `RetryEvidenceRecorded` fact for `superseded`.
        evidence_event: EventId,
    },
    /// Issue a cooperative cancellation signal on a `Submitted` or `Running` `Job`.
    RequestCancel {
        /// Target `JobId`.
        job: JobId,
    },
    /// Acknowledge an active cancellation signal, moving a `Running` `Job` to `CancelObserved`.
    AcknowledgeCancel {
        /// Target `JobId`.
        job: JobId,
        /// Optional `EventId` of the active `Fact::CancelRequested` being acknowledged.
        ///
        /// When supplied, the kernel rejects mismatched or stale cancellation tokens with
        /// [`KernelError::CancelRequestMismatch`].
        #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
        cancel_event: Option<EventId>,
    },
    /// Report success for a `Running` `Job`, optionally proposing a child `WorkflowNet` expansion.
    ReportSuccess {
        /// Target `Running` `JobId`.
        job: JobId,
        /// Outcome `GuardTag` carried by the result `Token`.
        outcome: GuardTag,
        /// Output `ContextId` carried by the result `Token`.
        output_context_id: ContextId,
        /// Optional child `WorkflowNet` expansion awaiting [`Command::AdmitSplice`].
        proposed_expansion: Option<WorkflowNet<CapabilityId, GuardTag>>,
    },
    /// Terminate an open `Job` with zero data-token emissions.
    ReportFailure {
        /// Target open `JobId`.
        job: JobId,
        /// Non-success termination reason.
        reason: FailureKind,
    },
    /// Record a resurfaced late notification from a `Retried`, `Failed`, or `Cancelled` `Job`.
    RecordLateNotification {
        /// Terminal predecessor `JobId`.
        job: JobId,
        /// Descriptive detail for inspection without mutating any `Marking`.
        detail: String,
    },
    /// Admit a pending `Splice`, minting a strictly greater `RevisionId` and forwarding the result token.
    AdmitSplice {
        /// Target `ScopeInstanceId` owning the pending expansion.
        scope: ScopeInstanceId,
        /// Accepted `EventId` of the `JobSucceeded` fact carrying the proposed expansion.
        source_result_event: EventId,
        /// Strictly greater `RevisionId` to assign to the spliced `WorkflowNet`.
        new_revision: RevisionId,
    },
    /// Reject an inadmissible pending `Splice`, clearing it without mutating the `WorkflowNet`.
    RejectSplice {
        /// Target `ScopeInstanceId` owning the pending expansion.
        scope: ScopeInstanceId,
        /// Accepted `EventId` of the `JobSucceeded` fact carrying the proposed expansion.
        source_result_event: EventId,
    },
}

/// Minimal domain `Fact` committed to the `EventLog` after a `WitnessedTransition` fires.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub enum Fact {
    /// Root `Session` started with an initial `WorkflowNet` and entry `Token`.
    SessionStarted {
        /// Started `SessionId`.
        session: SessionId,
        /// Initial validated `WorkflowNet`.
        workflow: WorkflowNet<CapabilityId, GuardTag>,
        /// Initial entry `ContextId`.
        initial_context_id: ContextId,
        /// Initial entry outcome `GuardTag`.
        entry_outcome: GuardTag,
        /// Optional explicit [`SessionRunSalt`] persisted to disambiguate independent runs.
        #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
        run_salt: Option<SessionRunSalt>,
        /// Causal ancestor `EventId`s (empty for session start).
        causes: Vec<EventId>,
    },
    /// Atomic `Transition` materialized into a `Created` `Job` without duplicating `Context`.
    JobCreated {
        /// Owning `ScopeInstanceId`.
        scope: ScopeInstanceId,
        /// Active `RevisionId` when the `Job` was created.
        revision: RevisionId,
        /// Created `JobId`.
        job: JobId,
        /// Materialized atomic `TransitionId`.
        transition: TransitionId,
        /// Consumed input tokens paired with their declared [`PortKind`] in port order.
        input_tokens: Vec<(PortKind, KernelToken)>,
        /// Causal ancestor `EventId`s (consumed token receipts and scope structural event).
        causes: Vec<EventId>,
    },
    /// Composite `Transition` entered an isolated child `ScopeInstance`.
    CompositeEntered {
        /// Enclosing parent `ScopeInstanceId`.
        parent_scope: ScopeInstanceId,
        /// Isolated child `ScopeInstanceId`.
        child_scope: ScopeInstanceId,
        /// Parent `RevisionId` at composite entry.
        parent_revision: RevisionId,
        /// Entered composite `TransitionId`.
        transition: TransitionId,
        /// Outer input tokens consumed from `parent_scope` in declared port order.
        consumed_tokens: Vec<KernelToken>,
        /// Initial `ContextId` placed on the child `entry` place.
        entry_context_id: ContextId,
        /// Initial outcome `GuardTag` placed on the child `entry` place.
        entry_outcome: GuardTag,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// Composite `Transition` entry rejected, consuming matched outer tokens without opening a child `ScopeInstance` or emitting outputs.
    CompositeEntryRejected {
        /// Enclosing parent `ScopeInstanceId`.
        parent_scope: ScopeInstanceId,
        /// Parent `RevisionId` at composite entry rejection.
        parent_revision: RevisionId,
        /// Rejected composite `TransitionId`.
        transition: TransitionId,
        /// Outer input tokens consumed from `parent_scope` in declared port order.
        consumed_tokens: Vec<KernelToken>,
        /// Closed classification of why composite entry was rejected.
        reason: CompositeEntryRejectionReason,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// Isolated child `ScopeInstance` forwarded an `exit` `Token` to parent outputs.
    CompositeExited {
        /// Enclosing parent `ScopeInstanceId`.
        parent_scope: ScopeInstanceId,
        /// Child `ScopeInstanceId` that forwarded the `exit` `Token`.
        child_scope: ScopeInstanceId,
        /// Consumed child exit `Token`.
        exit_token: KernelToken,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// `Job` moved from `Created` to `Submitted`.
    JobSubmitted {
        /// Submitted `JobId`.
        job: JobId,
        /// Optional durable wall-clock deadline recorded for crash recovery.
        #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
        deadline_epoch_ms: Option<EpochMillis>,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// `Job` moved from `Submitted` or `InDoubt` to `Running`.
    JobRunning {
        /// Running `JobId`.
        job: JobId,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// `Job` moved from `Submitted` or `Running` to `InDoubt`.
    JobInDoubt {
        /// Affected `JobId`.
        job: JobId,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// Accepted [`RetrySafetyEvidence`] recorded for an `InDoubt` `Job`.
    RetryEvidenceRecorded {
        /// Target `InDoubt` `JobId`.
        job: JobId,
        /// Accepted typed retry-authorization attestation.
        evidence: RetrySafetyEvidence,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// `InDoubt` `Job` moved to `Retried` and materialized a fresh replacement `Job`.
    JobRetried {
        /// Superseded `JobId`.
        superseded: JobId,
        /// Replacement `JobId` created in `JobPhase::Created`.
        replacement: JobId,
        /// Accepted `RetryEvidenceRecorded` event authorizing the retry.
        evidence_event: EventId,
        /// Causal ancestor `EventId`s (`RetryEvidenceRecorded` and `JobInDoubt`).
        causes: Vec<EventId>,
    },
    /// Cooperative cancellation signal recorded on a `Submitted` or `Running` `Job`.
    CancelRequested {
        /// Target `JobId`.
        job: JobId,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// `Running` `Job` observed the cancellation signal and moved to `CancelObserved`.
    CancelAcknowledged {
        /// Target `JobId`.
        job: JobId,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// `Running` `Job` succeeded with an output `ContextId`, outcome tag, and optional expansion.
    JobSucceeded {
        /// Succeeded `JobId`.
        job: JobId,
        /// Output outcome `GuardTag`.
        outcome: GuardTag,
        /// Output `ContextId`.
        output_context_id: ContextId,
        /// Optional child `WorkflowNet` expansion awaiting [`Fact::SpliceAdmitted`].
        proposed_expansion: Option<WorkflowNet<CapabilityId, GuardTag>>,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// Open `Job` terminated in `JobPhase::Failed` with zero data-token emissions.
    JobFailed {
        /// Failed `JobId`.
        job: JobId,
        /// Non-cancelled failure classification.
        reason: FailureKind,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// Open `Job` terminated in `JobPhase::Cancelled` with zero data-token emissions.
    JobCancelled {
        /// Cancelled `JobId`.
        job: JobId,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// Late notification recorded from a terminal predecessor without mutating any `Marking`.
    LateNotificationRecorded {
        /// Terminal predecessor `JobId`.
        job: JobId,
        /// Descriptive detail for inspection.
        detail: String,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// Pending `Splice` admitted under a strictly greater `RevisionId`.
    SpliceAdmitted {
        /// Spliced `ScopeInstanceId`.
        scope: ScopeInstanceId,
        /// Accepted `JobSucceeded` event that supplied the child `WorkflowNet`.
        source_result_event: EventId,
        /// Newly assigned `RevisionId`.
        new_revision: RevisionId,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// Pending `Splice` rejected after structural validation failed, emitting zero data tokens.
    SpliceRejected {
        /// Target `ScopeInstanceId` whose active `WorkflowNet` rejected the expansion.
        scope: ScopeInstanceId,
        /// Accepted `JobSucceeded` event that supplied the inadmissible child `WorkflowNet`.
        source_result_event: EventId,
        /// Closed structural [`SpliceRejectionReason`] derived by kernel validation.
        reason: SpliceRejectionReason,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
}

impl CausalRecord for Fact {
    fn causes(&self) -> &[EventId] {
        match self {
            Self::SessionStarted { causes, .. }
            | Self::JobCreated { causes, .. }
            | Self::CompositeEntered { causes, .. }
            | Self::CompositeEntryRejected { causes, .. }
            | Self::CompositeExited { causes, .. }
            | Self::JobSubmitted { causes, .. }
            | Self::JobRunning { causes, .. }
            | Self::JobInDoubt { causes, .. }
            | Self::RetryEvidenceRecorded { causes, .. }
            | Self::JobRetried { causes, .. }
            | Self::CancelRequested { causes, .. }
            | Self::CancelAcknowledged { causes, .. }
            | Self::JobSucceeded { causes, .. }
            | Self::JobFailed { causes, .. }
            | Self::JobCancelled { causes, .. }
            | Self::LateNotificationRecorded { causes, .. }
            | Self::SpliceAdmitted { causes, .. }
            | Self::SpliceRejected { causes, .. } => causes,
        }
    }
}

/// Typed domain rejection returned when a `Command` or replay fact violates kernel invariants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KernelError {
    /// A `Session` has already started in this `ExecutionState`.
    SessionAlreadyStarted,
    /// No `Session` has started yet in this `ExecutionState`.
    SessionNotStarted,
    /// Referenced `ScopeInstanceId` does not exist.
    UnknownScope(ScopeInstanceId),
    /// Proposed child `ScopeInstanceId` already exists.
    ScopeAlreadyExists(ScopeInstanceId),
    /// `ExitComposite` cannot target the root `ScopeInstance`.
    CannotExitRootScope,
    /// Requested `exit` token index is out of bounds for the child `ScopeInstance`.
    MissingExitToken {
        /// Target child `ScopeInstanceId`.
        scope: ScopeInstanceId,
        /// Requested exit token index.
        index: usize,
        /// Number of tokens currently on the child `exit` place.
        available: usize,
    },
    /// Referenced `JobId` does not exist.
    UnknownJob(JobId),
    /// Proposed `JobId` already exists.
    DuplicateJob(JobId),
    /// `CreateJob` targeted a non-atomic `Transition`.
    ExpectedAtomicTransition(TransitionId),
    /// `EnterComposite` or `RejectCompositeEntry` targeted a non-composite `Transition`.
    ExpectedCompositeTransition(TransitionId),
    /// `EnterComposite` supplied an `entry_context_id` that does not match the derived `Dependency` `Context`.
    CompositeEntryContextMismatch {
        /// Expected `ContextId` derived from consumed `Dependency` input tokens, when already interned.
        expected: Option<ContextId>,
        /// Rejected caller-supplied `entry_context_id`.
        supplied: ContextId,
    },
    /// `RejectCompositeEntry` targeted a composite `Transition` whose `Dependency` `Context` join fits within bounds.
    CompositeEntryStillAdmissible {
        /// Target enclosing `ScopeInstanceId`.
        scope: ScopeInstanceId,
        /// Composite `TransitionId` whose entry `Context` remains admissible.
        transition: TransitionId,
    },
    /// Petri enablement or token selection check failed.
    Petri(FireError),
    /// Requested lifecycle action is invalid for the current [`JobPhase`].
    InvalidPhaseTransition {
        /// Target `JobId`.
        job: JobId,
        /// Current [`JobPhase`] that rejected the transition.
        phase: JobPhase,
    },
    /// Cooperative cancellation was already requested for this `Job`.
    CancelAlreadyRequested(JobId),
    /// `AcknowledgeCancel` requires a prior `RequestCancel` on this `Job`.
    CancelNotRequested(JobId),
    /// `AcknowledgeCancel` supplied a cancellation correlation `EventId` that does not match
    /// the accepted `Fact::CancelRequested` for this `Job`.
    CancelRequestMismatch {
        /// Target `JobId`.
        job: JobId,
        /// Accepted `EventId` of the active `Fact::CancelRequested` for `job`.
        expected: EventId,
        /// Rejected caller-supplied correlation `EventId`.
        supplied: EventId,
    },
    /// A `Job` in `JobPhase::CancelObserved` cannot transition to `JobPhase::Succeeded`.
    ObservedCancellationForbidsSuccess(JobId),
    /// A `Job` in `JobPhase::CancelObserved` accepts only `Cancelled` or `TimedOut` failure reasons.
    InvalidObservedCancelFailure {
        /// Target `JobId`.
        job: JobId,
        /// Rejected [`FailureKind`].
        reason: FailureKind,
    },
    /// `RetryJob` cited an `EventId` that is not an accepted `RetryEvidenceRecorded` fact for `job`.
    RetryEvidenceNotFound {
        /// Superseded `JobId`.
        job: JobId,
        /// Missing or mismatched evidence `EventId`.
        evidence_event: EventId,
    },
    /// `RecordRetryEvidence` exceeded the bounded per-job cap (`MAX_RETRY_EVIDENCE_PER_JOB`).
    RetryEvidenceLimitExceeded {
        /// Target `JobId`.
        job: JobId,
        /// Maximum permitted accepted retry-evidence records for one `Job`.
        max: usize,
    },
    /// An active `CancelRequested` signal forbids retrying this `Job`.
    CancelRequestedForbidsRetry(JobId),
    /// `RecordLateNotification` requires a `Retried`, `Failed`, or `Cancelled` predecessor `Job`.
    LateNotificationRequiresTerminalPredecessor {
        /// Target `JobId`.
        job: JobId,
        /// Current non-matching [`JobPhase`].
        phase: JobPhase,
    },
    /// `RecordLateNotification` exceeded the bounded per-job cap (`MAX_LATE_NOTIFICATIONS_PER_JOB`).
    LateNotificationLimitExceeded {
        /// Target `JobId`.
        job: JobId,
        /// Maximum permitted accepted late notifications for one terminal `Job`.
        max: usize,
    },
    /// `RecordLateNotification` exceeded the bounded session-wide cap (`MAX_LATE_NOTIFICATIONS_PER_SESSION`).
    SessionLateNotificationLimitExceeded {
        /// Maximum permitted accepted late notifications across one `Session`.
        max: usize,
    },
    /// `AdmitSplice` cited a `source_result_event` with no pending expansion in `scope`.
    PendingExpansionNotFound {
        /// Target `ScopeInstanceId`.
        scope: ScopeInstanceId,
        /// Missing or already-admitted source result `EventId`.
        source_result_event: EventId,
    },
    /// `AdmitSplice` proposed a `RevisionId` that is not strictly greater than the highest used revision.
    RevisionNotStrictlyIncreasing {
        /// Highest `RevisionId` already assigned in this `Session`.
        current: RevisionId,
        /// Rejected proposed `RevisionId`.
        proposed: RevisionId,
    },
    /// `WorkflowNet::splice` rejected the proposed child expansion.
    SpliceRejected(SpliceError),
    /// `RejectSplice` targeted a pending expansion that currently satisfies `WorkflowNet::splice`.
    SpliceStillAdmissible {
        /// Target `ScopeInstanceId`.
        scope: ScopeInstanceId,
        /// Pending expansion source result `EventId` that remains admissible.
        source_result_event: EventId,
    },
    /// Referenced `ContextId` is missing from the supplied `ContextStore`.
    MissingContext(ContextId),
    /// `ReportSuccess` supplied an `output_context_id` whose `Context` does not extend the derived input `Context`.
    JobOutputNotMonotonic {
        /// Target `JobId`.
        job: JobId,
        /// Rejected caller-supplied `output_context_id`.
        output_context_id: ContextId,
    },
    /// `Context::join` returned a bounded context error.
    Context(ContextError),
    /// Replay encountered a fact that failed causal `EventLog` verification or depth matching.
    ReplayLogMismatch(EventId),
    /// Rejected `EventId` conflicts with an already accepted event in the `EventLog`.
    EventIdConflict(EventId),
    /// `EventLog` reached its maximum accepted or rejected identifier capacity.
    EventLogCapacityExceeded,
}

impl fmt::Display for KernelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SessionAlreadyStarted => f.write_str("session has already started"),
            Self::SessionNotStarted => f.write_str("session has not started"),
            Self::UnknownScope(id) => write!(f, "unknown scope instance {}", id.as_u64()),
            Self::ScopeAlreadyExists(id) => {
                write!(f, "scope instance {} already exists", id.as_u64())
            }
            Self::CannotExitRootScope => f.write_str("cannot exit root scope via ExitComposite"),
            Self::MissingExitToken { scope, index, available } => {
                fmt_missing_exit_token(f, *scope, *index, *available)
            }
            Self::UnknownJob(id) => write!(f, "unknown job {}", id.as_u64()),
            Self::DuplicateJob(id) => write!(f, "job {} already exists", id.as_u64()),
            Self::ExpectedAtomicTransition(id) => {
                write!(f, "transition {} is not atomic", id.as_inner())
            }
            Self::ExpectedCompositeTransition(id) => {
                write!(f, "transition {} is not composite", id.as_inner())
            }
            Self::CompositeEntryContextMismatch { expected, supplied } => {
                fmt_composite_entry_context_mismatch(f, *expected, *supplied)
            }
            Self::CompositeEntryStillAdmissible { scope, transition } => {
                fmt_composite_entry_still_admissible(f, *scope, *transition)
            }
            Self::Petri(err) => write!(f, "petri firing error: {err}"),
            Self::InvalidPhaseTransition { job, phase } => {
                write!(f, "invalid lifecycle transition for job {} in phase {phase}", job.as_u64())
            }
            Self::CancelAlreadyRequested(job) => {
                write!(f, "cancellation was already requested for job {}", job.as_u64())
            }
            Self::CancelNotRequested(job) => {
                write!(f, "cancellation has not been requested for job {}", job.as_u64())
            }
            Self::CancelRequestMismatch { job, expected, supplied } => {
                write!(
                    f,
                    "cancellation token {supplied} does not match expected request {expected} for job {}",
                    job.as_u64()
                )
            }
            Self::ObservedCancellationForbidsSuccess(job) => {
                write!(f, "observed cancellation forbids success for job {}", job.as_u64())
            }
            Self::InvalidObservedCancelFailure { job, reason } => {
                fmt_invalid_observed_cancel_failure(f, *job, *reason)
            }
            Self::RetryEvidenceNotFound { job, evidence_event } => {
                fmt_retry_evidence_not_found(f, *job, *evidence_event)
            }
            Self::RetryEvidenceLimitExceeded { job, max } => {
                write!(f, "retry evidence limit ({max}) exceeded for job {}", job.as_u64())
            }
            Self::CancelRequestedForbidsRetry(job) => {
                write!(f, "active cancellation request forbids retry for job {}", job.as_u64())
            }
            Self::LateNotificationRequiresTerminalPredecessor { job, phase } => {
                write!(f, "late notification rejected for job {} in phase {phase}", job.as_u64())
            }
            Self::LateNotificationLimitExceeded { job, max } => {
                write!(f, "late notification limit ({max}) exceeded for job {}", job.as_u64())
            }
            Self::SessionLateNotificationLimitExceeded { max } => {
                write!(f, "session late notification limit ({max}) exceeded")
            }
            Self::PendingExpansionNotFound { scope, source_result_event } => {
                fmt_pending_expansion_not_found(f, *scope, *source_result_event)
            }
            Self::RevisionNotStrictlyIncreasing { current, proposed } => {
                fmt_revision_not_strictly_increasing(f, *current, *proposed)
            }
            Self::SpliceRejected(err) => write!(f, "workflow splice rejected: {err}"),
            Self::SpliceStillAdmissible { scope, source_result_event } => {
                fmt_splice_still_admissible(f, *scope, *source_result_event)
            }
            Self::MissingContext(id) => {
                write!(f, "context {} is missing from context store", id.as_inner())
            }
            Self::JobOutputNotMonotonic { job, output_context_id } => {
                fmt_job_output_not_monotonic(f, *job, *output_context_id)
            }
            Self::Context(err) => write!(f, "context error: {err}"),
            Self::ReplayLogMismatch(id) => {
                write!(f, "replay event {id} failed causal event log verification")
            }
            Self::EventIdConflict(id) => {
                write!(f, "event {id} conflicts with an already accepted event")
            }
            Self::EventLogCapacityExceeded => f.write_str("event log capacity exceeded"),
        }
    }
}

fn fmt_missing_exit_token(
    f: &mut fmt::Formatter<'_>,
    scope: ScopeInstanceId,
    index: usize,
    available: usize,
) -> fmt::Result {
    write!(
        f,
        "exit token index {index} is out of bounds for scope {} (available {available})",
        scope.as_u64()
    )
}

fn fmt_composite_entry_context_mismatch(
    f: &mut fmt::Formatter<'_>,
    expected: Option<ContextId>,
    supplied: ContextId,
) -> fmt::Result {
    match expected {
        Some(expected) => write!(
            f,
            "composite entry context {} does not match expected context {}",
            supplied.as_inner(),
            expected.as_inner()
        ),
        None => write!(
            f,
            "composite entry context {} does not match derived dependency context",
            supplied.as_inner()
        ),
    }
}

fn fmt_composite_entry_still_admissible(
    f: &mut fmt::Formatter<'_>,
    scope: ScopeInstanceId,
    transition: TransitionId,
) -> fmt::Result {
    write!(
        f,
        "composite transition {} in scope {} has an admissible entry context",
        transition.as_inner(),
        scope.as_u64()
    )
}

fn fmt_invalid_observed_cancel_failure(
    f: &mut fmt::Formatter<'_>,
    job: JobId,
    reason: FailureKind,
) -> fmt::Result {
    write!(f, "observed cancellation on job {} rejects failure reason {reason}", job.as_u64())
}

fn fmt_retry_evidence_not_found(
    f: &mut fmt::Formatter<'_>,
    job: JobId,
    evidence_event: EventId,
) -> fmt::Result {
    write!(f, "accepted retry safety evidence {evidence_event} not found for job {}", job.as_u64())
}

fn fmt_pending_expansion_not_found(
    f: &mut fmt::Formatter<'_>,
    scope: ScopeInstanceId,
    source_result_event: EventId,
) -> fmt::Result {
    write!(f, "pending expansion {source_result_event} not found in scope {}", scope.as_u64())
}

fn fmt_revision_not_strictly_increasing(
    f: &mut fmt::Formatter<'_>,
    current: RevisionId,
    proposed: RevisionId,
) -> fmt::Result {
    write!(
        f,
        "proposed revision {} is not strictly greater than {}",
        proposed.as_u64(),
        current.as_u64()
    )
}

fn fmt_splice_still_admissible(
    f: &mut fmt::Formatter<'_>,
    scope: ScopeInstanceId,
    source_result_event: EventId,
) -> fmt::Result {
    write!(
        f,
        "pending expansion {source_result_event} in scope {} is still structurally admissible",
        scope.as_u64()
    )
}

fn fmt_job_output_not_monotonic(
    f: &mut fmt::Formatter<'_>,
    job: JobId,
    output_context_id: ContextId,
) -> fmt::Result {
    write!(
        f,
        "output context {} for job {} does not extend its derived input context",
        output_context_id.as_inner(),
        job.as_u64()
    )
}

impl core::error::Error for KernelError {}

/// Read-only summary of a `Created` `Job` exposed for scheduling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CreatedJobSummary {
    /// Materialized `JobId`.
    pub job_id: JobId,
    /// Owning `ScopeInstanceId`.
    pub scope: ScopeInstanceId,
    /// Active `RevisionId` at `Job` creation.
    pub revision: RevisionId,
    /// Materialized atomic `TransitionId`.
    pub transition: TransitionId,
    /// Target atomic `CapabilityId`.
    pub capability: CapabilityId,
    /// View-independent `CausalDepth` of the event that created this `Job`.
    pub causal_depth: CausalDepth,
}

/// Enabled `Transition` with concrete non-FIFO `selected_indices` ready to fire.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ReadyTransition {
    /// Owning `ScopeInstanceId`.
    pub scope: ScopeInstanceId,
    /// Current `RevisionId` of `scope`.
    pub revision: RevisionId,
    /// Enabled `TransitionId`.
    pub transition: TransitionId,
    /// Concrete non-FIFO token indices matching each declared input port.
    pub selected_indices: Vec<usize>,
}

/// Derived child-scope entry `Context` and outcome `GuardTag` for a ready composite `Transition`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CompositeEntryInput<Item> {
    /// Joined `Context` derived strictly from `PortKind::Dependency` input tokens.
    pub context: Context<Item>,
    /// Initial outcome `GuardTag` carried onto the child `WorkflowNet`'s `entry` place.
    pub outcome: GuardTag,
}

/// Data `Token` sitting on a `Place` whose outgoing arcs are all guarded and reject its `GuardTag`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct UnmatchedDataToken {
    /// Owning `ScopeInstanceId`.
    pub scope: ScopeInstanceId,
    /// `PlaceId` holding the unmatched `Token`.
    pub place: PlaceId,
    /// Index of the unmatched `Token` within `place`.
    pub token_index: usize,
    /// Unmatched colored `Token`.
    pub token: KernelToken,
}

/// Hierarchical observability rollup for one `ScopeInstance`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ScopeRollup {
    /// `ScopeInstanceId` described by this rollup.
    pub scope_id: ScopeInstanceId,
    /// Parent `ScopeInstanceId`, or `None` for the root scope.
    pub parent: Option<ScopeInstanceId>,
    /// Current active `RevisionId` of this `ScopeInstance`.
    pub revision: RevisionId,
    /// Number of open (`Created` through `CancelObserved`) `Job`s in this scope.
    pub open_jobs: usize,
    /// Number of terminal (`Succeeded`, `Failed`, `Cancelled`, `Retried`) `Job`s in this scope.
    pub completed_jobs: usize,
    /// Output-return state of this `ScopeInstance` (`Pending` or `Returned`).
    pub output_state: ScopeOutputState,
    /// Work-drain state of this `ScopeInstance` (`Active` or `Drained`).
    pub drain_state: ScopeDrainState,
}

/// Read-only derived state of one materialized `Job`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct JobRecord {
    /// Materialized `JobId`.
    pub job_id: JobId,
    /// Owning `ScopeInstanceId`.
    pub scope: ScopeInstanceId,
    /// `RevisionId` active when this `Job` was created.
    pub revision: RevisionId,
    /// Materialized atomic `TransitionId`.
    pub transition: TransitionId,
    /// Atomic `CapabilityId` executed by this `Job`.
    pub capability: CapabilityId,
    /// Current lifecycle [`JobPhase`].
    pub phase: JobPhase,
    /// `true` when a cooperative cancellation signal is active on this `Job`.
    pub cancel_requested: bool,
    /// Consumed input tokens paired with their declared [`PortKind`] in declared port order.
    pub input_tokens: Vec<(PortKind, KernelToken)>,
    /// View-independent `CausalDepth` of the event that created this `Job`.
    pub causal_depth: CausalDepth,
    /// Optional durable wall-clock deadline recorded on `JobSubmitted`.
    pub deadline_epoch_ms: Option<EpochMillis>,
}

#[cfg(test)]
mod tests {
    use symbiote_context::{ContextError, ContextId};
    use symbiote_event_log::{CausalRecord, EventId};
    use symbiote_petri::{
        FireError, GuardTag, InputPort, PetriNet, PlaceId, PortKind, SpliceError, Transition,
        TransitionId, WorkflowNet,
    };

    #[cfg(feature = "serde")]
    use super::Command;
    use super::{Fact, KernelError};
    #[cfg(feature = "serde")]
    use crate::domain::SessionRunSalt;
    use crate::domain::{
        CapabilityId, CompositeEntryRejectionReason, FailureKind, INITIAL_REVISION_ID, JobId,
        JobPhase, KernelToken, ROOT_SCOPE_ID, RetrySafetyEvidence, RetryWitnessId, RevisionId,
        SessionId, SpliceRejectionReason,
    };

    fn sample_facts_for_causes(
        wf: WorkflowNet<CapabilityId, GuardTag>,
        e1: EventId,
        e2: EventId,
    ) -> Vec<Fact> {
        let t1 = TransitionId::const_new::<1>();
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let tok = KernelToken::new(e1, ctx, tag);
        let job = JobId::const_new::<1>();
        let job2 = JobId::const_new::<2>();
        let child_scope = crate::domain::ScopeInstanceId::const_new::<2>();
        vec![
            Fact::SessionStarted {
                session: SessionId::const_new::<1>(),
                workflow: wf.clone(),
                initial_context_id: ctx,
                entry_outcome: tag,
                run_salt: None,
                causes: vec![],
            },
            Fact::JobCreated {
                scope: ROOT_SCOPE_ID,
                revision: INITIAL_REVISION_ID,
                job,
                transition: t1,
                input_tokens: vec![(PortKind::Dependency, tok)],
                causes: vec![e1],
            },
            Fact::CompositeEntered {
                parent_scope: ROOT_SCOPE_ID,
                child_scope,
                parent_revision: INITIAL_REVISION_ID,
                transition: t1,
                consumed_tokens: vec![tok],
                entry_context_id: ctx,
                entry_outcome: tag,
                causes: vec![e1],
            },
            Fact::CompositeEntryRejected {
                parent_scope: ROOT_SCOPE_ID,
                parent_revision: INITIAL_REVISION_ID,
                transition: t1,
                consumed_tokens: vec![tok],
                reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                causes: vec![e1],
            },
            Fact::CompositeExited {
                parent_scope: ROOT_SCOPE_ID,
                child_scope,
                exit_token: tok,
                causes: vec![e1, e2],
            },
            Fact::JobSubmitted { job, deadline_epoch_ms: None, causes: vec![e1] },
            Fact::JobRunning { job, causes: vec![e1] },
            Fact::JobInDoubt { job, causes: vec![e1] },
            Fact::RetryEvidenceRecorded {
                job,
                evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<7>()),
                causes: vec![e1],
            },
            Fact::JobRetried {
                superseded: job,
                replacement: job2,
                evidence_event: e2,
                causes: vec![e1, e2],
            },
            Fact::CancelRequested { job, causes: vec![e1] },
            Fact::CancelAcknowledged { job, causes: vec![e1, e2] },
            Fact::JobSucceeded {
                job,
                outcome: tag,
                output_context_id: ctx,
                proposed_expansion: Some(wf),
                causes: vec![e1],
            },
            Fact::JobFailed { job, reason: FailureKind::TimedOut, causes: vec![e1] },
            Fact::JobCancelled { job, causes: vec![e1] },
            Fact::LateNotificationRecorded {
                job,
                detail: "late result".to_owned(),
                causes: vec![e1],
            },
            Fact::SpliceAdmitted {
                scope: ROOT_SCOPE_ID,
                source_result_event: e2,
                new_revision: RevisionId::const_new::<2>(),
                causes: vec![e1, e2],
            },
            Fact::SpliceRejected {
                scope: ROOT_SCOPE_ID,
                source_result_event: e2,
                reason: SpliceRejectionReason::PlaceLimitExceeded,
                causes: vec![e1, e2],
            },
        ]
    }

    #[test]
    fn fact_causal_record_exposes_declared_causes_for_all_variants() {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let t1 = TransitionId::const_new::<1>();
        let cap = CapabilityId::const_new::<1>();
        let wf = Transition::try_atomic(t1, vec![InputPort::dependency(p1, None)], vec![p2], cap)
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
        let events = EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok());
        let checked = wf.zip(events).map(|(wf, (e1, e2))| {
            let facts = sample_facts_for_causes(wf, e1, e2);
            assert_eq!(facts[0].causes(), &[]);
            for fact in &facts[1..] {
                assert_ne!(fact.causes(), []);
            }
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn kernel_error_display_covers_all_variants() {
        let checked = EventId::try_new(1, 1).ok().map(|e1| {
            let scope = ROOT_SCOPE_ID;
            let job = JobId::const_new::<1>();
            let t1 = TransitionId::const_new::<1>();
            let errors = vec![
                KernelError::SessionAlreadyStarted,
                KernelError::SessionNotStarted,
                KernelError::UnknownScope(scope),
                KernelError::ScopeAlreadyExists(scope),
                KernelError::CannotExitRootScope,
                KernelError::MissingExitToken { scope, index: 0, available: 0 },
                KernelError::UnknownJob(job),
                KernelError::DuplicateJob(job),
                KernelError::ExpectedAtomicTransition(t1),
                KernelError::ExpectedCompositeTransition(t1),
                KernelError::CompositeEntryContextMismatch {
                    expected: Some(ContextId::const_new::<1>()),
                    supplied: ContextId::const_new::<2>(),
                },
                KernelError::CompositeEntryContextMismatch {
                    expected: None,
                    supplied: ContextId::const_new::<2>(),
                },
                KernelError::CompositeEntryStillAdmissible { scope, transition: t1 },
                KernelError::Petri(FireError::UnknownTransition(t1)),
                KernelError::InvalidPhaseTransition { job, phase: JobPhase::Created },
                KernelError::CancelAlreadyRequested(job),
                KernelError::CancelNotRequested(job),
                KernelError::CancelRequestMismatch { job, expected: e1, supplied: e1 },
                KernelError::ObservedCancellationForbidsSuccess(job),
                KernelError::InvalidObservedCancelFailure {
                    job,
                    reason: FailureKind::CapabilityError,
                },
                KernelError::RetryEvidenceNotFound { job, evidence_event: e1 },
                KernelError::RetryEvidenceLimitExceeded {
                    job,
                    max: crate::domain::MAX_RETRY_EVIDENCE_PER_JOB,
                },
                KernelError::CancelRequestedForbidsRetry(job),
                KernelError::LateNotificationRequiresTerminalPredecessor {
                    job,
                    phase: JobPhase::Running,
                },
                KernelError::LateNotificationLimitExceeded {
                    job,
                    max: crate::domain::MAX_LATE_NOTIFICATIONS_PER_JOB,
                },
                KernelError::SessionLateNotificationLimitExceeded {
                    max: crate::domain::MAX_LATE_NOTIFICATIONS_PER_SESSION,
                },
                KernelError::PendingExpansionNotFound { scope, source_result_event: e1 },
                KernelError::RevisionNotStrictlyIncreasing {
                    current: INITIAL_REVISION_ID,
                    proposed: INITIAL_REVISION_ID,
                },
                KernelError::SpliceRejected(SpliceError::UnknownTargetTransition(t1)),
                KernelError::SpliceStillAdmissible { scope, source_result_event: e1 },
                KernelError::MissingContext(ContextId::const_new::<1>()),
                KernelError::JobOutputNotMonotonic {
                    job,
                    output_context_id: ContextId::const_new::<2>(),
                },
                KernelError::Context(ContextError::LimitExceeded),
                KernelError::ReplayLogMismatch(e1),
                KernelError::EventIdConflict(e1),
                KernelError::EventLogCapacityExceeded,
            ];

            for err in errors {
                assert_ne!(err.to_string(), "");
            }
        });
        assert_eq!(checked, Some(()));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn command_and_fact_serde_round_trip() -> Result<(), Box<dyn std::error::Error>> {
        let cmd = Command::RecordLateNotification {
            job: JobId::const_new::<5>(),
            detail: "superseded ack".to_owned(),
        };
        let encoded = serde_json::to_string(&cmd)?;
        let decoded: Command = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, cmd);

        let e1 = EventId::try_new(1, 1)?;
        let e2 = EventId::try_new(2, 1)?;
        let reject_cmd = Command::RejectSplice { scope: ROOT_SCOPE_ID, source_result_event: e2 };
        let reject_cmd_json = serde_json::to_string(&reject_cmd)?;
        assert_eq!(serde_json::from_str::<Command>(&reject_cmd_json)?, reject_cmd);

        let reject_fact = Fact::SpliceRejected {
            scope: ROOT_SCOPE_ID,
            source_result_event: e2,
            reason: SpliceRejectionReason::PlaceLimitExceeded,
            causes: vec![e2, e1],
        };
        let reject_fact_json = serde_json::to_string(&reject_fact)?;
        assert_eq!(serde_json::from_str::<Fact>(&reject_fact_json)?, reject_fact);

        for reason in [
            CompositeEntryRejectionReason::ContextLimitExceeded,
            CompositeEntryRejectionReason::RecordTooLarge,
            CompositeEntryRejectionReason::InvalidRecord,
        ] {
            let reject_comp_cmd = Command::RejectCompositeEntry {
                parent_scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                selected_indices: vec![0, 0],
                reason,
            };
            let reject_comp_cmd_json = serde_json::to_string(&reject_comp_cmd)?;
            assert_eq!(serde_json::from_str::<Command>(&reject_comp_cmd_json)?, reject_comp_cmd);
        }

        // Legacy or tampered JSON carrying removed or unknown fields fails closed.
        let legacy_enter = r#"{"EnterComposite":{"parent_scope":1,"child_scope":2,"transition":1,"selected_indices":[0],"entry_context_id":1,"entry_outcome":2}}"#;
        assert!(serde_json::from_str::<Command>(legacy_enter).is_err());
        let tampered_reject = r#"{"RejectCompositeEntry":{"parent_scope":1,"transition":1,"selected_indices":[0,0],"reason":"context_limit_exceeded","extra":1}}"#;
        assert!(serde_json::from_str::<Command>(tampered_reject).is_err());

        let tok = KernelToken::new(e1, ContextId::const_new::<1>(), GuardTag::const_new::<1>());
        let reject_comp_fact = Fact::CompositeEntryRejected {
            parent_scope: ROOT_SCOPE_ID,
            parent_revision: INITIAL_REVISION_ID,
            transition: TransitionId::const_new::<1>(),
            consumed_tokens: vec![tok],
            reason: CompositeEntryRejectionReason::ContextLimitExceeded,
            causes: vec![e1],
        };
        let reject_comp_fact_json = serde_json::to_string(&reject_comp_fact)?;
        assert_eq!(serde_json::from_str::<Fact>(&reject_comp_fact_json)?, reject_comp_fact);

        // Unknown or misspelled fields must fail closed on both Command and Fact.
        assert!(
            serde_json::from_str::<Command>(
                r#"{"ReportSuccess":{"job":1,"outcome":1,"output_context_id":1,"proposed_expansoin":null}}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<Fact>(
                r#"{"JobSucceeded":{"job":1,"outcome":1,"output_context_id":1,"proposed_expansoin":null,"causes":[{"producer":1,"seq":1}]}}"#
            )
            .is_err()
        );

        // Durable job deadline metadata round-trips when present and omits / defaults to None
        // for backwards compatibility with legacy logs.
        let deadline_job = JobId::const_new::<1>();
        let deadline = crate::domain::EpochMillis::from_millis(1_700_000_005_000);
        let submitted_with_deadline = Fact::JobSubmitted {
            job: deadline_job,
            deadline_epoch_ms: Some(deadline),
            causes: vec![e1],
        };
        let submitted_json = serde_json::to_string(&submitted_with_deadline)?;
        assert!(submitted_json.contains("deadline_epoch_ms"));
        assert_eq!(serde_json::from_str::<Fact>(&submitted_json)?, submitted_with_deadline);

        let submitted_legacy =
            Fact::JobSubmitted { job: deadline_job, deadline_epoch_ms: None, causes: vec![e1] };
        let legacy_json = serde_json::to_string(&submitted_legacy)?;
        assert!(!legacy_json.contains("deadline_epoch_ms"));
        assert_eq!(serde_json::from_str::<Fact>(&legacy_json)?, submitted_legacy);
        Ok(())
    }

    #[cfg(feature = "serde")]
    #[test]
    fn session_started_salt_serde_round_trip() -> Result<(), Box<dyn std::error::Error>> {
        let (p1, p2) = (PlaceId::const_new::<1>(), PlaceId::const_new::<2>());
        let tr = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2],
            CapabilityId::const_new::<1>(),
        )?;
        let wf = WorkflowNet::try_new(PetriNet::try_new(vec![p1, p2], vec![tr])?, p1, p2, vec![])?;
        let unsalted_fact = Fact::SessionStarted {
            session: SessionId::const_new::<1>(),
            workflow: wf.clone(),
            initial_context_id: ContextId::const_new::<1>(),
            entry_outcome: GuardTag::const_new::<1>(),
            run_salt: None,
            causes: Vec::new(),
        };
        let unsalted_json = serde_json::to_string(&unsalted_fact)?;
        assert!(!unsalted_json.contains("run_salt"));
        assert_eq!(serde_json::from_str::<Fact>(&unsalted_json)?, unsalted_fact);

        let salted_fact = Fact::SessionStarted {
            session: SessionId::const_new::<1>(),
            workflow: wf,
            initial_context_id: ContextId::const_new::<1>(),
            entry_outcome: GuardTag::const_new::<1>(),
            run_salt: Some(SessionRunSalt::const_new::<42>()),
            causes: Vec::new(),
        };
        let salted_json = serde_json::to_string(&salted_fact)?;
        assert!(salted_json.contains(r#""run_salt":42"#));
        assert_eq!(serde_json::from_str::<Fact>(&salted_json)?, salted_fact);
        Ok(())
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_event_log::{CausalRecord, EventId};

    use super::{Command, Fact};
    use crate::domain::JobId;

    proptest! {
        #[test]
        fn fact_causes_returns_exact_declared_slice(seq in 1u64..=10_000, job_raw in 1u64..=10_000) {
            if let (Ok(eid), Ok(job)) = (EventId::try_new(1, seq), JobId::try_new(job_raw)) {
                let fact = Fact::JobSubmitted { job, deadline_epoch_ms: None, causes: vec![eid] };
                prop_assert_eq!(fact.causes(), &[eid]);
                let cmd = Command::SubmitJob { job, deadline_epoch_ms: None };
                prop_assert_eq!(cmd, Command::SubmitJob { job, deadline_epoch_ms: None });
            }
        }
    }
}
