//! Port 3 (`PatternCatalog` expansion bridge) and Port 4 (`WorkerPort`) contracts.

use std::collections::{BTreeMap, VecDeque};

use symbiote_atlas::{PatternCatalog, PatternId, PatternVersion};
use symbiote_context::{Context, EffectiveInput};
use symbiote_event_log::EventId;
use symbiote_kernel::{
    CapabilityId, EpochMillis, FailureKind, JobId, RetrySafetyEvidence, ScopeInstanceId,
};
use symbiote_petri::{GuardTag, TransitionId, WorkflowNet};

use crate::coordinator::SteeringGuidance;
use crate::domain::{
    JobReportCursor, JobReportSeq, ReportSeqDisposition, SessionBinding, WorkerJobOwnership,
    WorkerRetentionState, WorkerSessionError, WorkerSessionSlot, check_report_seq,
};
use crate::producer::ProducerProvenance;

/// Worker-proposed dynamic `Splice` expansion resolved either inline or via [`PatternCatalog`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub enum ExpansionProposal {
    /// Already-validated child [`WorkflowNet`] carried inline.
    Inline(WorkflowNet<CapabilityId, GuardTag>),
    /// Named [`symbiote_atlas::Pattern`] reference resolved through [`PatternCatalog`].
    PatternRef {
        /// Catalog [`PatternId`].
        id: PatternId,
        /// Exact [`PatternVersion`], or `None` to resolve the latest registered version.
        version: Option<PatternVersion>,
    },
}

/// Resolved child workflow paired with the historical `(PatternId, PatternVersion)` when
/// resolved from an [`ExpansionProposal::PatternRef`].
pub type ResolvedExpansion =
    (WorkflowNet<CapabilityId, GuardTag>, Option<(PatternId, PatternVersion)>);

impl ExpansionProposal {
    /// Resolve this expansion proposal into a validated [`WorkflowNet`] via `catalog`,
    /// also returning the exact `(PatternId, PatternVersion)` resolved for a
    /// [`Self::PatternRef`] proposal (or `None` for [`Self::Inline`]).
    #[must_use]
    pub fn resolve_with_pattern<P: PatternCatalog<CapabilityId, GuardTag>>(
        &self,
        catalog: &P,
    ) -> Option<ResolvedExpansion> {
        match self {
            Self::Inline(workflow) => Some((workflow.clone(), None)),
            Self::PatternRef { id, version: Some(version) } => {
                catalog.get(id, *version).map(|pattern| {
                    (pattern.workflow().clone(), Some((pattern.id().clone(), pattern.version())))
                })
            }
            Self::PatternRef { id, version: None } => catalog.latest(id).map(|pattern| {
                (pattern.workflow().clone(), Some((pattern.id().clone(), pattern.version())))
            }),
        }
    }

    /// Resolve this expansion proposal into a validated [`WorkflowNet`] via `catalog`.
    ///
    /// Inline proposals return a clone of their embedded workflow directly.
    /// `PatternRef` proposals query [`PatternCatalog::get`] when `version` is `Some`
    /// or [`PatternCatalog::latest`] when `version` is `None`.
    #[must_use]
    pub fn resolve<P: PatternCatalog<CapabilityId, GuardTag>>(
        &self,
        catalog: &P,
    ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        self.resolve_with_pattern(catalog).map(|(workflow, _)| workflow)
    }
}

/// Typed error returned when [`WorkerPort::dispatch`] cannot accept a [`DispatchedJob`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkerError {
    /// Worker rejected the dispatched `Job` with a diagnostic explanation.
    #[error("worker dispatch rejected: {0}")]
    DispatchRejected(String),
}

/// Target routing identity of a `Job` awaiting durable deadline evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JobDeadlineTarget {
    /// Owning `ScopeInstanceId`.
    pub scope: ScopeInstanceId,
    /// Target atomic `TransitionId`.
    pub transition: TransitionId,
    /// Target atomic `CapabilityId`.
    pub capability: CapabilityId,
}

/// Submitted atomic `Job` payload delivered from `Coordinator` to [`WorkerPort`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(
    feature = "serde",
    serde(
        deny_unknown_fields,
        bound(deserialize = "Item: serde::Deserialize<'de> + symbiote_context::ContextItemBytes")
    )
)]
pub struct DispatchedJob<Item> {
    /// Materialized `JobId`.
    pub job_id: JobId,
    /// Owning `ScopeInstanceId`.
    pub scope: ScopeInstanceId,
    /// Target atomic `TransitionId`.
    pub transition: TransitionId,
    /// Content-addressed [`EffectiveInput`] derived strictly from `Dependency` input tokens.
    pub input: EffectiveInput<CapabilityId, Item>,
    /// Optional durable wall-clock deadline established when `Coordinator` submitted this `Job`.
    #[cfg_attr(feature = "serde", serde(default))]
    pub deadline_epoch_ms: Option<EpochMillis>,
}

verin::verus! {
/// Typed stop signal delivered to [`WorkerPort::send_cancel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(
    all(feature = "serde", not(verus_keep_ghost)),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(all(feature = "serde", not(verus_keep_ghost)), serde(deny_unknown_fields))]
pub enum CancelSignal {
    /// Cooperative cancellation correlated with the accepted
    /// `Fact::CancelRequested` `EventId`.
    Requested(EventId),
    /// Retirement fence for a `Job` that is already terminal without an active
    /// `Fact::CancelRequested` signal.
    FenceRetired,
    /// Stop the program without requesting cancellation of the `Job`.
    Interrupted,
}

impl CancelSignal {
    /// Spec view of the correlated `Fact::CancelRequested` `EventId`.
    pub open spec fn spec_cancel_event(self) -> Option<EventId> {
        match self {
            Self::Requested(cancel_event) => Some(cancel_event),
            Self::FenceRetired | Self::Interrupted => None,
        }
    }

    /// Spec view of merging an existing [`CancelSignal`] with an incoming one.
    pub open spec fn spec_merge(self, incoming: Self) -> Self {
        match (self, incoming) {
            (_, Self::FenceRetired) | (Self::Requested(_), Self::Interrupted) => self,
            (_, next) => next,
        }
    }

    /// Return the correlated `Fact::CancelRequested` `EventId` only for a request.
    #[inline]
    #[must_use]
    pub const fn cancel_event(self) -> (out: Option<EventId>)
        ensures
            out == self.spec_cancel_event(),
    {
        match self {
            Self::Requested(cancel_event) => Some(cancel_event),
            Self::FenceRetired | Self::Interrupted => None,
        }
    }

    /// Merge an incoming cancellation signal with an existing one.
    ///
    /// Keep the latest request. Without a request, an interruption takes
    /// precedence over a retirement fence.
    #[inline]
    #[must_use]
    pub const fn merge(self, incoming: Self) -> (out: Self)
        ensures
            out == self.spec_merge(incoming),
            self.spec_cancel_event().is_some() ==> out.spec_cancel_event().is_some(),
            incoming.spec_cancel_event().is_some() ==> out == incoming,
            incoming is FenceRetired ==> out == self,
            incoming is Interrupted && self is Requested ==> out == self,
            incoming is Interrupted && !(self is Requested) ==> out is Interrupted,
    {
        match (self, incoming) {
            (_, Self::FenceRetired) | (Self::Requested(_), Self::Interrupted) => self,
            (_, next) => next,
        }
    }

    /// Merge an incoming cancellation signal into an optional existing one.
    #[inline]
    #[must_use]
    pub const fn merge_option(existing: Option<Self>, incoming: Self) -> (out: Self)
        ensures
            match existing {
                Some(prev) => out == prev.spec_merge(incoming),
                None => out == incoming,
            },
            incoming.spec_cancel_event().is_some() ==> out == incoming,
    {
        match existing {
            Some(prev) => prev.merge(incoming),
            None => incoming,
        }
    }
}
} // verin::verus!

/// Classify ownership of `job` from a worker's single source of held `JobId`s.
#[must_use]
pub fn ownership_among(held: &mut dyn Iterator<Item = JobId>, job: JobId) -> WorkerJobOwnership {
    for id in held {
        if id == job {
            return WorkerJobOwnership::Owned;
        }
    }
    WorkerJobOwnership::Unknown
}

/// Classify retention state from a worker's single source of held `JobId`s.
#[must_use]
pub fn retention_of(held: &mut dyn Iterator<Item = JobId>) -> WorkerRetentionState {
    if held.next().is_some() {
        WorkerRetentionState::RetainingWork
    } else {
        WorkerRetentionState::Clean
    }
}

/// Non-blocking lifecycle report polled from [`WorkerPort::poll_report`].
///
/// A refused report without a sequence number can be refused and recorded a second time if
/// the coordinator crashes after persisting the refusal and before acknowledging the report.
/// A stored refusal holds only an `EventId` and a reason, so it cannot be matched back to
/// an unsequenced report. The `Job` state does not change.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub enum WorkerReport<Item> {
    /// Worker confirmed the submitted `Job` began executing (`MarkRunning`).
    Started {
        /// Target `JobId`.
        job: JobId,
    },
    /// Worker or transport marked a `Submitted` or `Running` `Job` as `InDoubt` (`MarkInDoubt`).
    ///
    /// If the `Job` is already `InDoubt` because the coordinator marked it in doubt, this
    /// report is refused.
    InDoubt {
        /// Target `JobId`.
        job: JobId,
    },
    /// Worker reconciled an `InDoubt` `Job` back into `Running` (`ReconcileRunning`).
    Reconciled {
        /// Target `JobId`.
        job: JobId,
    },
    /// Worker or policy supplied typed [`RetrySafetyEvidence`] for an `InDoubt` `Job`.
    RetryEvidence {
        /// Target `JobId`.
        job: JobId,
        /// Typed retry-authorization attestation.
        evidence: RetrySafetyEvidence,
    },
    /// Worker observed an active cooperative cancellation signal correlated with the
    /// persisted `Fact::CancelRequested` `EventId` (`AcknowledgeCancel`).
    CancelAcknowledged {
        /// Target `JobId`.
        job: JobId,
        /// `EventId` of the `Fact::CancelRequested` signal delivered via
        /// [`WorkerPort::send_cancel`].
        cancel_event: EventId,
    },
    /// Worker finished the `Job` successfully with outcome tag, context delta, and optional expansion.
    Succeeded {
        /// Target `JobId`.
        job: JobId,
        /// Output outcome `GuardTag`.
        outcome: GuardTag,
        /// Context items appended to the `Job`'s derived `Dependency` `Context`.
        context_delta: Vec<Item>,
        /// Optional child `WorkflowNet` expansion awaiting `AdmitSplice`.
        expansion: Option<ExpansionProposal>,
    },
    /// The worker explicitly answered that it did not complete the job. This records
    /// the same capability failure as before, with a distinct durable report digest.
    NotDone {
        /// Target `JobId`.
        job: JobId,
    },
    /// Worker terminated the `Job` without emitting data tokens (`ReportFailure`).
    Failed {
        /// Target `JobId`.
        job: JobId,
        /// Non-success failure classification.
        reason: FailureKind,
    },
    /// Resurfaced late notification from a terminal predecessor `Job` (`RecordLateNotification`).
    ///
    /// If the coordinator crashes after persisting an unsequenced late notification and before
    /// acknowledging it, recovery can record it a second time against the late-notification
    /// limits because equal text does not distinguish repeated notifications.
    LateNotification {
        /// Terminal predecessor `JobId`.
        job: JobId,
        /// Diagnostic detail recorded without mutating any `Marking`.
        detail: String,
    },
}

impl<Item> WorkerReport<Item> {
    /// Return the target [`JobId`] carried by this [`WorkerReport`].
    #[inline]
    #[must_use]
    pub const fn job_id(&self) -> JobId {
        match self {
            Self::Started { job }
            | Self::InDoubt { job }
            | Self::Reconciled { job }
            | Self::RetryEvidence { job, .. }
            | Self::CancelAcknowledged { job, .. }
            | Self::Succeeded { job, .. }
            | Self::NotDone { job }
            | Self::Failed { job, .. }
            | Self::LateNotification { job, .. } => *job,
        }
    }

    /// Return `true` when this report carries a terminal job outcome (`Succeeded`, `NotDone` or `Failed`).
    #[inline]
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Succeeded { .. } | Self::NotDone { .. } | Self::Failed { .. })
    }
}

/// Non-blocking injectable execution boundary for atomic `Job`s.
///
/// Every method is explicitly required with zero fail-open defaults so forwarding
/// wrappers (`OrderedWorkerPort`, adapters, and simulation decorators) cannot
/// silently drop ownership, deadline, clock, cancellation, sequencing, or session
/// binding semantics.
pub trait WorkerPort<Item> {
    /// Dispatch a submitted `Job` to the worker implementation.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] if the worker refuses the dispatch.
    fn dispatch(&mut self, job: DispatchedJob<Item>) -> Result<(), WorkerError>;

    /// Dispatch a submitted `Job` with the operator guidance for it, in queue order.
    ///
    /// `Coordinator` dispatches only through this method. A worker that consumes steering
    /// guidance overrides this so guidance stays attached to the dispatched `Job` (and is
    /// never leaked when dispatch fails), and a forwarding wrapper must forward it.
    ///
    /// Defaults to [`Self::deliver_steering_guidance`], when `guidance` is non-empty,
    /// followed by [`Self::dispatch`].
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] if the worker refuses the dispatch.
    fn dispatch_with_guidance(
        &mut self,
        job: DispatchedJob<Item>,
        guidance: &[SteeringGuidance],
    ) -> Result<(), WorkerError> {
        if !guidance.is_empty() {
            self.deliver_steering_guidance(job.job_id, guidance);
        }
        self.dispatch(job)
    }

    /// Deliver a typed [`CancelSignal`] to a previously submitted `Job`.
    ///
    /// Workers acknowledging [`CancelSignal::Requested`] must echo the exact
    /// `EventId` in [`WorkerReport::CancelAcknowledged`].
    fn send_cancel(&mut self, job: JobId, signal: CancelSignal);

    /// Poll the next buffered [`WorkerReport`], if any is ready.
    #[must_use]
    fn poll_report(&mut self) -> Option<WorkerReport<Item>>;

    /// Poll the next buffered [`WorkerReport`] without discarding it until
    /// [`Self::acknowledge_report`] confirms that the report is settled.
    #[must_use]
    fn poll_durable_report(&mut self) -> Option<WorkerReport<Item>>;

    /// Poll the next monotonic per-job [`SequencedWorkerReport`] when this worker
    /// emits sequenced reports for an enclosing [`OrderedWorkerPort`], or return
    /// `None` when this worker is unsequenced or has no ready report.
    #[must_use]
    fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<Item>>;

    /// Acknowledge that the currently delivered [`WorkerReport`] for `job` is settled
    /// (durably persisted, permanently refused, or intentionally dropped via
    /// [`crate::TickOutcome::ReportDropped`]), allowing the worker to retire it.
    ///
    /// Unknown or already-acknowledged `JobId`s must be treated as a safe no-op.
    fn acknowledge_report(&mut self, job: JobId);

    /// Return any already-delivered unacknowledged [`WorkerReport`] retained by
    /// this worker without executing queued work or mutating internal state.
    ///
    /// Retaining durable workers return their buffered unacknowledged report so
    /// `Coordinator::recover` and direct coordinator commands preserve report
    /// ordering ahead of lifecycle mutations.
    #[must_use]
    fn unacknowledged_report(&self) -> Option<WorkerReport<Item>>;

    /// Return the [`JobReportSeq`] of the currently unacknowledged report when
    /// this worker tracks monotonic per-job report sequences.
    #[must_use]
    fn unacknowledged_report_seq(&self) -> Option<JobReportSeq>;

    /// Report whether this worker currently holds in-flight execution state or an
    /// unacknowledged report for `job`.
    #[must_use]
    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership;

    /// Return the durable wall-clock deadline that will apply to a newly
    /// submitted `Job` described by `target`, or `None` when this worker
    /// enforces no bounded deadline for that job (such as a synthetic
    /// in-process routing step).
    #[must_use]
    fn next_job_deadline(&self, target: JobDeadlineTarget) -> Option<EpochMillis>;

    /// Return the explicit [`ProducerProvenance`] classifying whether `job` executes
    /// through an external producer (supplying standing instruction bytes and rendered
    /// outbound prompt bytes to persist in [`crate::ArtifactStore`]) or executes
    /// synthetically/locally without external producer artifacts.
    #[must_use]
    fn producer_provenance(&self, job: &DispatchedJob<Item>) -> ProducerProvenance;

    /// Return the [`ProducerProvenance`] of `job` when `guidance` will be delivered
    /// with it through [`Self::dispatch_with_guidance`].
    ///
    /// Defaults to [`Self::producer_provenance`], which matches workers that ignore
    /// steering guidance. A worker that incorporates steering guidance into its prompt
    /// must override this, and a forwarding wrapper must forward it.
    #[must_use]
    fn steered_producer_provenance(
        &self,
        job: &DispatchedJob<Item>,
        _guidance: &[SteeringGuidance],
    ) -> ProducerProvenance {
        self.producer_provenance(job)
    }

    /// Return this worker's current wall-clock timestamp for evaluating
    /// recorded durable `Job` deadlines, or `None` when this worker has no
    /// wall-clock source.
    #[must_use]
    fn current_epoch_millis(&self) -> Option<EpochMillis>;

    /// Return the durable [`SessionBinding`] currently bound to this worker port, if any.
    ///
    /// Retaining or stateful workers must track their binding with
    /// [`crate::WorkerSessionSlot`] or [`WorkerSessionContextSlot`] so `Coordinator`
    /// rejects cross-`Session` reuse before polling, cancelling, or acknowledging
    /// retained work.
    #[must_use]
    fn session_binding(&self) -> Option<SessionBinding>;

    /// Classify whether this worker currently holds any dispatched, queued,
    /// in-flight, or unacknowledged work.
    #[must_use]
    fn retention_state(&self) -> WorkerRetentionState;

    /// Verify without mutating state whether this worker is compatible with `expected`.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerSessionError::DirtyUnbound`] when unbound with retained
    /// work, or [`WorkerSessionError::AlreadyBound`] when bound to a different
    /// [`SessionBinding`].
    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError>;

    /// Bind this worker port to `binding` on first clean attachment, or verify
    /// that it already matches `binding`.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerSessionError::DirtyUnbound`] when unbound with retained
    /// work, or [`WorkerSessionError::AlreadyBound`] when already bound to a
    /// different [`SessionBinding`].
    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError>;

    /// Return the exact initial [`Context`] of the `Session` currently bound to
    /// this worker port, if recorded.
    #[must_use]
    fn session_initial_context(&self) -> Option<&Context<Item>>;

    /// Verify without mutating state whether this worker is compatible with
    /// `expected` and the exact `initial_context` of that `Session`.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerSessionError::DirtyUnbound`] when unbound with retained
    /// work, or [`WorkerSessionError::AlreadyBound`] when bound to a different
    /// [`SessionBinding`] or distinct initial [`Context`].
    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<Item>,
    ) -> Result<(), WorkerSessionError>
    where
        Item: PartialEq;

    /// Bind this worker port to `(binding, initial_context)` on first clean
    /// attachment, or verify that both already match identically.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerSessionError::DirtyUnbound`] when unbound with retained
    /// work, or [`WorkerSessionError::AlreadyBound`] when already bound to a
    /// different [`SessionBinding`] or distinct initial [`Context`].
    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<Item>,
    ) -> Result<(), WorkerSessionError>
    where
        Item: PartialEq;

    /// Restore the durable per-job [`JobReportCursor`] during recovery
    /// for a previously dispatched `Job`.
    fn restore_job_report_cursor(&mut self, job: JobId, cursor: JobReportCursor);

    /// Receive bounded operator [`SteeringGuidance`] queued on `Coordinator`
    /// immediately before [`Self::dispatch`] is called for `job`.
    fn deliver_steering_guidance(&mut self, job: JobId, guidance: &[SteeringGuidance]);
}

/// Maximum out-of-order future [`SequencedWorkerReport`]s buffered per `Job` while
/// waiting for earlier sequence numbers to arrive.
pub const MAX_OUT_OF_ORDER_REPORTS_PER_JOB: usize = 16;

/// One [`WorkerReport`] tagged with its monotonic per-job [`JobReportSeq`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct SequencedWorkerReport<Item> {
    /// Monotonic 1-based sequence number within `report.job_id()`.
    pub seq: JobReportSeq,
    /// Underlying [`WorkerReport`] payload.
    pub report: WorkerReport<Item>,
}

/// Typed error returned when enqueueing an invalid or overflowing [`SequencedWorkerReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum ReportOrderError {
    /// Target `JobId` has not been dispatched or restored into this orderer yet.
    #[error("worker report rejected for undispatched job {}", .job.as_u64())]
    UndispatchedJob {
        /// Undispatched target `JobId`.
        job: JobId,
    },
    /// Received sequence number is strictly less than the next expected sequence for `job`.
    #[error(
        "stale worker report sequence {} for job {} (expected >= {})",
        .received.as_u64(),
        .job.as_u64(),
        .expected.as_u64()
    )]
    StaleReportSeq {
        /// Target `JobId`.
        job: JobId,
        /// Next expected [`JobReportSeq`].
        expected: JobReportSeq,
        /// Rejected stale [`JobReportSeq`].
        received: JobReportSeq,
    },
    /// Received future sequence number is already buffered for `job`.
    #[error(
        "duplicate buffered worker report sequence {} for job {}",
        .seq.as_u64(),
        .job.as_u64()
    )]
    DuplicateBufferedSeq {
        /// Target `JobId`.
        job: JobId,
        /// Duplicate buffered [`JobReportSeq`].
        seq: JobReportSeq,
    },
    /// Per-job out-of-order buffer reached [`MAX_OUT_OF_ORDER_REPORTS_PER_JOB`].
    #[error(
        "out-of-order worker report buffer limit ({max}) exceeded for job {}",
        .job.as_u64()
    )]
    BufferLimitExceeded {
        /// Target `JobId`.
        job: JobId,
        /// Maximum buffered out-of-order reports per `Job`.
        max: usize,
    },
    /// Per-job sequence counter reached [`JobReportSeq::MAX`] and cannot advance further.
    #[error("worker report sequence space exhausted for job {}", .job.as_u64())]
    SequenceExhausted {
        /// Target `JobId`.
        job: JobId,
    },
}

/// Classify [`WorkerRetentionState`] from whether a worker retains an unacknowledged report.
#[inline]
#[must_use]
pub const fn retention_state_from_unacknowledged(has_unacknowledged: bool) -> WorkerRetentionState {
    if has_unacknowledged {
        WorkerRetentionState::RetainingWork
    } else {
        WorkerRetentionState::Clean
    }
}

/// Verify session binding compatibility from explicit `binding` and `retention` state.
///
/// # Errors
///
/// Returns [`WorkerSessionError::DirtyUnbound`] when unbound with retained work,
/// or [`WorkerSessionError::AlreadyBound`] when bound to a different [`SessionBinding`].
pub fn verify_worker_session_binding(
    binding: Option<SessionBinding>,
    retention: WorkerRetentionState,
    expected: SessionBinding,
) -> Result<(), WorkerSessionError> {
    match binding {
        Some(actual) if actual == expected => Ok(()),
        Some(actual) => Err(WorkerSessionError::AlreadyBound(actual)),
        None if retention.has_retained_work() => Err(WorkerSessionError::DirtyUnbound),
        None => Ok(()),
    }
}

/// Combine a [`verify_worker_session_binding`] result with an explicit initial-context match check.
///
/// # Errors
///
/// Propagates `binding_result`, or returns [`WorkerSessionError::AlreadyBound`]
/// when `context_matches` is `false`.
pub fn verify_worker_session_context_match(
    binding_result: Result<(), WorkerSessionError>,
    current_binding: Option<SessionBinding>,
    context_matches: bool,
    expected: SessionBinding,
) -> Result<(), WorkerSessionError> {
    binding_result?;
    if !context_matches {
        return Err(WorkerSessionError::AlreadyBound(current_binding.unwrap_or(expected)));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct JobOrderState<Item> {
    next_expected: Option<JobReportSeq>,
    last_acknowledged: Option<JobReportSeq>,
    buffered: BTreeMap<JobReportSeq, WorkerReport<Item>>,
}

impl<Item> Default for JobOrderState<Item> {
    fn default() -> Self {
        Self {
            next_expected: Some(JobReportSeq::INITIAL),
            last_acknowledged: None,
            buffered: BTreeMap::new(),
        }
    }
}

/// Bounded durable per-job reorder buffer guaranteeing strict monotonic delivery
/// (`1, 2, 3, ...`) for every `Job`.
///
/// Prevents a valid `Succeeded(seq=2)` report arriving before `Started(seq=1)`
/// from being refused and stranding the workflow while bounding buffered
/// out-of-order reports per `Job` to [`MAX_OUT_OF_ORDER_REPORTS_PER_JOB`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerJobReportOrderer<Item> {
    per_job: BTreeMap<JobId, JobOrderState<Item>>,
    ready: VecDeque<SequencedWorkerReport<Item>>,
    unacknowledged: Option<SequencedWorkerReport<Item>>,
}

impl<Item> Default for PerJobReportOrderer<Item> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Item> PerJobReportOrderer<Item> {
    /// Create an empty [`PerJobReportOrderer`].
    #[must_use]
    pub const fn new() -> Self {
        Self { per_job: BTreeMap::new(), ready: VecDeque::new(), unacknowledged: None }
    }

    /// Register a dispatched `JobId` so sequenced reports for `job` are accepted
    /// starting at [`JobReportSeq::INITIAL`].
    ///
    /// Calling `register_job` for an already tracked `JobId` is an idempotent no-op.
    pub fn register_job(&mut self, job: JobId) {
        let _ = self.per_job.entry(job).or_default();
    }

    /// Restore a previously dispatched `JobId` and monotonically advance its next
    /// expected sequence cursor to at least `next_expected`.
    ///
    /// Never rewinds an orderer whose cursor is already ahead of `next_expected`.
    /// Retires any consumed reports (`seq < next_expected`) for `job` across the
    /// unacknowledged slot, durable ready queue, and out-of-order buffer, then
    /// releases any out-of-order buffered reports now contiguous with
    /// `next_expected` into the durable ready queue in ascending sequence order.
    pub fn restore_job(&mut self, job: JobId, next_expected: JobReportSeq) {
        self.restore_job_cursor(job, JobReportCursor::Next(next_expected));
    }

    /// Restore a previously dispatched `JobId` and monotonically advance its durable
    /// [`JobReportCursor`] (including [`JobReportCursor::Exhausted`] after consuming
    /// [`JobReportSeq::MAX`]).
    ///
    /// Avoids scanning the durable ready queue when `job` has already acknowledged
    /// every sequence covered by `cursor` and its expected cursor is already at or
    /// past `cursor`, keeping ordinary acknowledgement paths `O(1)`.
    pub fn restore_job_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
        let already_covered = self.per_job.get(&job).is_some_and(|state| {
            let ack_covers = match state.last_acknowledged {
                Some(last) => JobReportCursor::after_consumed(last) >= cursor,
                None => cursor == JobReportCursor::INITIAL,
            };
            let next_covers = match state.next_expected {
                Some(next) => JobReportCursor::Next(next) >= cursor,
                None => true,
            };
            ack_covers && next_covers
        });
        if already_covered {
            return;
        }

        if self
            .unacknowledged
            .as_ref()
            .is_some_and(|entry| entry.report.job_id() == job && cursor.is_consumed(entry.seq))
        {
            self.unacknowledged = None;
        }
        self.ready.retain(|entry| entry.report.job_id() != job || !cursor.is_consumed(entry.seq));
        let state = self.per_job.entry(job).or_default();
        match cursor {
            JobReportCursor::Next(next_expected) => {
                if let Some(prev) =
                    JobReportSeq::try_from_u64(next_expected.as_u64().saturating_sub(1))
                {
                    state.last_acknowledged =
                        Some(state.last_acknowledged.map_or(prev, |cur| cur.max(prev)));
                }
                let Some(current) = state.next_expected else {
                    return;
                };
                if next_expected <= current {
                    return;
                }
                state.buffered.retain(|&seq, _| seq >= next_expected);
                let mut next_cursor = Some(next_expected);
                while let Some(next_seq) = next_cursor {
                    if let Some(buffered_report) = state.buffered.remove(&next_seq) {
                        self.ready.push_back(SequencedWorkerReport {
                            seq: next_seq,
                            report: buffered_report,
                        });
                        next_cursor = next_seq.next();
                    } else {
                        break;
                    }
                }
                state.next_expected = next_cursor;
            }
            JobReportCursor::Exhausted => {
                state.last_acknowledged = Some(JobReportSeq::MAX);
                state.buffered.clear();
                state.next_expected = None;
            }
        }
    }

    /// Return `true` when `job` has been registered via dispatch or recovery restoration.
    #[must_use]
    pub fn is_job_tracked(&self, job: JobId) -> bool {
        self.per_job.contains_key(&job)
    }

    /// Return `true` when at least one `JobId` has been registered in this orderer.
    #[must_use]
    pub fn has_tracked_jobs(&self) -> bool {
        !self.per_job.is_empty()
    }

    /// Return the highest [`JobReportSeq`] acknowledged for `job`, if any.
    #[must_use]
    pub fn last_acknowledged_seq(&self, job: JobId) -> Option<JobReportSeq> {
        self.per_job.get(&job).and_then(|state| state.last_acknowledged)
    }

    /// Enqueue one [`SequencedWorkerReport`], releasing it (and any newly contiguous
    /// buffered reports) into the durable ready queue in strict ascending sequence order.
    ///
    /// # Errors
    ///
    /// Returns [`ReportOrderError::UndispatchedJob`], [`ReportOrderError::SequenceExhausted`],
    /// [`ReportOrderError::StaleReportSeq`], [`ReportOrderError::DuplicateBufferedSeq`], or
    /// [`ReportOrderError::BufferLimitExceeded`].
    pub fn enqueue(
        &mut self,
        sequenced: SequencedWorkerReport<Item>,
    ) -> Result<(), ReportOrderError> {
        let job = sequenced.report.job_id();
        let Some(state) = self.per_job.get_mut(&job) else {
            return Err(ReportOrderError::UndispatchedJob { job });
        };
        let Some(expected) = state.next_expected else {
            return Err(ReportOrderError::SequenceExhausted { job });
        };
        match check_report_seq(expected, sequenced.seq) {
            ReportSeqDisposition::InOrder => {
                self.ready.push_back(sequenced);
                let mut cursor = expected.next();
                while let Some(next_seq) = cursor {
                    if let Some(buffered_report) = state.buffered.remove(&next_seq) {
                        self.ready.push_back(SequencedWorkerReport {
                            seq: next_seq,
                            report: buffered_report,
                        });
                        cursor = next_seq.next();
                    } else {
                        break;
                    }
                }
                state.next_expected = cursor;
                Ok(())
            }
            ReportSeqDisposition::OutOfOrderFuture => {
                if state.buffered.contains_key(&sequenced.seq) {
                    return Err(ReportOrderError::DuplicateBufferedSeq { job, seq: sequenced.seq });
                }
                if state.buffered.len() >= MAX_OUT_OF_ORDER_REPORTS_PER_JOB {
                    return Err(ReportOrderError::BufferLimitExceeded {
                        job,
                        max: MAX_OUT_OF_ORDER_REPORTS_PER_JOB,
                    });
                }
                drop(state.buffered.insert(sequenced.seq, sequenced.report));
                Ok(())
            }
            ReportSeqDisposition::StaleOrDuplicate => {
                Err(ReportOrderError::StaleReportSeq { job, expected, received: sequenced.seq })
            }
        }
    }

    /// Poll the next contiguous report durably, retaining it until [`Self::acknowledge`].
    #[must_use]
    pub fn poll_durable(&mut self) -> Option<WorkerReport<Item>>
    where
        Item: Clone,
    {
        if let Some(existing) = &self.unacknowledged {
            return Some(existing.report.clone());
        }
        let next = self.ready.pop_front()?;
        let out = next.report.clone();
        self.unacknowledged = Some(next);
        Some(out)
    }

    /// Poll and immediately acknowledge the next contiguous [`SequencedWorkerReport`].
    #[must_use]
    pub fn poll_sequenced(&mut self) -> Option<SequencedWorkerReport<Item>> {
        let entry = self.unacknowledged.take().or_else(|| self.ready.pop_front())?;
        let job = entry.report.job_id();
        let _ =
            self.per_job.entry(job).and_modify(|state| state.last_acknowledged = Some(entry.seq));
        Some(entry)
    }

    /// Acknowledge and retire the currently delivered report when it belongs to `job`.
    pub fn acknowledge(&mut self, job: JobId) {
        if let Some(retired) = self.unacknowledged.take_if(|entry| entry.report.job_id() == job) {
            let _ = self
                .per_job
                .entry(job)
                .and_modify(|state| state.last_acknowledged = Some(retired.seq));
        }
    }

    /// Peek at the currently unacknowledged report, if any.
    #[must_use]
    pub fn unacknowledged_report(&self) -> Option<WorkerReport<Item>>
    where
        Item: Clone,
    {
        self.unacknowledged.as_ref().map(|entry| entry.report.clone())
    }

    /// Return the [`JobReportSeq`] of the currently unacknowledged report, if any.
    #[must_use]
    pub fn unacknowledged_seq(&self) -> Option<JobReportSeq> {
        self.unacknowledged.as_ref().map(|entry| entry.seq)
    }

    /// Return the next expected [`JobReportSeq`] for `job`, or `None` if `job` is
    /// untracked or its sequence space is exhausted.
    #[must_use]
    pub fn next_expected_seq(&self, job: JobId) -> Option<JobReportSeq> {
        self.per_job.get(&job).and_then(|state| state.next_expected)
    }

    /// Return the number of out-of-order future reports currently buffered for `job`.
    #[must_use]
    pub fn buffered_out_of_order_len(&self, job: JobId) -> usize {
        self.per_job.get(&job).map_or(0, |state| state.buffered.len())
    }

    /// Return `true` when any unacknowledged, ready, or out-of-order report is held for `job`.
    #[must_use]
    pub fn has_pending_for_job(&self, job: JobId) -> bool {
        self.unacknowledged.as_ref().is_some_and(|entry| entry.report.job_id() == job)
            || self.ready.iter().any(|entry| entry.report.job_id() == job)
            || self.per_job.get(&job).is_some_and(|state| !state.buffered.is_empty())
    }

    /// Return `true` when an unacknowledged or contiguous ready report is queued.
    #[must_use]
    pub fn has_ready_or_unacknowledged(&self) -> bool {
        self.unacknowledged.is_some() || !self.ready.is_empty()
    }

    /// Return `true` when any unacknowledged, ready, or out-of-order report is held for any `Job`.
    #[must_use]
    pub fn has_any_pending(&self) -> bool {
        self.unacknowledged.is_some()
            || !self.ready.is_empty()
            || self.per_job.values().any(|state| !state.buffered.is_empty())
    }
}

/// Per-job monotonic sequence emitter for adapters feeding [`OrderedWorkerPort`].
///
/// Tracks the next [`JobReportSeq`] for each active `Job`, honors durable
/// [`JobReportCursor`] restoration across crash recovery, and prunes
/// sequence state once a terminal report is emitted so memory remains
/// bounded by active jobs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobReportSequencer {
    next_seq: BTreeMap<JobId, Option<JobReportSeq>>,
}

impl JobReportSequencer {
    /// Construct an empty [`JobReportSequencer`].
    #[must_use]
    pub const fn new() -> Self {
        Self { next_seq: BTreeMap::new() }
    }

    /// Register `job` at [`JobReportSeq::INITIAL`] unless a higher durable cursor
    /// was already restored via [`Self::restore_cursor`].
    pub fn register_job(&mut self, job: JobId) {
        let _ = self.next_seq.entry(job).or_insert(Some(JobReportSeq::INITIAL));
    }

    /// Monotonically advance `job`'s next sequence floor to at least `cursor`
    /// (including [`JobReportCursor::Exhausted`]).
    pub fn restore_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
        let next = match (self.next_seq.get(&job).copied(), cursor) {
            (_, JobReportCursor::Exhausted) | (Some(None), JobReportCursor::Next(_)) => None,
            (Some(Some(current)), JobReportCursor::Next(restored)) => Some(current.max(restored)),
            (None, JobReportCursor::Next(restored)) => Some(restored),
        };
        let _ = self.next_seq.insert(job, next);
    }

    /// Allocate and advance the next [`JobReportSeq`] for `job`.
    ///
    /// When `is_terminal` is `true`, prunes the entry for `job` after emitting
    /// its final sequence number so completed jobs do not accumulate unbounded
    /// sequencer state. Returns `None` if `job`'s cursor is exhausted.
    #[must_use]
    pub fn next_seq(&mut self, job: JobId, is_terminal: bool) -> Option<JobReportSeq> {
        let current = self.next_seq.get(&job).copied().unwrap_or(Some(JobReportSeq::INITIAL))?;
        if is_terminal {
            let _ = self.next_seq.remove(&job);
        } else {
            let _ = self.next_seq.insert(job, current.next());
        }
        Some(current)
    }

    /// Return the next sequence number scheduled for `job`, if tracked and not exhausted.
    #[must_use]
    pub fn next_expected(&self, job: JobId) -> Option<JobReportSeq> {
        self.next_seq.get(&job).copied().flatten()
    }

    /// Return `true` when no active jobs are tracked in this sequencer.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.next_seq.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainSequencedAction {
    Stop,
    AckAndContinue,
}

const fn classify_drain_enqueue_outcome(
    result: Result<(), ReportOrderError>,
    has_ready_or_unacknowledged: bool,
) -> DrainSequencedAction {
    match result {
        Ok(()) if has_ready_or_unacknowledged => DrainSequencedAction::Stop,
        Ok(())
        | Err(
            ReportOrderError::StaleReportSeq { .. } | ReportOrderError::DuplicateBufferedSeq { .. },
        ) => DrainSequencedAction::AckAndContinue,
        Err(
            ReportOrderError::UndispatchedJob { .. }
            | ReportOrderError::SequenceExhausted { .. }
            | ReportOrderError::BufferLimitExceeded { .. },
        ) => DrainSequencedAction::Stop,
    }
}

/// Write-once durable session identity slot pairing [`WorkerSessionSlot`] with
/// the exact initial [`Context<Item>`] of the bound `Session`.
///
/// Prevents hash-colliding initial [`Context`] values with identical
/// [`SessionBinding`] digests from transferring retained worker reports across
/// distinct `Session`s at the worker attachment boundary (`@RT-22`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerSessionContextSlot<Item> {
    session: WorkerSessionSlot,
    initial_context: Option<Context<Item>>,
}

impl<Item> Default for WorkerSessionContextSlot<Item> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Item> WorkerSessionContextSlot<Item> {
    /// Construct an unbound [`WorkerSessionContextSlot`].
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { session: WorkerSessionSlot::new(), initial_context: None }
    }

    /// Return the currently bound [`SessionBinding`], if any.
    #[inline]
    #[must_use]
    pub const fn binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    /// Borrow the bound initial [`Context`], if recorded.
    #[inline]
    #[must_use]
    pub const fn initial_context(&self) -> Option<&Context<Item>> {
        self.initial_context.as_ref()
    }

    /// Verify without mutating state whether this slot is compatible with
    /// `(expected, initial_context)` given `retention`.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerSessionError::DirtyUnbound`] when unbound with retained
    /// work, or [`WorkerSessionError::AlreadyBound`] when bound to a different
    /// [`SessionBinding`], a different initial [`Context`], or a legacy binding
    /// without initial context while retaining work.
    pub fn verify_with_state(
        &self,
        expected: SessionBinding,
        initial_context: &Context<Item>,
        retention: WorkerRetentionState,
    ) -> Result<(), WorkerSessionError>
    where
        Item: PartialEq,
    {
        match (self.session.binding(), self.initial_context.as_ref()) {
            (Some(actual), Some(bound_ctx)) => {
                if actual == expected && bound_ctx == initial_context {
                    Ok(())
                } else {
                    Err(WorkerSessionError::AlreadyBound(actual))
                }
            }
            (Some(actual), None) => {
                if actual != expected || retention.has_retained_work() {
                    Err(WorkerSessionError::AlreadyBound(actual))
                } else {
                    Ok(())
                }
            }
            (None, _) => {
                if retention.has_retained_work() {
                    Err(WorkerSessionError::DirtyUnbound)
                } else {
                    Ok(())
                }
            }
        }
    }

    /// Bind once to `(expected, initial_context)` when clean, succeeding
    /// idempotently when both already match and failing closed otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerSessionError::DirtyUnbound`] when unbound with retained
    /// work, or [`WorkerSessionError::AlreadyBound`] when already bound to a
    /// different `Session` or initial [`Context`].
    pub fn bind_or_verify_with_state(
        &mut self,
        expected: SessionBinding,
        initial_context: &Context<Item>,
        retention: WorkerRetentionState,
    ) -> Result<(), WorkerSessionError>
    where
        Item: Clone + PartialEq,
    {
        self.verify_with_state(expected, initial_context, retention)?;
        if self.session.binding().is_none() {
            let _ = self.session.bind_or_verify_with_state(expected, retention);
        }
        if self.initial_context.is_none() {
            self.initial_context = Some(initial_context.clone());
        }
        Ok(())
    }

    /// Bind or verify only the digest [`SessionBinding`] for legacy callers.
    ///
    /// # Errors
    ///
    /// Propagates [`WorkerSessionError`] from [`WorkerSessionSlot::bind_or_verify_with_state`].
    pub fn bind_or_verify_binding_with_state(
        &mut self,
        expected: SessionBinding,
        retention: WorkerRetentionState,
    ) -> Result<(), WorkerSessionError> {
        self.session.bind_or_verify_with_state(expected, retention)
    }
}

/// [`WorkerPort`] decorator enforcing monotonic per-job report delivery via
/// [`PerJobReportOrderer`] while preserving durable ownership and retention state
/// across crash recovery.
///
/// Sequence numbers belong to the `Job`, not to one worker instance. The first
/// numbered report of a `Job` carries sequence number `1` even when an unnumbered
/// worker reported earlier transitions on that `Job`. A numbered worker that takes
/// over after earlier numbered reports continues after the last consumed number;
/// repeating already-consumed numbers drops held reports at recovery or swap and
/// rejects later submissions with [`ReportOrderError::StaleReportSeq`] or
/// [`ReportOrderError::SequenceExhausted`]. When the log shows another report used
/// the sequence number of a held report, a tick reports
/// [`crate::TickOutcome::ReportDropped`] (or [`crate::RuntimeError::CancelTerminalOverdue`]
/// if a cancellation wait is overdue), and updates the worker cursor only on that tick.
#[derive(Debug, Clone)]
pub struct OrderedWorkerPort<W, Item> {
    inner: W,
    orderer: PerJobReportOrderer<Item>,
    session: WorkerSessionContextSlot<Item>,
}

impl<W, Item> OrderedWorkerPort<W, Item> {
    /// Wrap `inner` with an empty [`PerJobReportOrderer`].
    #[must_use]
    pub const fn new(inner: W) -> Self {
        Self {
            inner,
            orderer: PerJobReportOrderer::new(),
            session: WorkerSessionContextSlot::new(),
        }
    }

    /// Borrow the wrapped [`WorkerPort`].
    #[inline]
    #[must_use]
    pub const fn inner(&self) -> &W {
        &self.inner
    }

    /// Mutably borrow the wrapped [`WorkerPort`].
    #[inline]
    pub const fn inner_mut(&mut self) -> &mut W {
        &mut self.inner
    }

    /// Unwrap the inner [`WorkerPort`].
    #[inline]
    #[must_use]
    pub fn into_inner(self) -> W {
        self.inner
    }

    /// Borrow the per-job [`PerJobReportOrderer`].
    #[inline]
    #[must_use]
    pub const fn orderer(&self) -> &PerJobReportOrderer<Item> {
        &self.orderer
    }

    /// Enqueue one [`SequencedWorkerReport`] into the per-job reorder guard.
    ///
    /// # Errors
    ///
    /// Propagates [`ReportOrderError`] from [`PerJobReportOrderer::enqueue`].
    pub fn enqueue_sequenced_report(
        &mut self,
        sequenced: SequencedWorkerReport<Item>,
    ) -> Result<(), ReportOrderError> {
        self.orderer.enqueue(sequenced)
    }

    /// Restore a previously dispatched `JobId` and advance its next expected sequence
    /// cursor to at least `next_expected`.
    pub fn restore_job_seq(&mut self, job: JobId, next_expected: JobReportSeq) {
        self.orderer.restore_job(job, next_expected);
    }

    /// Restore a previously dispatched `JobId` and monotonically advance its durable
    /// [`JobReportCursor`] (including [`JobReportCursor::Exhausted`]).
    pub fn restore_job_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
        self.orderer.restore_job_cursor(job, cursor);
    }

    fn is_orderer_dirty(&self) -> bool {
        self.orderer.has_any_pending() || self.orderer.has_tracked_jobs()
    }

    fn drain_inner_sequenced(&mut self)
    where
        W: WorkerPort<Item>,
    {
        if self.orderer.has_ready_or_unacknowledged() {
            return;
        }
        for _ in 0..=MAX_OUT_OF_ORDER_REPORTS_PER_JOB {
            let Some(sequenced) = self.inner.poll_sequenced_report() else {
                break;
            };
            let job = sequenced.report.job_id();
            let res = self.orderer.enqueue(sequenced);
            match classify_drain_enqueue_outcome(res, self.orderer.has_ready_or_unacknowledged()) {
                DrainSequencedAction::Stop => break,
                DrainSequencedAction::AckAndContinue => self.inner.acknowledge_report(job),
            }
        }
    }
}

impl<W, Item> WorkerPort<Item> for OrderedWorkerPort<W, Item>
where
    W: WorkerPort<Item>,
    Item: Clone,
{
    fn dispatch(&mut self, job: DispatchedJob<Item>) -> Result<(), WorkerError> {
        let job_id = job.job_id;
        self.inner.dispatch(job)?;
        self.orderer.register_job(job_id);
        Ok(())
    }

    fn dispatch_with_guidance(
        &mut self,
        job: DispatchedJob<Item>,
        guidance: &[SteeringGuidance],
    ) -> Result<(), WorkerError> {
        let job_id = job.job_id;
        self.inner.dispatch_with_guidance(job, guidance)?;
        self.orderer.register_job(job_id);
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId, signal: CancelSignal) {
        self.inner.send_cancel(job, signal);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<Item>> {
        self.drain_inner_sequenced();
        let report = self.orderer.poll_durable()?;
        let job = report.job_id();
        self.orderer.acknowledge(job);
        self.inner.acknowledge_report(job);
        Some(report)
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<Item>> {
        self.drain_inner_sequenced();
        self.orderer.poll_durable()
    }

    fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<Item>> {
        self.drain_inner_sequenced();
        let sequenced = self.orderer.poll_sequenced()?;
        self.inner.acknowledge_report(sequenced.report.job_id());
        Some(sequenced)
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.orderer.acknowledge(job);
        self.inner.acknowledge_report(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<Item>> {
        self.orderer.unacknowledged_report()
    }

    fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
        self.orderer.unacknowledged_seq()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.orderer.has_pending_for_job(job) {
            WorkerJobOwnership::Owned
        } else {
            self.inner.job_ownership(job)
        }
    }

    fn next_job_deadline(&self, target: JobDeadlineTarget) -> Option<EpochMillis> {
        self.inner.next_job_deadline(target)
    }

    fn producer_provenance(&self, job: &DispatchedJob<Item>) -> ProducerProvenance {
        self.inner.producer_provenance(job)
    }

    fn steered_producer_provenance(
        &self,
        job: &DispatchedJob<Item>,
        guidance: &[SteeringGuidance],
    ) -> ProducerProvenance {
        self.inner.steered_producer_provenance(job, guidance)
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        self.inner.current_epoch_millis()
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        if let Some(binding) = self.session.binding() {
            return Some(binding);
        }
        if self.is_orderer_dirty() {
            return None;
        }
        self.inner.session_binding()
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        if let Some(own) = self.session.binding() {
            if own != expected {
                return Err(WorkerSessionError::AlreadyBound(own));
            }
        } else if self.is_orderer_dirty() {
            return Err(WorkerSessionError::DirtyUnbound);
        }
        self.inner.verify_session_binding(expected)
    }

    fn retention_state(&self) -> WorkerRetentionState {
        if self.is_orderer_dirty() {
            WorkerRetentionState::RetainingWork
        } else {
            self.inner.retention_state()
        }
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        if let Some(own) = self.session.binding() {
            if own != binding {
                return Err(WorkerSessionError::AlreadyBound(own));
            }
        } else if self.is_orderer_dirty() {
            return Err(WorkerSessionError::DirtyUnbound);
        }
        self.inner.bind_session(binding)?;
        self.session.bind_or_verify_binding_with_state(binding, WorkerRetentionState::Clean)
    }

    fn session_initial_context(&self) -> Option<&Context<Item>> {
        if let Some(ctx) = self.session.initial_context() {
            return Some(ctx);
        }
        if self.is_orderer_dirty() {
            return None;
        }
        self.inner.session_initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<Item>,
    ) -> Result<(), WorkerSessionError>
    where
        Item: PartialEq,
    {
        let own_retention = if self.is_orderer_dirty() {
            WorkerRetentionState::RetainingWork
        } else {
            WorkerRetentionState::Clean
        };
        self.session.verify_with_state(expected, initial_context, own_retention)?;
        self.inner.verify_session_binding_with_context(expected, initial_context)
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<Item>,
    ) -> Result<(), WorkerSessionError>
    where
        Item: PartialEq,
    {
        let own_retention = if self.is_orderer_dirty() {
            WorkerRetentionState::RetainingWork
        } else {
            WorkerRetentionState::Clean
        };
        self.session.verify_with_state(binding, initial_context, own_retention)?;
        self.inner.bind_session_with_context(binding, initial_context)?;
        self.session.bind_or_verify_with_state(binding, initial_context, own_retention)
    }

    fn restore_job_report_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
        self.orderer.restore_job_cursor(job, cursor);
        self.inner.restore_job_report_cursor(job, cursor);
    }

    fn deliver_steering_guidance(&mut self, job: JobId, guidance: &[SteeringGuidance]) {
        self.inner.deliver_steering_guidance(job, guidance);
    }
}

#[cfg(test)]
#[path = "../tests/unit/worker.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/worker.rs"]
mod proptests;
