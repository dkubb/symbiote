//! Untrusted `Command` inputs, minimal `Fact` outputs, `KernelError` rejections, and read-only view structs.

use core::fmt;

use symbiote_context::{Context, ContextError, ContextId};
use symbiote_event_log::{CausalDepth, CausalRecord, EventId};
use symbiote_petri::{
    FireError, GuardTag, PlaceId, PortKind, SpliceError, TransitionId, WorkflowNet,
};

use crate::domain::{
    ArtifactDigest, CapabilityId, CompositeEntryRejectionReason, ConsumedGuidanceCount,
    CoordinatorSteeringState, EpochMillis, FailureKind, JobId, JobLifecycle, JobPhase, KernelToken,
    RetrySafetyEvidence, RevisionId, ScopeDrainState, ScopeInstanceId, ScopeOutputState, SessionId,
    SessionLateNotificationCount, SessionRunSalt, SessionStatus, SpliceRejectionReason,
    SteeringGuidance,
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
        /// Optional content-addressed [`ArtifactDigest`] referencing the `ProducerDescriptor`
        /// stored in `ArtifactStore`.
        #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
        producer_descriptor_id: Option<ArtifactDigest>,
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
        /// Accepted `EventId` of a `RetryEvidenceRecorded` fact in the current doubt of `superseded`.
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
        /// Accepted `EventId` of the active `Fact::CancelRequested` being acknowledged.
        ///
        /// The kernel rejects mismatched or stale cancellation tokens with
        /// [`KernelError::CancelRequestMismatch`].
        cancel_event: EventId,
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
    /// Pause new `Job` admissions globally across all `Session`s while allowing in-flight reports and structural transitions to drain.
    PauseAdmissions,
    /// Resume global `Job` admissions after a prior [`Command::PauseAdmissions`].
    ResumeAdmissions,
    /// Append one bounded [`SteeringGuidance`] value to the global FIFO pending guidance queue.
    QueueSteeringGuidance {
        /// Bounded operator [`SteeringGuidance`] delivered to the next submitted `Job`.
        guidance: SteeringGuidance,
    },
    /// Complete an `Active` `Session` after its root `exit` `Token` arrives and all its work drains.
    CompleteSession {
        /// Target `SessionId` to complete.
        session: SessionId,
    },
    /// Cancel an `Active` `Session` without halting sibling `Session`s in the shared `WorkflowNet`.
    CancelSession {
        /// Target `SessionId` to cancel.
        session: SessionId,
    },
    /// Advance an `Active` `Session`'s mutable head `ContextId` monotonically.
    UpdateSessionContext {
        /// Target `SessionId` whose head `ContextId` advances.
        session: SessionId,
        /// New head `ContextId` owned by `session`.
        context_id: ContextId,
    },
    /// Pause new `Job` admissions for one specific `Session` without blocking sibling `Session`s.
    PauseSessionAdmissions {
        /// Target `SessionId` to pause.
        session: SessionId,
    },
    /// Resume new `Job` admissions for one specific `Session` after [`Command::PauseSessionAdmissions`].
    ResumeSessionAdmissions {
        /// Target `SessionId` to resume.
        session: SessionId,
    },
    /// Append one bounded [`SteeringGuidance`] value to a specific `Session`'s FIFO pending guidance queue.
    QueueSessionSteeringGuidance {
        /// Target `SessionId` whose guidance queue receives `guidance`.
        session: SessionId,
        /// Bounded operator [`SteeringGuidance`] delivered to the next submitted `Job` of `session`.
        guidance: SteeringGuidance,
    },
}

/// Minimal domain `Fact` recorded in the `EventLog` after a `WitnessedTransition` fires.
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
        /// Optional content-addressed [`ArtifactDigest`] referencing the `ProducerDescriptor`
        /// stored in `ArtifactStore`.
        #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
        producer_descriptor_id: Option<ArtifactDigest>,
        /// Optional count of pending [`SteeringGuidance`] entries durably consumed in FIFO order
        /// by this `Job` submission (omitted when zero for wire compatibility).
        #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
        consumed_guidance_count: Option<ConsumedGuidanceCount>,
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
    /// Operator steering paused new `Job` admissions (`Running -> Paused`), globally (`None`) or for one `Session` (`Some`).
    AdmissionsPaused {
        /// Optional target `SessionId`; `None` applies globally across all `Session`s.
        #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
        session: Option<SessionId>,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// Operator steering resumed new `Job` admissions (`Paused -> Running`), globally (`None`) or for one `Session` (`Some`).
    AdmissionsResumed {
        /// Optional target `SessionId`; `None` applies globally across all `Session`s.
        #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
        session: Option<SessionId>,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// Bounded operator [`SteeringGuidance`] appended to the global (`None`) or per-`Session` (`Some`) FIFO pending queue.
    SteeringGuidanceQueued {
        /// Optional target `SessionId`; `None` targets the global pending guidance queue.
        #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
        session: Option<SessionId>,
        /// Bounded operator [`SteeringGuidance`] text.
        guidance: SteeringGuidance,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// `Session` reached root `exit` with all work drained and transitioned to `SessionStatus::Completed`.
    SessionCompleted {
        /// Completed `SessionId`.
        session: SessionId,
        /// Final head `ContextId` of `session` at completion.
        head_context_id: ContextId,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// `Session` transitioned to `SessionStatus::Cancelled` without halting sibling `Session`s.
    SessionCancelled {
        /// Cancelled `SessionId`.
        session: SessionId,
        /// Causal ancestor `EventId`s.
        causes: Vec<EventId>,
    },
    /// `Session` advanced its mutable head `ContextId` explicitly.
    ContextUpdated {
        /// Target `SessionId`.
        session: SessionId,
        /// Previous head `ContextId` of `session`.
        previous_head: ContextId,
        /// New head `ContextId` of `session`.
        context_id: ContextId,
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
            | Self::SpliceRejected { causes, .. }
            | Self::AdmissionsPaused { causes, .. }
            | Self::AdmissionsResumed { causes, .. }
            | Self::SteeringGuidanceQueued { causes, .. }
            | Self::SessionCompleted { causes, .. }
            | Self::SessionCancelled { causes, .. }
            | Self::ContextUpdated { causes, .. } => causes,
        }
    }
}

struct ExpectedContextDisplay(Option<ContextId>);

impl fmt::Display for ExpectedContextDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(expected) => write!(f, "expected context {}", expected.as_inner()),
            None => f.write_str("derived dependency context"),
        }
    }
}

/// Typed domain rejection returned when a `Command` or replay fact violates kernel invariants.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KernelError {
    /// A `Session` has already started in this `ExecutionState`.
    #[error("session has already started")]
    SessionAlreadyStarted,
    /// No `Session` has started yet in this `ExecutionState`.
    #[error("session has not started")]
    SessionNotStarted,
    /// Referenced `ScopeInstanceId` does not exist.
    #[error("unknown scope instance {}", .0.as_u64())]
    UnknownScope(ScopeInstanceId),
    /// Proposed child `ScopeInstanceId` already exists.
    #[error("scope instance {} already exists", .0.as_u64())]
    ScopeAlreadyExists(ScopeInstanceId),
    /// `ExitComposite` cannot target the root `ScopeInstance`.
    #[error("cannot exit root scope via ExitComposite")]
    CannotExitRootScope,
    /// Requested `exit` token index is out of bounds for the child `ScopeInstance`.
    #[error(
        "exit token index {index} is out of bounds for scope {} (available {available})",
        .scope.as_u64()
    )]
    MissingExitToken {
        /// Target child `ScopeInstanceId`.
        scope: ScopeInstanceId,
        /// Requested exit token index.
        index: usize,
        /// Number of tokens currently on the child `exit` place.
        available: usize,
    },
    /// Referenced `JobId` does not exist.
    #[error("unknown job {}", .0.as_u64())]
    UnknownJob(JobId),
    /// Proposed `JobId` already exists.
    #[error("job {} already exists", .0.as_u64())]
    DuplicateJob(JobId),
    /// `CreateJob` targeted a non-atomic `Transition`.
    #[error("transition {} is not atomic", .0.as_inner())]
    ExpectedAtomicTransition(TransitionId),
    /// `EnterComposite` or `RejectCompositeEntry` targeted a non-composite `Transition`.
    #[error("transition {} is not composite", .0.as_inner())]
    ExpectedCompositeTransition(TransitionId),
    /// `EnterComposite` supplied an `entry_context_id` that does not match the derived `Dependency` `Context`.
    #[error(
        "composite entry context {} does not match {}",
        .supplied.as_inner(),
        ExpectedContextDisplay(*.expected)
    )]
    CompositeEntryContextMismatch {
        /// Expected `ContextId` derived from consumed `Dependency` input tokens, when already interned.
        expected: Option<ContextId>,
        /// Rejected caller-supplied `entry_context_id`.
        supplied: ContextId,
    },
    /// `RejectCompositeEntry` targeted a composite `Transition` whose `Dependency` `Context` join fits within bounds.
    #[error(
        "composite transition {} in scope {} has an admissible entry context",
        .transition.as_inner(),
        .scope.as_u64()
    )]
    CompositeEntryStillAdmissible {
        /// Target enclosing `ScopeInstanceId`.
        scope: ScopeInstanceId,
        /// Composite `TransitionId` whose entry `Context` remains admissible.
        transition: TransitionId,
    },
    /// Petri enablement or token selection check failed.
    #[error("petri firing error: {0}")]
    Petri(FireError),
    /// Requested lifecycle action is invalid for the current [`JobPhase`].
    #[error("invalid lifecycle transition for job {} in phase {phase}", .job.as_u64())]
    InvalidPhaseTransition {
        /// Target `JobId`.
        job: JobId,
        /// Current [`JobPhase`] that rejected the transition.
        phase: JobPhase,
    },
    /// Cooperative cancellation was already requested for this `Job`.
    #[error("cancellation was already requested for job {}", .0.as_u64())]
    CancelAlreadyRequested(JobId),
    /// `AcknowledgeCancel` requires a prior `RequestCancel` on this `Job`.
    #[error("cancellation has not been requested for job {}", .0.as_u64())]
    CancelNotRequested(JobId),
    /// `AcknowledgeCancel` supplied a cancellation correlation `EventId` that does not match
    /// the accepted `Fact::CancelRequested` for this `Job`.
    #[error(
        "cancellation token {supplied} does not match expected request {expected} for job {}",
        .job.as_u64()
    )]
    CancelRequestMismatch {
        /// Target `JobId`.
        job: JobId,
        /// Accepted `EventId` of the active `Fact::CancelRequested` for `job`.
        expected: EventId,
        /// Rejected caller-supplied correlation `EventId`.
        supplied: EventId,
    },
    /// A `Job` in `JobPhase::CancelObserved` cannot transition to `JobPhase::Succeeded`.
    #[error("observed cancellation forbids success for job {}", .0.as_u64())]
    ObservedCancellationForbidsSuccess(JobId),
    /// A `Job` in `JobPhase::CancelObserved` accepts only `Cancelled` or `TimedOut` failure reasons.
    #[error("observed cancellation on job {} rejects failure reason {reason}", .job.as_u64())]
    InvalidObservedCancelFailure {
        /// Target `JobId`.
        job: JobId,
        /// Rejected [`FailureKind`].
        reason: FailureKind,
    },
    /// `RetryJob` cited an `EventId` that did not record evidence in the current doubt of `job`.
    #[error(
        "retry safety evidence {evidence_event} not found in the current doubt of job {}",
        .job.as_u64()
    )]
    RetryEvidenceNotFound {
        /// Superseded `JobId`.
        job: JobId,
        /// Missing or mismatched evidence `EventId`.
        evidence_event: EventId,
    },
    /// `RecordRetryEvidence` exceeded the per-doubt cap (`MAX_RETRY_EVIDENCE_PER_JOB`).
    #[error("retry evidence limit ({max}) exceeded for job {}", .job.as_u64())]
    RetryEvidenceLimitExceeded {
        /// Target `JobId`.
        job: JobId,
        /// Maximum permitted accepted retry-evidence records for one `Job`.
        max: usize,
    },
    /// An active `CancelRequested` signal forbids retrying this `Job`.
    #[error("active cancellation request forbids retry for job {}", .0.as_u64())]
    CancelRequestedForbidsRetry(JobId),
    /// `RecordLateNotification` requires a `Retried`, `Failed`, or `Cancelled` predecessor `Job`.
    #[error("late notification rejected for job {} in phase {phase}", .job.as_u64())]
    LateNotificationRequiresTerminalPredecessor {
        /// Target `JobId`.
        job: JobId,
        /// Current non-matching [`JobPhase`].
        phase: JobPhase,
    },
    /// `RecordLateNotification` exceeded the bounded per-job cap (`MAX_LATE_NOTIFICATIONS_PER_JOB`).
    #[error("late notification limit ({max}) exceeded for job {}", .job.as_u64())]
    LateNotificationLimitExceeded {
        /// Target `JobId`.
        job: JobId,
        /// Maximum permitted accepted late notifications for one terminal `Job`.
        max: usize,
    },
    /// `RecordLateNotification` exceeded the bounded session-wide cap (`MAX_LATE_NOTIFICATIONS_PER_SESSION`).
    #[error("session late notification limit ({max}) exceeded")]
    SessionLateNotificationLimitExceeded {
        /// Maximum permitted accepted late notifications across one `Session`.
        max: usize,
    },
    /// `AdmitSplice` cited a `source_result_event` with no pending expansion in `scope`.
    #[error("pending expansion {source_result_event} not found in scope {}", .scope.as_u64())]
    PendingExpansionNotFound {
        /// Target `ScopeInstanceId`.
        scope: ScopeInstanceId,
        /// Missing or already-admitted source result `EventId`.
        source_result_event: EventId,
    },
    /// `AdmitSplice` proposed a `RevisionId` that is not strictly greater than the highest used revision.
    #[error(
        "proposed revision {} is not strictly greater than {}",
        .proposed.as_u64(),
        .current.as_u64()
    )]
    RevisionNotStrictlyIncreasing {
        /// Highest `RevisionId` already assigned in this `Session`.
        current: RevisionId,
        /// Rejected proposed `RevisionId`.
        proposed: RevisionId,
    },
    /// `WorkflowNet::splice` rejected the proposed child expansion.
    #[error("workflow splice rejected: {0}")]
    SpliceRejected(SpliceError),
    /// `RejectSplice` targeted a pending expansion that currently satisfies `WorkflowNet::splice`.
    #[error(
        "pending expansion {source_result_event} in scope {} is still structurally admissible",
        .scope.as_u64()
    )]
    SpliceStillAdmissible {
        /// Target `ScopeInstanceId`.
        scope: ScopeInstanceId,
        /// Pending expansion source result `EventId` that remains admissible.
        source_result_event: EventId,
    },
    /// Referenced `ContextId` is missing from the supplied `ContextStore`.
    #[error("context {} is missing from context store", .0.as_inner())]
    MissingContext(ContextId),
    /// `ReportSuccess` supplied an `output_context_id` whose `Context` does not extend the derived input `Context`.
    #[error(
        "output context {} for job {} does not extend its derived input context",
        .output_context_id.as_inner(),
        .job.as_u64()
    )]
    JobOutputNotMonotonic {
        /// Target `JobId`.
        job: JobId,
        /// Rejected caller-supplied `output_context_id`.
        output_context_id: ContextId,
    },
    /// `Context::join` returned a bounded context error.
    #[error("context error: {0}")]
    Context(ContextError),
    /// Replay encountered a fact that failed causal `EventLog` verification or depth matching.
    #[error("replay event {0} failed causal event log verification")]
    ReplayLogMismatch(EventId),
    /// Rejected `EventId` conflicts with an already accepted event in the `EventLog`.
    #[error("event {0} conflicts with an already accepted event")]
    EventIdConflict(EventId),
    /// `EventLog` reached its maximum accepted or rejected identifier capacity.
    #[error("event log capacity exceeded")]
    EventLogCapacityExceeded,
    /// `SubmitJob` was rejected because operator steering currently holds admissions `Paused`.
    #[error("job submission rejected while admissions are paused")]
    AdmissionsPaused,
    /// Steering pause or resume violated the strict alternating `Running`/`Paused` transition law.
    #[error(
        "invalid steering transition from {} to {}",
        .current.as_str(),
        .target.as_str()
    )]
    InvalidSteeringTransition {
        /// Active [`CoordinatorSteeringState`] that rejected the transition.
        current: CoordinatorSteeringState,
        /// Requested target [`CoordinatorSteeringState`].
        target: CoordinatorSteeringState,
    },
    /// `QueueSteeringGuidance` exceeded the bounded pending guidance capacity (`MAX_PENDING_STEERING_GUIDANCE`).
    #[error("steering guidance queue reached maximum capacity of {max}")]
    SteeringGuidanceQueueFull {
        /// Maximum permitted queued [`SteeringGuidance`] entries.
        max: usize,
    },
    /// Referenced `SessionId` does not exist in this `ExecutionState`.
    #[error("unknown session {}", .0.as_u64())]
    UnknownSession(SessionId),
    /// Additional `StartSession` supplied a `WorkflowNet` differing from the root `WorkflowNet`.
    #[error("session {} workflow does not match active root workflow", .session.as_u64())]
    SessionWorkflowMismatch {
        /// Rejected `SessionId`.
        session: SessionId,
    },
    /// `Command` requires `SessionStatus::Active` on the target `Session`.
    #[error("session {} is not active (status {})", .session.as_u64(), .status.as_str())]
    SessionNotActive {
        /// Target `SessionId`.
        session: SessionId,
        /// Current non-active [`SessionStatus`].
        status: SessionStatus,
    },
    /// Requested `Session` lifecycle transition is invalid for the current [`SessionStatus`].
    #[error(
        "invalid session transition for session {} from {} to {}",
        .session.as_u64(),
        .current.as_str(),
        .target.as_str()
    )]
    InvalidSessionTransition {
        /// Target `SessionId`.
        session: SessionId,
        /// Active or terminal [`SessionStatus`] that rejected the transition.
        current: SessionStatus,
        /// Requested target [`SessionStatus`].
        target: SessionStatus,
    },
    /// `CompleteSession` requires at least one root `exit` `Token` owned by `Session` and zero active work.
    #[error("session {} has not exited root with all work drained", .0.as_u64())]
    SessionNotReadyToComplete(SessionId),
    /// Referenced `ContextId` is already owned by another `SessionId`.
    #[error(
        "context {} is owned by session {}, not session {}",
        .context_id.as_u64(),
        .owner.as_u64(),
        .requester.as_u64()
    )]
    ContextOwnedByAnotherSession {
        /// Conflicting `ContextId`.
        context_id: ContextId,
        /// Existing owning `SessionId`.
        owner: SessionId,
        /// Requesting `SessionId` that tried to claim `context_id`.
        requester: SessionId,
    },
    /// `Transition` firing attempted to synchronize input `Token`s belonging to distinct `SessionId`s.
    #[error(
        "transition cannot synchronize tokens from session {} and session {}",
        .expected.as_u64(),
        .actual.as_u64()
    )]
    CrossSessionTokenMix {
        /// Owning `SessionId` of the first consumed `Token`.
        expected: SessionId,
        /// Conflicting owning `SessionId` of another consumed `Token`.
        actual: SessionId,
    },
    /// `UpdateSessionContext` supplied a `ContextId` whose `Context` does not monotonically extend the current head `Context`.
    #[error(
        "context {} for session {} does not extend current head context {}",
        .supplied.as_u64(),
        .session.as_u64(),
        .head.as_u64()
    )]
    SessionContextNotMonotonic {
        /// Target `SessionId`.
        session: SessionId,
        /// Current head `ContextId` of `session`.
        head: ContextId,
        /// Rejected caller-supplied `ContextId`.
        supplied: ContextId,
    },
}

/// Read-only derived state of one `Session` threaded through the shared `WorkflowNet`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SessionRecord {
    /// Unique identifier of this `Session`.
    pub session_id: SessionId,
    /// Current lifecycle [`SessionStatus`] (`Active`, `Completed`, or `Cancelled`).
    pub status: SessionStatus,
    /// Initial root `ContextId` registered when this `Session` started.
    pub initial_context_id: ContextId,
    /// Current mutable head `ContextId` of this `Session`.
    pub head: ContextId,
    /// Optional explicit [`SessionRunSalt`] persisted on `Fact::SessionStarted`.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    pub run_salt: Option<SessionRunSalt>,
    /// Accepted `EventId` of this `Session`'s `Fact::SessionStarted`.
    pub start_event: EventId,
    /// Per-`Session` [`CoordinatorSteeringState`] controlling admission of this `Session`'s `Job`s.
    pub steering_state: CoordinatorSteeringState,
    /// Bounded count of accepted late notifications recorded across this `Session` (`0..=512`).
    pub late_notification_count: SessionLateNotificationCount,
}

/// Read-only summary of a `Created` `Job` exposed for scheduling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CreatedJobSummary {
    /// Materialized `JobId`.
    pub job_id: JobId,
    /// Owning `SessionId` resolved from this `Job`'s consumed input `Token`s.
    pub session_id: SessionId,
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
    /// Owning `SessionId` of the matched input `Token`s.
    pub session_id: SessionId,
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
#[cfg_attr(
    feature = "serde",
    serde(bound(
        deserialize = "Item: serde::Deserialize<'de> + symbiote_context::ContextItemBytes"
    ))
)]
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
    /// Owning `SessionId` resolved from `token`'s `ContextId`.
    pub session_id: SessionId,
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
    /// Owning `SessionId` for isolated child scopes, or `None` for the shared root `WorkflowNet`.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    pub session_id: Option<SessionId>,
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
    /// Owning `SessionId` resolved from this `Job`'s consumed input `Token`s.
    pub session_id: SessionId,
    /// Owning `ScopeInstanceId`.
    pub scope: ScopeInstanceId,
    /// `RevisionId` active when this `Job` was created.
    pub revision: RevisionId,
    /// Materialized atomic `TransitionId`.
    pub transition: TransitionId,
    /// Atomic `CapabilityId` executed by this `Job`.
    pub capability: CapabilityId,
    /// Current data-carrying [`JobLifecycle`] state.
    pub lifecycle: JobLifecycle,
    /// Consumed input tokens paired with their declared [`PortKind`] in declared port order.
    pub input_tokens: Vec<(PortKind, KernelToken)>,
    /// View-independent `CausalDepth` of the event that created this `Job`.
    pub causal_depth: CausalDepth,
    /// Optional durable wall-clock deadline recorded on `JobSubmitted`.
    pub deadline_epoch_ms: Option<EpochMillis>,
    /// Optional content-addressed [`ArtifactDigest`] recorded on `JobSubmitted`.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    pub producer_descriptor_id: Option<ArtifactDigest>,
}

impl JobRecord {
    /// Return the coarse [`JobPhase`] projected from [`Self::lifecycle`].
    #[inline]
    #[must_use]
    pub const fn phase(&self) -> JobPhase {
        self.lifecycle.phase()
    }

    /// Return `true` when [`Self::lifecycle`] holds a `Fact::CancelRequested` `EventId`.
    #[inline]
    #[must_use]
    pub const fn is_cancel_requested(&self) -> bool {
        self.lifecycle.is_cancel_requested()
    }

    /// Return the accepted `Fact::CancelRequested` `EventId` held by [`Self::lifecycle`], if any.
    #[inline]
    #[must_use]
    pub const fn cancel_requested_event(&self) -> Option<EventId> {
        self.lifecycle.cancel_requested_event()
    }

    /// Return the accepted `Fact::JobInDoubt` `EventId` when in `InDoubt`, or `None` otherwise.
    #[inline]
    #[must_use]
    pub const fn in_doubt_event(&self) -> Option<EventId> {
        self.lifecycle.in_doubt_event()
    }

    /// Return the optional bounding deadline when in `CancelObserved`, or `None` otherwise.
    #[inline]
    #[must_use]
    pub const fn cancel_observed_deadline(&self) -> Option<EpochMillis> {
        self.lifecycle.cancel_observed_deadline()
    }
}

#[cfg(test)]
#[path = "../tests/unit/protocol.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/protocol.rs"]
mod proptests;
