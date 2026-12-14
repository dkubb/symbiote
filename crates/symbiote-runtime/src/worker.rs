//! Port 3 (`PatternCatalog` expansion bridge) and Port 4 (`WorkerPort`) contracts.

use core::fmt;
use std::collections::{BTreeMap, VecDeque};

use symbiote_atlas::{PatternCatalog, PatternId, PatternVersion};
use symbiote_context::EffectiveInput;
use symbiote_event_log::EventId;
use symbiote_kernel::{
    CapabilityId, EpochMillis, FailureKind, JobId, RetrySafetyEvidence, ScopeInstanceId,
};
use symbiote_petri::{GuardTag, TransitionId, WorkflowNet};

use crate::domain::{
    JobReportSeq, ReportSeqDisposition, SessionBinding, WorkerJobOwnership, WorkerRetentionState,
    WorkerSessionError, WorkerSessionSlot, check_report_seq,
};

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

impl ExpansionProposal {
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
        match self {
            Self::Inline(workflow) => Some(workflow.clone()),
            Self::PatternRef { id, version: Some(version) } => {
                catalog.get(id, *version).map(|pattern| pattern.workflow().clone())
            }
            Self::PatternRef { id, version: None } => {
                catalog.latest(id).map(|pattern| pattern.workflow().clone())
            }
        }
    }
}

/// Typed error returned when [`WorkerPort::dispatch`] cannot accept a [`DispatchedJob`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerError {
    /// Worker rejected the dispatched `Job` with a diagnostic explanation.
    DispatchRejected(String),
}

impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DispatchRejected(reason) => write!(f, "worker dispatch rejected: {reason}"),
        }
    }
}

impl core::error::Error for WorkerError {}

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
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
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

/// Non-blocking lifecycle report polled from [`WorkerPort::poll_report`].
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
    /// Worker observed an active cooperative cancellation signal (`AcknowledgeCancel`).
    CancelAcknowledged {
        /// Target `JobId`.
        job: JobId,
    },
    /// Worker observed an active cooperative cancellation signal correlated with the
    /// persisted `Fact::CancelRequested` `EventId` (`AcknowledgeCancel`).
    CancelAcknowledgedWithToken {
        /// Target `JobId`.
        job: JobId,
        /// `EventId` of the `Fact::CancelRequested` signal received via
        /// [`WorkerPort::send_cancel_with_token`].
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
    /// Worker terminated the `Job` without emitting data tokens (`ReportFailure`).
    Failed {
        /// Target `JobId`.
        job: JobId,
        /// Non-success failure classification.
        reason: FailureKind,
    },
    /// Resurfaced late notification from a terminal predecessor `Job` (`RecordLateNotification`).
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
            | Self::CancelAcknowledged { job }
            | Self::CancelAcknowledgedWithToken { job, .. }
            | Self::Succeeded { job, .. }
            | Self::Failed { job, .. }
            | Self::LateNotification { job, .. } => *job,
        }
    }
}

/// Non-blocking injectable execution boundary for atomic `Job`s.
///
/// Supports Deterministic Simulation Testing worlds, CLI adapters, and model
/// runners without coupling `symbiote-runtime` to any async runtime or network stack.
pub trait WorkerPort<Item> {
    /// Dispatch a submitted `Job` to the worker implementation.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] if the worker refuses the dispatch.
    fn dispatch(&mut self, job: DispatchedJob<Item>) -> Result<(), WorkerError>;

    /// Deliver a cooperative cancellation signal to a previously submitted `Job`.
    fn send_cancel(&mut self, job: JobId);

    /// Deliver a cooperative cancellation signal tagged with the persisted
    /// `Fact::CancelRequested` `EventId` so correlated workers can echo the exact
    /// token in [`WorkerReport::CancelAcknowledgedWithToken`].
    ///
    /// Defaults to forwarding to [`Self::send_cancel`].
    fn send_cancel_with_token(&mut self, job: JobId, _cancel_event: EventId) {
        self.send_cancel(job);
    }

    /// Return `true` when this worker enforces correlated cancellation tokens and
    /// uncorrelated [`WorkerReport::CancelAcknowledged`] reports must be refused.
    ///
    /// Defaults to `false` for legacy workers that emit [`WorkerReport::CancelAcknowledged`].
    #[must_use]
    fn requires_cancel_token(&self) -> bool {
        false
    }

    /// Poll the next buffered [`WorkerReport`], if any is ready.
    #[must_use]
    fn poll_report(&mut self) -> Option<WorkerReport<Item>>;

    /// Poll the next buffered [`WorkerReport`] without discarding it until
    /// [`Self::acknowledge_report`] confirms durable persistence or permanent refusal.
    ///
    /// Defaults to [`Self::poll_report`] for lightweight mocks that do not retain
    /// unacknowledged reports across coordinator restarts.
    #[must_use]
    fn poll_durable_report(&mut self) -> Option<WorkerReport<Item>> {
        self.poll_report()
    }

    /// Acknowledge that the currently delivered [`WorkerReport`] for `job` was
    /// durably persisted or permanently refused, allowing the worker to retire it.
    ///
    /// Unknown or already-acknowledged `JobId`s must be treated as a safe no-op.
    fn acknowledge_report(&mut self, _job: JobId) {}

    /// Return any already-delivered unacknowledged [`WorkerReport`] retained by
    /// this worker without executing queued work or mutating internal state.
    ///
    /// Retaining durable workers return their buffered unacknowledged report so
    /// `Coordinator::recover` and direct coordinator commands preserve report
    /// ordering ahead of lifecycle mutations.
    #[must_use]
    fn unacknowledged_report(&self) -> Option<WorkerReport<Item>> {
        None
    }

    /// Return the [`JobReportSeq`] of the currently unacknowledged report when
    /// this worker tracks monotonic per-job report sequences.
    ///
    /// Defaults to `None` for unsequenced workers; [`OrderedWorkerPort`] overrides
    /// this so `Coordinator` persists the exact consumed sequence cursor atomically
    /// across accepted facts, permanent refusals, and dropped capped reports.
    #[must_use]
    fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
        None
    }

    /// Report whether this worker currently holds in-flight execution state or an
    /// unacknowledged report for `job`.
    ///
    /// Defaults to [`WorkerJobOwnership::Unknown`] for stateless or non-retaining workers.
    #[must_use]
    fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
        WorkerJobOwnership::Unknown
    }

    /// Return the durable wall-clock deadline that will apply to a newly
    /// submitted `Job` described by `target`, or `None` when this worker
    /// enforces no bounded deadline for that job (such as a synthetic
    /// in-process routing step).
    #[must_use]
    fn next_job_deadline(&self, _target: JobDeadlineTarget) -> Option<EpochMillis> {
        None
    }

    /// Return this worker's current wall-clock timestamp for evaluating
    /// recorded durable `Job` deadlines, or `None` when this worker has no
    /// wall-clock source.
    #[must_use]
    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        None
    }

    /// Return the durable [`SessionBinding`] currently bound to this worker port, if any.
    ///
    /// Retaining or stateful workers must track their binding with
    /// [`crate::WorkerSessionSlot`] so `Coordinator` rejects cross-`Session` reuse
    /// before polling, cancelling, or acknowledging retained work.
    #[must_use]
    fn session_binding(&self) -> Option<SessionBinding> {
        None
    }

    /// Classify whether this worker currently holds any dispatched, queued,
    /// in-flight, or unacknowledged work.
    ///
    /// Retaining workers override this alongside [`Self::bind_session`] so
    /// `Coordinator` rejects a dirty unbound worker before mutating
    /// `EventLogStore` or binding a fresh `Session`.
    #[must_use]
    fn retention_state(&self) -> WorkerRetentionState {
        if self.unacknowledged_report().is_some() {
            WorkerRetentionState::RetainingWork
        } else {
            WorkerRetentionState::Clean
        }
    }

    /// Verify without mutating state whether this worker is compatible with `expected`.
    ///
    /// Defaults to checking [`Self::session_binding`] and [`Self::retention_state`];
    /// composite decorators such as [`OrderedWorkerPort`] override this to verify
    /// both their own retained session identity and their wrapped inner worker.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerSessionError::DirtyUnbound`] when unbound with retained
    /// work, or [`WorkerSessionError::AlreadyBound`] when bound to a different
    /// [`SessionBinding`].
    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        match self.session_binding() {
            Some(actual) if actual == expected => Ok(()),
            Some(actual) => Err(WorkerSessionError::AlreadyBound(actual)),
            None if self.retention_state().has_retained_work() => {
                Err(WorkerSessionError::DirtyUnbound)
            }
            None => Ok(()),
        }
    }

    /// Bind this worker port to `binding` on first clean attachment, or verify
    /// that it already matches `binding`.
    ///
    /// Retaining or stateful workers must delegate to
    /// [`crate::WorkerSessionSlot::bind_or_verify_with_state`] so the first clean
    /// `Session` binds once, dirty unbound workers fail closed with
    /// [`WorkerSessionError::DirtyUnbound`], and any mismatched `Session` fails
    /// closed with [`WorkerSessionError::AlreadyBound`].
    ///
    /// # Errors
    ///
    /// Returns [`WorkerSessionError::DirtyUnbound`] when unbound with retained
    /// work, or [`WorkerSessionError::AlreadyBound`] when already bound to a
    /// different [`SessionBinding`].
    fn bind_session(&mut self, _binding: SessionBinding) -> Result<(), WorkerSessionError> {
        Ok(())
    }

    /// Restore the next expected per-job [`JobReportSeq`] cursor during recovery
    /// for a previously dispatched `Job`.
    ///
    /// Defaults to a no-op for unsequenced workers; [`OrderedWorkerPort`] overrides
    /// this so fresh wrappers reconstructed on recovery track dispatched jobs and
    /// advance past already-persisted worker reports.
    fn restore_job_report_cursor(&mut self, _job: JobId, _next_expected: JobReportSeq) {}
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReportOrderError {
    /// Target `JobId` has not been dispatched or restored into this orderer yet.
    UndispatchedJob {
        /// Undispatched target `JobId`.
        job: JobId,
    },
    /// Received sequence number is strictly less than the next expected sequence for `job`.
    StaleReportSeq {
        /// Target `JobId`.
        job: JobId,
        /// Next expected [`JobReportSeq`].
        expected: JobReportSeq,
        /// Rejected stale [`JobReportSeq`].
        received: JobReportSeq,
    },
    /// Received future sequence number is already buffered for `job`.
    DuplicateBufferedSeq {
        /// Target `JobId`.
        job: JobId,
        /// Duplicate buffered [`JobReportSeq`].
        seq: JobReportSeq,
    },
    /// Per-job out-of-order buffer reached [`MAX_OUT_OF_ORDER_REPORTS_PER_JOB`].
    BufferLimitExceeded {
        /// Target `JobId`.
        job: JobId,
        /// Maximum buffered out-of-order reports per `Job`.
        max: usize,
    },
    /// Per-job sequence counter reached [`JobReportSeq::MAX`] and cannot advance further.
    SequenceExhausted {
        /// Target `JobId`.
        job: JobId,
    },
}

impl fmt::Display for ReportOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UndispatchedJob { job } => {
                write!(f, "worker report rejected for undispatched job {}", job.as_u64())
            }
            Self::StaleReportSeq { job, expected, received } => write!(
                f,
                "stale worker report sequence {} for job {} (expected >= {})",
                received.as_u64(),
                job.as_u64(),
                expected.as_u64()
            ),
            Self::DuplicateBufferedSeq { job, seq } => write!(
                f,
                "duplicate buffered worker report sequence {} for job {}",
                seq.as_u64(),
                job.as_u64()
            ),
            Self::BufferLimitExceeded { job, max } => write!(
                f,
                "out-of-order worker report buffer limit ({max}) exceeded for job {}",
                job.as_u64()
            ),
            Self::SequenceExhausted { job } => {
                write!(f, "worker report sequence space exhausted for job {}", job.as_u64())
            }
        }
    }
}

impl core::error::Error for ReportOrderError {}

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
        if self
            .unacknowledged
            .as_ref()
            .is_some_and(|entry| entry.report.job_id() == job && entry.seq < next_expected)
        {
            self.unacknowledged = None;
        }
        self.ready.retain(|entry| entry.report.job_id() != job || entry.seq >= next_expected);
        let state = self.per_job.entry(job).or_default();
        if let Ok(prev) = JobReportSeq::try_new(next_expected.as_u64().saturating_sub(1)) {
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
        let mut cursor = Some(next_expected);
        while let Some(next_seq) = cursor {
            if let Some(buffered_report) = state.buffered.remove(&next_seq) {
                self.ready
                    .push_back(SequencedWorkerReport { seq: next_seq, report: buffered_report });
                cursor = next_seq.next();
            } else {
                break;
            }
        }
        state.next_expected = cursor;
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

    /// Acknowledge and retire the currently delivered report when it belongs to `job`.
    pub fn acknowledge(&mut self, job: JobId) {
        if self.unacknowledged.as_ref().is_some_and(|entry| entry.report.job_id() == job)
            && let Some(retired) = self.unacknowledged.take()
            && let Some(state) = self.per_job.get_mut(&job)
        {
            state.last_acknowledged = Some(retired.seq);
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

    /// Return `true` when any unacknowledged, ready, or out-of-order report is held for any `Job`.
    #[must_use]
    pub fn has_any_pending(&self) -> bool {
        self.unacknowledged.is_some()
            || !self.ready.is_empty()
            || self.per_job.values().any(|state| !state.buffered.is_empty())
    }
}

/// [`WorkerPort`] decorator enforcing monotonic per-job report delivery via
/// [`PerJobReportOrderer`] while preserving durable ownership and retention state
/// across crash recovery.
#[derive(Debug, Clone)]
pub struct OrderedWorkerPort<W, Item> {
    inner: W,
    orderer: PerJobReportOrderer<Item>,
    session: WorkerSessionSlot,
}

impl<W, Item> OrderedWorkerPort<W, Item> {
    /// Wrap `inner` with an empty [`PerJobReportOrderer`].
    #[must_use]
    pub const fn new(inner: W) -> Self {
        Self { inner, orderer: PerJobReportOrderer::new(), session: WorkerSessionSlot::new() }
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

    fn is_orderer_dirty(&self) -> bool {
        self.orderer.has_any_pending() || self.orderer.has_tracked_jobs()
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

    fn send_cancel(&mut self, job: JobId) {
        self.inner.send_cancel(job);
    }

    fn send_cancel_with_token(&mut self, job: JobId, cancel_event: EventId) {
        self.inner.send_cancel_with_token(job, cancel_event);
    }

    fn requires_cancel_token(&self) -> bool {
        self.inner.requires_cancel_token()
    }

    fn poll_report(&mut self) -> Option<WorkerReport<Item>> {
        let report = self.orderer.poll_durable()?;
        let job = report.job_id();
        self.orderer.acknowledge(job);
        Some(report)
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<Item>> {
        self.orderer.poll_durable()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.orderer.acknowledge(job);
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
        self.session.bind_or_verify_with_state(binding, WorkerRetentionState::Clean)
    }

    fn restore_job_report_cursor(&mut self, job: JobId, next_expected: JobReportSeq) {
        self.orderer.restore_job(job, next_expected);
    }
}

#[cfg(test)]
mod tests {
    use symbiote_atlas::{
        InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, sequence,
    };
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{
        CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID, RetrySafetyEvidence, RetryWitnessId,
    };
    use symbiote_petri::{GuardTag, TransitionId};

    use super::{DispatchedJob, ExpansionProposal, WorkerError, WorkerPort, WorkerReport};
    use crate::domain::{SessionBinding, WorkerJobOwnership, WorkerRetentionState};

    mod expansion_proposal {
        use super::*;

        mod resolve {
            use super::*;

            #[test]
            fn resolves_inline_exact_version_and_latest_from_catalog() {
                let mut catalog = InMemoryPatternCatalog::new();
                let wf_v1 = sequence(vec![CapabilityId::const_new::<1>()]).ok();
                let wf_v2 =
                    sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()])
                        .ok();
                let id = PatternId::try_new("core/expand".to_owned()).ok();
                let missing_id = PatternId::try_new("core/missing".to_owned()).ok();

                let checked =
                    wf_v1.zip(wf_v2).zip(id.zip(missing_id)).map(|((w1, w2), (pid, missing))| {
                        let p1 =
                            Pattern::new(pid.clone(), PatternVersion::const_new::<1>(), w1.clone());
                        let p2 =
                            Pattern::new(pid.clone(), PatternVersion::const_new::<2>(), w2.clone());
                        assert_eq!(catalog.register(p1), Ok(()));
                        assert_eq!(catalog.register(p2), Ok(()));

                        let inline = ExpansionProposal::Inline(w1.clone());
                        assert_eq!(inline.resolve(&catalog), Some(w1.clone()));

                        let exact = ExpansionProposal::PatternRef {
                            id: pid.clone(),
                            version: Some(PatternVersion::const_new::<1>()),
                        };
                        assert_eq!(exact.resolve(&catalog), Some(w1));

                        let latest =
                            ExpansionProposal::PatternRef { id: pid.clone(), version: None };
                        assert_eq!(latest.resolve(&catalog), Some(w2));

                        let absent_ver = ExpansionProposal::PatternRef {
                            id: pid,
                            version: Some(PatternVersion::const_new::<9>()),
                        };
                        assert_eq!(absent_ver.resolve(&catalog), None);

                        let absent_id =
                            ExpansionProposal::PatternRef { id: missing, version: None };
                        assert_eq!(absent_id.resolve(&catalog), None);
                    });
                assert_eq!(checked, Some(()));
            }
        }
    }

    mod worker_error {
        use super::*;

        #[test]
        fn displays_dispatch_rejection_reason() {
            let err = WorkerError::DispatchRejected("queue full".to_owned());
            assert!(err.to_string().contains("queue full"));
        }
    }

    mod worker_report {
        use super::*;

        mod job_id {
            use symbiote_event_log::EventId;

            use super::*;

            #[test]
            fn returns_target_job_id_for_every_variant() {
                let checked = EventId::try_new(1, 9).ok().map(|cancel_event| {
                    let job = JobId::const_new::<42>();
                    let reports = [
                        WorkerReport::<u8>::Started { job },
                        WorkerReport::InDoubt { job },
                        WorkerReport::Reconciled { job },
                        WorkerReport::RetryEvidence {
                            job,
                            evidence: RetrySafetyEvidence::typed_semantics(
                                RetryWitnessId::const_new::<7>(),
                            ),
                        },
                        WorkerReport::CancelAcknowledged { job },
                        WorkerReport::CancelAcknowledgedWithToken { job, cancel_event },
                        WorkerReport::Succeeded {
                            job,
                            outcome: GuardTag::const_new::<1>(),
                            context_delta: vec![1],
                            expansion: None,
                        },
                        WorkerReport::Failed { job, reason: FailureKind::TimedOut },
                        WorkerReport::LateNotification { job, detail: "late".to_owned() },
                    ];
                    for report in &reports {
                        assert_eq!(report.job_id(), job);
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }
    }

    mod worker_messages {
        use symbiote_kernel::EpochMillis;

        use super::*;

        #[test]
        fn constructs_dispatched_job_and_all_report_variants() {
            let job = JobId::const_new::<1>();
            let dispatched = DispatchedJob {
                job_id: job,
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::<u8>::empty()),
                deadline_epoch_ms: Some(EpochMillis::from_millis(5_000)),
            };
            assert_eq!(dispatched.job_id, job);
            assert_eq!(dispatched.deadline_epoch_ms, Some(EpochMillis::from_millis(5_000)));

            let reports = [
                WorkerReport::<u8>::Started { job },
                WorkerReport::InDoubt { job },
                WorkerReport::Reconciled { job },
                WorkerReport::RetryEvidence {
                    job,
                    evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<7>()),
                },
                WorkerReport::CancelAcknowledged { job },
                WorkerReport::Succeeded {
                    job,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec![42],
                    expansion: None,
                },
                WorkerReport::Failed { job, reason: FailureKind::TimedOut },
                WorkerReport::LateNotification { job, detail: "late".to_owned() },
            ];
            assert_eq!(reports.len(), 8);
        }

        #[cfg(feature = "serde")]
        #[test]
        fn wire_messages_deny_unknown_fields() {
            assert!(
                serde_json::from_str::<ExpansionProposal>(
                    r#"{"PatternRef":{"id":"core/expand","versoin":1}}"#
                )
                .is_err()
            );
            assert!(
                serde_json::from_str::<DispatchedJob<u8>>(
                    r#"{"job_id":1,"scope":1,"transition":1,"input":{"capability":1,"context":[]},"extra":true}"#
                )
                .is_err()
            );
            assert!(
                serde_json::from_str::<WorkerReport<u8>>(
                    r#"{"Succeeded":{"job":1,"outcome":1,"context_delta":[],"expansoin":null}}"#
                )
                .is_err()
            );
        }

        #[cfg(feature = "serde")]
        #[test]
        fn dispatched_job_defaults_missing_deadline_epoch_ms_to_none() {
            let decoded: Result<DispatchedJob<u8>, _> = serde_json::from_str(
                r#"{"job_id":1,"scope":1,"transition":1,"input":{"capability":1,"context":[]}}"#,
            );
            assert!(matches!(decoded, Ok(job) if job.deadline_epoch_ms.is_none()));
        }
    }

    mod worker_port {
        use std::collections::VecDeque;

        use super::*;

        #[derive(Default)]
        struct MinimalWorker {
            reports: VecDeque<WorkerReport<u8>>,
        }

        impl WorkerPort<u8> for MinimalWorker {
            fn dispatch(&mut self, _job: DispatchedJob<u8>) -> Result<(), WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId) {}

            fn poll_report(&mut self) -> Option<WorkerReport<u8>> {
                self.reports.pop_front()
            }
        }

        #[test]
        fn default_methods_delegate_poll_report_and_report_unknown_ownership() {
            let job = JobId::const_new::<5>();
            let mut worker = MinimalWorker::default();
            worker.reports.push_back(WorkerReport::Started { job });

            assert_eq!(worker.job_ownership(job), WorkerJobOwnership::Unknown);
            assert_eq!(worker.unacknowledged_report(), None);
            assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);
            assert_eq!(worker.session_binding(), None);
            let binding = SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<1>(),
                crate::domain::SessionOriginDigest::from_bytes(b"default-worker"),
            );
            assert_eq!(worker.bind_session(binding), Ok(()));
            assert_eq!(worker.session_binding(), None);
            assert_eq!(worker.poll_durable_report(), Some(WorkerReport::Started { job }));
            worker.acknowledge_report(job);
            assert_eq!(worker.poll_durable_report(), None);
            assert_eq!(worker.job_ownership(job), WorkerJobOwnership::Unknown);
        }
    }

    mod per_job_report_orderer {
        use super::super::{
            MAX_OUT_OF_ORDER_REPORTS_PER_JOB, PerJobReportOrderer, ReportOrderError,
            SequencedWorkerReport,
        };
        use super::*;
        use crate::domain::JobReportSeq;

        mod enqueue {
            use super::*;

            #[test]
            fn holds_out_of_order_succeeded_until_started_arrives_and_enforces_bounds() {
                let job = JobId::const_new::<1>();
                let mut orderer = PerJobReportOrderer::<u8>::new();
                assert_eq!(orderer.next_expected_seq(job), None);
                assert!(!orderer.is_job_tracked(job));
                assert!(!orderer.has_tracked_jobs());
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::INITIAL,
                        report: WorkerReport::Started { job },
                    }),
                    Err(ReportOrderError::UndispatchedJob { job })
                );
                orderer.register_job(job);
                assert!(orderer.is_job_tracked(job));
                assert!(orderer.has_tracked_jobs());
                assert_eq!(orderer.next_expected_seq(job), Some(JobReportSeq::INITIAL));
                assert!(!orderer.has_pending_for_job(job));
                assert!(!orderer.has_any_pending());

                let succeeded = WorkerReport::Succeeded {
                    job,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec![7],
                    expansion: None,
                };
                // Succeeded(seq=2) arrives before Started(seq=1): held durably, not released yet.
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<2>(),
                        report: succeeded.clone(),
                    }),
                    Ok(())
                );
                assert_eq!(orderer.buffered_out_of_order_len(job), 1);
                assert!(orderer.has_pending_for_job(job));
                assert!(orderer.has_any_pending());
                assert_eq!(orderer.poll_durable(), None);

                // Duplicate future seq=2 is rejected cleanly.
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<2>(),
                        report: succeeded.clone(),
                    }),
                    Err(ReportOrderError::DuplicateBufferedSeq {
                        job,
                        seq: JobReportSeq::const_new::<2>(),
                    })
                );

                // Started(seq=1) arrives: releases Started then Succeeded in strict order!
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<1>(),
                        report: WorkerReport::Started { job },
                    }),
                    Ok(())
                );
                assert_eq!(orderer.buffered_out_of_order_len(job), 0);
                assert_eq!(orderer.next_expected_seq(job), Some(JobReportSeq::const_new::<3>()));

                // Stale seq=1 or seq=2 is rejected.
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<1>(),
                        report: WorkerReport::Started { job },
                    }),
                    Err(ReportOrderError::StaleReportSeq {
                        job,
                        expected: JobReportSeq::const_new::<3>(),
                        received: JobReportSeq::const_new::<1>(),
                    })
                );

                assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job }));
                // Re-polling before acknowledge returns the same unacknowledged report.
                assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job }));
                orderer.acknowledge(job);
                assert_eq!(orderer.poll_durable(), Some(succeeded));
                orderer.acknowledge(job);
                assert_eq!(orderer.poll_durable(), None);
                assert!(!orderer.has_pending_for_job(job));
            }

            #[test]
            fn enforces_per_job_buffer_cap_and_displays_all_errors() {
                let checked = (|| -> Option<()> {
                    let job = JobId::const_new::<1>();
                    let job2 = JobId::const_new::<2>();
                    let mut orderer = PerJobReportOrderer::<u8>::new();
                    orderer.register_job(job2);
                    for offset in 0..MAX_OUT_OF_ORDER_REPORTS_PER_JOB {
                        let seq = JobReportSeq::try_new(u64::try_from(offset + 2).ok()?).ok()?;
                        assert_eq!(
                            orderer.enqueue(SequencedWorkerReport {
                                seq,
                                report: WorkerReport::Started { job: job2 },
                            }),
                            Ok(())
                        );
                    }
                    let overflow_seq = JobReportSeq::try_new(
                        u64::try_from(MAX_OUT_OF_ORDER_REPORTS_PER_JOB + 2).ok()?,
                    )
                    .ok()?;
                    assert_eq!(
                        orderer.enqueue(SequencedWorkerReport {
                            seq: overflow_seq,
                            report: WorkerReport::Started { job: job2 },
                        }),
                        Err(ReportOrderError::BufferLimitExceeded {
                            job: job2,
                            max: MAX_OUT_OF_ORDER_REPORTS_PER_JOB,
                        })
                    );
                    for err in [
                        ReportOrderError::UndispatchedJob { job },
                        ReportOrderError::StaleReportSeq {
                            job,
                            expected: JobReportSeq::const_new::<2>(),
                            received: JobReportSeq::const_new::<1>(),
                        },
                        ReportOrderError::DuplicateBufferedSeq {
                            job,
                            seq: JobReportSeq::const_new::<2>(),
                        },
                        ReportOrderError::BufferLimitExceeded {
                            job,
                            max: MAX_OUT_OF_ORDER_REPORTS_PER_JOB,
                        },
                        ReportOrderError::SequenceExhausted { job },
                    ] {
                        assert_ne!(err.to_string(), "");
                    }
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod register_job {
            use super::*;

            #[test]
            fn registers_new_job_at_initial_and_is_idempotent_without_rewinding() {
                let job = JobId::const_new::<10>();
                let mut orderer = PerJobReportOrderer::<u8>::new();
                assert!(!orderer.is_job_tracked(job));
                orderer.register_job(job);
                assert!(orderer.is_job_tracked(job));
                assert_eq!(orderer.next_expected_seq(job), Some(JobReportSeq::INITIAL));
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::INITIAL,
                        report: WorkerReport::Started { job },
                    }),
                    Ok(())
                );
                orderer.register_job(job);
                assert_eq!(orderer.next_expected_seq(job), Some(JobReportSeq::const_new::<2>()));
            }
        }

        mod restore_job {
            use super::*;

            #[test]
            fn retires_consumed_ready_and_unacknowledged_reports_without_affecting_other_jobs() {
                let job_a = JobId::const_new::<1>();
                let job_b = JobId::const_new::<2>();
                let mut orderer = PerJobReportOrderer::<u8>::new();
                orderer.register_job(job_a);
                orderer.register_job(job_b);

                // Queue job_a seq 1 (unacked), seq 2 (ready), seq 3 (ready), plus job_b seq 1.
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<1>(),
                        report: WorkerReport::InDoubt { job: job_a },
                    }),
                    Ok(())
                );
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<2>(),
                        report: WorkerReport::Reconciled { job: job_a },
                    }),
                    Ok(())
                );
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<1>(),
                        report: WorkerReport::Started { job: job_b },
                    }),
                    Ok(())
                );
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<3>(),
                        report: WorkerReport::Failed { job: job_a, reason: FailureKind::TimedOut },
                    }),
                    Ok(())
                );

                // Poll seq 1 of job_a into unacknowledged slot.
                assert_eq!(orderer.poll_durable(), Some(WorkerReport::InDoubt { job: job_a }));
                assert_eq!(
                    orderer.unacknowledged_report(),
                    Some(WorkerReport::InDoubt { job: job_a })
                );

                // Restore job_a to seq 3 (already <= current 4): MUST still retire seq 1 (unacked)
                // and seq 2 (ready), keeping job_b seq 1 and job_a seq 3 intact!
                orderer.restore_job(job_a, JobReportSeq::const_new::<3>());
                assert_eq!(orderer.unacknowledged_report(), None);
                assert_eq!(orderer.next_expected_seq(job_a), Some(JobReportSeq::const_new::<4>()));
                assert_eq!(
                    orderer.last_acknowledged_seq(job_a),
                    Some(JobReportSeq::const_new::<2>())
                );
                // job_b seq 1 is untouched and delivers next.
                assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job: job_b }));
                // Restoring job_a to 1 does not clear job_b's unacknowledged report or rewind cursor.
                orderer.restore_job(job_a, JobReportSeq::INITIAL);
                assert_eq!(
                    orderer.unacknowledged_report(),
                    Some(WorkerReport::Started { job: job_b })
                );
                orderer.acknowledge(job_b);
                // job_a seq 3 delivers next; restoring job_a to 3 keeps seq 3 unacknowledged.
                assert_eq!(
                    orderer.poll_durable(),
                    Some(WorkerReport::Failed { job: job_a, reason: FailureKind::TimedOut })
                );
                orderer.restore_job(job_a, JobReportSeq::const_new::<3>());
                assert_eq!(
                    orderer.unacknowledged_report(),
                    Some(WorkerReport::Failed { job: job_a, reason: FailureKind::TimedOut })
                );
                orderer.acknowledge(job_a);
                assert_eq!(orderer.poll_durable(), None);
            }

            #[test]
            fn advances_past_gap_releases_contiguous_buffered_and_handles_exhausted_cursor() {
                let job = JobId::const_new::<7>();
                let mut orderer = PerJobReportOrderer::<u8>::new();
                orderer.register_job(job);
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<2>(),
                        report: WorkerReport::InDoubt { job },
                    }),
                    Ok(())
                );
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<4>(),
                        report: WorkerReport::Reconciled { job },
                    }),
                    Ok(())
                );
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<5>(),
                        report: WorkerReport::Failed { job, reason: FailureKind::TimedOut },
                    }),
                    Ok(())
                );
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<7>(),
                        report: WorkerReport::LateNotification { job, detail: "tail".to_owned() },
                    }),
                    Ok(())
                );

                // Restoring to 4 drops buffered seq 2, releases contiguous 4 and 5, keeps 7 buffered.
                orderer.restore_job(job, JobReportSeq::const_new::<4>());
                assert_eq!(orderer.next_expected_seq(job), Some(JobReportSeq::const_new::<6>()));
                assert_eq!(orderer.buffered_out_of_order_len(job), 1);
                assert_eq!(orderer.poll_durable(), Some(WorkerReport::Reconciled { job }));
                orderer.acknowledge(job);
                assert_eq!(
                    orderer.poll_durable(),
                    Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
                );
                orderer.acknowledge(job);

                // Exhaust at JobReportSeq::MAX and verify restore_job handles None cursor cleanly.
                let job_max = JobId::const_new::<8>();
                orderer.restore_job(job_max, JobReportSeq::MAX);
                assert_eq!(orderer.next_expected_seq(job_max), Some(JobReportSeq::MAX));
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::MAX,
                        report: WorkerReport::Started { job: job_max },
                    }),
                    Ok(())
                );
                assert_eq!(orderer.next_expected_seq(job_max), None);
                orderer.restore_job(job_max, JobReportSeq::MAX);
                assert_eq!(orderer.next_expected_seq(job_max), None);
                assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job: job_max }));
                orderer.acknowledge(job_max);

                // Releasing a buffered JobReportSeq::MAX via restore_job exhausts the loop cursor.
                let job_max_buf = JobId::const_new::<9>();
                orderer.register_job(job_max_buf);
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::MAX,
                        report: WorkerReport::Started { job: job_max_buf },
                    }),
                    Ok(())
                );
                orderer.restore_job(job_max_buf, JobReportSeq::MAX);
                assert_eq!(orderer.next_expected_seq(job_max_buf), None);
                assert_eq!(
                    orderer.poll_durable(),
                    Some(WorkerReport::Started { job: job_max_buf })
                );
                orderer.acknowledge(job_max_buf);
            }
        }

        mod is_job_tracked {
            use super::*;

            #[test]
            fn reflects_registration_and_restoration_per_job() {
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let mut orderer = PerJobReportOrderer::<u8>::new();
                assert!(!orderer.is_job_tracked(j1));
                assert!(!orderer.is_job_tracked(j2));
                orderer.register_job(j1);
                assert!(orderer.is_job_tracked(j1));
                assert!(!orderer.is_job_tracked(j2));
                orderer.restore_job(j2, JobReportSeq::const_new::<2>());
                assert!(orderer.is_job_tracked(j2));
            }
        }

        mod has_tracked_jobs {
            use super::*;

            #[test]
            fn transitions_from_false_to_true_on_first_tracked_job() {
                let mut orderer = PerJobReportOrderer::<u8>::new();
                assert!(!orderer.has_tracked_jobs());
                orderer.register_job(JobId::const_new::<1>());
                assert!(orderer.has_tracked_jobs());
            }
        }

        mod last_acknowledged_seq {
            use super::*;

            #[test]
            fn tracks_highest_acknowledged_or_restored_sequence() {
                let job = JobId::const_new::<1>();
                let mut orderer = PerJobReportOrderer::<u8>::new();
                assert_eq!(orderer.last_acknowledged_seq(job), None);
                orderer.register_job(job);
                assert_eq!(orderer.last_acknowledged_seq(job), None);
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::INITIAL,
                        report: WorkerReport::Started { job },
                    }),
                    Ok(())
                );
                assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job }));
                assert_eq!(orderer.last_acknowledged_seq(job), None);
                orderer.acknowledge(job);
                assert_eq!(orderer.last_acknowledged_seq(job), Some(JobReportSeq::INITIAL));
            }
        }

        mod next_expected_seq {
            use super::*;

            #[test]
            fn reports_none_untracked_then_advances_with_enqueue_and_restore() {
                let job = JobId::const_new::<1>();
                let mut orderer = PerJobReportOrderer::<u8>::new();
                assert_eq!(orderer.next_expected_seq(job), None);
                orderer.register_job(job);
                assert_eq!(orderer.next_expected_seq(job), Some(JobReportSeq::INITIAL));
                orderer.restore_job(job, JobReportSeq::const_new::<4>());
                assert_eq!(orderer.next_expected_seq(job), Some(JobReportSeq::const_new::<4>()));
            }
        }

        mod buffered_out_of_order_len {
            use super::*;

            #[test]
            fn counts_only_future_buffered_reports_for_target_job() {
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let mut orderer = PerJobReportOrderer::<u8>::new();
                assert_eq!(orderer.buffered_out_of_order_len(j1), 0);
                orderer.register_job(j1);
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<3>(),
                        report: WorkerReport::Started { job: j1 },
                    }),
                    Ok(())
                );
                assert_eq!(orderer.buffered_out_of_order_len(j1), 1);
                assert_eq!(orderer.buffered_out_of_order_len(j2), 0);
            }
        }

        mod unacknowledged_report {
            use super::*;

            #[test]
            fn exposes_current_polled_report_until_acknowledged() {
                let job = JobId::const_new::<1>();
                let mut orderer = PerJobReportOrderer::<u8>::new();
                orderer.register_job(job);
                assert_eq!(orderer.unacknowledged_report(), None);
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::INITIAL,
                        report: WorkerReport::Started { job },
                    }),
                    Ok(())
                );
                assert_eq!(orderer.unacknowledged_report(), None);
                assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job }));
                assert_eq!(orderer.unacknowledged_report(), Some(WorkerReport::Started { job }));
                orderer.acknowledge(job);
                assert_eq!(orderer.unacknowledged_report(), None);
            }
        }

        mod unacknowledged_seq {
            use super::*;

            #[test]
            fn exposes_polled_report_sequence_until_acknowledged() {
                let job = JobId::const_new::<1>();
                let mut orderer = PerJobReportOrderer::<u8>::new();
                orderer.register_job(job);
                assert_eq!(orderer.unacknowledged_seq(), None);
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::INITIAL,
                        report: WorkerReport::Started { job },
                    }),
                    Ok(())
                );
                assert_eq!(orderer.unacknowledged_seq(), None);
                assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job }));
                assert_eq!(orderer.unacknowledged_seq(), Some(JobReportSeq::INITIAL));
                orderer.acknowledge(job);
                assert_eq!(orderer.unacknowledged_seq(), None);
            }
        }

        mod has_pending_for_job {
            use super::*;

            #[test]
            fn detects_buffered_ready_and_unacknowledged_reports_for_job() {
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let mut orderer = PerJobReportOrderer::<u8>::new();
                orderer.register_job(j1);
                assert!(!orderer.has_pending_for_job(j1));
                assert!(!orderer.has_pending_for_job(j2));
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<2>(),
                        report: WorkerReport::InDoubt { job: j1 },
                    }),
                    Ok(())
                );
                assert!(orderer.has_pending_for_job(j1));
                assert!(!orderer.has_pending_for_job(j2));
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<1>(),
                        report: WorkerReport::Started { job: j1 },
                    }),
                    Ok(())
                );
                assert!(orderer.has_pending_for_job(j1));
                assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job: j1 }));
                assert!(orderer.has_pending_for_job(j1));
                orderer.acknowledge(j1);
                assert!(orderer.has_pending_for_job(j1));
                assert_eq!(orderer.poll_durable(), Some(WorkerReport::InDoubt { job: j1 }));
                orderer.acknowledge(j1);
                assert!(!orderer.has_pending_for_job(j1));
            }
        }

        mod has_any_pending {
            use super::*;

            #[test]
            fn reflects_any_buffered_ready_or_unacknowledged_entry() {
                let j1 = JobId::const_new::<1>();
                let mut orderer = PerJobReportOrderer::<u8>::new();
                assert!(!orderer.has_any_pending());
                orderer.register_job(j1);
                assert!(!orderer.has_any_pending());
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<2>(),
                        report: WorkerReport::InDoubt { job: j1 },
                    }),
                    Ok(())
                );
                assert!(orderer.has_any_pending());
                orderer.restore_job(j1, JobReportSeq::const_new::<3>());
                assert!(!orderer.has_any_pending());
            }
        }
    }

    mod ordered_worker_port {
        use std::collections::VecDeque;

        use super::super::{OrderedWorkerPort, SequencedWorkerReport};
        use super::*;
        use crate::domain::JobReportSeq;

        #[derive(Default, Clone)]
        struct StubWorker {
            reports: VecDeque<WorkerReport<u8>>,
            cancels: Vec<(JobId, Option<symbiote_event_log::EventId>)>,
            deadline: Option<symbiote_kernel::EpochMillis>,
            now_epoch: Option<symbiote_kernel::EpochMillis>,
        }

        impl WorkerPort<u8> for StubWorker {
            fn dispatch(&mut self, _job: DispatchedJob<u8>) -> Result<(), WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, job: JobId) {
                self.cancels.push((job, None));
            }

            fn send_cancel_with_token(
                &mut self,
                job: JobId,
                cancel_event: symbiote_event_log::EventId,
            ) {
                self.cancels.push((job, Some(cancel_event)));
            }

            fn poll_report(&mut self) -> Option<WorkerReport<u8>> {
                self.reports.pop_front()
            }

            fn next_job_deadline(
                &self,
                _target: super::super::JobDeadlineTarget,
            ) -> Option<symbiote_kernel::EpochMillis> {
                self.deadline
            }

            fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
                self.now_epoch
            }
        }

        mod worker_port {
            use symbiote_kernel::SessionId;

            use super::*;
            use crate::domain::{SessionOriginDigest, WorkerSessionError, WorkerSessionSlot};

            #[derive(Default, Clone)]
            struct BindableWorker {
                session: WorkerSessionSlot,
                retaining: bool,
            }

            impl WorkerPort<u8> for BindableWorker {
                fn dispatch(&mut self, _job: DispatchedJob<u8>) -> Result<(), WorkerError> {
                    Ok(())
                }

                fn send_cancel(&mut self, _job: JobId) {}

                fn poll_report(&mut self) -> Option<WorkerReport<u8>> {
                    None
                }

                fn session_binding(&self) -> Option<SessionBinding> {
                    self.session.binding()
                }

                fn retention_state(&self) -> WorkerRetentionState {
                    if self.retaining {
                        WorkerRetentionState::RetainingWork
                    } else {
                        WorkerRetentionState::Clean
                    }
                }

                fn bind_session(
                    &mut self,
                    binding: SessionBinding,
                ) -> Result<(), WorkerSessionError> {
                    let retention = self.retention_state();
                    self.session.bind_or_verify_with_state(binding, retention)
                }
            }

            mod session_binding {
                use super::*;

                #[test]
                fn returns_own_binding_hides_inner_when_dirty_and_delegates_when_clean() {
                    let b_a = SessionBinding::new(
                        SessionId::const_new::<1>(),
                        SessionOriginDigest::from_bytes(b"a"),
                    );
                    let mut inner = BindableWorker::default();
                    assert_eq!(inner.bind_session(b_a), Ok(()));
                    let mut port = OrderedWorkerPort::new(inner);
                    assert_eq!(port.session_binding(), Some(b_a));

                    // Tracked job on unbound wrapper reports None so preflight treats it as dirty unbound.
                    port.restore_job_seq(JobId::const_new::<1>(), JobReportSeq::INITIAL);
                    assert_eq!(port.session_binding(), None);

                    // Clean bound wrapper returns its own binding directly.
                    let mut clean = OrderedWorkerPort::new(BindableWorker::default());
                    assert_eq!(clean.session_binding(), None);
                    assert_eq!(clean.bind_session(b_a), Ok(()));
                    assert_eq!(clean.session_binding(), Some(b_a));
                }
            }

            mod retention_state {
                use super::*;

                #[test]
                fn aligns_with_bind_session_on_tracked_jobs_and_delegates_when_clean() {
                    let mut port = OrderedWorkerPort::new(BindableWorker::default());
                    assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
                    port.restore_job_seq(JobId::const_new::<1>(), JobReportSeq::INITIAL);
                    assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);

                    let dirty_inner = OrderedWorkerPort::new(BindableWorker {
                        retaining: true,
                        ..Default::default()
                    });
                    assert_eq!(dirty_inner.retention_state(), WorkerRetentionState::RetainingWork);
                }
            }

            mod verify_session_binding {
                use super::*;

                #[test]
                fn rejects_dirty_unbound_foreign_own_binding_and_foreign_inner_swap() {
                    let b_a = SessionBinding::new(
                        SessionId::const_new::<1>(),
                        SessionOriginDigest::from_bytes(b"a"),
                    );
                    let b_b = SessionBinding::new(
                        SessionId::const_new::<1>(),
                        SessionOriginDigest::from_bytes(b"b"),
                    );

                    let mut dirty = OrderedWorkerPort::new(BindableWorker::default());
                    dirty.restore_job_seq(JobId::const_new::<1>(), JobReportSeq::INITIAL);
                    assert_eq!(
                        dirty.verify_session_binding(b_a),
                        Err(WorkerSessionError::DirtyUnbound)
                    );

                    let mut bound = OrderedWorkerPort::new(BindableWorker::default());
                    assert_eq!(bound.bind_session(b_a), Ok(()));
                    assert_eq!(bound.verify_session_binding(b_a), Ok(()));
                    assert_eq!(
                        bound.verify_session_binding(b_b),
                        Err(WorkerSessionError::AlreadyBound(b_a))
                    );

                    let mut foreign_inner = BindableWorker::default();
                    assert_eq!(foreign_inner.bind_session(b_b), Ok(()));
                    *bound.inner_mut() = foreign_inner;
                    assert_eq!(
                        bound.verify_session_binding(b_a),
                        Err(WorkerSessionError::AlreadyBound(b_b))
                    );
                }
            }

            mod bind_session {
                use super::*;

                #[test]
                fn binds_clean_wrapper_idempotently_and_rejects_dirty_or_foreign() {
                    let b_a = SessionBinding::new(
                        SessionId::const_new::<1>(),
                        SessionOriginDigest::from_bytes(b"a"),
                    );
                    let b_b = SessionBinding::new(
                        SessionId::const_new::<1>(),
                        SessionOriginDigest::from_bytes(b"b"),
                    );

                    let mut dirty = OrderedWorkerPort::new(BindableWorker::default());
                    dirty.restore_job_seq(JobId::const_new::<1>(), JobReportSeq::INITIAL);
                    assert_eq!(dirty.bind_session(b_a), Err(WorkerSessionError::DirtyUnbound));

                    let mut port = OrderedWorkerPort::new(BindableWorker::default());
                    assert_eq!(port.bind_session(b_a), Ok(()));
                    assert_eq!(port.bind_session(b_a), Ok(()));
                    assert_eq!(port.bind_session(b_b), Err(WorkerSessionError::AlreadyBound(b_a)));

                    let mut foreign_inner = BindableWorker::default();
                    assert_eq!(foreign_inner.bind_session(b_b), Ok(()));
                    *port.inner_mut() = foreign_inner;
                    assert_eq!(port.bind_session(b_a), Err(WorkerSessionError::AlreadyBound(b_b)));
                }
            }

            mod restore_job_report_cursor {
                use super::*;

                #[test]
                fn delegates_to_orderer_restore_job() {
                    let job = JobId::const_new::<5>();
                    let mut port = OrderedWorkerPort::new(StubWorker::default());
                    port.restore_job_report_cursor(job, JobReportSeq::const_new::<3>());
                    assert_eq!(
                        port.orderer().next_expected_seq(job),
                        Some(JobReportSeq::const_new::<3>())
                    );
                }
            }

            mod unacknowledged_report_seq {
                use super::*;

                #[test]
                fn returns_none_for_unsequenced_and_exact_seq_for_ordered_port() {
                    let stub = StubWorker::default();
                    assert_eq!(stub.unacknowledged_report_seq(), None);

                    let job = JobId::const_new::<5>();
                    let mut port = OrderedWorkerPort::new(stub);
                    port.restore_job_report_cursor(job, JobReportSeq::const_new::<3>());
                    assert_eq!(port.unacknowledged_report_seq(), None);
                    assert_eq!(
                        port.enqueue_sequenced_report(SequencedWorkerReport {
                            seq: JobReportSeq::const_new::<3>(),
                            report: WorkerReport::Started { job },
                        }),
                        Ok(())
                    );
                    assert_eq!(port.poll_durable_report(), Some(WorkerReport::Started { job }));
                    assert_eq!(
                        port.unacknowledged_report_seq(),
                        Some(JobReportSeq::const_new::<3>())
                    );
                    port.acknowledge_report(job);
                    assert_eq!(port.unacknowledged_report_seq(), None);
                }
            }

            mod next_job_deadline {
                use super::*;

                mod item {
                    use super::*;

                    #[test]
                    fn delegates_to_inner_worker() {
                        let target = crate::JobDeadlineTarget {
                            scope: ROOT_SCOPE_ID,
                            transition: TransitionId::const_new::<1>(),
                            capability: CapabilityId::const_new::<1>(),
                        };
                        let deadline = symbiote_kernel::EpochMillis::from_millis(1_700_000_005_000);
                        let port = OrderedWorkerPort::new(StubWorker {
                            deadline: Some(deadline),
                            ..StubWorker::default()
                        });
                        assert_eq!(port.next_job_deadline(target), Some(deadline));

                        let none_port = OrderedWorkerPort::new(StubWorker::default());
                        assert_eq!(none_port.next_job_deadline(target), None);
                    }
                }
            }

            mod current_epoch_millis {
                use super::*;

                mod item {
                    use super::*;

                    #[test]
                    fn delegates_to_inner_worker() {
                        let now = symbiote_kernel::EpochMillis::from_millis(1_700_000_000_000);
                        let port = OrderedWorkerPort::new(StubWorker {
                            now_epoch: Some(now),
                            ..StubWorker::default()
                        });
                        assert_eq!(port.current_epoch_millis(), Some(now));

                        let none_port = OrderedWorkerPort::new(StubWorker::default());
                        assert_eq!(none_port.current_epoch_millis(), None);
                    }
                }
            }
        }

        mod enqueue_sequenced_report {
            use super::*;

            #[test]
            fn preserves_ownership_and_retention_while_future_reports_wait() {
                let job = JobId::const_new::<3>();
                let mut port = OrderedWorkerPort::new(StubWorker::default());
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
                assert_eq!(port.retention_state(), WorkerRetentionState::Clean);

                let dispatched = DispatchedJob {
                    job_id: job,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                    deadline_epoch_ms: None,
                };
                assert_eq!(port.dispatch(dispatched), Ok(()));

                let succeeded = WorkerReport::Succeeded {
                    job,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec![9],
                    expansion: None,
                };
                assert_eq!(
                    port.enqueue_sequenced_report(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<2>(),
                        report: succeeded.clone(),
                    }),
                    Ok(())
                );
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
                assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
                assert_eq!(port.poll_durable_report(), None);

                assert_eq!(
                    port.enqueue_sequenced_report(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<1>(),
                        report: WorkerReport::Started { job },
                    }),
                    Ok(())
                );
                assert_eq!(port.poll_durable_report(), Some(WorkerReport::Started { job }));
                assert_eq!(port.unacknowledged_report(), Some(WorkerReport::Started { job }));
                port.acknowledge_report(job);
                assert_eq!(port.poll_durable_report(), Some(succeeded));
                port.acknowledge_report(job);
                assert_eq!(port.poll_durable_report(), None);
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
                // Unbound orderer still retains tracked job cursors and refuses fresh binding.
                assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
                let fresh_binding = SessionBinding::new(
                    symbiote_kernel::SessionId::const_new::<1>(),
                    crate::domain::SessionOriginDigest::from_bytes(b"fresh-after-unbound-dispatch"),
                );
                assert_eq!(
                    port.bind_session(fresh_binding),
                    Err(crate::domain::WorkerSessionError::DirtyUnbound)
                );
                assert_eq!(port.inner().cancels.len(), 0);
                assert_eq!(port.into_inner().reports.len(), 0);
            }
        }

        mod restore_job_seq {
            use super::*;

            #[test]
            fn retires_stale_ready_and_unacknowledged_reports_on_wrapper_restore() {
                let job = JobId::const_new::<1>();
                let mut port = OrderedWorkerPort::new(StubWorker::default());
                let dispatched = DispatchedJob {
                    job_id: job,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                    deadline_epoch_ms: None,
                };
                assert_eq!(port.dispatch(dispatched), Ok(()));
                assert_eq!(
                    port.enqueue_sequenced_report(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<1>(),
                        report: WorkerReport::InDoubt { job },
                    }),
                    Ok(())
                );
                let mut saved_ready = port.clone();
                assert_eq!(port.poll_durable_report(), Some(WorkerReport::InDoubt { job }));
                let mut saved_unacked = port.clone();

                // Restoring saved wrapper with stale ready InDoubt(1) to cursor 3 retires it.
                saved_ready.restore_job_seq(job, JobReportSeq::const_new::<3>());
                assert_eq!(saved_ready.poll_durable_report(), None);
                assert_eq!(
                    saved_ready.orderer().next_expected_seq(job),
                    Some(JobReportSeq::const_new::<3>())
                );

                // Restoring saved wrapper with stale unacked InDoubt(1) to cursor 3 retires it.
                saved_unacked.restore_job_seq(job, JobReportSeq::const_new::<3>());
                assert_eq!(saved_unacked.unacknowledged_report(), None);
                assert_eq!(saved_unacked.poll_durable_report(), None);
                assert_eq!(
                    saved_unacked.enqueue_sequenced_report(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<3>(),
                        report: WorkerReport::Reconciled { job },
                    }),
                    Ok(())
                );
                assert_eq!(
                    saved_unacked.poll_durable_report(),
                    Some(WorkerReport::Reconciled { job })
                );
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_atlas::{
        InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, sequence,
    };
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, RetrySafetyEvidence, RetryWitnessId};
    use symbiote_petri::GuardTag;

    use super::{DispatchedJob, ExpansionProposal, WorkerError, WorkerPort, WorkerReport};
    use crate::domain::{SessionBinding, WorkerJobOwnership, WorkerRetentionState};

    mod expansion_proposal {
        use super::*;

        mod resolve {
            use super::*;

            proptest! {
                #[test]
                fn latest_matches_highest_registered_version(
                    versions in prop::collection::btree_set(1u16..=64, 1..=8)
                ) {
                    let mut catalog = InMemoryPatternCatalog::new();
                    let id = PatternId::try_new("prop/expand".to_owned());
                    if let Ok(pid) = id {
                        let mut expected_max = None;
                        for raw_ver in versions {
                            if let (Ok(ver), Ok(cap)) = (
                                PatternVersion::try_new(raw_ver),
                                CapabilityId::try_new(raw_ver),
                            ) && let Ok(wf) = sequence(vec![cap])
                            {
                                prop_assert!(
                                    catalog
                                        .register(Pattern::new(pid.clone(), ver, wf.clone()))
                                        .is_ok()
                                );
                                expected_max = Some(wf);
                            }
                        }
                        let proposal = ExpansionProposal::PatternRef { id: pid, version: None };
                        prop_assert_eq!(proposal.resolve(&catalog), expected_max);
                    }
                }
            }
        }
    }

    mod worker_report {
        use super::*;

        mod job_id {
            use symbiote_event_log::EventId;

            use super::*;

            proptest! {
                #[test]
                fn matches_embedded_job_id_across_all_variants(
                    raw_job in 1u64..=10_000,
                    variant in 0u8..9,
                ) {
                    if let (Ok(job), Ok(cancel_event)) =
                        (JobId::try_new(raw_job), EventId::try_new(1, raw_job))
                    {
                        let report = match variant {
                            0 => WorkerReport::<u8>::Started { job },
                            1 => WorkerReport::InDoubt { job },
                            2 => WorkerReport::Reconciled { job },
                            3 => WorkerReport::RetryEvidence {
                                job,
                                evidence: RetrySafetyEvidence::typed_semantics(
                                    RetryWitnessId::const_new::<1>(),
                                ),
                            },
                            4 => WorkerReport::CancelAcknowledged { job },
                            5 => WorkerReport::CancelAcknowledgedWithToken { job, cancel_event },
                            6 => WorkerReport::Succeeded {
                                job,
                                outcome: GuardTag::const_new::<1>(),
                                context_delta: Vec::new(),
                                expansion: None,
                            },
                            7 => WorkerReport::Failed {
                                job,
                                reason: FailureKind::CapabilityError,
                            },
                            _ => WorkerReport::LateNotification {
                                job,
                                detail: "late".to_owned(),
                            },
                        };
                        prop_assert_eq!(report.job_id(), job);
                    }
                }
            }
        }
    }

    mod worker_port {
        use std::collections::VecDeque;

        use super::*;

        #[derive(Default)]
        struct PropMinimalWorker {
            reports: VecDeque<WorkerReport<u8>>,
        }

        impl WorkerPort<u8> for PropMinimalWorker {
            fn dispatch(&mut self, _job: DispatchedJob<u8>) -> Result<(), WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId) {}

            fn poll_report(&mut self) -> Option<WorkerReport<u8>> {
                self.reports.pop_front()
            }
        }

        proptest! {
            #[test]
            fn defaults_drain_reports_and_report_unknown_ownership(
                raw_jobs in prop::collection::vec(1u64..=10_000, 0..=8)
            ) {
                let mut worker = PropMinimalWorker::default();
                let binding = SessionBinding::new(
                    symbiote_kernel::SessionId::const_new::<1>(),
                    crate::domain::SessionOriginDigest::from_bytes(b"prop-worker"),
                );
                prop_assert_eq!(worker.session_binding(), None);
                prop_assert_eq!(worker.unacknowledged_report(), None);
                prop_assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);
                prop_assert_eq!(worker.bind_session(binding), Ok(()));
                prop_assert_eq!(worker.session_binding(), None);
                prop_assert_eq!(worker.unacknowledged_report(), None);
                prop_assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);
                let mut expected = Vec::new();
                for raw in raw_jobs {
                    if let Ok(job) = JobId::try_new(raw) {
                        prop_assert_eq!(worker.job_ownership(job), WorkerJobOwnership::Unknown);
                        let report = WorkerReport::Started { job };
                        worker.reports.push_back(report.clone());
                        expected.push(report);
                    }
                }
                for report in expected {
                    let polled = worker.poll_durable_report();
                    prop_assert_eq!(polled.as_ref(), Some(&report));
                    worker.acknowledge_report(report.job_id());
                    prop_assert_eq!(
                        worker.job_ownership(report.job_id()),
                        WorkerJobOwnership::Unknown
                    );
                }
                prop_assert_eq!(worker.poll_durable_report(), None);
            }
        }
    }

    mod per_job_report_orderer {
        use super::super::{PerJobReportOrderer, SequencedWorkerReport};
        use super::*;
        use crate::domain::JobReportSeq;

        mod enqueue {
            use super::*;

            proptest! {
                #[test]
                fn arbitrary_permutation_delivers_strict_ascending_order_per_job(
                    perm in Just((1u64..=8).collect::<Vec<u64>>()).prop_shuffle(),
                ) {
                    let job = JobId::const_new::<1>();
                    let mut orderer = PerJobReportOrderer::<u8>::new();
                    orderer.register_job(job);
                    for seq_raw in perm {
                        if let Ok(seq) = JobReportSeq::try_new(seq_raw) {
                            let report = WorkerReport::LateNotification {
                                job,
                                detail: seq_raw.to_string(),
                            };
                            prop_assert_eq!(
                                orderer.enqueue(SequencedWorkerReport { seq, report }),
                                Ok(())
                            );
                        }
                    }
                    let mut delivered = Vec::new();
                    while let Some(report) = orderer.poll_durable() {
                        if let WorkerReport::LateNotification { detail, .. } = report {
                            delivered.push(detail);
                        }
                        orderer.acknowledge(job);
                    }
                    let expected: Vec<String> = (1u64..=8).map(|n| n.to_string()).collect();
                    prop_assert_eq!(delivered, expected);
                    prop_assert!(!orderer.has_any_pending());
                }
            }
        }

        mod register_job {
            use super::*;

            proptest! {
                #[test]
                fn registers_any_job_idempotently(raw_job in 1u64..=10_000) {
                    if let Ok(job) = JobId::try_new(raw_job) {
                        let mut orderer = PerJobReportOrderer::<u8>::new();
                        prop_assert!(!orderer.is_job_tracked(job));
                        orderer.register_job(job);
                        prop_assert!(orderer.is_job_tracked(job));
                        prop_assert_eq!(orderer.next_expected_seq(job), Some(JobReportSeq::INITIAL));
                        orderer.restore_job(job, JobReportSeq::const_new::<3>());
                        orderer.register_job(job);
                        prop_assert_eq!(
                            orderer.next_expected_seq(job),
                            Some(JobReportSeq::const_new::<3>())
                        );
                    }
                }
            }
        }

        mod restore_job {
            use super::*;

            proptest! {
                #[test]
                fn retires_all_sequences_below_restored_cursor_across_all_queues(
                    raw_a in 1u64..=5_000,
                    raw_b in 5_001u64..=10_000,
                    ready_count in 1u64..=5,
                    restore_at in 1u64..=7,
                    poll_first in any::<bool>(),
                    exhaust_max in any::<bool>(),
                ) {
                    if let (Ok(job_a), Ok(job_b), Ok(target)) = (
                        JobId::try_new(raw_a),
                        JobId::try_new(raw_b),
                        JobReportSeq::try_new(restore_at),
                    ) {
                        let mut orderer = PerJobReportOrderer::<u8>::new();
                        orderer.register_job(job_a);
                        orderer.register_job(job_b);
                        for s in 1..=ready_count {
                            if let Ok(seq) = JobReportSeq::try_new(s) {
                                prop_assert_eq!(
                                    orderer.enqueue(SequencedWorkerReport {
                                        seq,
                                        report: WorkerReport::LateNotification {
                                            job: job_a,
                                            detail: s.to_string(),
                                        },
                                    }),
                                    Ok(())
                                );
                            }
                        }
                        prop_assert_eq!(
                            orderer.enqueue(SequencedWorkerReport {
                                seq: JobReportSeq::INITIAL,
                                report: WorkerReport::Started { job: job_b },
                            }),
                            Ok(())
                        );
                        // Also add a future buffered report at ready_count + 2.
                        if let Ok(future_seq) = JobReportSeq::try_new(ready_count + 2) {
                            prop_assert_eq!(
                                orderer.enqueue(SequencedWorkerReport {
                                    seq: future_seq,
                                    report: WorkerReport::LateNotification {
                                        job: job_a,
                                        detail: (ready_count + 2).to_string(),
                                    },
                                }),
                                Ok(())
                            );
                        }
                        if poll_first {
                            drop(orderer.poll_durable());
                        }
                        orderer.restore_job(job_a, target);
                        if restore_at > 1 {
                            prop_assert_eq!(
                                orderer.last_acknowledged_seq(job_a),
                                JobReportSeq::try_new(restore_at - 1).ok()
                            );
                        }
                        let mut seen_a = Vec::new();
                        let mut seen_b = false;
                        while let Some(rep) = orderer.poll_durable() {
                            let j = rep.job_id();
                            match rep {
                                WorkerReport::LateNotification { job, detail } if job == job_a => {
                                    if let Ok(n) = detail.parse::<u64>() {
                                        seen_a.push(n);
                                    }
                                }
                                WorkerReport::Started { job } if job == job_b => {
                                    seen_b = true;
                                }
                                _ => {}
                            }
                            orderer.acknowledge(j);
                        }
                        prop_assert!(seen_b);
                        prop_assert!(seen_a.iter().all(|&n| n >= restore_at));

                        if exhaust_max {
                            orderer.restore_job(job_b, JobReportSeq::MAX);
                            prop_assert_eq!(
                                orderer.enqueue(SequencedWorkerReport {
                                    seq: JobReportSeq::MAX,
                                    report: WorkerReport::InDoubt { job: job_b },
                                }),
                                Ok(())
                            );
                            orderer.restore_job(job_b, JobReportSeq::MAX);
                            prop_assert_eq!(orderer.next_expected_seq(job_b), None);
                        }
                    }
                }
            }
        }

        mod is_job_tracked {
            use super::*;

            proptest! {
                #[test]
                fn returns_true_only_for_registered_or_restored_jobs(
                    raw_tracked in 1u64..=5_000,
                    raw_other in 5_001u64..=10_000,
                ) {
                    if let (Ok(tracked), Ok(other)) =
                        (JobId::try_new(raw_tracked), JobId::try_new(raw_other))
                    {
                        let mut orderer = PerJobReportOrderer::<u8>::new();
                        prop_assert!(!orderer.is_job_tracked(tracked));
                        orderer.register_job(tracked);
                        prop_assert!(orderer.is_job_tracked(tracked));
                        prop_assert!(!orderer.is_job_tracked(other));
                    }
                }
            }
        }

        mod has_tracked_jobs {
            use super::*;

            proptest! {
                #[test]
                fn matches_whether_any_job_was_registered(raw_job in 1u64..=10_000) {
                    if let Ok(job) = JobId::try_new(raw_job) {
                        let mut orderer = PerJobReportOrderer::<u8>::new();
                        prop_assert!(!orderer.has_tracked_jobs());
                        orderer.register_job(job);
                        prop_assert!(orderer.has_tracked_jobs());
                    }
                }
            }
        }

        mod last_acknowledged_seq {
            use super::*;

            proptest! {
                #[test]
                fn matches_last_acknowledged_sequence_number(
                    raw_job in 1u64..=10_000,
                    count in 1u64..=5,
                ) {
                    if let Ok(job) = JobId::try_new(raw_job) {
                        let mut orderer = PerJobReportOrderer::<u8>::new();
                        prop_assert_eq!(orderer.last_acknowledged_seq(job), None);
                        orderer.register_job(job);
                        for s in 1..=count {
                            if let Ok(seq) = JobReportSeq::try_new(s) {
                                prop_assert_eq!(
                                    orderer.enqueue(SequencedWorkerReport {
                                        seq,
                                        report: WorkerReport::Started { job },
                                    }),
                                    Ok(())
                                );
                                prop_assert!(orderer.poll_durable().is_some());
                                orderer.acknowledge(job);
                                prop_assert_eq!(orderer.last_acknowledged_seq(job), Some(seq));
                            }
                        }
                    }
                }
            }
        }

        mod next_expected_seq {
            use super::*;

            proptest! {
                #[test]
                fn tracks_next_expected_cursor_monotonically(
                    raw_job in 1u64..=10_000,
                    cursor_raw in 1u64..=100,
                ) {
                    if let (Ok(job), Ok(cursor)) =
                        (JobId::try_new(raw_job), JobReportSeq::try_new(cursor_raw))
                    {
                        let mut orderer = PerJobReportOrderer::<u8>::new();
                        prop_assert_eq!(orderer.next_expected_seq(job), None);
                        orderer.restore_job(job, cursor);
                        prop_assert_eq!(orderer.next_expected_seq(job), Some(cursor));
                    }
                }
            }
        }

        mod buffered_out_of_order_len {
            use super::*;

            proptest! {
                #[test]
                fn equals_count_of_distinct_future_sequences(
                    raw_job in 1u64..=10_000,
                    seqs in prop::collection::btree_set(2u64..=12, 0..=8),
                ) {
                    if let Ok(job) = JobId::try_new(raw_job) {
                        let mut orderer = PerJobReportOrderer::<u8>::new();
                        prop_assert_eq!(orderer.buffered_out_of_order_len(job), 0);
                        orderer.register_job(job);
                        for s in &seqs {
                            if let Ok(seq) = JobReportSeq::try_new(*s) {
                                prop_assert_eq!(
                                    orderer.enqueue(SequencedWorkerReport {
                                        seq,
                                        report: WorkerReport::Started { job },
                                    }),
                                    Ok(())
                                );
                            }
                        }
                        prop_assert_eq!(orderer.buffered_out_of_order_len(job), seqs.len());
                    }
                }
            }
        }

        mod unacknowledged_report {
            use super::*;

            proptest! {
                #[test]
                fn matches_polled_report_until_acknowledge(raw_job in 1u64..=10_000) {
                    if let Ok(job) = JobId::try_new(raw_job) {
                        let mut orderer = PerJobReportOrderer::<u8>::new();
                        orderer.register_job(job);
                        prop_assert_eq!(orderer.unacknowledged_report(), None);
                        prop_assert_eq!(
                            orderer.enqueue(SequencedWorkerReport {
                                seq: JobReportSeq::INITIAL,
                                report: WorkerReport::Started { job },
                            }),
                            Ok(())
                        );
                        let polled = orderer.poll_durable();
                        prop_assert_eq!(orderer.unacknowledged_report(), polled);
                        orderer.acknowledge(job);
                        prop_assert_eq!(orderer.unacknowledged_report(), None);
                    }
                }
            }
        }

        mod unacknowledged_seq {
            use super::*;

            proptest! {
                #[test]
                fn matches_polled_report_seq_until_acknowledge(
                    raw_job in 1u64..=10_000,
                    seq_raw in 1u64..=64,
                ) {
                    if let (Ok(job), Ok(seq)) =
                        (JobId::try_new(raw_job), JobReportSeq::try_new(seq_raw))
                    {
                        let mut orderer = PerJobReportOrderer::<u8>::new();
                        orderer.restore_job(job, seq);
                        prop_assert_eq!(orderer.unacknowledged_seq(), None);
                        prop_assert_eq!(
                            orderer.enqueue(SequencedWorkerReport {
                                seq,
                                report: WorkerReport::Started { job },
                            }),
                            Ok(())
                        );
                        drop(orderer.poll_durable());
                        prop_assert_eq!(orderer.unacknowledged_seq(), Some(seq));
                        orderer.acknowledge(job);
                        prop_assert_eq!(orderer.unacknowledged_seq(), None);
                    }
                }
            }
        }

        mod has_pending_for_job {
            use super::*;

            proptest! {
                #[test]
                fn reflects_pending_reports_across_all_queues(
                    raw_a in 1u64..=5_000,
                    raw_b in 5_001u64..=10_000,
                ) {
                    if let (Ok(job_a), Ok(job_b)) = (JobId::try_new(raw_a), JobId::try_new(raw_b)) {
                        let mut orderer = PerJobReportOrderer::<u8>::new();
                        orderer.register_job(job_a);
                        prop_assert!(!orderer.has_pending_for_job(job_a));
                        prop_assert!(!orderer.has_pending_for_job(job_b));
                        prop_assert_eq!(
                            orderer.enqueue(SequencedWorkerReport {
                                seq: JobReportSeq::const_new::<2>(),
                                report: WorkerReport::InDoubt { job: job_a },
                            }),
                            Ok(())
                        );
                        prop_assert!(orderer.has_pending_for_job(job_a));
                        prop_assert!(!orderer.has_pending_for_job(job_b));
                        prop_assert_eq!(
                            orderer.enqueue(SequencedWorkerReport {
                                seq: JobReportSeq::INITIAL,
                                report: WorkerReport::Started { job: job_a },
                            }),
                            Ok(())
                        );
                        drop(orderer.poll_durable());
                        prop_assert!(orderer.has_pending_for_job(job_a));
                        orderer.acknowledge(job_a);
                        prop_assert!(orderer.has_pending_for_job(job_a));
                        drop(orderer.poll_durable());
                        orderer.acknowledge(job_a);
                        prop_assert!(!orderer.has_pending_for_job(job_a));
                    }
                }
            }
        }

        mod has_any_pending {
            use super::*;

            proptest! {
                #[test]
                fn is_true_whenever_any_queue_holds_a_report(raw_job in 1u64..=10_000) {
                    if let Ok(job) = JobId::try_new(raw_job) {
                        let mut orderer = PerJobReportOrderer::<u8>::new();
                        prop_assert!(!orderer.has_any_pending());
                        orderer.register_job(job);
                        prop_assert!(!orderer.has_any_pending());
                        prop_assert_eq!(
                            orderer.enqueue(SequencedWorkerReport {
                                seq: JobReportSeq::INITIAL,
                                report: WorkerReport::Started { job },
                            }),
                            Ok(())
                        );
                        prop_assert!(orderer.has_any_pending());
                        drop(orderer.poll_durable());
                        prop_assert!(orderer.has_any_pending());
                        orderer.acknowledge(job);
                        prop_assert!(!orderer.has_any_pending());
                    }
                }
            }
        }
    }

    mod ordered_worker_port {
        use symbiote_context::{Context, EffectiveInput};
        use symbiote_kernel::{ROOT_SCOPE_ID, SessionId};
        use symbiote_petri::TransitionId;

        use super::super::{
            JobDeadlineTarget, OrderedWorkerPort, ReportOrderError, SequencedWorkerReport,
        };
        use super::*;
        use crate::domain::{
            JobReportSeq, SessionOriginDigest, WorkerSessionError, WorkerSessionSlot,
        };

        #[derive(Default)]
        struct PropInnerWorker {
            session: WorkerSessionSlot,
            retaining: bool,
        }

        impl WorkerPort<u8> for PropInnerWorker {
            fn dispatch(&mut self, _job: DispatchedJob<u8>) -> Result<(), WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId) {}

            fn poll_report(&mut self) -> Option<WorkerReport<u8>> {
                None
            }

            fn session_binding(&self) -> Option<SessionBinding> {
                self.session.binding()
            }

            fn retention_state(&self) -> WorkerRetentionState {
                if self.retaining {
                    WorkerRetentionState::RetainingWork
                } else {
                    WorkerRetentionState::Clean
                }
            }

            fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
                let retention = self.retention_state();
                self.session.bind_or_verify_with_state(binding, retention)
            }
        }

        fn make_dispatch(job: JobId) -> DispatchedJob<u8> {
            DispatchedJob {
                job_id: job,
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                deadline_epoch_ms: None,
            }
        }

        mod enqueue_sequenced_report {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn rejects_undispatched_and_orders_any_dispatched_permutation(
                    raw_dispatched in 1u64..=1_000,
                    raw_undispatched in 1_001u64..=2_000,
                    perm in Just((1u64..=6).collect::<Vec<u64>>()).prop_shuffle(),
                ) {
                    if let (Ok(dispatched), Ok(undispatched)) = (
                        JobId::try_new(raw_dispatched),
                        JobId::try_new(raw_undispatched),
                    ) {
                        let mut port = OrderedWorkerPort::new(PropInnerWorker::default());
                        prop_assert_eq!(
                            port.enqueue_sequenced_report(SequencedWorkerReport {
                                seq: JobReportSeq::INITIAL,
                                report: WorkerReport::Started { job: undispatched },
                            }),
                            Err(ReportOrderError::UndispatchedJob { job: undispatched })
                        );
                        prop_assert_eq!(port.dispatch(make_dispatch(dispatched)), Ok(()));
                        for seq_raw in perm {
                            if let Ok(seq) = JobReportSeq::try_new(seq_raw) {
                                prop_assert_eq!(
                                    port.enqueue_sequenced_report(SequencedWorkerReport {
                                        seq,
                                        report: WorkerReport::LateNotification {
                                            job: dispatched,
                                            detail: seq_raw.to_string(),
                                        },
                                    }),
                                    Ok(())
                                );
                            }
                        }
                        let mut delivered = Vec::new();
                        while let Some(report) = port.poll_durable_report() {
                            if let WorkerReport::LateNotification { detail, .. } = report {
                                delivered.push(detail);
                            }
                            port.acknowledge_report(dispatched);
                        }
                        let expected: Vec<String> = (1u64..=6).map(|n| n.to_string()).collect();
                        prop_assert_eq!(delivered, expected);
                    }
                }
            }
        }

        mod restore_job_seq {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn advances_cursor_monotonically_and_releases_subsequent_reports(
                    raw_job in 1u64..=1_000,
                    first_next in 2u64..=6,
                    second_next in 1u64..=8,
                    poll_before_restore in any::<bool>(),
                ) {
                    if let (Ok(job), Ok(s1), Ok(s2)) = (
                        JobId::try_new(raw_job),
                        JobReportSeq::try_new(first_next),
                        JobReportSeq::try_new(second_next),
                    ) {
                        let mut port = OrderedWorkerPort::new(PropInnerWorker::default());
                        prop_assert_eq!(port.dispatch(make_dispatch(job)), Ok(()));
                        prop_assert_eq!(
                            port.enqueue_sequenced_report(SequencedWorkerReport {
                                seq: JobReportSeq::INITIAL,
                                report: WorkerReport::InDoubt { job },
                            }),
                            Ok(())
                        );
                        if poll_before_restore {
                            drop(port.poll_durable_report());
                        }
                        port.restore_job_seq(job, s1);
                        port.restore_job_seq(job, s2);
                        prop_assert_eq!(port.unacknowledged_report(), None);
                        prop_assert_eq!(port.poll_durable_report(), None);
                        let effective_raw = first_next.max(second_next);
                        if let Ok(effective) = JobReportSeq::try_new(effective_raw) {
                            prop_assert_eq!(
                                port.orderer().next_expected_seq(job),
                                Some(effective)
                            );
                            if effective_raw > 1
                                && let Ok(stale) = JobReportSeq::try_new(effective_raw - 1)
                            {
                                prop_assert_eq!(
                                    port.enqueue_sequenced_report(SequencedWorkerReport {
                                        seq: stale,
                                        report: WorkerReport::Started { job },
                                    }),
                                    Err(ReportOrderError::StaleReportSeq {
                                        job,
                                        expected: effective,
                                        received: stale,
                                    })
                                );
                            }
                            prop_assert_eq!(
                                port.enqueue_sequenced_report(SequencedWorkerReport {
                                    seq: effective,
                                    report: WorkerReport::Started { job },
                                }),
                                Ok(())
                            );
                            prop_assert_eq!(
                                port.poll_durable_report(),
                                Some(WorkerReport::Started { job })
                            );
                        }
                    }
                }
            }
        }

        struct PropDeadlineWorker {
            deadline: Option<symbiote_kernel::EpochMillis>,
            now_epoch: Option<symbiote_kernel::EpochMillis>,
        }

        impl WorkerPort<u8> for PropDeadlineWorker {
            fn dispatch(&mut self, _job: DispatchedJob<u8>) -> Result<(), WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId) {}

            fn poll_report(&mut self) -> Option<WorkerReport<u8>> {
                None
            }

            fn next_job_deadline(
                &self,
                _target: JobDeadlineTarget,
            ) -> Option<symbiote_kernel::EpochMillis> {
                self.deadline
            }

            fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
                self.now_epoch
            }
        }

        mod worker_port {
            use super::*;

            mod session_binding {
                use super::*;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(32))]

                    #[test]
                    fn reflects_own_binding_or_clean_inner_and_hides_inner_when_dirty(
                        salt in 1u8..=250,
                        raw_job in 1u64..=1_000,
                    ) {
                        if let Ok(job) = JobId::try_new(raw_job) {
                            let binding = SessionBinding::new(
                                SessionId::const_new::<1>(),
                                SessionOriginDigest::from_bytes(&[salt]),
                            );
                            let mut inner = PropInnerWorker::default();
                            prop_assert_eq!(inner.bind_session(binding), Ok(()));
                            let mut port = OrderedWorkerPort::new(inner);
                            prop_assert_eq!(port.session_binding(), Some(binding));
                            port.restore_job_seq(job, JobReportSeq::INITIAL);
                            prop_assert_eq!(port.session_binding(), None);

                            let mut clean = OrderedWorkerPort::new(PropInnerWorker::default());
                            prop_assert_eq!(clean.session_binding(), None);
                            prop_assert_eq!(clean.bind_session(binding), Ok(()));
                            prop_assert_eq!(clean.session_binding(), Some(binding));
                        }
                    }
                }
            }

            mod retention_state {
                use super::*;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(32))]

                    #[test]
                    fn reports_retaining_work_whenever_orderer_or_inner_is_dirty(
                        raw_job in 1u64..=1_000,
                        seq_raw in 1u64..=8,
                        inner_dirty in any::<bool>(),
                    ) {
                        if let (Ok(job), Ok(seq)) =
                            (JobId::try_new(raw_job), JobReportSeq::try_new(seq_raw))
                        {
                            let mut port = OrderedWorkerPort::new(PropInnerWorker {
                                retaining: inner_dirty,
                                ..Default::default()
                            });
                            let expected_before = if inner_dirty {
                                WorkerRetentionState::RetainingWork
                            } else {
                                WorkerRetentionState::Clean
                            };
                            prop_assert_eq!(port.retention_state(), expected_before);
                            port.restore_job_seq(job, seq);
                            prop_assert_eq!(
                                port.retention_state(),
                                WorkerRetentionState::RetainingWork
                            );
                        }
                    }
                }
            }

            mod verify_session_binding {
                use super::*;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(32))]

                    #[test]
                    fn rejects_dirty_unbound_foreign_own_binding_and_foreign_inner_swaps(
                        raw_job in 1u64..=1_000,
                        salt_a in 1u8..=120,
                        salt_b in 121u8..=250,
                    ) {
                        if let Ok(job) = JobId::try_new(raw_job) {
                            let sid = SessionId::const_new::<1>();
                            let binding_a = SessionBinding::new(
                                sid,
                                SessionOriginDigest::from_bytes(&[salt_a]),
                            );
                            let binding_b = SessionBinding::new(
                                sid,
                                SessionOriginDigest::from_bytes(&[salt_b]),
                            );
                            let mut dirty = OrderedWorkerPort::new(PropInnerWorker::default());
                            dirty.restore_job_seq(job, JobReportSeq::INITIAL);
                            prop_assert_eq!(
                                dirty.verify_session_binding(binding_a),
                                Err(WorkerSessionError::DirtyUnbound)
                            );

                            let mut port = OrderedWorkerPort::new(PropInnerWorker::default());
                            prop_assert_eq!(port.bind_session(binding_a), Ok(()));
                            prop_assert_eq!(port.verify_session_binding(binding_a), Ok(()));
                            prop_assert_eq!(
                                port.verify_session_binding(binding_b),
                                Err(WorkerSessionError::AlreadyBound(binding_a))
                            );

                            let mut foreign = PropInnerWorker::default();
                            prop_assert_eq!(foreign.bind_session(binding_b), Ok(()));
                            *port.inner_mut() = foreign;
                            prop_assert_eq!(
                                port.verify_session_binding(binding_a),
                                Err(WorkerSessionError::AlreadyBound(binding_b))
                            );
                        }
                    }
                }
            }

            mod bind_session {
                use super::*;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(32))]

                    #[test]
                    fn agrees_with_retention_state_preflight_on_dirty_and_foreign_workers(
                        raw_job in 1u64..=1_000,
                        salt_a in 1u8..=120,
                        salt_b in 121u8..=250,
                    ) {
                        if let Ok(job) = JobId::try_new(raw_job) {
                            let sid = SessionId::const_new::<1>();
                            let binding_a = SessionBinding::new(
                                sid,
                                SessionOriginDigest::from_bytes(&[salt_a]),
                            );
                            let binding_b = SessionBinding::new(
                                sid,
                                SessionOriginDigest::from_bytes(&[salt_b]),
                            );
                            let mut dirty = OrderedWorkerPort::new(PropInnerWorker::default());
                            dirty.restore_job_seq(job, JobReportSeq::INITIAL);
                            prop_assert_eq!(
                                dirty.retention_state(),
                                WorkerRetentionState::RetainingWork
                            );
                            prop_assert_eq!(
                                dirty.bind_session(binding_a),
                                Err(WorkerSessionError::DirtyUnbound)
                            );

                            let mut port = OrderedWorkerPort::new(PropInnerWorker::default());
                            prop_assert_eq!(port.bind_session(binding_a), Ok(()));
                            prop_assert_eq!(port.bind_session(binding_a), Ok(()));
                            prop_assert_eq!(
                                port.bind_session(binding_b),
                                Err(WorkerSessionError::AlreadyBound(binding_a))
                            );

                            let mut foreign = PropInnerWorker::default();
                            prop_assert_eq!(foreign.bind_session(binding_b), Ok(()));
                            *port.inner_mut() = foreign;
                            prop_assert_eq!(
                                port.bind_session(binding_a),
                                Err(WorkerSessionError::AlreadyBound(binding_b))
                            );
                        }
                    }
                }
            }

            mod restore_job_report_cursor {
                use super::*;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(32))]

                    #[test]
                    fn advances_orderer_cursor_via_trait_method(
                        raw_job in 1u64..=1_000,
                        seq_raw in 1u64..=32,
                    ) {
                        if let (Ok(job), Ok(seq)) =
                            (JobId::try_new(raw_job), JobReportSeq::try_new(seq_raw))
                        {
                            let mut port = OrderedWorkerPort::new(PropInnerWorker::default());
                            port.restore_job_report_cursor(job, seq);
                            prop_assert_eq!(port.orderer().next_expected_seq(job), Some(seq));
                        }
                    }
                }
            }

            mod unacknowledged_report_seq {
                use super::*;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(32))]

                    #[test]
                    fn exposes_polled_sequence_until_acknowledge(
                        raw_job in 1u64..=1_000,
                        seq_raw in 1u64..=32,
                    ) {
                        if let (Ok(job), Ok(seq)) =
                            (JobId::try_new(raw_job), JobReportSeq::try_new(seq_raw))
                        {
                            let mut port = OrderedWorkerPort::new(PropInnerWorker::default());
                            port.restore_job_report_cursor(job, seq);
                            prop_assert_eq!(port.unacknowledged_report_seq(), None);
                            prop_assert_eq!(
                                port.enqueue_sequenced_report(SequencedWorkerReport {
                                    seq,
                                    report: WorkerReport::Started { job },
                                }),
                                Ok(())
                            );
                            drop(port.poll_durable_report());
                            prop_assert_eq!(port.unacknowledged_report_seq(), Some(seq));
                            port.acknowledge_report(job);
                            prop_assert_eq!(port.unacknowledged_report_seq(), None);
                        }
                    }
                }
            }

            mod next_job_deadline {
                use super::*;

                mod item {
                    use super::*;

                    proptest! {
                        #[test]
                        fn forwards_any_optional_deadline_from_inner_worker(
                            raw_deadline in prop::option::of(any::<u64>()),
                        ) {
                            let expected = raw_deadline.map(symbiote_kernel::EpochMillis::from_millis);
                            let port = OrderedWorkerPort::new(PropDeadlineWorker {
                                deadline: expected,
                                now_epoch: None,
                            });
                            let target = JobDeadlineTarget {
                                scope: symbiote_kernel::ROOT_SCOPE_ID,
                                transition: symbiote_petri::TransitionId::const_new::<1>(),
                                capability: CapabilityId::const_new::<1>(),
                            };
                            prop_assert_eq!(port.next_job_deadline(target), expected);
                        }
                    }
                }
            }

            mod current_epoch_millis {
                use super::*;

                mod item {
                    use super::*;

                    proptest! {
                        #[test]
                        fn forwards_any_optional_epoch_from_inner_worker(
                            raw_epoch in prop::option::of(any::<u64>()),
                        ) {
                            let expected = raw_epoch.map(symbiote_kernel::EpochMillis::from_millis);
                            let port = OrderedWorkerPort::new(PropDeadlineWorker {
                                deadline: None,
                                now_epoch: expected,
                            });
                            prop_assert_eq!(port.current_epoch_millis(), expected);
                        }
                    }
                }
            }
        }
    }
}
