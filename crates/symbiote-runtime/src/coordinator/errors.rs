//! Coordinator constants, error types, refusal/drop diagnostics, and `TickOutcome`.

use core::fmt;

#[cfg(doc)]
use symbiote_context::{Context, ContextStore};
use symbiote_context::{ContextError, ContextId};
use symbiote_event_log::{Accepted, EventId, ProducerId, Refusal};
#[cfg(doc)]
use symbiote_kernel::Command;
use symbiote_kernel::{
    ExecutionView, Fact, JobId, KernelError, KernelToken, MAX_PENDING_STEERING_GUIDANCE, SessionId,
    UnmatchedDataToken,
};
use symbiote_scheduler::BlockedCounts;

#[cfg(doc)]
use super::Coordinator;
#[cfg(doc)]
use crate::artifact_store::ArtifactStore;
use crate::artifact_store::ArtifactStoreError;
use crate::domain::{JobReportSeq, ReportRefusalKind, SessionBinding, TickKind};
use crate::env::EnvError;
#[cfg(doc)]
use crate::env::RuntimeEnv;
#[cfg(doc)]
use crate::event_store::EventLogStore;
use crate::event_store::StoreError;
use crate::refusal_limit::{MAX_STORED_REFUSALS_PER_JOB, RefusalLimit};
use crate::worker::WorkerError;
#[cfg(doc)]
use crate::worker::{WorkerPort, WorkerReport};

/// Canonical [`ProducerId`] used by [`Coordinator`] for coordinator-originated proposals.
pub const COORDINATOR_PRODUCER: ProducerId = ProducerId::const_new::<1>();

/// Canonical [`ProducerId`] used by [`Coordinator`] when admitting polled [`WorkerReport`]s.
pub const WORKER_PRODUCER: ProducerId = ProducerId::const_new::<2>();

/// Maximum permitted byte length of diagnostic detail persisted for a late worker notification.
pub const MAX_LATE_NOTIFICATION_DETAIL_BYTES: usize = 4096;

/// Maximum capped terminal-job [`WorkerReport::LateNotification`] reports acknowledged
/// and dropped in a single [`Coordinator::tick`] before yielding to non-report progress.
pub const MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK: usize = 1024;

/// Maximum wall-clock milliseconds [`Coordinator`] waits for a terminal report after
/// admitting [`Fact::CancelAcknowledged`] before returning
/// [`RuntimeError::CancelTerminalOverdue`] on no-progress ticks (`30_000` ms).
pub const MAX_CANCEL_TERMINAL_WAIT_MILLIS: u64 = 30_000;

/// Typed error returned when [`Coordinator::inject_guidance`] exceeds bounded queue capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum SteeringError {
    /// Pending steering guidance queue reached [`MAX_PENDING_STEERING_GUIDANCE`].
    #[error("steering guidance queue reached maximum capacity of {max}")]
    QueueFull {
        /// Maximum buffered guidance count.
        max: usize,
    },
}

pub(super) fn check_inject_guidance_capacity(view: ExecutionView<'_>) -> Result<(), RuntimeError> {
    if view.pending_guidance().len() >= MAX_PENDING_STEERING_GUIDANCE {
        return Err(RuntimeError::Steering(SteeringError::QueueFull {
            max: MAX_PENDING_STEERING_GUIDANCE,
        }));
    }
    Ok(())
}

pub(super) fn check_inject_session_guidance_capacity(
    view: ExecutionView<'_>,
    session: SessionId,
) -> Result<(), RuntimeError> {
    if view.session_pending_guidance(session).len() >= MAX_PENDING_STEERING_GUIDANCE {
        return Err(RuntimeError::Steering(SteeringError::QueueFull {
            max: MAX_PENDING_STEERING_GUIDANCE,
        }));
    }
    Ok(())
}

struct WorkerSessionMismatchDisplay(Option<SessionBinding>, SessionBinding);

impl fmt::Display for WorkerSessionMismatchDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(expected) => write!(f, "worker port is bound to {}, expected {expected}", self.1),
            None => write!(
                f,
                "worker port is already bound to {}, expected an unbound worker for an unstarted session",
                self.1
            ),
        }
    }
}

struct DirtyUnboundTargetDisplay(Option<SessionBinding>);

impl fmt::Display for DirtyUnboundTargetDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(expected) => write!(f, "bind to {expected}"),
            None => f.write_str("attach to an unstarted session"),
        }
    }
}

/// Typed runtime error returned by [`Coordinator`] operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuntimeError {
    /// Persistence error from [`EventLogStore`].
    #[error("event log store error: {0}")]
    Store(StoreError),
    /// Content-addressed artifact persistence error from [`ArtifactStore`].
    #[error("artifact store error: {0}")]
    Artifact(ArtifactStoreError),
    /// Dispatch rejection from [`WorkerPort`].
    #[error("worker port error: {0}")]
    Worker(WorkerError),
    /// Bounded identifier exhaustion from [`RuntimeEnv`].
    #[error("runtime environment error: {0}")]
    Env(EnvError),
    /// Pure kernel replay or effective-input derivation error.
    #[error("kernel error: {0}")]
    Kernel(KernelError),
    /// Direct coordinator [`Command`] refused by the kernel.
    #[error("proposal {id} refused by kernel: {refusal}")]
    Refused {
        /// Permanently consumed [`EventId`] of the refused proposal.
        id: EventId,
        /// Typed causal or domain [`Refusal`].
        refusal: Refusal<KernelError>,
    },
    /// Bounded [`Context`] join or interning error.
    #[error("context store error: {0}")]
    Context(ContextError),
    /// Loaded [`crate::EventLogSnapshot`] listed the same [`EventId`] as both accepted and rejected.
    #[error("event log snapshot lists {0} in both accepted and rejected sets")]
    SnapshotConflict(EventId),
    /// Recovered [`ContextStore`] is missing a [`ContextId`] referenced by the replayed `EventLog`.
    #[error("recovered context store is missing referenced context {0}")]
    IncompleteContextRecovery(ContextId),
    /// `EventLog` reached its maximum event capacity before admitting a new proposal.
    #[error("event log capacity exceeded")]
    EventLogCapacityExceeded,
    /// A rejected worker dispatch must be flushed via [`Coordinator::tick`] before issuing direct mutations.
    #[error(
        "pending dispatch failure for job {} must be flushed via tick before direct commands",
        .0.as_u64()
    )]
    PendingDispatchFailure(JobId),
    /// A buffered [`WorkerReport`] must be flushed via [`Coordinator::tick`] before mutating a `Job` lifecycle.
    #[error(
        "pending worker report for job {} must be flushed via tick before mutating job lifecycle",
        .0.as_u64()
    )]
    PendingWorkerReport(JobId),
    /// [`WorkerPort::job_ownership`] still reports [`crate::WorkerJobOwnership::Owned`] for this `Job`.
    #[error("worker still owns job {} and cannot mark in doubt or retry", .0.as_u64())]
    WorkerStillOwnsJob(JobId),
    /// Attached [`WorkerPort`] is bound to a different `Session` than this [`Coordinator`].
    #[error("{}", WorkerSessionMismatchDisplay(*.expected, *.actual))]
    WorkerSessionMismatch {
        /// Durable [`SessionBinding`] expected by this [`Coordinator`], or `None` if unstarted.
        expected: Option<SessionBinding>,
        /// Durable [`SessionBinding`] already bound on the attached [`WorkerPort`].
        actual: SessionBinding,
    },
    /// Attached unbound [`WorkerPort`] already holds dispatched, queued, in-flight, or buffered work.
    #[error(
        "unbound worker port already holds retained work and cannot {}",
        DirtyUnboundTargetDisplay(*.expected)
    )]
    DirtyUnboundWorker {
        /// Durable [`SessionBinding`] expected by this [`Coordinator`], or `None` if unstarted.
        expected: Option<SessionBinding>,
    },
    /// Attempted fresh [`Coordinator::start_session`] against a non-empty [`EventLogStore`].
    #[error("event log store already contains persisted history; use Coordinator::recover")]
    StoreNotEmpty,
    /// A `CancelObserved` `Job` received no terminal worker report within
    /// [`MAX_CANCEL_TERMINAL_WAIT_MILLIS`] after its cancellation acknowledgement was admitted.
    #[error("terminal report for cancel-observed job {} is overdue", .0.as_u64())]
    CancelTerminalOverdue(JobId),
    /// Typed operator steering failure (such as bounded pending guidance queue saturation).
    #[error("steering error: {0}")]
    Steering(SteeringError),
}

/// Closed typed refusal reason carried by [`TickOutcome::ReportRefused`].
///
/// Mirrors [`Refusal<KernelError>`] with [`Refusal::CapacityExceeded`] excluded
/// by construction because capacity exhaustion surfaces as
/// [`RuntimeError::EventLogCapacityExceeded`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportRefusalReason {
    /// Proposed [`EventId`] already exists in the accepted history.
    RepeatedAcceptedId(EventId),
    /// Proposed [`EventId`] was permanently consumed by an earlier refusal.
    RepeatedRejectedId(EventId),
    /// Declared causal ancestor does not exist in the accepted history.
    MissingCause(EventId),
    /// Direct or transitive ancestor from the same producer has a sequence
    /// greater than or equal to the proposed [`EventId`].
    NonMonotonicProducerCause {
        /// Proposed event identifier that violated producer monotonicity.
        proposed: EventId,
        /// Existing ancestor identifier from the same producer.
        cause: EventId,
    },
    /// Domain check rejected the translated worker report `Command`.
    DomainRejected(KernelError),
}

impl ReportRefusalReason {
    /// Convert a kernel [`Refusal<KernelError>`] into [`ReportRefusalReason`],
    /// returning `None` only for [`Refusal::CapacityExceeded`].
    #[inline]
    #[must_use]
    pub fn try_from_refusal(refusal: Refusal<KernelError>) -> Option<Self> {
        match refusal {
            Refusal::RepeatedAcceptedId(id) => Some(Self::RepeatedAcceptedId(id)),
            Refusal::RepeatedRejectedId(id) => Some(Self::RepeatedRejectedId(id)),
            Refusal::MissingCause(id) => Some(Self::MissingCause(id)),
            Refusal::NonMonotonicProducerCause { proposed, cause } => {
                Some(Self::NonMonotonicProducerCause { proposed, cause })
            }
            Refusal::DomainRejected(err) => Some(Self::DomainRejected(err)),
            Refusal::CapacityExceeded => None,
        }
    }

    /// Convert this typed refusal reason back into a kernel [`Refusal<KernelError>`].
    #[inline]
    #[must_use]
    pub fn into_refusal(self) -> Refusal<KernelError> {
        match self {
            Self::RepeatedAcceptedId(id) => Refusal::RepeatedAcceptedId(id),
            Self::RepeatedRejectedId(id) => Refusal::RepeatedRejectedId(id),
            Self::MissingCause(id) => Refusal::MissingCause(id),
            Self::NonMonotonicProducerCause { proposed, cause } => {
                Refusal::NonMonotonicProducerCause { proposed, cause }
            }
            Self::DomainRejected(err) => Refusal::DomainRejected(err),
        }
    }

    /// Return the closed [`ReportRefusalKind`] classification of this refusal reason.
    #[inline]
    #[must_use]
    pub const fn kind(&self) -> ReportRefusalKind {
        match self {
            Self::RepeatedAcceptedId(_) => ReportRefusalKind::RepeatedAcceptedId,
            Self::RepeatedRejectedId(_) => ReportRefusalKind::RepeatedRejectedId,
            Self::MissingCause(_) => ReportRefusalKind::MissingCause,
            Self::NonMonotonicProducerCause { .. } => ReportRefusalKind::NonMonotonicProducerCause,
            Self::DomainRejected(_) => ReportRefusalKind::DomainRejected,
        }
    }
}

impl fmt::Display for ReportRefusalReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RepeatedAcceptedId(id) => write!(f, "event id {id} is already accepted"),
            Self::RepeatedRejectedId(id) => write!(f, "event id {id} is permanently rejected"),
            Self::MissingCause(cause) => write!(f, "causal ancestor {cause} is missing"),
            Self::NonMonotonicProducerCause { proposed, cause } => {
                write!(
                    f,
                    "proposed event {proposed} does not strictly follow same-producer cause {cause}"
                )
            }
            Self::DomainRejected(err) => write!(f, "domain check rejected proposal: {err}"),
        }
    }
}

/// Why a [`WorkerReport`] was dropped without persisting a `Fact` or refusal
/// (carried by [`TickOutcome::ReportDropped`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportDropCause {
    /// Its sequence number is already consumed and it is not known to be a repeat.
    ///
    /// Across a worker swap two workers can assign the same sequence number to
    /// different reports; only the first counts, matching crash-recovery semantics.
    NumberUsed {
        /// Sequence number of the dropped report.
        seq: JobReportSeq,
        /// `true` when the log holds another accepted report under this number;
        /// `false` when no digest is stored for it (refused, dropped, skipped, or legacy).
        other_recorded: bool,
    },
    /// It was refused, and a limit prevented persisting the refusal.
    ///
    /// A report that would be accepted is never dropped for this reason.
    RefusalNotStored {
        /// The refusal storage limit that was reached.
        limit: RefusalLimit,
        /// Closed typed refusal reason explaining why the report was refused.
        reason: ReportRefusalReason,
    },
}

impl fmt::Display for ReportDropCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NumberUsed { seq, other_recorded: true } => {
                write!(f, "another report used sequence number {} before", seq.as_u64())
            }
            Self::NumberUsed { seq, other_recorded: false } => write!(
                f,
                "sequence number {} is already consumed and the log cannot identify which report used it",
                seq.as_u64()
            ),
            Self::RefusalNotStored { limit: RefusalLimit::Job, reason } => write!(
                f,
                "refused, and this job already has {MAX_STORED_REFUSALS_PER_JOB} stored refusals: {reason}"
            ),
            Self::RefusalNotStored { limit: RefusalLimit::Log, reason } => {
                write!(f, "refused, and the log has no room for this refusal: {reason}")
            }
        }
    }
}

/// Exact observable outcome of one deterministic [`Coordinator::tick`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TickOutcome {
    /// One domain [`Fact`] was admitted to the `EventLog` and persisted.
    Progressed(Accepted<Fact>),
    /// A polled [`WorkerReport`] was refused by the kernel and its [`EventId`] was persisted as rejected.
    ReportRefused {
        /// Permanently consumed [`EventId`] of the refused worker report.
        id: EventId,
        /// Closed typed refusal reason recorded in [`EventLogStore`].
        reason: ReportRefusalReason,
    },
    /// A [`WorkerReport`] was intentionally dropped without persisting a `Fact` or refusal.
    ReportDropped {
        /// Target `JobId` carried by the dropped report.
        job: JobId,
        /// Typed reason explaining why the report was dropped.
        cause: ReportDropCause,
    },
    /// Root `WorkflowNet` returned exit output and zero open `Job`s, ready work, or unmatched `Token`s remain.
    Completed(Vec<KernelToken>),
    /// Admitted `Job`s or exhausted capacity prevent submitting additional `Job`s.
    Blocked(BlockedCounts),
    /// Unmatched guarded `Token`s exist with zero ready work or open `Job`s.
    Stuck(Vec<UnmatchedDataToken>),
    /// Quiescent `Session` awaiting external input or `StartSession`.
    Idle,
}

impl TickOutcome {
    /// Return the closed [`TickKind`] classification of this tick outcome.
    #[inline]
    #[must_use]
    pub const fn kind(&self) -> TickKind {
        match self {
            Self::Progressed(_) => TickKind::Progressed,
            Self::ReportRefused { .. } => TickKind::ReportRefused,
            Self::ReportDropped { .. } => TickKind::ReportDropped,
            Self::Completed(_) => TickKind::Completed,
            Self::Blocked(_) => TickKind::Blocked,
            Self::Stuck(_) => TickKind::Stuck,
            Self::Idle => TickKind::Idle,
        }
    }
}
