//! Steppable `Runtime` `Coordinator` wiring kernel, scheduler, and injectable effect ports.

use core::fmt;
use core::hash::Hash;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use symbiote_atlas::{PatternCatalog, PatternId, PatternVersion};
use symbiote_context::{Context, ContextError, ContextId, ContextItemBytes, ContextStore};
use symbiote_event_log::{Accepted, EventId, ProducerId, Proposal, Refusal};
use symbiote_kernel::{
    CapabilityId, Command, CompositeEntryRejectionReason, EpochMillis, ExecutionView, Fact,
    FailureKind, JobId, JobPhase, KernelError, KernelToken, ReadyTransition, RetrySafetyEvidence,
    RetrySafetyKind, SessionId, SessionStatus, UnmatchedDataToken,
    check_cancel_observed_deadline_expired,
};
use symbiote_petri::{GuardTag, PortKind, TransitionBody, WorkflowNet};
use symbiote_scheduler::{
    BlockedCounts, CausalFifoRanker, DiagnosisDisposition, Ranker, SchedulerPolicy,
    SessionDisposition, plan_diagnosis, plan_submissions,
};

use crate::artifact_store::{ArtifactStore, ArtifactStoreError, InMemoryArtifactStore};
use crate::domain::{
    DiagnosedTickOutcome, JobReportCursor, JobReportSeq, ReportRefusalKind, SessionBinding,
    SessionOriginDigest, SessionRunSalt, TickDiagnosisInput, TickKind, TickMode,
    WorkerReportDigest, WorkerSessionError, diagnose_tick_outcome,
};
use crate::env::{EnvError, RuntimeEnv};
use crate::event_store::{
    AcceptedReportMetadata, ContextStoreSink, EventLogStore, ExpansionProposalIdentity,
    NoopContextSink, StoreError,
};
#[cfg(feature = "serde")]
use crate::file_store::{DurableContextStore, FileContextLog};
use crate::held_report::{HeldReport, HeldReportFate, NumberRecord};
use crate::refusal_limit::{MAX_STORED_REFUSALS_PER_JOB, RefusalLimit, RefusalRoom, refusal_room};
use crate::report_cursors::{ReportCursors, may_have_number};
use crate::worker::{
    CancelSignal, DispatchedJob, ExpansionProposal, WorkerError, WorkerPort, WorkerReport,
};

mod ownership_witness {
    use symbiote_kernel::{ExecutionView, JobId, JobLifecycle, KernelError};

    use crate::coordinator::RuntimeError;
    use crate::domain::WorkerJobOwnership;

    /// Move-once witness proving a `WorkerPort` does not report
    /// [`WorkerJobOwnership::Owned`] for `job` when validated.
    #[derive(Debug)]
    pub(super) struct UnownedJobWitness {
        job: JobId,
    }

    /// Move-once witness proving `job` is unowned and currently in
    /// [`JobLifecycle::InDoubt`] with an active cancellation signal.
    #[derive(Debug)]
    pub(super) struct UnownedCancelledInDoubtWitness {
        job: JobId,
    }

    impl UnownedJobWitness {
        pub(super) const fn probe(
            job: JobId,
            ownership: WorkerJobOwnership,
        ) -> Result<Self, RuntimeError> {
            if ownership.is_owned() {
                Err(RuntimeError::WorkerStillOwnsJob(job))
            } else {
                Ok(Self { job })
            }
        }

        pub(super) fn into_cancelled_in_doubt(
            self,
            view: ExecutionView<'_>,
        ) -> Result<UnownedCancelledInDoubtWitness, RuntimeError> {
            let job = self.job;
            let Some(record) = view.job(job) else {
                return Err(RuntimeError::Kernel(KernelError::UnknownJob(job)));
            };
            match record.lifecycle {
                JobLifecycle::InDoubt { cancel_request: Some(_), .. } => {
                    Ok(UnownedCancelledInDoubtWitness { job })
                }
                JobLifecycle::InDoubt { cancel_request: None, .. } => {
                    Err(RuntimeError::Kernel(KernelError::CancelNotRequested(job)))
                }
                _ => Err(RuntimeError::Kernel(KernelError::InvalidPhaseTransition {
                    job,
                    phase: record.phase(),
                })),
            }
        }

        pub(super) const fn into_job(self) -> JobId {
            self.job
        }
    }

    impl UnownedCancelledInDoubtWitness {
        pub(super) const fn into_job(self) -> JobId {
            self.job
        }
    }
}

use ownership_witness::UnownedJobWitness;

mod persisted {
    use core::hash::Hash;

    use symbiote_context::{ContextItemBytes, ContextStore, EffectiveInput};
    use symbiote_event_log::{Accepted, EventId, Proposal, Refusal};
    use symbiote_kernel::{
        CapabilityId, Command, ExecutionState, ExecutionView, Fact, JobId, KernelError,
    };

    use crate::coordinator::{ReportRefusalReason, RuntimeError, next_cursor_for};
    use crate::domain::{JobReportCursor, JobReportSeq};
    use crate::event_store::{AcceptedReportMetadata, EventLogStore, StoreError};
    use crate::refusal_limit::RefusalRoom;
    use crate::worker::WorkerReport;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum FreshStoreCheck {
        Unchecked,
        VerifiedEmptyOrRecovered,
        PreexistingHistoryDetected,
    }

    /// Atomic persistence boundary coupling [`ExecutionState`] with [`EventLogStore`].
    ///
    /// Keeping `state` and `store` private inside this module prevents
    /// `Coordinator` methods from mutating `ExecutionState` unless the
    /// corresponding `EventLogStore` write succeeds first.
    #[derive(Debug)]
    pub(super) struct PersistedState<S> {
        state: ExecutionState,
        store: S,
        fresh_store_check: FreshStoreCheck,
    }

    impl<S> PersistedState<S> {
        #[inline]
        #[must_use]
        pub(super) const fn new(store: S) -> Self {
            Self {
                state: ExecutionState::new(),
                store,
                fresh_store_check: FreshStoreCheck::Unchecked,
            }
        }

        #[cfg(test)]
        #[inline]
        #[must_use]
        pub(super) const fn with_max_events(
            store: S,
            max_events: symbiote_event_log::EventCapacity,
        ) -> Self {
            Self {
                state: ExecutionState::with_max_events(max_events),
                store,
                fresh_store_check: FreshStoreCheck::Unchecked,
            }
        }

        #[inline]
        #[must_use]
        pub(super) const fn view(&self) -> ExecutionView<'_> {
            self.state.view()
        }

        #[inline]
        #[must_use]
        pub(super) const fn store(&self) -> &S {
            &self.store
        }

        #[cfg(test)]
        #[inline]
        #[must_use]
        pub(super) const fn store_mut(&mut self) -> &mut S {
            &mut self.store
        }

        pub(super) fn derive_effective_input<Item: Clone + Eq + ContextItemBytes>(
            &self,
            job: JobId,
            contexts: &ContextStore<Item>,
        ) -> Result<EffectiveInput<CapabilityId, Item>, KernelError> {
            self.state.derive_effective_input(job, contexts)
        }
    }

    /// Permission to let the worker forget one report.
    ///
    /// Only [`PersistedState`] gives one, after the store took what is kept of the report.
    /// Three cases store nothing. A refusal for an [`EventId`] that the log already knows is
    /// final without a record. A report without a sequence number has no cursor, so when it
    /// is dropped, or is found in the log, there is nothing left to write.
    #[must_use]
    pub(super) struct Settled(());

    pub(super) enum PersistedOutcome {
        Accepted(Accepted<Fact>, Settled),
        Refused {
            id: EventId,
            reason: ReportRefusalReason,
            settled: Settled,
        },
        /// The log has no room for the event or its refusal, so nothing was stored.
        CapacityExceeded,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) enum PersistErrorOrigin {
        AcceptedJobSucceeded,
        AcceptedCompositeEntered,
        /// The command was refused for this typed reason, and the store had no room for it.
        RefusalWithoutRoom(ReportRefusalReason),
        Other,
    }

    pub(super) fn refusal_persist_error_origin(
        err: &StoreError,
        refusal: &Refusal<KernelError>,
    ) -> PersistErrorOrigin {
        if err.is_refusals_full()
            && let Some(reason) = ReportRefusalReason::try_from_refusal(refusal.clone())
        {
            PersistErrorOrigin::RefusalWithoutRoom(reason)
        } else {
            PersistErrorOrigin::Other
        }
    }

    impl<S: EventLogStore> PersistedState<S> {
        pub(super) fn ensure_empty_store_for_fresh_start(&self) -> Result<(), RuntimeError> {
            if self.fresh_store_check == FreshStoreCheck::PreexistingHistoryDetected {
                return Err(RuntimeError::StoreNotEmpty);
            }
            let log = self.state.view().event_log();
            if log.is_empty() {
                let snapshot = self.store.load_snapshot().map_err(RuntimeError::Store)?;
                if !snapshot.accepted.is_empty()
                    || snapshot.rejected.iter().any(|id| !log.rejected().contains(id))
                {
                    return Err(RuntimeError::StoreNotEmpty);
                }
            }
            Ok(())
        }

        fn restore_rejected_ids(
            state: &mut ExecutionState,
            rejected: &[EventId],
        ) -> Result<(), RuntimeError> {
            for &rejected_id in rejected {
                if let Err(err) = state.restore_rejected(rejected_id) {
                    return Err(match err {
                        KernelError::EventLogCapacityExceeded => {
                            RuntimeError::EventLogCapacityExceeded
                        }
                        KernelError::EventIdConflict(id) => RuntimeError::SnapshotConflict(id),
                        other => RuntimeError::Kernel(other),
                    });
                }
            }
            Ok(())
        }

        pub(super) fn replay_store<Item: Clone + Eq + Hash + ContextItemBytes>(
            store: &S,
            contexts: &ContextStore<Item>,
        ) -> Result<ExecutionState, RuntimeError> {
            let snapshot = store.load_snapshot().map_err(RuntimeError::Store)?;
            let mut state = match ExecutionState::replay_with_contexts(&snapshot.accepted, contexts)
            {
                Ok(state) => state,
                Err(err) => {
                    let mut unchecked =
                        ExecutionState::replay(&snapshot.accepted).map_err(RuntimeError::Kernel)?;
                    Self::restore_rejected_ids(&mut unchecked, &snapshot.rejected)?;
                    return Err(match err {
                        KernelError::MissingContext(missing) => {
                            RuntimeError::IncompleteContextRecovery(missing)
                        }
                        other => RuntimeError::Kernel(other),
                    });
                }
            };
            Self::restore_rejected_ids(&mut state, &snapshot.rejected)?;
            Ok(state)
        }

        pub(super) fn recover<Item: Clone + Eq + Hash + ContextItemBytes>(
            store: S,
            contexts: &ContextStore<Item>,
        ) -> Result<Self, RuntimeError> {
            let state = Self::replay_store(&store, contexts)?;
            Ok(Self { state, store, fresh_store_check: FreshStoreCheck::VerifiedEmptyOrRecovered })
        }

        pub(super) fn apply_and_persist<Item: Clone + Eq + Hash + ContextItemBytes, Diag>(
            &mut self,
            proposal: Proposal<Command, Diag>,
            contexts: &ContextStore<Item>,
        ) -> Result<PersistedOutcome, RuntimeError> {
            self.apply_and_persist_with_origin(proposal, contexts, None, RefusalRoom::Free)
                .map_err(|(err, _)| err)
        }

        pub(super) fn apply_and_persist_with_origin<
            Item: Clone + Eq + Hash + ContextItemBytes,
            Diag,
        >(
            &mut self,
            proposal: Proposal<Command, Diag>,
            contexts: &ContextStore<Item>,
            metadata: Option<&AcceptedReportMetadata>,
            room: RefusalRoom,
        ) -> Result<PersistedOutcome, (RuntimeError, PersistErrorOrigin)> {
            if self.fresh_store_check == FreshStoreCheck::Unchecked {
                let snapshot = self
                    .store
                    .load_snapshot()
                    .map_err(|err| (RuntimeError::Store(err), PersistErrorOrigin::Other))?;
                self.fresh_store_check = if snapshot.is_empty() {
                    FreshStoreCheck::VerifiedEmptyOrRecovered
                } else {
                    FreshStoreCheck::PreexistingHistoryDetected
                };
            }
            let event_id = proposal.id();
            let store = &mut self.store;
            let mut origin = PersistErrorOrigin::Other;
            self.state
                .apply_with_contexts_and_persist(proposal, contexts, |decision| match decision {
                    Ok(accepted) => {
                        origin = match accepted.payload() {
                            Fact::JobSucceeded { .. } => PersistErrorOrigin::AcceptedJobSucceeded,
                            Fact::CompositeEntered { .. } => {
                                PersistErrorOrigin::AcceptedCompositeEntered
                            }
                            _ => PersistErrorOrigin::Other,
                        };
                        match metadata {
                            Some(meta) => store
                                .persist_accepted_with_metadata(accepted, meta)
                                .map_err(RuntimeError::Store),
                            None => store.persist_accepted(accepted).map_err(RuntimeError::Store),
                        }
                    }
                    Err((rejected_id, refusal)) => {
                        origin = PersistErrorOrigin::Other;
                        let reason = room.describe(refusal);
                        let cursor = metadata.and_then(|meta| meta.job_report_cursor);
                        store.persist_rejected_with_cursor(rejected_id, &reason, cursor).map_err(
                            |err| {
                                origin = refusal_persist_error_origin(&err, refusal);
                                RuntimeError::Store(err)
                            },
                        )
                    }
                })
                .map_err(|err| (err, origin))
                .map(|outcome| match outcome {
                    Ok(accepted) => PersistedOutcome::Accepted(accepted, Settled(())),
                    Err(refusal) => match ReportRefusalReason::try_from_refusal(refusal) {
                        Some(reason) => {
                            PersistedOutcome::Refused { id: event_id, reason, settled: Settled(()) }
                        }
                        None => PersistedOutcome::CapacityExceeded,
                    },
                })
        }

        /// Return why `command` would be refused without mutating state or storage.
        pub(super) fn refusal<Item: Clone + Eq + Hash + ContextItemBytes>(
            &self,
            event_id: EventId,
            command: &Command,
            contexts: &ContextStore<Item>,
        ) -> Option<ReportRefusalReason> {
            self.state
                .refusal_with_contexts(event_id, command.clone(), contexts)
                .map(ReportRefusalReason::DomainRejected)
        }

        /// Settle a report that adds no event, by storing that its sequence number is used unless
        /// the store already covers that cursor.
        pub(super) fn settle_without_event<Item>(
            &mut self,
            report: &WorkerReport<Item>,
            seq: Option<JobReportSeq>,
        ) -> Result<Settled, RuntimeError> {
            settle_cursor_without_event(&mut self.store, next_cursor_for(report, seq))
        }
    }

    fn settle_cursor_without_event(
        store: &mut dyn EventLogStore,
        target: Option<(JobId, JobReportCursor)>,
    ) -> Result<Settled, RuntimeError> {
        if let Some((job, cursor)) = target
            && store.job_report_cursor(job).is_none_or(|stored| stored.max_cursor(cursor) != stored)
        {
            store.persist_job_report_cursor(job, cursor).map_err(RuntimeError::Store)?;
        }
        Ok(Settled(()))
    }
}

use persisted::{PersistErrorOrigin, PersistedOutcome, PersistedState, Settled};

/// Canonical [`ProducerId`] used by [`Coordinator`] for coordinator-originated proposals.
pub const COORDINATOR_PRODUCER: ProducerId = ProducerId::const_new::<1>();

/// Canonical [`ProducerId`] used by [`Coordinator`] when admitting polled [`WorkerReport`]s.
pub const WORKER_PRODUCER: ProducerId = ProducerId::const_new::<2>();

/// Maximum permitted byte length of diagnostic detail persisted for a late worker notification.
pub const MAX_LATE_NOTIFICATION_DETAIL_BYTES: usize = 4096;

/// Maximum capped terminal-job [`WorkerReport::LateNotification`] reports acknowledged
/// and dropped in a single [`Coordinator::tick`] before yielding to non-report progress.
pub const MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK: usize = 1024;

pub use symbiote_kernel::{
    CoordinatorSteeringState, MAX_PENDING_STEERING_GUIDANCE, MAX_STEERING_GUIDANCE_BYTES,
    SteeringGuidance,
};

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

fn check_inject_guidance_capacity(view: ExecutionView<'_>) -> Result<(), RuntimeError> {
    if view.pending_guidance().len() >= MAX_PENDING_STEERING_GUIDANCE {
        return Err(RuntimeError::Steering(SteeringError::QueueFull {
            max: MAX_PENDING_STEERING_GUIDANCE,
        }));
    }
    Ok(())
}

fn check_inject_session_guidance_capacity(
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

#[derive(Debug)]
struct PendingWorkerReport<Item> {
    report: WorkerReport<Item>,
    seq: Option<JobReportSeq>,
    event_id: Option<EventId>,
    worker_mutated: bool,
    reconcile_ownership: bool,
}

impl<Item> PendingWorkerReport<Item> {
    const fn new(
        report: WorkerReport<Item>,
        seq: Option<JobReportSeq>,
        reconcile_ownership: bool,
    ) -> Self {
        Self { report, seq, event_id: None, worker_mutated: false, reconcile_ownership }
    }

    fn ensure_event_id<E: RuntimeEnv>(&mut self, env: &mut E) -> Result<EventId, RuntimeError> {
        if let Some(id) = self.event_id {
            Ok(id)
        } else {
            let id = env.next_event_id(WORKER_PRODUCER).map_err(RuntimeError::Env)?;
            self.event_id = Some(id);
            Ok(id)
        }
    }
}

/// How a pending report was settled, so that it may leave the queue.
enum SettledReport {
    /// It was accepted or refused in the log.
    Processed(TickOutcome),
    /// It is not recorded, see [`is_capped_droppable_report`].
    Dropped,
}

/// Thin steppable `Runtime` `Coordinator` connecting `ExecutionState`, `Scheduler`, and effect ports.
///
/// Contains zero Tokio, network, or filesystem I/O; every effect flows through
/// `EventLogStore`, `ContextStoreSink`, `ArtifactStore`, `PatternCatalog`,
/// `WorkerPort`, and `RuntimeEnv`.
#[derive(Debug)]
pub struct Coordinator<
    Item,
    S,
    P,
    W,
    E,
    R = CausalFifoRanker,
    C = NoopContextSink,
    A = InMemoryArtifactStore,
> {
    persisted: PersistedState<S>,
    catalog: P,
    worker: W,
    env: E,
    policy: SchedulerPolicy<R>,
    contexts: ContextStore<Item>,
    context_sink: C,
    artifacts: A,
    pending_reports: VecDeque<PendingWorkerReport<Item>>,
    pending_dispatch_failure: Option<JobId>,
    recovered_jobs: BTreeSet<JobId>,
    cancel_terminal_deadlines: BTreeMap<JobId, EpochMillis>,
    owned_jobs: BTreeSet<JobId>,
    session_binding: Option<SessionBinding>,
    session_initial_context_id: Option<ContextId>,
    run_salt: Option<SessionRunSalt>,
    needs_cancel_redelivery: bool,
    worker_was_bound: bool,
    worker_replaced_fresh: bool,
    persisted_report_metadata: BTreeMap<EventId, AcceptedReportMetadata>,
    persisted_reports: BTreeMap<EventId, WorkerReport<Item>>,
    /// Refused worker reports stored per `Job` since this coordinator was constructed.
    /// Starts at zero on recovery while the log-wide rejection ceiling still bounds total refusals.
    stored_refusals: BTreeMap<JobId, u32>,
    /// Unused [`EventId`] reclaimed from a dropped refusal for the next worker report.
    spare_report_event_id: Option<EventId>,
}

impl<Item, S, P, W, E, R> Coordinator<Item, S, P, W, E, R, NoopContextSink> {
    /// Construct a fresh [`Coordinator`] before [`Self::start_session`].
    #[inline]
    #[must_use]
    pub const fn new(
        store: S,
        catalog: P,
        worker: W,
        env: E,
        policy: SchedulerPolicy<R>,
        contexts: ContextStore<Item>,
    ) -> Self {
        Self::with_context_sink(store, catalog, worker, env, policy, contexts, NoopContextSink)
    }
}

#[cfg(feature = "serde")]
impl<Item, S, P, W, E, R> Coordinator<Item, S, P, W, E, R, FileContextLog<Item>> {
    /// Construct a fresh [`Coordinator`] wired with a single owning [`DurableContextStore`].
    #[inline]
    #[must_use]
    pub fn with_durable_contexts(
        store: S,
        catalog: P,
        worker: W,
        env: E,
        policy: SchedulerPolicy<R>,
        durable_contexts: DurableContextStore<Item>,
    ) -> Self {
        let (context_log, contexts) = durable_contexts.into_parts();
        Self::with_context_sink(store, catalog, worker, env, policy, contexts, context_log)
    }

    /// Recover a [`Coordinator`] wired with a single owning [`DurableContextStore`],
    /// returning `worker` intact inside `Err((worker, err))` on failure so live
    /// foreign workers are never dropped.
    ///
    /// # Errors
    ///
    /// Returns `Err((worker, err))` when snapshot loading, replay validation,
    /// accepted/rejected disjointness checks, [`ContextStore`] completeness checks,
    /// or worker [`SessionBinding`] verification fail.
    pub fn try_recover_with_durable_contexts(
        store: S,
        catalog: P,
        worker: W,
        env: E,
        policy: SchedulerPolicy<R>,
        durable_contexts: DurableContextStore<Item>,
    ) -> Result<Self, (W, RuntimeError)>
    where
        Item: Clone + Eq + Hash + ContextItemBytes + serde::Serialize + serde::de::DeserializeOwned,
        S: EventLogStore,
        P: PatternCatalog<CapabilityId, GuardTag>,
        W: WorkerPort<Item>,
        E: RuntimeEnv,
    {
        let (context_log, contexts) = durable_contexts.into_parts();
        Self::try_recover_with_context_sink(
            store,
            catalog,
            worker,
            env,
            policy,
            contexts,
            context_log,
        )
    }

    /// Recover a [`Coordinator`] wired with a single owning [`DurableContextStore`].
    ///
    /// Consuming convenience wrapper over [`Self::try_recover_with_durable_contexts`]
    /// that drops `worker` on failure. Callers holding live or retaining workers
    /// should use [`Self::try_recover_with_durable_contexts`] or
    /// [`Self::verify_worker_binding`] to preserve worker ownership on mismatch.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when snapshot loading, replay validation,
    /// accepted/rejected disjointness checks, [`ContextStore`] completeness checks,
    /// or worker [`SessionBinding`] verification fail.
    pub fn recover_with_durable_contexts(
        store: S,
        catalog: P,
        worker: W,
        env: E,
        policy: SchedulerPolicy<R>,
        durable_contexts: DurableContextStore<Item>,
    ) -> Result<Self, RuntimeError>
    where
        Item: Clone + Eq + Hash + ContextItemBytes + serde::Serialize + serde::de::DeserializeOwned,
        S: EventLogStore,
        P: PatternCatalog<CapabilityId, GuardTag>,
        W: WorkerPort<Item>,
        E: RuntimeEnv,
    {
        Self::try_recover_with_durable_contexts(
            store,
            catalog,
            worker,
            env,
            policy,
            durable_contexts,
        )
        .map_err(|(_worker, err)| err)
    }
}

impl<Item, S, P, W, E, R, C> Coordinator<Item, S, P, W, E, R, C, InMemoryArtifactStore> {
    /// Construct a fresh [`Coordinator`] wired with an explicit [`ContextStoreSink`]
    /// so every newly interned [`Context`] persists before its referencing [`Fact`].
    #[inline]
    #[must_use]
    pub const fn with_context_sink(
        store: S,
        catalog: P,
        worker: W,
        env: E,
        policy: SchedulerPolicy<R>,
        contexts: ContextStore<Item>,
        context_sink: C,
    ) -> Self {
        Self::with_context_sink_and_artifact_store(
            store,
            catalog,
            worker,
            env,
            policy,
            contexts,
            context_sink,
            InMemoryArtifactStore::new(),
        )
    }
}

impl<Item, S, P, W, E, R, C, A> Coordinator<Item, S, P, W, E, R, C, A> {
    /// Construct a fresh [`Coordinator`] wired with both an explicit [`ContextStoreSink`]
    /// and an explicit [`ArtifactStore`].
    #[inline]
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "composition-root constructor accepts all injectable runtime effect ports explicitly"
    )]
    pub const fn with_context_sink_and_artifact_store(
        store: S,
        catalog: P,
        worker: W,
        env: E,
        policy: SchedulerPolicy<R>,
        contexts: ContextStore<Item>,
        context_sink: C,
        artifacts: A,
    ) -> Self {
        Self {
            persisted: PersistedState::new(store),
            catalog,
            worker,
            env,
            policy,
            contexts,
            context_sink,
            artifacts,
            pending_reports: VecDeque::new(),
            pending_dispatch_failure: None,
            recovered_jobs: BTreeSet::new(),
            cancel_terminal_deadlines: BTreeMap::new(),
            owned_jobs: BTreeSet::new(),
            session_binding: None,
            session_initial_context_id: None,
            run_salt: None,
            needs_cancel_redelivery: false,
            worker_was_bound: false,
            worker_replaced_fresh: false,
            persisted_report_metadata: BTreeMap::new(),
            persisted_reports: BTreeMap::new(),
            stored_refusals: BTreeMap::new(),
            spare_report_event_id: None,
        }
    }

    /// Replace this [`Coordinator`]'s [`ArtifactStore`] with an explicit implementation
    /// (such as [`crate::FileArtifactStore`] for durable runs or a fault-injecting
    /// [`ArtifactStore`] for DST).
    #[inline]
    #[must_use]
    pub fn with_artifact_store<A2>(self, artifacts: A2) -> Coordinator<Item, S, P, W, E, R, C, A2> {
        Coordinator {
            persisted: self.persisted,
            catalog: self.catalog,
            worker: self.worker,
            env: self.env,
            policy: self.policy,
            contexts: self.contexts,
            context_sink: self.context_sink,
            artifacts,
            pending_reports: self.pending_reports,
            pending_dispatch_failure: self.pending_dispatch_failure,
            recovered_jobs: self.recovered_jobs,
            cancel_terminal_deadlines: self.cancel_terminal_deadlines,
            owned_jobs: self.owned_jobs,
            session_binding: self.session_binding,
            session_initial_context_id: self.session_initial_context_id,
            run_salt: self.run_salt,
            needs_cancel_redelivery: self.needs_cancel_redelivery,
            worker_was_bound: self.worker_was_bound,
            worker_replaced_fresh: self.worker_replaced_fresh,
            persisted_report_metadata: self.persisted_report_metadata,
            persisted_reports: self.persisted_reports,
            stored_refusals: self.stored_refusals,
            spare_report_event_id: self.spare_report_event_id,
        }
    }

    /// Borrow the injected [`ArtifactStore`].
    #[inline]
    #[must_use]
    pub const fn artifacts(&self) -> &A {
        &self.artifacts
    }

    /// Configure an explicit [`SessionRunSalt`] persisted in
    /// [`Fact::SessionStarted`] and mixed into the derived
    /// [`SessionOriginDigest`] when [`Self::start_session`] runs, returning
    /// `self` intact inside `Err((Box<Self>, err))` when called after
    /// [`Self::start_session`] or after recovering a started `Session`.
    ///
    /// Keeps replay deterministic while allowing callers to disambiguate
    /// independent runs that share identical `SessionId`, `WorkflowNet`, and
    /// initial `Context`, without dropping a live `Coordinator` or its worker
    /// on rejection.
    ///
    /// # Errors
    ///
    /// Returns `Err((Box::new(self), RuntimeError::Kernel(KernelError::SessionAlreadyStarted)))`
    /// when called after [`Self::start_session`] or after recovering a started
    /// `Session`.
    #[inline]
    pub fn try_with_run_salt(
        mut self,
        run_salt: SessionRunSalt,
    ) -> Result<Self, (Box<Self>, RuntimeError)> {
        if self.session_binding.is_some() {
            return Err((Box::new(self), RuntimeError::Kernel(KernelError::SessionAlreadyStarted)));
        }
        self.run_salt = Some(run_salt);
        Ok(self)
    }

    /// Configure an explicit [`SessionRunSalt`] persisted in
    /// [`Fact::SessionStarted`] and mixed into the derived
    /// [`SessionOriginDigest`] when [`Self::start_session`] runs.
    ///
    /// Consuming convenience wrapper over [`Self::try_with_run_salt`] that
    /// drops `self` (and its owned worker) on failure. Callers holding an
    /// active coordinator should use [`Self::try_with_run_salt`] to preserve
    /// ownership on rejection.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Kernel`] wrapping
    /// [`KernelError::SessionAlreadyStarted`] when called after
    /// [`Self::start_session`] or after recovering a started `Session`.
    #[inline]
    pub fn with_run_salt(self, run_salt: SessionRunSalt) -> Result<Self, RuntimeError> {
        self.try_with_run_salt(run_salt).map_err(|(_coord, err)| err)
    }

    /// Return the configured [`SessionRunSalt`], if any.
    #[inline]
    #[must_use]
    pub const fn run_salt(&self) -> Option<SessionRunSalt> {
        self.run_salt
    }

    /// Return the durable [`SessionBinding`] for this `Session`, or `None` before `StartSession`.
    #[inline]
    #[must_use]
    pub const fn session_binding(&self) -> Option<SessionBinding> {
        self.session_binding
    }

    /// Return a read-only [`ExecutionView`] over the kernel's current state.
    #[inline]
    #[must_use]
    pub const fn view(&self) -> ExecutionView<'_> {
        self.persisted.view()
    }

    /// Borrow the [`ContextStore`] holding interned `Context` values.
    #[inline]
    #[must_use]
    pub const fn contexts(&self) -> &ContextStore<Item> {
        &self.contexts
    }

    /// Observe all bounded Tier 0 resource usages against their `1x` expected
    /// worst-case soft limits and report any crossings to `observer`.
    pub fn observe_soft_limits(&self, observer: &mut dyn crate::SoftLimitObserver) {
        crate::observe_execution_soft_limits(
            observer,
            self.view(),
            self.contexts.len(),
            self.contexts.max_payload_bytes(),
        );
        crate::observe_resource_soft_limit(
            observer,
            crate::BoundedResourceKind::StoredRefusalsOfJob,
            self.max_stored_refusals_of_job(),
        );
    }

    /// Return the highest number of refused worker reports stored by this coordinator for one `Job`.
    #[must_use]
    pub fn max_stored_refusals_of_job(&self) -> usize {
        max_stored_refusals(&self.stored_refusals)
    }

    /// Borrow the injected [`ContextStoreSink`].
    #[inline]
    #[must_use]
    pub const fn context_sink(&self) -> &C {
        &self.context_sink
    }

    /// Borrow the injected [`EventLogStore`].
    #[inline]
    #[must_use]
    pub const fn store(&self) -> &S {
        self.persisted.store()
    }

    #[cfg(test)]
    #[inline]
    #[must_use]
    const fn store_mut(&mut self) -> &mut S {
        self.persisted.store_mut()
    }

    /// Borrow the injected [`WorkerPort`].
    #[inline]
    #[must_use]
    pub const fn worker(&self) -> &W {
        &self.worker
    }

    /// Mutably borrow the injected [`WorkerPort`].
    ///
    /// Marks outstanding [`Fact::CancelRequested`] signals for idempotent
    /// redelivery on the next [`Self::tick`] so replacing the worker cannot
    /// bypass cooperative cancellation before queued work executes.
    #[inline]
    #[must_use]
    pub const fn worker_mut(&mut self) -> &mut W {
        self.needs_cancel_redelivery = true;
        &mut self.worker
    }

    /// Borrow the active unlogged [`SchedulerPolicy`].
    #[inline]
    #[must_use]
    pub const fn policy(&self) -> &SchedulerPolicy<R> {
        &self.policy
    }

    /// Return the active durable [`CoordinatorSteeringState`] controlling new `Job` admissions.
    #[inline]
    #[must_use]
    pub const fn steering_state(&self) -> CoordinatorSteeringState {
        self.persisted.view().steering_state()
    }

    /// Borrow the FIFO slice of durable unconsumed [`SteeringGuidance`] awaiting delivery
    /// to the next submitted `Job`.
    #[inline]
    #[must_use]
    pub fn pending_guidance(&self) -> &[SteeringGuidance] {
        self.persisted.view().pending_guidance()
    }

    /// Return the per-`Session` durable [`CoordinatorSteeringState`] for `session`, if started.
    #[inline]
    #[must_use]
    pub fn session_steering_state(&self, session: SessionId) -> Option<CoordinatorSteeringState> {
        self.persisted.view().session_steering_state(session)
    }

    /// Borrow the FIFO slice of durable unconsumed [`SteeringGuidance`] queued specifically
    /// for `session`, or an empty slice when unknown or empty.
    #[inline]
    #[must_use]
    pub fn session_pending_guidance(&self, session: SessionId) -> &[SteeringGuidance] {
        self.persisted.view().session_pending_guidance(session)
    }
}

impl<Item, S, P, W, E, R> Coordinator<Item, S, P, W, E, R, NoopContextSink>
where
    Item: Clone + Eq,
    S: EventLogStore,
    E: RuntimeEnv,
{
    /// Recover a [`Coordinator`] by replaying the durable [`crate::EventLogSnapshot`] from `store`,
    /// returning `worker` intact inside `Err((worker, err))` on failure so live foreign
    /// workers are never dropped.
    ///
    /// # Errors
    ///
    /// Returns `Err((worker, err))` when snapshot loading, replay validation,
    /// accepted/rejected disjointness checks, [`ContextStore`] completeness checks,
    /// or worker [`SessionBinding`] verification fail.
    pub fn try_recover(
        store: S,
        catalog: P,
        worker: W,
        env: E,
        policy: SchedulerPolicy<R>,
        contexts: ContextStore<Item>,
    ) -> Result<Self, (W, RuntimeError)>
    where
        Item: Hash + ContextItemBytes,
        P: PatternCatalog<CapabilityId, GuardTag>,
        W: WorkerPort<Item>,
    {
        Self::try_recover_with_context_sink(
            store,
            catalog,
            worker,
            env,
            policy,
            contexts,
            NoopContextSink,
        )
    }

    /// Recover a [`Coordinator`] by replaying the durable [`crate::EventLogSnapshot`] from `store`.
    ///
    /// Consuming convenience wrapper over [`Self::try_recover`] that drops `worker` on
    /// failure. Callers holding live or retaining workers should use [`Self::try_recover`]
    /// or [`Self::verify_worker_binding`] to preserve worker ownership on mismatch.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when snapshot loading, replay validation,
    /// accepted/rejected disjointness checks, [`ContextStore`] completeness checks,
    /// or worker [`SessionBinding`] verification fail.
    pub fn recover(
        store: S,
        catalog: P,
        worker: W,
        env: E,
        policy: SchedulerPolicy<R>,
        contexts: ContextStore<Item>,
    ) -> Result<Self, RuntimeError>
    where
        Item: Hash + ContextItemBytes,
        P: PatternCatalog<CapabilityId, GuardTag>,
        W: WorkerPort<Item>,
    {
        Self::try_recover(store, catalog, worker, env, policy, contexts)
            .map_err(|(_worker, err)| err)
    }
}

impl<Item, S, P, W, E, R, C> Coordinator<Item, S, P, W, E, R, C, InMemoryArtifactStore>
where
    Item: Clone + Eq + Hash + ContextItemBytes,
    S: EventLogStore,
    E: RuntimeEnv,
{
    /// Verify that `worker` is compatible with the durable `Session` stored in
    /// `store` without consuming or mutating `worker`.
    ///
    /// Derives the expected [`SessionBinding`] from the persisted
    /// [`Fact::SessionStarted`] (including any persisted [`SessionRunSalt`]),
    /// matching [`Self::recover`] and [`Self::try_recover_with_context_sink`]
    /// identically so a verified worker is never rejected and dropped.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when snapshot loading, replay validation,
    /// accepted/rejected disjointness checks, [`ContextStore`] completeness
    /// checks, or worker [`SessionBinding`] compatibility checks fail.
    pub fn verify_worker_binding(
        store: &S,
        contexts: &ContextStore<Item>,
        worker: &W,
    ) -> Result<Option<SessionBinding>, RuntimeError>
    where
        Item: Hash,
        W: WorkerPort<Item>,
    {
        let state = PersistedState::replay_store(store, contexts)?;
        let expected = derive_session_identity(state.view(), contexts);
        check_worker_binding_compatible(
            worker,
            expected.map(|(binding, _id, ctx)| (binding, ctx)),
        )?;
        Ok(expected.map(|(binding, _, _)| binding))
    }

    /// Recover a [`Coordinator`] wired with an explicit [`ContextStoreSink`],
    /// deriving the durable [`SessionBinding`] from the persisted
    /// [`Fact::SessionStarted`] (including any persisted [`SessionRunSalt`])
    /// and returning `worker` intact inside `Err((worker, err))` whenever
    /// recovery or binding verification fails so live foreign workers are never
    /// dropped on mismatch.
    ///
    /// # Errors
    ///
    /// Returns `Err((worker, err))` when snapshot loading, replay validation,
    /// accepted/rejected disjointness checks, [`ContextStore`] completeness
    /// checks, or worker [`SessionBinding`] verification fail.
    pub fn try_recover_with_context_sink(
        store: S,
        catalog: P,
        mut worker: W,
        mut env: E,
        policy: SchedulerPolicy<R>,
        contexts: ContextStore<Item>,
        mut context_sink: C,
    ) -> Result<Self, (W, RuntimeError)>
    where
        Item: Hash,
        P: PatternCatalog<CapabilityId, GuardTag>,
        W: WorkerPort<Item>,
        C: ContextStoreSink<Item>,
    {
        let mut persisted = match PersistedState::recover(store, &contexts) {
            Ok(persisted) => persisted,
            Err(err) => return Err((worker, err)),
        };
        if let Err(err) =
            verify_recovered_contexts_against_sink(persisted.view(), &contexts, &mut context_sink)
        {
            return Err((worker, err));
        }
        let session_identity = derive_session_identity(persisted.view(), &contexts);
        let session_binding = session_identity.map(|(binding, _, _)| binding);
        let session_initial_context_id = session_identity.map(|(_, ctx_id, _)| ctx_id);
        if let Err(err) = verify_or_bind_worker(
            &mut worker,
            session_identity.map(|(binding, _, ctx)| (binding, ctx)),
        ) {
            return Err((worker, err));
        }
        let run_salt = persisted.view().run_salt();
        env.advance_past_state(&persisted.view());
        let recovered_jobs = collect_recovered_active_jobs(persisted.view());
        let cancel_terminal_deadlines =
            init_cancel_terminal_deadlines(persisted.view(), worker.current_epoch_millis());
        let owned_jobs: BTreeSet<JobId> = recovered_jobs
            .iter()
            .copied()
            .filter(|&job| worker.job_ownership(job).is_owned())
            .collect();
        let worker_was_bound = worker.session_binding().is_some();
        redeliver_outstanding_cancels(persisted.view(), &mut worker);
        let empty_metadata = BTreeMap::new();
        let empty_reports = BTreeMap::new();
        restore_worker_report_cursors(&persisted, &empty_metadata, &mut worker);
        let mut pending_reports = VecDeque::new();
        match reconcile_persisted_unacknowledged_report(
            &mut persisted,
            &catalog,
            &contexts,
            &empty_metadata,
            &empty_reports,
            &pending_reports,
            &mut worker,
        ) {
            Ok(UnackedReconcileOutcome::RetainedUnresolved { report, seq }) => {
                queue_held_report(
                    &mut pending_reports,
                    PendingWorkerReport::new(report, seq, true),
                );
            }
            Ok(
                UnackedReconcileOutcome::None
                | UnackedReconcileOutcome::AcknowledgedPersisted(_)
                | UnackedReconcileOutcome::DroppedCapped(_),
            ) => {}
            Err(err) => return Err((worker, err)),
        }
        Ok(Self {
            persisted,
            catalog,
            worker,
            env,
            policy,
            contexts,
            context_sink,
            artifacts: InMemoryArtifactStore::new(),
            pending_reports,
            pending_dispatch_failure: None,
            recovered_jobs,
            cancel_terminal_deadlines,
            owned_jobs,
            session_binding,
            session_initial_context_id,
            run_salt,
            needs_cancel_redelivery: false,
            worker_was_bound,
            worker_replaced_fresh: false,
            persisted_report_metadata: BTreeMap::new(),
            persisted_reports: BTreeMap::new(),
            stored_refusals: BTreeMap::new(),
            spare_report_event_id: None,
        })
    }

    /// Recover a [`Coordinator`] wired with an explicit [`ContextStoreSink`].
    ///
    /// Consuming convenience wrapper over [`Self::try_recover_with_context_sink`]
    /// that drops `worker` on failure. Callers holding live or retaining workers
    /// should use [`Self::try_recover_with_context_sink`] or
    /// [`Self::verify_worker_binding`] to preserve worker ownership on mismatch.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when snapshot loading, replay validation,
    /// accepted/rejected disjointness checks, [`ContextStore`] completeness checks,
    /// or worker [`SessionBinding`] verification fail.
    pub fn recover_with_context_sink(
        store: S,
        catalog: P,
        worker: W,
        env: E,
        policy: SchedulerPolicy<R>,
        contexts: ContextStore<Item>,
        context_sink: C,
    ) -> Result<Self, RuntimeError>
    where
        Item: Hash,
        P: PatternCatalog<CapabilityId, GuardTag>,
        W: WorkerPort<Item>,
        C: ContextStoreSink<Item>,
    {
        Self::try_recover_with_context_sink(
            store,
            catalog,
            worker,
            env,
            policy,
            contexts,
            context_sink,
        )
        .map_err(|(_worker, err)| err)
    }
}

impl<Item, S, P, W, E, R, C, A> Coordinator<Item, S, P, W, E, R, C, A>
where
    Item: Clone + Eq + Hash + ContextItemBytes,
    S: EventLogStore,
    E: RuntimeEnv,
{
    fn intern_and_persist_context(
        &mut self,
        context: Context<Item>,
    ) -> Result<ContextId, RuntimeError>
    where
        C: ContextStoreSink<Item>,
    {
        self.contexts
            .intern_with_persist(context, |id, ctx| self.context_sink.persist_context(id, ctx))
            .map_err(RuntimeError::Store)
            .and_then(|res| res.map_err(RuntimeError::Context))
            .and_then(|id| {
                self.contexts
                    .get(id)
                    .map_or(Ok(()), |stored| {
                        self.context_sink.ensure_persisted(id, stored).map_err(RuntimeError::Store)
                    })
                    .map(|()| id)
            })
    }

    fn verify_or_bind_current_worker(&mut self) -> Result<(), RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        let was_unbound = self.worker.session_binding().is_none();
        let expected = self
            .session_binding
            .zip(self.session_initial_context_id.and_then(|id| self.contexts.get(id)));
        verify_or_bind_worker(&mut self.worker, expected)?;
        if self.needs_cancel_redelivery && self.worker_was_bound && was_unbound {
            self.worker_replaced_fresh = true;
        }
        if self.worker.session_binding().is_some() {
            self.worker_was_bound = true;
        }
        Ok(())
    }

    /// Start a new `Session`, interning `initial_context`, persisting [`Fact::SessionStarted`],
    /// and binding [`WorkerPort`] to the resulting durable [`SessionBinding`].
    ///
    /// Additional `Session`s may be started on the same shared root `WorkflowNet` with distinct
    /// `SessionId`s and distinct initial `Context`s.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure awaits cleanup, `EventLog`
    /// capacity is exhausted, a buffered [`WorkerReport`] awaits persistence, `worker` is
    /// already bound to another `Session`, or context interning, ID allocation, kernel
    /// admission, or persistence fails.
    pub fn start_session(
        &mut self,
        session: SessionId,
        workflow: WorkflowNet<CapabilityId, GuardTag>,
        initial_context: Context<Item>,
        entry_outcome: GuardTag,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        Item: Hash,
        W: WorkerPort<Item>,
        C: ContextStoreSink<Item>,
    {
        let salt = if self.persisted.view().session_id().is_none() { self.run_salt } else { None };
        self.start_session_with_salt(session, workflow, initial_context, entry_outcome, salt)
    }

    /// Start a new `Session` with an explicit optional [`SessionRunSalt`], interning
    /// `initial_context` and persisting [`Fact::SessionStarted`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] under the same conditions as [`Self::start_session`].
    pub fn start_session_with_salt(
        &mut self,
        session: SessionId,
        workflow: WorkflowNet<CapabilityId, GuardTag>,
        initial_context: Context<Item>,
        entry_outcome: GuardTag,
        run_salt: Option<SessionRunSalt>,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        Item: Hash,
        W: WorkerPort<Item>,
        C: ContextStoreSink<Item>,
    {
        self.prepare_direct_command()
            .and_then(|()| self.persisted.ensure_empty_store_for_fresh_start())
            .and_then(|()| self.intern_and_persist_context(initial_context))
            .and_then(|initial_context_id| {
                self.apply_coordinator_command(Command::StartSession {
                    session,
                    workflow,
                    initial_context_id,
                    entry_outcome,
                    run_salt,
                })
            })
            .and_then(|accepted| {
                if self.session_binding.is_none() {
                    let identity = derive_session_identity(self.persisted.view(), &self.contexts);
                    self.session_binding = identity.map(|(binding, _, _)| binding);
                    self.session_initial_context_id = identity.map(|(_, ctx_id, _)| ctx_id);
                }
                self.verify_or_bind_current_worker().map(|()| accepted)
            })
    }

    /// Complete an `Active` `Session` after its root `exit` `Token` arrives and all its work drains,
    /// persisting [`Fact::SessionCompleted`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure or worker report awaits flushing,
    /// `EventLog` capacity is exhausted, `session` is unknown, not `Active`, or not ready to
    /// complete, or persistence fails.
    pub fn complete_session(&mut self, session: SessionId) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.apply_direct_coordinator_command(Command::CompleteSession { session })
    }

    /// Cancel an `Active` `Session` without disturbing sibling `Session`s, persisting
    /// [`Fact::SessionCancelled`]. Subsequent [`Self::tick`] calls automatically cancel
    /// any remaining `Created` or uncancelled in-flight `Job`s of `session`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure or worker report awaits flushing,
    /// `EventLog` capacity is exhausted, `session` is unknown or already terminal, or persistence fails.
    pub fn cancel_session(&mut self, session: SessionId) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.apply_direct_coordinator_command(Command::CancelSession { session })
    }

    /// Advance an `Active` `Session`'s mutable head `ContextId` monotonically, interning and
    /// persisting `context` before admitting [`Fact::ContextUpdated`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure or worker report awaits flushing,
    /// `EventLog` capacity is exhausted, `session` is unknown or not `Active`, `context` does
    /// not extend the current head or aliases another `Session`'s `ContextId`, or persistence fails.
    pub fn update_session_context(
        &mut self,
        session: SessionId,
        context: Context<Item>,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        Item: Hash,
        W: WorkerPort<Item>,
        C: ContextStoreSink<Item>,
    {
        self.prepare_direct_command()
            .and_then(|()| self.intern_and_persist_context(context))
            .and_then(|context_id| {
                self.apply_coordinator_command(Command::UpdateSessionContext {
                    session,
                    context_id,
                })
            })
    }

    /// Pause new `Job` admissions for one specific `Session` without blocking sibling `Session`s,
    /// persisting [`Fact::AdmissionsPaused`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure or worker report awaits flushing,
    /// `EventLog` capacity is exhausted, `session` is unknown, not `Active`, or already `Paused`,
    /// or persistence fails.
    pub fn pause_session_admissions(
        &mut self,
        session: SessionId,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.apply_direct_coordinator_command(Command::PauseSessionAdmissions { session })
    }

    /// Resume new `Job` admissions for one specific `Session` after [`Self::pause_session_admissions`],
    /// persisting [`Fact::AdmissionsResumed`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure or worker report awaits flushing,
    /// `EventLog` capacity is exhausted, `session` is unknown, not `Active`, or already `Running`,
    /// or persistence fails.
    pub fn resume_session_admissions(
        &mut self,
        session: SessionId,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.apply_direct_coordinator_command(Command::ResumeSessionAdmissions { session })
    }

    /// Append bounded operator [`SteeringGuidance`] durably to one specific `Session`'s FIFO
    /// queue by persisting [`Fact::SteeringGuidanceQueued`] with `session: Some(session)`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Steering`] wrapping [`SteeringError::QueueFull`] when
    /// [`MAX_PENDING_STEERING_GUIDANCE`] guidance entries are already buffered for `session`,
    /// or another [`RuntimeError`] if direct command preconditions or kernel validation fail.
    pub fn inject_session_guidance(
        &mut self,
        session: SessionId,
        guidance: SteeringGuidance,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.prepare_direct_command()
            .and_then(|()| check_inject_session_guidance_capacity(self.persisted.view(), session))
            .and_then(|()| {
                self.apply_coordinator_command(Command::QueueSessionSteeringGuidance {
                    session,
                    guidance,
                })
            })
    }

    /// Issue a cooperative cancellation signal on `job`, persisting [`Fact::CancelRequested`]
    /// before notifying [`WorkerPort::send_cancel`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure awaits cleanup, `EventLog`
    /// capacity is exhausted, a buffered [`WorkerReport`] awaits persistence, `worker` is
    /// bound to another `Session`, or ID allocation, kernel admission, or persistence fails.
    pub fn request_cancel(&mut self, job: JobId) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.apply_direct_coordinator_command(Command::RequestCancel { job }).inspect(|accepted| {
            self.worker.send_cancel(job, CancelSignal::Requested(accepted.id()));
        })
    }

    /// Pause new `Job` admissions durably by persisting [`Fact::AdmissionsPaused`],
    /// allowing in-flight `Job` reports and structural transitions to continue draining.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure awaits cleanup, `EventLog`
    /// capacity is exhausted, a buffered [`WorkerReport`] awaits persistence, `worker` is
    /// bound to another `Session`, the `Session` has not started or is already `Paused`,
    /// or ID allocation, kernel admission, or persistence fails.
    pub fn pause_admissions(&mut self) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.apply_direct_coordinator_command(Command::PauseAdmissions)
    }

    /// Resume new `Job` admissions durably by persisting [`Fact::AdmissionsResumed`]
    /// after a prior [`Self::pause_admissions`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure awaits cleanup, `EventLog`
    /// capacity is exhausted, a buffered [`WorkerReport`] awaits persistence, `worker` is
    /// bound to another `Session`, the `Session` has not started or is already `Running`,
    /// or ID allocation, kernel admission, or persistence fails.
    pub fn resume_admissions(&mut self) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.apply_direct_coordinator_command(Command::ResumeAdmissions)
    }

    /// Append bounded operator [`SteeringGuidance`] durably by persisting
    /// [`Fact::SteeringGuidanceQueued`] for FIFO delivery to the next submitted `Job`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Steering`] wrapping [`SteeringError::QueueFull`] when
    /// [`MAX_PENDING_STEERING_GUIDANCE`] guidance entries are already buffered, or
    /// another [`RuntimeError`] if a pending dispatch failure or worker report awaits
    /// flushing, `worker` is bound to another `Session`, the `Session` has not started,
    /// or ID allocation, kernel admission, or persistence fails.
    pub fn inject_guidance(
        &mut self,
        guidance: SteeringGuidance,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.prepare_direct_command()?;
        check_inject_guidance_capacity(self.persisted.view())?;
        self.apply_coordinator_command(Command::QueueSteeringGuidance { guidance })
    }

    fn prepare_direct_command(&mut self) -> Result<(), RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.verify_or_bind_current_worker()?;
        self.ensure_direct_command_ready()?;
        Ok(())
    }

    fn apply_direct_coordinator_command(
        &mut self,
        command: Command,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.prepare_direct_command()?;
        self.apply_coordinator_command(command)
    }

    fn probe_unowned_job(&mut self, job: JobId) -> Result<UnownedJobWitness, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.prepare_direct_command()?;
        UnownedJobWitness::probe(job, self.worker.job_ownership(job))
    }

    /// Mark an unowned `Submitted` or `Running` `Job` as `InDoubt`, persisting [`Fact::JobInDoubt`].
    ///
    /// Enables a recovered [`Coordinator`] whose process crashed while a `Job` was
    /// `Submitted` or `Running` to move any unowned `Job` into `InDoubt` for
    /// standard reconciliation or [`Self::retry_job`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure awaits cleanup, `EventLog`
    /// capacity is exhausted, a buffered [`WorkerReport`] awaits persistence, `worker` is
    /// bound to another `Session`, [`WorkerPort::job_ownership`] still reports
    /// [`crate::WorkerJobOwnership::Owned`] for `job`, or ID allocation, kernel admission,
    /// or persistence fails.
    pub fn mark_in_doubt(&mut self, job: JobId) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        let witness = self.probe_unowned_job(job)?;
        let job = witness.into_job();
        let accepted = self.apply_coordinator_command(Command::MarkInDoubt { job })?;
        let _ = self.recovered_jobs.remove(&job);
        Ok(accepted)
    }

    /// Resolve an unowned `InDoubt` `Job` with an active cancellation signal into
    /// `JobPhase::Cancelled`, persisting [`Fact::JobCancelled`].
    ///
    /// Enables a recovered [`Coordinator`] that crashed between [`Fact::CancelRequested`]
    /// and [`Fact::CancelAcknowledged`] (and restarted with an unowning worker that moved
    /// `job` into `InDoubt`) to release admission capacity and terminate the cancelled `Job`
    /// without violating `CancelRequestedForbidsRetry`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure awaits cleanup, `EventLog`
    /// capacity is exhausted, a buffered [`WorkerReport`] awaits persistence, `worker` is
    /// bound to another `Session`, [`WorkerPort::job_ownership`] still reports
    /// [`crate::WorkerJobOwnership::Owned`] for `job`, `job` is unknown, not in
    /// [`JobPhase::InDoubt`], or has no active cancellation signal, or ID allocation,
    /// kernel admission, or persistence fails.
    pub fn resolve_in_doubt_cancelled(&mut self, job: JobId) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        let witness =
            self.probe_unowned_job(job)?.into_cancelled_in_doubt(self.persisted.view())?;
        let job = witness.into_job();
        let accepted = self.apply_coordinator_command(Command::ReportFailure {
            job,
            reason: FailureKind::Cancelled,
        })?;
        let _ = self.recovered_jobs.remove(&job);
        Ok(accepted)
    }

    /// Record typed [`RetrySafetyEvidence`] authorizing retry of an `InDoubt` `Job`,
    /// persisting [`Fact::RetryEvidenceRecorded`].
    ///
    /// Enables a [`Coordinator`] caller (such as a policy controller attesting an
    /// idempotent synthetic step) to record retry authorization directly before
    /// calling [`Self::retry_job`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure awaits cleanup, `EventLog`
    /// capacity is exhausted, a buffered [`WorkerReport`] awaits persistence, `worker` is
    /// bound to another `Session`, [`WorkerPort::job_ownership`] still reports
    /// [`crate::WorkerJobOwnership::Owned`] for `job`, or ID allocation, kernel admission,
    /// or persistence fails.
    pub fn record_retry_evidence(
        &mut self,
        job: JobId,
        evidence: RetrySafetyEvidence,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        let witness = self.probe_unowned_job(job)?;
        self.apply_coordinator_command(Command::RecordRetryEvidence {
            job: witness.into_job(),
            evidence,
        })
    }

    /// Supersede an `InDoubt` `Job` into `Retried` using an accepted [`Fact::RetryEvidenceRecorded`]
    /// event and materialize a fresh replacement `Job`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] if a pending dispatch failure awaits cleanup, `EventLog`
    /// capacity is exhausted, a buffered [`WorkerReport`] awaits persistence, `worker` is
    /// bound to another `Session`, [`WorkerPort::job_ownership`] still reports
    /// [`crate::WorkerJobOwnership::Owned`] for `superseded`, or ID allocation, kernel
    /// admission, or persistence fails.
    pub fn retry_job(
        &mut self,
        superseded: JobId,
        evidence_event: EventId,
    ) -> Result<Accepted<Fact>, RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        let witness = self.probe_unowned_job(superseded)?;
        self.env.next_job_id().map_err(RuntimeError::Env).and_then(|replacement| {
            self.apply_coordinator_command(Command::RetryJob {
                superseded: witness.into_job(),
                replacement,
                evidence_event,
            })
        })
    }

    fn ensure_direct_command_ready(&self) -> Result<(), RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        self.ensure_no_pending_dispatch_failure()?;
        self.ensure_event_log_capacity()?;
        self.ensure_no_pending_report()?;
        Ok(())
    }

    const fn ensure_no_pending_dispatch_failure(&self) -> Result<(), RuntimeError> {
        if let Some(job) = self.pending_dispatch_failure {
            return Err(RuntimeError::PendingDispatchFailure(job));
        }
        Ok(())
    }

    fn ensure_no_pending_report(&self) -> Result<(), RuntimeError>
    where
        W: WorkerPort<Item>,
    {
        if let Some(pending) = self.pending_reports.front() {
            return Err(RuntimeError::PendingWorkerReport(pending.report.job_id()));
        }
        if let Some(report) = self.worker.unacknowledged_report() {
            return Err(RuntimeError::PendingWorkerReport(report.job_id()));
        }
        Ok(())
    }

    fn ensure_event_log_capacity(&self) -> Result<(), RuntimeError> {
        let log = self.persisted.view().event_log();
        if log.len() >= log.max_events().as_usize() {
            return Err(RuntimeError::EventLogCapacityExceeded);
        }
        Ok(())
    }

    fn apply_coordinator_command(
        &mut self,
        command: Command,
    ) -> Result<Accepted<Fact>, RuntimeError> {
        self.ensure_event_log_capacity()?;
        self.env.next_event_id(COORDINATOR_PRODUCER).map_err(RuntimeError::Env).and_then(
            |event_id| {
                let proposal =
                    Proposal::with_diagnostic(event_id, command, self.env.diagnostic_timestamp());
                self.persisted.apply_and_persist(proposal, &self.contexts).and_then(|outcome| {
                    match outcome {
                        PersistedOutcome::Accepted(accepted, _) => Ok(accepted),
                        PersistedOutcome::CapacityExceeded => {
                            Err(RuntimeError::EventLogCapacityExceeded)
                        }
                        PersistedOutcome::Refused { id, reason, .. } => {
                            Err(RuntimeError::Refused { id, refusal: reason.into_refusal() })
                        }
                    }
                })
            },
        )
    }
}

impl<Item, S, P, W, E, R, C, A> Coordinator<Item, S, P, W, E, R, C, A>
where
    Item: Clone + Eq + Hash + ContextItemBytes,
    S: EventLogStore,
    P: PatternCatalog<CapabilityId, GuardTag>,
    W: WorkerPort<Item>,
    E: RuntimeEnv,
    R: Ranker,
    C: ContextStoreSink<Item>,
    A: ArtifactStore,
{
    /// Execute one deterministic coordination tick.
    ///
    /// Follows strict step priority (emitting at most one accepted `Fact` per tick):
    /// 0. Flush any pending dispatch failure recorded after a rejected [`WorkerPort::dispatch`]
    ///    via [`Command::ReportFailure`] with [`FailureKind::CapabilityError`].
    /// 1. Poll one [`WorkerReport`] via [`WorkerPort::poll_durable_report`], acknowledging
    ///    and dropping up to [`MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK`] excess
    ///    capped terminal-job late notifications without touching the `EventLog`, then
    ///    admitting or refusing the next report cleanly and acknowledging via
    ///    [`WorkerPort::acknowledge_report`] only after persistence.
    /// 2. Reconcile any recovered `Submitted`, `Running`, or `CancelObserved` `Job` whose
    ///    [`WorkerPort::job_ownership`] reports [`crate::WorkerJobOwnership::Unknown`] via
    ///    [`Command::MarkInDoubt`] (`Submitted` or `Running`, preserving any durable
    ///    `deadline_epoch_ms` on `JobRecord` and keeping scheduler capacity occupied even
    ///    past deadline expiry because wall-clock expiry does not prove physical stop) or
    ///    [`Command::ReportFailure`] with [`FailureKind::Cancelled`] (`CancelObserved`);
    ///    then terminate any live `CancelObserved` `Job` whose durable `bounding_deadline`
    ///    has been reached according to [`WorkerPort::current_epoch_millis`] via
    ///    [`Command::ReportFailure`] with [`FailureKind::TimedOut`].
    /// 3. Admit an admissible pending `Splice` under the next strictly greater `RevisionId`,
    ///    or reject an inadmissible pending `Splice` once via [`Command::RejectSplice`].
    /// 4. Exit one ready child composite `ScopeInstance`.
    /// 5. Enter one ready composite `Transition` with joined `Dependency` `Context`,
    ///    or reject composite entry once via [`Command::RejectCompositeEntry`] when
    ///    the joined `Dependency` `Context` exceeds `MAX_CONTEXT_ITEMS`.
    /// 6. Materialize one ready atomic `Transition` as a `Created` `Job`.
    /// 7. Run [`plan_submissions`] to submit and dispatch the highest-ranked `Created` `Job`,
    ///    or report `Blocked`, `Stuck`, `Completed`, or `Idle`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when persistence, identifier allocation, context
    /// derivation, or worker dispatch fails, or [`RuntimeError::CancelTerminalOverdue`]
    /// when a tick makes no progress and a `CancelObserved` `Job` exceeds
    /// [`MAX_CANCEL_TERMINAL_WAIT_MILLIS`].
    pub fn tick(&mut self) -> Result<TickOutcome, RuntimeError> {
        if self.persisted.view().steering_state().is_paused() {
            return self.tick_drain_only();
        }
        let outcome = match self.tick_before_submission()? {
            Some(outcome) => outcome,
            None => self.schedule_or_diagnose()?,
        };
        check_cancel_terminal_overdue(
            self.persisted.view(),
            &mut self.cancel_terminal_deadlines,
            self.worker.current_epoch_millis(),
            outcome,
        )
    }

    /// Execute one deterministic coordination tick in drain-only mode.
    ///
    /// Processes pending dispatch failures, worker reports, orphan reconciliation,
    /// pending `Splice` resolution, composite scope exits/entries, and ready atomic
    /// transition materialization without submitting or dispatching any new `Created`
    /// `Job`s.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when persistence, identifier allocation, context
    /// derivation, or worker binding validation fails, or
    /// [`RuntimeError::CancelTerminalOverdue`] under the same condition as [`Self::tick`].
    pub fn tick_drain_only(&mut self) -> Result<TickOutcome, RuntimeError> {
        let outcome = match self.tick_before_submission()? {
            Some(outcome) => outcome,
            None => self.diagnose_without_mutation(),
        };
        check_cancel_terminal_overdue(
            self.persisted.view(),
            &mut self.cancel_terminal_deadlines,
            self.worker.current_epoch_millis(),
            outcome,
        )
    }

    /// Execute one deterministic coordination tick under the explicit [`TickMode`].
    ///
    /// Delegates to [`Self::tick`] for [`TickMode::Normal`] and
    /// [`Self::tick_drain_only`] for [`TickMode::DrainOnly`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when persistence, identifier allocation, context
    /// derivation, worker binding validation, or worker dispatch fails.
    pub fn tick_with_mode(&mut self, mode: TickMode) -> Result<TickOutcome, RuntimeError> {
        if mode.allows_job_submission() { self.tick() } else { self.tick_drain_only() }
    }

    fn tick_before_submission(&mut self) -> Result<Option<TickOutcome>, RuntimeError> {
        self.verify_or_bind_current_worker()?;
        let mut dropped_capped = self.sync_worker_after_mut()?;

        if let Some(job) = self.pending_dispatch_failure {
            let accepted = self.apply_coordinator_command(Command::ReportFailure {
                job,
                reason: FailureKind::CapabilityError,
            })?;
            self.pending_dispatch_failure = None;
            return Ok(Some(TickOutcome::Progressed(accepted)));
        }

        let mut skip_orphan_sweep = false;
        loop {
            if self.pending_reports.is_empty()
                && let Some(polled) = self.worker.poll_durable_report().map(normalize_worker_report)
            {
                let seq = self.worker.unacknowledged_report_seq();
                self.pending_reports.push_back(PendingWorkerReport::new(polled, seq, false));
            }
            match self.settle_front_report()? {
                None => break,
                Some(SettledReport::Processed(outcome)) => return Ok(Some(outcome)),
                Some(SettledReport::Dropped) => {}
            }
            dropped_capped += 1;
            if dropped_capped >= MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK {
                let diagnosis = self.diagnose_without_mutation();
                if diagnosis == TickOutcome::Idle && self.has_ready_structural_work() {
                    skip_orphan_sweep = true;
                    break;
                }
                return Ok(Some(diagnosis));
            }
        }

        if !skip_orphan_sweep && let Some((witness, command)) = self.next_unowned_recovered_job() {
            let job = witness.into_job();
            let accepted = self.apply_coordinator_command(command)?;
            let _ = self.recovered_jobs.remove(&job);
            return Ok(Some(TickOutcome::Progressed(accepted)));
        }

        if !skip_orphan_sweep && let Some(outcome) = self.reconcile_expired_cancel_observed_job()? {
            return Ok(Some(outcome));
        }

        if let Some(outcome) = self.drain_cancelled_session_job()? {
            return Ok(Some(outcome));
        }

        if let Some((scope, source_result_event)) =
            self.persisted.view().pending_expansions().into_iter().next()
        {
            let view = self.persisted.view();
            let admissible_revision = view
                .pending_splice_admissibility(scope, source_result_event)
                .filter(|admissibility| admissibility.is_admissible())
                .and_then(|_| view.highest_revision().next());
            return match admissible_revision {
                Some(new_revision) => self
                    .apply_coordinator_command(Command::AdmitSplice {
                        scope,
                        source_result_event,
                        new_revision,
                    })
                    .map(|accepted| Some(TickOutcome::Progressed(accepted))),
                None => self
                    .apply_coordinator_command(Command::RejectSplice { scope, source_result_event })
                    .map(|accepted| Some(TickOutcome::Progressed(accepted))),
            };
        }

        if let Some((child_scope, exit_token_index)) =
            self.persisted.view().ready_composite_exits().into_iter().next()
        {
            return self
                .apply_coordinator_command(Command::ExitComposite { child_scope, exit_token_index })
                .map(|accepted| Some(TickOutcome::Progressed(accepted)));
        }

        if let Some(ready) = self.persisted.view().ready_composite_entries().into_iter().next() {
            return self.enter_ready_composite(ready).map(Some);
        }

        if let Some(ready) = self.persisted.view().ready_atomic_transitions().into_iter().next() {
            return self.materialize_ready_atomic(ready).map(Some);
        }

        Ok(None)
    }

    fn materialize_ready_atomic(
        &mut self,
        ready: ReadyTransition,
    ) -> Result<TickOutcome, RuntimeError> {
        self.ensure_event_log_capacity()?;
        self.env.next_job_id().map_err(RuntimeError::Env).and_then(|job| {
            self.apply_coordinator_command(Command::CreateJob {
                scope: ready.scope,
                job,
                transition: ready.transition,
                selected_indices: ready.selected_indices,
            })
            .map(TickOutcome::Progressed)
        })
    }

    fn sync_worker_after_mut(&mut self) -> Result<usize, RuntimeError> {
        if !self.needs_cancel_redelivery {
            return Ok(0);
        }
        for pending in &mut self.pending_reports {
            pending.worker_mutated = true;
            pending.reconcile_ownership = true;
        }
        redeliver_outstanding_cancels(self.persisted.view(), &mut self.worker);
        restore_worker_report_cursors(
            &self.persisted,
            &self.persisted_report_metadata,
            &mut self.worker,
        );
        let dropped = match reconcile_persisted_unacknowledged_report(
            &mut self.persisted,
            &self.catalog,
            &self.contexts,
            &self.persisted_report_metadata,
            &self.persisted_reports,
            &self.pending_reports,
            &mut self.worker,
        )? {
            UnackedReconcileOutcome::DroppedCapped(job) => {
                self.watch_job(job);
                1
            }
            UnackedReconcileOutcome::AcknowledgedPersisted(job) => {
                self.watch_job(job);
                0
            }
            UnackedReconcileOutcome::RetainedUnresolved { report, seq } => {
                queue_held_report(
                    &mut self.pending_reports,
                    PendingWorkerReport::new(report, seq, true),
                );
                0
            }
            UnackedReconcileOutcome::None => 0,
        };
        let view = self.persisted.view();
        if self.worker_replaced_fresh {
            for job in collect_recovered_active_jobs(view) {
                let _ = self.recovered_jobs.insert(job);
            }
            self.worker_replaced_fresh = false;
        }
        self.owned_jobs.retain(|job| recovered_reconcile_command(view, *job).is_some());
        let mut lost_ownership = Vec::new();
        for &job in &self.owned_jobs {
            if !self.worker.job_ownership(job).is_owned() {
                lost_ownership.push(job);
            }
        }
        for job in lost_ownership {
            let _ = self.owned_jobs.remove(&job);
            let _ = self.recovered_jobs.insert(job);
        }
        let now = self.worker.current_epoch_millis();
        for job in collect_cancel_observed_jobs(view) {
            let _ = self.recovered_jobs.insert(job);
            record_cancel_terminal_deadline(&mut self.cancel_terminal_deadlines, job, now);
        }
        self.needs_cancel_redelivery = false;
        Ok(dropped)
    }

    fn next_unowned_recovered_job(&mut self) -> Option<(UnownedJobWitness, Command)> {
        let view = self.persisted.view();
        self.recovered_jobs.retain(|job| recovered_reconcile_command(view, *job).is_some());
        self.recovered_jobs.iter().copied().find_map(|job| {
            let witness = UnownedJobWitness::probe(job, self.worker.job_ownership(job)).ok()?;
            recovered_reconcile_command(view, job).map(|cmd| (witness, cmd))
        })
    }

    fn reconcile_expired_cancel_observed_job(
        &mut self,
    ) -> Result<Option<TickOutcome>, RuntimeError> {
        let Some(now) = self.worker.current_epoch_millis() else {
            return Ok(None);
        };
        let Some(job) = find_expired_cancel_observed_job(self.persisted.view(), now) else {
            return Ok(None);
        };
        let accepted = self.apply_coordinator_command(Command::ReportFailure {
            job,
            reason: FailureKind::TimedOut,
        })?;
        let _ = self.recovered_jobs.remove(&job);
        let _ = self.cancel_terminal_deadlines.remove(&job);
        let _ = self.owned_jobs.remove(&job);
        fence_worker_job(self.persisted.view(), &mut self.worker, job);
        Ok(Some(TickOutcome::Progressed(accepted)))
    }

    fn drain_cancelled_session_job(&mut self) -> Result<Option<TickOutcome>, RuntimeError> {
        let next_action = {
            let view = self.persisted.view();
            view.sessions().into_iter().filter(|s| s.status == SessionStatus::Cancelled).find_map(
                |s| {
                    view.session_open_jobs(s.session_id).into_iter().find_map(|job_id| {
                        view.job(job_id).and_then(|rec| match rec.phase() {
                            JobPhase::Created => Some((job_id, false)),
                            JobPhase::Submitted | JobPhase::Running
                                if !rec.is_cancel_requested() =>
                            {
                                Some((job_id, true))
                            }
                            _ => None,
                        })
                    })
                },
            )
        };
        let Some((job, request_cancel)) = next_action else {
            return Ok(None);
        };
        if request_cancel {
            self.apply_coordinator_command(Command::RequestCancel { job }).map(|accepted| {
                self.worker.send_cancel(job, CancelSignal::Requested(accepted.id()));
                Some(TickOutcome::Progressed(accepted))
            })
        } else {
            self.apply_coordinator_command(Command::ReportFailure {
                job,
                reason: FailureKind::Cancelled,
            })
            .map(|accepted| Some(TickOutcome::Progressed(accepted)))
        }
    }

    /// Settle the oldest pending report, if there is one.
    ///
    /// This is the only place that takes a report out of the queue. The functions that settle
    /// it borrow it, so none of them can lose it, and after any error it is in front again.
    fn settle_front_report(&mut self) -> Result<Option<SettledReport>, RuntimeError> {
        let Some(mut pending) = self.pending_reports.pop_front() else {
            return Ok(None);
        };
        let settled = self.settle_report(&mut pending);
        if settled.is_err() {
            self.pending_reports.push_front(pending);
        }
        settled.map(Some)
    }

    /// Drop the report if its sequence number is already consumed or a cap permits dropping it.
    fn drop_report(
        &mut self,
        pending: &PendingWorkerReport<Item>,
    ) -> Result<Option<SettledReport>, RuntimeError> {
        let capped = is_capped_droppable_report(self.persisted.view(), &pending.report);
        let held = pending.seq.map_or(HeldReport::Unsequenced { recorded: false }, |seq| {
            sequenced_report(&self.persisted, &self.persisted_report_metadata, &pending.report, seq)
        });
        let Some(settled_report) = drop_report_disposition(pending.report.job_id(), held, capped)
        else {
            return Ok(None);
        };
        let settled = self.persisted.settle_without_event(&pending.report, pending.seq)?;
        self.acknowledge_pending_report(pending, settled);
        self.watch_forgotten(pending);
        Ok(Some(settled_report))
    }

    fn watch_job(&mut self, job: JobId) {
        record_watched_job(
            &mut self.recovered_jobs,
            &mut self.owned_jobs,
            job,
            self.worker.job_ownership(job).is_owned(),
        );
    }

    /// Preserve orphan job watches whenever a worker forgets a held or displaced report
    /// (via drop or refusal) that may have been the only reason the worker appeared to own it.
    fn watch_forgotten(&mut self, forgotten: &PendingWorkerReport<Item>) {
        if forgotten.reconcile_ownership {
            self.watch_job(forgotten.report.job_id());
        }
    }

    fn settle_report(
        &mut self,
        pending: &mut PendingWorkerReport<Item>,
    ) -> Result<SettledReport, RuntimeError> {
        if let Some(dropped) = self.drop_report(pending)? {
            return Ok(dropped);
        }
        self.ensure_event_log_capacity()?;
        let (command, resolved_pattern) = translate_worker_report(
            &self.persisted,
            &self.catalog,
            &mut self.contexts,
            &mut self.context_sink,
            &pending.report,
        )?;
        pending.event_id = pending.event_id.or_else(|| self.spare_report_event_id.take());
        let event_id = pending.ensure_event_id(&mut self.env)?;
        if let RefusalRoom::Full(limit) = self.refusal_room(pending.report.job_id())
            && let Some(reason) = self.persisted.refusal(event_id, &command, &self.contexts)
        {
            return self.drop_refused(pending, limit, reason).map(SettledReport::Processed);
        }
        self.admit_pending_worker_command(pending, event_id, command, resolved_pattern)
            .map(SettledReport::Processed)
    }

    fn refusal_room(&self, job: JobId) -> RefusalRoom {
        coordinator_refusal_room(&self.stored_refusals, self.persisted.view(), job)
    }

    /// Settle a refused report without persisting a refusal when refusal storage is full.
    fn drop_refused(
        &mut self,
        pending: &mut PendingWorkerReport<Item>,
        limit: RefusalLimit,
        reason: ReportRefusalReason,
    ) -> Result<TickOutcome, RuntimeError> {
        let settled = self.persisted.settle_without_event(&pending.report, pending.seq)?;
        self.spare_report_event_id = pending.event_id.take();
        self.acknowledge_pending_report(pending, settled);
        self.watch_forgotten(pending);
        Ok(TickOutcome::ReportDropped {
            job: pending.report.job_id(),
            cause: ReportDropCause::RefusalNotStored { limit, reason },
        })
    }

    fn admit_pending_worker_command(
        &mut self,
        pending: &mut PendingWorkerReport<Item>,
        event_id: EventId,
        command: Command,
        resolved_pattern: Option<(PatternId, PatternVersion)>,
    ) -> Result<TickOutcome, RuntimeError> {
        let report_job = pending.report.job_id();
        let result =
            match self.admit_worker_command_with_id(pending, event_id, command, resolved_pattern) {
                Err((RuntimeError::Store(err), PersistErrorOrigin::AcceptedJobSucceeded))
                    if err.is_permanent_record_error() =>
                {
                    self.admit_worker_command_with_id(
                        pending,
                        event_id,
                        Command::ReportFailure {
                            job: report_job,
                            reason: FailureKind::ValidationRejected,
                        },
                        None,
                    )
                    .map_err(|(fallback_err, _)| fallback_err)
                }
                Err((_, PersistErrorOrigin::RefusalWithoutRoom(reason))) => {
                    self.drop_refused(pending, RefusalLimit::Log, reason)
                }
                Err((err, _)) => Err(err),
                Ok(outcome) => Ok(outcome),
            };
        if matches!(&result, Err(RuntimeError::Store(StoreError::DuplicateEvent(dup))) if *dup == event_id)
        {
            pending.event_id = None;
        }
        result
    }

    fn acknowledge_pending_report(
        &mut self,
        completed: &PendingWorkerReport<Item>,
        settled: Settled,
    ) {
        let holds_another =
            self.worker.unacknowledged_report().map(normalize_worker_report).is_some_and(
                |unacked| {
                    unacked != completed.report
                        || self.worker.unacknowledged_report_seq() != completed.seq
                },
            );
        if !holds_another {
            acknowledge(&mut self.worker, &completed.report, settled);
        }
        let Some((job, next)) = next_cursor_for(&completed.report, completed.seq) else { return };
        // If the worker still holds another report with a reused number waiting in the queue,
        // wait until that report is settled before advancing its cursor so the drop is reported.
        let reused =
            job_with_reused_number(&self.persisted, &self.persisted_report_metadata, &self.worker);
        if reused != Some(job) {
            let stored = self.persisted.store().job_report_cursor(job);
            self.worker.restore_job_report_cursor(job, merge_worker_cursor(stored, next));
        }
    }

    fn admit_worker_command_with_id(
        &mut self,
        pending: &PendingWorkerReport<Item>,
        event_id: EventId,
        command: Command,
        resolved_pattern: Option<(PatternId, PatternVersion)>,
    ) -> Result<TickOutcome, (RuntimeError, PersistErrorOrigin)> {
        let metadata =
            build_accepted_report_metadata(&pending.report, pending.seq, resolved_pattern);
        let proposal =
            Proposal::with_diagnostic(event_id, command, self.env.diagnostic_timestamp());
        let room = self.refusal_room(pending.report.job_id());
        self.persisted
            .apply_and_persist_with_origin(proposal, &self.contexts, Some(&metadata), room)
            .and_then(|outcome| match outcome {
                PersistedOutcome::Accepted(accepted, settled) => {
                    match accepted.payload() {
                        Fact::CancelAcknowledged { job, .. } | Fact::JobRunning { job, .. } => {
                            if matches!(accepted.payload(), Fact::CancelAcknowledged { .. }) {
                                record_cancel_terminal_deadline(
                                    &mut self.cancel_terminal_deadlines,
                                    *job,
                                    self.worker.current_epoch_millis(),
                                );
                            }
                            if pending.reconcile_ownership {
                                let _ = self.recovered_jobs.insert(*job);
                            }
                            if self.worker.job_ownership(*job).is_owned() {
                                let _ = self.owned_jobs.insert(*job);
                            }
                        }
                        Fact::JobSucceeded { job, .. }
                        | Fact::JobFailed { job, .. }
                        | Fact::JobCancelled { job, .. } => {
                            let _ = self.cancel_terminal_deadlines.remove(job);
                            let _ = self.owned_jobs.remove(job);
                        }
                        _ => {}
                    }
                    drop(self.persisted_report_metadata.insert(accepted.id(), metadata));
                    drop(self.persisted_reports.insert(accepted.id(), pending.report.clone()));
                    self.acknowledge_pending_report(pending, settled);
                    if pending.worker_mutated
                        && let Fact::JobSucceeded { job, .. }
                        | Fact::JobFailed { job, .. }
                        | Fact::JobCancelled { job, .. } = accepted.payload()
                    {
                        fence_worker_job(self.persisted.view(), &mut self.worker, *job);
                    }
                    Ok(TickOutcome::Progressed(accepted))
                }
                PersistedOutcome::CapacityExceeded => {
                    Err((RuntimeError::EventLogCapacityExceeded, PersistErrorOrigin::Other))
                }
                PersistedOutcome::Refused { id, reason, settled } => {
                    record_stored_refusal(
                        &mut self.stored_refusals,
                        pending.report.job_id(),
                        &reason,
                    );
                    self.acknowledge_pending_report(pending, settled);
                    self.watch_forgotten(pending);
                    Ok(TickOutcome::ReportRefused { id, reason })
                }
            })
    }

    fn apply_coordinator_command_with_id(
        &mut self,
        event_id: EventId,
        command: Command,
    ) -> Result<Accepted<Fact>, (RuntimeError, PersistErrorOrigin)> {
        let proposal =
            Proposal::with_diagnostic(event_id, command, self.env.diagnostic_timestamp());
        self.persisted
            .apply_and_persist_with_origin(proposal, &self.contexts, None, RefusalRoom::Free)
            .and_then(|outcome| match outcome {
                PersistedOutcome::Accepted(accepted, _) => Ok(accepted),
                PersistedOutcome::CapacityExceeded => {
                    Err((RuntimeError::EventLogCapacityExceeded, PersistErrorOrigin::Other))
                }
                PersistedOutcome::Refused { id, reason, .. } => Err((
                    RuntimeError::Refused { id, refusal: reason.into_refusal() },
                    PersistErrorOrigin::Other,
                )),
            })
    }

    fn composite_rejection_reason_for_store_error(
        err: &StoreError,
    ) -> Option<CompositeEntryRejectionReason> {
        match err {
            StoreError::RecordTooLarge { .. } => {
                Some(CompositeEntryRejectionReason::RecordTooLarge)
            }
            StoreError::InvalidRecord(_) => Some(CompositeEntryRejectionReason::InvalidRecord),
            StoreError::DuplicateEvent(_)
            | StoreError::UnsupportedFormatVersion(_)
            | StoreError::CapacityExceeded { .. }
            | StoreError::UnsupportedOperation(_)
            | StoreError::CausalViolation(_)
            | StoreError::ContextIntegrity(_)
            | StoreError::CorruptLog { .. }
            | StoreError::InvalidPath(_)
            | StoreError::Poisoned(_)
            | StoreError::IdentityLost(_)
            | StoreError::RollbackFailed { .. }
            | StoreError::LockHeld
            | StoreError::Io { .. } => None,
        }
    }

    fn enter_ready_composite(
        &mut self,
        ready: ReadyTransition,
    ) -> Result<TickOutcome, RuntimeError> {
        self.ensure_event_log_capacity()?;
        match self.persisted.view().derive_composite_entry_input(&ready, &self.contexts) {
            Ok(entry) => match self.intern_and_persist_context(entry.context) {
                Ok(entry_context_id) => {
                    let child_scope = self.env.next_scope_id().map_err(RuntimeError::Env)?;
                    let event_id =
                        self.env.next_event_id(COORDINATOR_PRODUCER).map_err(RuntimeError::Env)?;
                    let enter_cmd = Command::EnterComposite {
                        parent_scope: ready.scope,
                        child_scope,
                        transition: ready.transition,
                        selected_indices: ready.selected_indices.clone(),
                        entry_context_id,
                    };
                    match self.apply_coordinator_command_with_id(event_id, enter_cmd) {
                        Ok(accepted) => Ok(TickOutcome::Progressed(accepted)),
                        Err((
                            RuntimeError::Store(err),
                            PersistErrorOrigin::AcceptedCompositeEntered,
                        )) => match Self::composite_rejection_reason_for_store_error(&err) {
                            Some(reason) => self
                                .apply_coordinator_command_with_id(
                                    event_id,
                                    Command::RejectCompositeEntry {
                                        parent_scope: ready.scope,
                                        transition: ready.transition,
                                        selected_indices: ready.selected_indices,
                                        reason,
                                    },
                                )
                                .map(TickOutcome::Progressed)
                                .map_err(|(fallback_err, _)| fallback_err),
                            None => Err(RuntimeError::Store(err)),
                        },
                        Err((err, _)) => Err(err),
                    }
                }
                Err(RuntimeError::Store(err)) => {
                    match Self::composite_rejection_reason_for_store_error(&err) {
                        Some(reason) => self
                            .apply_coordinator_command(Command::RejectCompositeEntry {
                                parent_scope: ready.scope,
                                transition: ready.transition,
                                selected_indices: ready.selected_indices,
                                reason,
                            })
                            .map(TickOutcome::Progressed),
                        None => Err(RuntimeError::Store(err)),
                    }
                }
                Err(err) => Err(err),
            },
            Err(KernelError::Context(ContextError::LimitExceeded)) => self
                .apply_coordinator_command(Command::RejectCompositeEntry {
                    parent_scope: ready.scope,
                    transition: ready.transition,
                    selected_indices: ready.selected_indices,
                    reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                })
                .map(TickOutcome::Progressed),
            Err(KernelError::Context(ContextError::ByteLimitExceeded)) => self
                .apply_coordinator_command(Command::RejectCompositeEntry {
                    parent_scope: ready.scope,
                    transition: ready.transition,
                    selected_indices: ready.selected_indices,
                    reason: CompositeEntryRejectionReason::RecordTooLarge,
                })
                .map(TickOutcome::Progressed),
            Err(err) => Err(RuntimeError::Kernel(err)),
        }
    }

    fn has_ready_structural_work(&self) -> bool {
        let view = self.persisted.view();
        !view.pending_expansions().is_empty()
            || !view.ready_composite_exits().is_empty()
            || !view.ready_composite_entries().is_empty()
            || !view.ready_atomic_transitions().is_empty()
    }

    fn materialize_diagnosed_tick(
        view: ExecutionView<'_>,
        diagnosed: DiagnosedTickOutcome<Vec<UnmatchedDataToken>>,
    ) -> TickOutcome {
        match diagnosed {
            DiagnosedTickOutcome::Completed => TickOutcome::Completed(view.root_exit_tokens()),
            DiagnosedTickOutcome::Blocked(counts) => TickOutcome::Blocked(counts),
            DiagnosedTickOutcome::Stuck(tokens) => TickOutcome::Stuck(tokens),
            DiagnosedTickOutcome::Idle => TickOutcome::Idle,
        }
    }

    fn diagnose_without_mutation(&self) -> TickOutcome {
        let view = self.persisted.view();
        let input = match plan_diagnosis(&view, &self.policy) {
            DiagnosisDisposition::Selected(counts) => TickDiagnosisInput::Selected(counts),
            DiagnosisDisposition::Blocked(counts) => TickDiagnosisInput::Blocked(counts),
            DiagnosisDisposition::Stuck(tokens) => TickDiagnosisInput::Stuck(tokens.into_vec()),
            DiagnosisDisposition::Waiting => TickDiagnosisInput::Waiting {
                root_exited: view.is_root_exited(),
                scopes_drained: view.is_all_scopes_drained(),
            },
        };
        Self::materialize_diagnosed_tick(view, diagnose_tick_outcome(input))
    }

    fn schedule_or_diagnose(&mut self) -> Result<TickOutcome, RuntimeError> {
        let view = self.persisted.view();
        let input = match plan_submissions(&view, &self.policy) {
            SessionDisposition::Selected(batch) => {
                return self.submit_and_dispatch(batch.first());
            }
            SessionDisposition::Blocked(counts) => TickDiagnosisInput::Blocked(counts),
            SessionDisposition::Stuck(tokens) => TickDiagnosisInput::Stuck(tokens.into_vec()),
            SessionDisposition::Waiting => TickDiagnosisInput::Waiting {
                root_exited: view.is_root_exited(),
                scopes_drained: view.is_all_scopes_drained(),
            },
        };
        Ok(Self::materialize_diagnosed_tick(view, diagnose_tick_outcome(input)))
    }

    fn submit_and_dispatch(&mut self, job_id: JobId) -> Result<TickOutcome, RuntimeError> {
        let (session_id, scope, transition) = self
            .persisted
            .view()
            .job(job_id)
            .map(|rec| (rec.session_id, rec.scope, rec.transition))
            .ok_or(RuntimeError::Kernel(KernelError::UnknownJob(job_id)))?;

        let input = match self.persisted.derive_effective_input(job_id, &self.contexts) {
            Ok(input) => input,
            Err(KernelError::Context(
                ContextError::LimitExceeded | ContextError::ByteLimitExceeded,
            )) => {
                return self
                    .apply_coordinator_command(Command::ReportFailure {
                        job: job_id,
                        reason: FailureKind::ValidationRejected,
                    })
                    .map(TickOutcome::Progressed);
            }
            Err(err) => return Err(RuntimeError::Kernel(err)),
        };

        let deadline_epoch_ms = self.worker.next_job_deadline(crate::JobDeadlineTarget {
            scope,
            transition,
            capability: *input.capability(),
        });
        let dispatched = DispatchedJob { job_id, scope, transition, input, deadline_epoch_ms };
        let view = self.persisted.view();
        let session_guidance = view.session_pending_guidance(session_id);
        let guidance_to_deliver = if session_guidance.is_empty() {
            view.pending_guidance().to_vec()
        } else {
            session_guidance.to_vec()
        };
        let provenance = self.worker.steered_producer_provenance(&dispatched, &guidance_to_deliver);
        let producer_descriptor_id = match provenance {
            crate::producer::ProducerProvenance::Recorded(recorded) => {
                Some(recorded.store_in(&mut self.artifacts).map_err(RuntimeError::Artifact)?)
            }
            crate::producer::ProducerProvenance::Synthetic => None,
        };
        let accepted = self.apply_coordinator_command(Command::SubmitJob {
            job: job_id,
            deadline_epoch_ms,
            producer_descriptor_id,
        })?;
        match self.worker.dispatch_with_guidance(dispatched, &guidance_to_deliver) {
            Ok(()) => {
                if self.worker.job_ownership(job_id).is_owned() {
                    let _ = self.owned_jobs.insert(job_id);
                }
                Ok(TickOutcome::Progressed(accepted))
            }
            Err(worker_err) => {
                self.pending_dispatch_failure = Some(job_id);
                Err(RuntimeError::Worker(worker_err))
            }
        }
    }
}

fn recovered_reconcile_command(view: ExecutionView<'_>, job: JobId) -> Option<Command> {
    let rec = view.job(job)?;
    match rec.phase() {
        JobPhase::Submitted | JobPhase::Running => Some(Command::MarkInDoubt { job }),
        JobPhase::CancelObserved => {
            Some(Command::ReportFailure { job, reason: FailureKind::Cancelled })
        }
        _ => None,
    }
}

fn collect_recovered_active_jobs(view: ExecutionView<'_>) -> BTreeSet<JobId> {
    let mut active = BTreeSet::new();
    for accepted in view.event_log().accepted() {
        if let Fact::JobSubmitted { job, .. } = accepted.payload()
            && recovered_reconcile_command(view, *job).is_some()
        {
            let _ = active.insert(*job);
        }
    }
    active
}

fn collect_cancel_observed_jobs(view: ExecutionView<'_>) -> BTreeSet<JobId> {
    let mut observed = BTreeSet::new();
    for accepted in view.event_log().accepted() {
        if let Fact::CancelAcknowledged { job, .. } = accepted.payload()
            && view.job(*job).is_some_and(|rec| rec.phase() == JobPhase::CancelObserved)
        {
            let _ = observed.insert(*job);
        }
    }
    observed
}

fn find_expired_cancel_observed_job(view: ExecutionView<'_>, now: EpochMillis) -> Option<JobId> {
    view.event_log()
        .accepted()
        .iter()
        .filter_map(|accepted| match accepted.payload() {
            Fact::CancelAcknowledged { job, .. }
                if view.job(*job).is_some_and(|rec| {
                    check_cancel_observed_deadline_expired(rec.lifecycle, now)
                }) =>
            {
                Some(*job)
            }
            _ => None,
        })
        .min()
}

fn record_cancel_terminal_deadline(
    deadlines: &mut BTreeMap<JobId, EpochMillis>,
    job: JobId,
    now: Option<EpochMillis>,
) {
    if let Some(now) = now {
        let _ = deadlines
            .entry(job)
            .or_insert_with(|| now.saturating_add_millis(MAX_CANCEL_TERMINAL_WAIT_MILLIS));
    }
}

fn init_cancel_terminal_deadlines(
    view: ExecutionView<'_>,
    now: Option<EpochMillis>,
) -> BTreeMap<JobId, EpochMillis> {
    let mut deadlines = BTreeMap::new();
    for job in collect_cancel_observed_jobs(view) {
        record_cancel_terminal_deadline(&mut deadlines, job, now);
    }
    deadlines
}

fn check_cancel_terminal_overdue(
    view: ExecutionView<'_>,
    deadlines: &mut BTreeMap<JobId, EpochMillis>,
    now: Option<EpochMillis>,
    outcome: TickOutcome,
) -> Result<TickOutcome, RuntimeError> {
    if outcome.kind().made_progress() {
        return Ok(outcome);
    }
    deadlines
        .retain(|job, _| view.job(*job).is_some_and(|rec| rec.phase() == JobPhase::CancelObserved));
    let Some(now) = now else {
        return Ok(outcome);
    };
    deadlines
        .iter()
        .find(|(_, deadline)| now.has_reached(**deadline))
        .map_or(Ok(outcome), |(&job, _)| Err(RuntimeError::CancelTerminalOverdue(job)))
}

fn collect_outstanding_cancel_jobs(view: ExecutionView<'_>) -> BTreeMap<JobId, EventId> {
    let mut pending_cancels = BTreeMap::new();
    for accepted in view.event_log().accepted() {
        if let Fact::CancelRequested { job, .. } = accepted.payload() {
            let _ = pending_cancels.insert(*job, accepted.id());
        }
    }
    pending_cancels
}

fn collect_retired_jobs(view: ExecutionView<'_>) -> BTreeSet<JobId> {
    let mut retired = BTreeSet::new();
    for accepted in view.event_log().accepted() {
        let maybe_job = match accepted.payload() {
            Fact::JobSucceeded { job, .. }
            | Fact::JobFailed { job, .. }
            | Fact::JobCancelled { job, .. } => Some(*job),
            Fact::JobRetried { superseded, .. } => Some(*superseded),
            _ => None,
        };
        if let Some(job) = maybe_job {
            let _ = retired.insert(job);
        }
    }
    retired
}

fn fence_worker_job<Item, W: WorkerPort<Item>>(
    view: ExecutionView<'_>,
    worker: &mut W,
    job: JobId,
) {
    let signal = view
        .cancel_requested_event(job)
        .map_or(CancelSignal::FenceRetired, CancelSignal::Requested);
    worker.send_cancel(job, signal);
}

fn redeliver_outstanding_cancels<Item, W: WorkerPort<Item>>(
    view: ExecutionView<'_>,
    worker: &mut W,
) {
    let cancel_jobs = collect_outstanding_cancel_jobs(view);
    for (&job, &cancel_event) in &cancel_jobs {
        worker.send_cancel(job, CancelSignal::Requested(cancel_event));
    }
    for job in collect_retired_jobs(view) {
        if !cancel_jobs.contains_key(&job) {
            worker.send_cancel(job, CancelSignal::FenceRetired);
        }
    }
}

pub(crate) const fn fact_worker_report_job(fact: &Fact) -> Option<JobId> {
    match fact {
        Fact::JobRunning { job, .. }
        | Fact::JobInDoubt { job, .. }
        | Fact::RetryEvidenceRecorded { job, .. }
        | Fact::CancelAcknowledged { job, .. }
        | Fact::JobSucceeded { job, .. }
        | Fact::JobFailed { job, .. }
        | Fact::JobCancelled { job, .. }
        | Fact::LateNotificationRecorded { job, .. } => Some(*job),
        Fact::SessionStarted { .. }
        | Fact::SessionCompleted { .. }
        | Fact::SessionCancelled { .. }
        | Fact::ContextUpdated { .. }
        | Fact::JobCreated { .. }
        | Fact::CompositeEntered { .. }
        | Fact::CompositeEntryRejected { .. }
        | Fact::CompositeExited { .. }
        | Fact::JobSubmitted { .. }
        | Fact::JobRetried { .. }
        | Fact::CancelRequested { .. }
        | Fact::SpliceAdmitted { .. }
        | Fact::SpliceRejected { .. }
        | Fact::AdmissionsPaused { .. }
        | Fact::AdmissionsResumed { .. }
        | Fact::SteeringGuidanceQueued { .. } => None,
    }
}

fn classify_sequenced_number_record(
    view: ExecutionView<'_>,
    stored: Option<JobReportCursor>,
    lookup_metadata: &dyn Fn(EventId) -> Option<AcceptedReportMetadata>,
    job: JobId,
    seq: JobReportSeq,
    report_digest: WorkerReportDigest,
) -> HeldReport {
    if !stored.is_some_and(|cursor| cursor.is_consumed(seq)) {
        return HeldReport::Sequenced { seq, stored, record: NumberRecord::Unknown };
    }
    let place = Some((job, JobReportCursor::after_consumed(seq)));
    let digest = view
        .event_log()
        .accepted()
        .iter()
        .rev()
        .filter(|event| *event.id().producer() == WORKER_PRODUCER.as_u16())
        .filter_map(|event| lookup_metadata(event.id()))
        .find(|metadata| metadata.job_report_cursor == place)
        .and_then(|metadata| metadata.report_digest);
    let record = digest.map_or(NumberRecord::Unknown, |digest| {
        if digest == report_digest { NumberRecord::Same } else { NumberRecord::Different }
    });
    HeldReport::Sequenced { seq, stored, record }
}

fn lookup_report_metadata(
    store: &dyn EventLogStore,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    id: EventId,
) -> Option<AcceptedReportMetadata> {
    in_memory_metadata.get(&id).cloned().or_else(|| store.accepted_report_metadata(id))
}

fn sequenced_report_from_store(
    view: ExecutionView<'_>,
    store: &dyn EventLogStore,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    job: JobId,
    seq: JobReportSeq,
    digest: WorkerReportDigest,
) -> HeldReport {
    let stored = store.job_report_cursor(job);
    classify_sequenced_number_record(
        view,
        stored,
        &|id| lookup_report_metadata(store, in_memory_metadata, id),
        job,
        seq,
        digest,
    )
}

fn sequenced_report<Item: ContextItemBytes, S: EventLogStore>(
    persisted: &PersistedState<S>,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    report: &WorkerReport<Item>,
    seq: JobReportSeq,
) -> HeldReport {
    sequenced_report_from_store(
        persisted.view(),
        persisted.store(),
        in_memory_metadata,
        report.job_id(),
        seq,
        compute_worker_report_digest(report),
    )
}

fn reused_number_job(held: HeldReport, job: JobId) -> Option<JobId> {
    match held.fate(false) {
        HeldReportFate::ForgetReused(_) => Some(job),
        HeldReportFate::Queue
        | HeldReportFate::LeaveHeld
        | HeldReportFate::ForgetProcessed
        | HeldReportFate::ForgetUsed(_)
        | HeldReportFate::ForgetCapped => None,
    }
}

fn job_with_reused_number<Item: Clone + ContextItemBytes, S: EventLogStore, W: WorkerPort<Item>>(
    persisted: &PersistedState<S>,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    worker: &W,
) -> Option<JobId> {
    let report = worker.unacknowledged_report().map(normalize_worker_report)?;
    let seq = worker.unacknowledged_report_seq()?;
    let held = sequenced_report(persisted, in_memory_metadata, &report, seq);
    reused_number_job(held, report.job_id())
}

fn queue_held_report<Item: PartialEq>(
    pending_reports: &mut VecDeque<PendingWorkerReport<Item>>,
    held: PendingWorkerReport<Item>,
) {
    if !pending_reports
        .iter()
        .any(|pending| (&pending.report, pending.seq) == (&held.report, held.seq))
    {
        pending_reports.push_back(held);
    }
}

fn compute_worker_report_cursors(
    view: ExecutionView<'_>,
    store: &dyn EventLogStore,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    reused: Option<JobId>,
) -> BTreeMap<JobId, JobReportCursor> {
    let mut counts: BTreeMap<JobId, u64> = BTreeMap::new();
    for accepted in view.event_log().accepted() {
        if let Fact::JobSubmitted { job, .. } = accepted.payload() {
            let _ = counts.entry(*job).or_insert(0);
        }
        if *accepted.id().producer() == WORKER_PRODUCER.as_u16()
            && let Some(job) = fact_worker_report_job(accepted.payload())
        {
            let stored = lookup_report_metadata(store, in_memory_metadata, accepted.id())
                .unwrap_or_default();
            if may_have_number(stored.report_digest.is_some(), stored.job_report_cursor.is_some()) {
                let _ = counts.entry(job).and_modify(|count| *count = count.saturating_add(1));
            }
        }
    }
    let mut cursors = ReportCursors::with_max_records(0);
    for (job, cursor) in store.job_report_cursors() {
        cursors.advance(job, cursor);
    }
    for (job, count) in counts {
        cursors.rebuild(job, count);
    }
    let mut map = cursors.to_map();
    if let Some(reused_job) = reused {
        let _ = map.remove(&reused_job);
    }
    map
}

fn restore_worker_report_cursors<
    Item: Clone + ContextItemBytes,
    S: EventLogStore,
    W: WorkerPort<Item>,
>(
    persisted: &PersistedState<S>,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    worker: &mut W,
) {
    let reused = job_with_reused_number(persisted, in_memory_metadata, &*worker);
    for (job, cursor) in compute_worker_report_cursors(
        persisted.view(),
        persisted.store(),
        in_memory_metadata,
        reused,
    ) {
        worker.restore_job_report_cursor(job, cursor);
    }
}

fn next_phase_for_job_fact(fact: &Fact, target_job: JobId) -> Option<JobPhase> {
    match fact {
        Fact::JobCreated { job, .. } if *job == target_job => Some(JobPhase::Created),
        Fact::JobRetried { replacement, .. } if *replacement == target_job => {
            Some(JobPhase::Created)
        }
        Fact::JobSubmitted { job, .. } if *job == target_job => Some(JobPhase::Submitted),
        Fact::JobRunning { job, .. } if *job == target_job => Some(JobPhase::Running),
        Fact::JobInDoubt { job, .. } if *job == target_job => Some(JobPhase::InDoubt),
        Fact::CancelAcknowledged { job, .. } if *job == target_job => {
            Some(JobPhase::CancelObserved)
        }
        Fact::JobSucceeded { job, .. } if *job == target_job => Some(JobPhase::Succeeded),
        Fact::JobFailed { job, .. } if *job == target_job => Some(JobPhase::Failed),
        Fact::JobCancelled { job, .. } if *job == target_job => Some(JobPhase::Cancelled),
        Fact::JobRetried { superseded, .. } if *superseded == target_job => Some(JobPhase::Retried),
        _ => None,
    }
}

fn phase_before_fact_for_job(
    accepted: &[Accepted<Fact>],
    target_job: JobId,
    target_idx: usize,
) -> Option<JobPhase> {
    let mut phase = None;
    for ev in accepted.iter().take(target_idx) {
        if let Some(next) = next_phase_for_job_fact(ev.payload(), target_job) {
            phase = Some(next);
        }
    }
    phase
}

fn last_phase_change(accepted: &[Accepted<Fact>], job: JobId) -> Option<&Accepted<Fact>> {
    accepted.iter().rev().find(|event| next_phase_for_job_fact(event.payload(), job).is_some())
}

fn last_phase_transition_for_job(
    accepted: &[Accepted<Fact>],
    target_job: JobId,
) -> Option<(JobPhase, JobPhase)> {
    let mut prev = None;
    let mut last = None;
    for ev in accepted {
        if let Some(next) = next_phase_for_job_fact(ev.payload(), target_job) {
            if let Some(before) = prev {
                last = Some((before, next));
            }
            prev = Some(next);
        }
    }
    last
}

/// Let `worker` forget `report`. This is the only call of [`WorkerPort::acknowledge_report`]
/// by the coordinator, and `settled` shows that the report was dealt with before.
fn acknowledge<Item, W: WorkerPort<Item>>(
    worker: &mut W,
    report: &WorkerReport<Item>,
    _settled: Settled,
) {
    worker.acknowledge_report(report.job_id());
}

fn next_cursor_for<Item>(
    report: &WorkerReport<Item>,
    seq: Option<JobReportSeq>,
) -> Option<(JobId, JobReportCursor)> {
    seq.map(|s| (report.job_id(), JobReportCursor::after_consumed(s)))
}

fn build_accepted_report_metadata<Item: ContextItemBytes>(
    report: &WorkerReport<Item>,
    seq: Option<JobReportSeq>,
    resolved_pattern: Option<(PatternId, PatternVersion)>,
) -> AcceptedReportMetadata {
    let report_digest = Some(compute_worker_report_digest(report));
    let (expansion_identity, resolved_pattern, succeeded_outcome) = match report {
        WorkerReport::Succeeded { outcome, expansion, .. } => (
            Some(ExpansionProposalIdentity::from_proposal(expansion.as_ref())),
            resolved_pattern,
            Some(*outcome),
        ),
        _ => (None, None, None),
    };
    AcceptedReportMetadata {
        report_digest,
        expansion_identity,
        resolved_pattern,
        succeeded_outcome,
        job_report_cursor: next_cursor_for(report, seq),
    }
}

type DeriveEffectiveInputFn<'a, Item> =
    &'a dyn Fn(
        JobId,
        &ContextStore<Item>,
    ) -> Result<symbiote_context::EffectiveInput<CapabilityId, Item>, KernelError>;

type ResolveExactPatternFn<'a> =
    &'a dyn Fn(&PatternId, PatternVersion) -> Option<WorkflowNet<CapabilityId, GuardTag>>;

#[expect(
    clippy::too_many_arguments,
    reason = "internal recovery helper matching persisted JobSucceeded/ValidationRejected facts"
)]
fn is_succeeded_report_already_persisted<Item: Clone + Eq + Hash + ContextItemBytes>(
    view: ExecutionView<'_>,
    lookup_metadata: &dyn Fn(EventId) -> Option<AcceptedReportMetadata>,
    resolve_proposal: &dyn Fn(&ExpansionProposal) -> Option<WorkflowNet<CapabilityId, GuardTag>>,
    resolve_exact_pattern: ResolveExactPatternFn<'_>,
    derive_input: DeriveEffectiveInputFn<'_, Item>,
    contexts: &ContextStore<Item>,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    in_memory_reports: &BTreeMap<EventId, WorkerReport<Item>>,
    report: &WorkerReport<Item>,
    report_digest: WorkerReportDigest,
    job: JobId,
    outcome: GuardTag,
    context_delta: &[Item],
    expansion: Option<&ExpansionProposal>,
) -> bool {
    let accepted = view.event_log().accepted();
    let expected_identity = ExpansionProposalIdentity::from_proposal(expansion);
    let recorded_metadata =
        |ev_id: EventId| lookup_metadata(ev_id).or_else(|| in_memory_metadata.get(&ev_id).cloned());
    accepted.iter().enumerate().any(|(idx, ev)| {
        if *ev.id().producer() != WORKER_PRODUCER.as_u16() {
            return false;
        }
        match ev.payload() {
            Fact::JobSucceeded {
                job: persisted_job,
                outcome: persisted_outcome,
                output_context_id,
                proposed_expansion,
                ..
            } => {
                if *persisted_job != job || *persisted_outcome != outcome {
                    return false;
                }
                if in_memory_reports.get(&ev.id()).is_some_and(|orig| orig != report) {
                    return false;
                }
                let meta = recorded_metadata(ev.id());
                if let Some(meta) = meta.as_ref()
                    && (meta
                        .expansion_identity
                        .as_ref()
                        .is_some_and(|recorded| *recorded != expected_identity)
                        || meta.report_digest.is_some_and(|recorded| recorded != report_digest))
                {
                    return false;
                }
                let expansion_matches = match (expansion, proposed_expansion) {
                    (None, None) => true,
                    (Some(ExpansionProposal::Inline(wf)), Some(persisted_wf)) => {
                        meta.as_ref().is_none_or(|m| m.resolved_pattern.is_none())
                            && wf == persisted_wf
                    }
                    (
                        Some(proposal @ ExpansionProposal::PatternRef { id, version }),
                        Some(persisted_wf),
                    ) => {
                        if let Some((resolved_id, resolved_ver)) =
                            meta.as_ref().and_then(|m| m.resolved_pattern.as_ref())
                        {
                            resolved_id == id
                                && version.is_none_or(|v| v == *resolved_ver)
                                && resolve_exact_pattern(resolved_id, *resolved_ver).as_ref()
                                    == Some(persisted_wf)
                        } else {
                            resolve_proposal(proposal).as_ref() == Some(persisted_wf)
                        }
                    }
                    _ => false,
                };
                if !expansion_matches {
                    return false;
                }
                let Ok(input) = derive_input(job, contexts) else {
                    return false;
                };
                let Ok(expected_ctx) = input.context().extend(context_delta) else {
                    return false;
                };
                contexts.get(*output_context_id) == Some(&expected_ctx)
            }
            Fact::JobFailed {
                job: persisted_job, reason: FailureKind::ValidationRejected, ..
            } => {
                *persisted_job == job
                    && phase_before_fact_for_job(accepted, job, idx) == Some(JobPhase::Running)
                    && in_memory_reports.get(&ev.id()) == Some(report)
            }
            _ => false,
        }
    })
}

fn is_unacknowledged_report_already_persisted<
    Item: Clone + Eq + Hash + ContextItemBytes,
    S: EventLogStore,
    P: PatternCatalog<CapabilityId, GuardTag>,
>(
    persisted: &PersistedState<S>,
    catalog: &P,
    contexts: &ContextStore<Item>,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    in_memory_reports: &BTreeMap<EventId, WorkerReport<Item>>,
    report: &WorkerReport<Item>,
) -> bool {
    is_unacknowledged_report_already_persisted_dyn(
        persisted.view(),
        &|ev_id| persisted.store().accepted_report_metadata(ev_id),
        &|proposal| proposal.resolve(catalog),
        &|id, ver| catalog.get(id, ver).map(|pat| pat.workflow().clone()),
        &|job, ctxs| persisted.derive_effective_input(job, ctxs),
        contexts,
        in_memory_metadata,
        in_memory_reports,
        report,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal recovery helper dispatches report variants without S/P monomorphization"
)]
fn is_unacknowledged_report_already_persisted_dyn<Item: Clone + Eq + Hash + ContextItemBytes>(
    view: ExecutionView<'_>,
    lookup_metadata: &dyn Fn(EventId) -> Option<AcceptedReportMetadata>,
    resolve_proposal: &dyn Fn(&ExpansionProposal) -> Option<WorkflowNet<CapabilityId, GuardTag>>,
    resolve_exact_pattern: ResolveExactPatternFn<'_>,
    derive_input: DeriveEffectiveInputFn<'_, Item>,
    contexts: &ContextStore<Item>,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    in_memory_reports: &BTreeMap<EventId, WorkerReport<Item>>,
    report: &WorkerReport<Item>,
) -> bool {
    let accepted = view.event_log().accepted();
    let report_digest = compute_worker_report_digest(report);
    let recorded_metadata =
        |ev_id: EventId| lookup_metadata(ev_id).or_else(|| in_memory_metadata.get(&ev_id).cloned());
    match report {
        WorkerReport::CancelAcknowledged { job, cancel_event } => {
            view.cancel_requested_event(*job) == Some(*cancel_event) && accepted.iter().any(|ev| {
                *ev.id().producer() == WORKER_PRODUCER.as_u16()
                    && matches!(ev.payload(), Fact::CancelAcknowledged { job: j, .. } if j == job)
            })
        }
        WorkerReport::Succeeded { job, outcome, context_delta, expansion } => {
            is_succeeded_report_already_persisted(
                view,
                lookup_metadata,
                resolve_proposal,
                resolve_exact_pattern,
                derive_input,
                contexts,
                in_memory_metadata,
                in_memory_reports,
                report,
                report_digest,
                *job,
                *outcome,
                context_delta,
                expansion.as_ref(),
            )
        }
        WorkerReport::Failed { job, reason: FailureKind::Cancelled } => accepted.iter().any(|ev| {
            *ev.id().producer() == WORKER_PRODUCER.as_u16()
                && matches!(ev.payload(), Fact::JobCancelled { job: j, .. } if j == job)
                && in_memory_reports.get(&ev.id()).is_none_or(|orig| orig == report)
        }),
        WorkerReport::Failed { job, reason: FailureKind::ValidationRejected } => {
            accepted.iter().any(|ev| {
                *ev.id().producer() == WORKER_PRODUCER.as_u16()
                    && matches!(
                        ev.payload(),
                        Fact::JobFailed { job: j, reason: FailureKind::ValidationRejected, .. }
                            if j == job
                    )
                    && (in_memory_reports.get(&ev.id()) == Some(report)
                        || (in_memory_reports.get(&ev.id()).is_none()
                            && recorded_metadata(ev.id()).is_some_and(|meta| {
                                meta.expansion_identity.is_none()
                                    && meta.succeeded_outcome.is_none()
                                    && meta.report_digest == Some(report_digest)
                            })))
            })
        }
        WorkerReport::Failed { job, reason } => accepted.iter().any(|ev| {
            *ev.id().producer() == WORKER_PRODUCER.as_u16()
                && matches!(
                    ev.payload(),
                    Fact::JobFailed { job: j, reason: r, .. } if j == job && r == reason
                )
                && in_memory_reports.get(&ev.id()).is_none_or(|orig| orig == report)
                && recorded_metadata(ev.id()).is_none_or(|meta| {
                    meta.expansion_identity.is_none()
                        && meta.succeeded_outcome.is_none()
                        && meta.report_digest.is_none_or(|d| d == report_digest)
                })
        }),
        WorkerReport::Started { job } => {
            view.job(*job).is_some_and(|rec| rec.phase() == JobPhase::Running)
                && last_phase_transition_for_job(accepted, *job)
                    == Some((JobPhase::Submitted, JobPhase::Running))
        }
        WorkerReport::Reconciled { job } => {
            view.job(*job).is_some_and(|rec| rec.phase() == JobPhase::Running)
                && last_phase_transition_for_job(accepted, *job)
                    == Some((JobPhase::InDoubt, JobPhase::Running))
        }
        WorkerReport::RetryEvidence { job, evidence } => {
            // A held unsequenced report does not identify which doubt episode it answered.
            // If the job already has equal recorded evidence from any doubt, treat the held
            // report as already recorded so stale evidence cannot authorize a later doubt.
            accepted.iter().any(|event| {
                matches!(
                    event.payload(),
                    Fact::RetryEvidenceRecorded { job: j, evidence: e, .. }
                        if j == job && e == evidence
                )
            })
        }
        // `HeldReport::Doubt` decides about `InDoubt` before this helper runs.
        // The log cannot match an unsequenced refusal or late notification, so those are
        // processed again unless a cap drops them (`WorkerReport` documents why).
        WorkerReport::InDoubt { .. } | WorkerReport::LateNotification { .. } => false,
    }
}

fn is_capped_late_notification<Item>(view: ExecutionView<'_>, report: &WorkerReport<Item>) -> bool {
    let WorkerReport::LateNotification { job, .. } = report else {
        return false;
    };
    let Some((record, count)) = view.job(*job).zip(view.late_notification_count(*job)) else {
        return false;
    };
    matches!(record.phase(), JobPhase::Retried | JobPhase::Failed | JobPhase::Cancelled)
        && (!count.can_record()
            || view
                .session_late_notification_count_for(record.session_id)
                .is_some_and(|session_count| !session_count.can_record()))
}

fn is_capped_retry_evidence<Item>(view: ExecutionView<'_>, report: &WorkerReport<Item>) -> bool {
    let WorkerReport::RetryEvidence { job, .. } = report else {
        return false;
    };
    let Some(record) = view.job(*job) else {
        return false;
    };
    if record.phase() != JobPhase::InDoubt {
        return false;
    }
    if record.is_cancel_requested() {
        return true;
    }
    view.retry_evidence_count(*job).is_some_and(|count| !count.can_record())
}

fn is_capped_droppable_report<Item>(view: ExecutionView<'_>, report: &WorkerReport<Item>) -> bool {
    is_capped_late_notification(view, report) || is_capped_retry_evidence(view, report)
}

enum UnackedReconcileOutcome<Item> {
    None,
    AcknowledgedPersisted(JobId),
    DroppedCapped(JobId),
    RetainedUnresolved { report: WorkerReport<Item>, seq: Option<JobReportSeq> },
}

fn max_stored_refusals(stored_refusals: &BTreeMap<JobId, u32>) -> usize {
    stored_refusals.values().max().map_or(0, |&count| count as usize)
}

fn coordinator_refusal_room(
    stored_refusals: &BTreeMap<JobId, u32>,
    view: ExecutionView<'_>,
    job: JobId,
) -> RefusalRoom {
    let log = view.event_log();
    refusal_room(
        stored_refusals.get(&job).copied().unwrap_or(0),
        log.rejected().len(),
        log.max_events().as_usize(),
    )
}

fn record_stored_refusal(
    stored_refusals: &mut BTreeMap<JobId, u32>,
    job: JobId,
    reason: &ReportRefusalReason,
) {
    if !matches!(
        reason,
        ReportRefusalReason::RepeatedAcceptedId(_) | ReportRefusalReason::RepeatedRejectedId(_)
    ) {
        let count = stored_refusals.entry(job).or_insert(0);
        *count = count.saturating_add(1);
    }
}

fn record_watched_job(
    recovered_jobs: &mut BTreeSet<JobId>,
    owned_jobs: &mut BTreeSet<JobId>,
    job: JobId,
    is_owned: bool,
) {
    let _ = recovered_jobs.insert(job);
    if is_owned {
        let _ = owned_jobs.insert(job);
    }
}

fn merge_worker_cursor(stored: Option<JobReportCursor>, next: JobReportCursor) -> JobReportCursor {
    stored.map_or(next, |stored| stored.max_cursor(next))
}

fn drop_report_disposition(job: JobId, held: HeldReport, capped: bool) -> Option<SettledReport> {
    match held.fate(capped) {
        HeldReportFate::Queue | HeldReportFate::LeaveHeld => None,
        HeldReportFate::ForgetReused(seq) => {
            Some(SettledReport::Processed(TickOutcome::ReportDropped {
                job,
                cause: ReportDropCause::NumberUsed { seq, other_recorded: true },
            }))
        }
        HeldReportFate::ForgetUsed(seq) => {
            Some(SettledReport::Processed(TickOutcome::ReportDropped {
                job,
                cause: ReportDropCause::NumberUsed { seq, other_recorded: false },
            }))
        }
        HeldReportFate::ForgetProcessed | HeldReportFate::ForgetCapped => {
            Some(SettledReport::Dropped)
        }
    }
}

fn unsequenced_report_waits_in_queue<Item: PartialEq>(
    report: &WorkerReport<Item>,
    pending_reports: &VecDeque<PendingWorkerReport<Item>>,
) -> bool {
    matches!(report, WorkerReport::RetryEvidence { .. } | WorkerReport::InDoubt { .. })
        && pending_reports.iter().any(|pending| pending.seq.is_none() && pending.report == *report)
}

fn in_doubt_held_report(view: ExecutionView<'_>, job: JobId) -> HeldReport {
    // If the coordinator marked the job in doubt, the log does not prove the worker
    // already reported it, so keep the worker report for explicit refusal recording.
    let last = last_phase_change(view.event_log().accepted(), job);
    HeldReport::Doubt {
        in_doubt: last.is_some_and(|event| matches!(event.payload(), Fact::JobInDoubt { .. })),
        by_worker: last.is_some_and(|event| *event.id().producer() == WORKER_PRODUCER.as_u16()),
    }
}

fn is_capped_numbered_behind_pending<Item>(
    report_job: JobId,
    seq: Option<JobReportSeq>,
    pending_reports: &VecDeque<PendingWorkerReport<Item>>,
) -> bool {
    seq.is_some() && pending_reports.iter().any(|older| older.report.job_id() == report_job)
}

fn reconcile_persisted_unacknowledged_report<
    Item: Clone + Eq + Hash + ContextItemBytes,
    S: EventLogStore,
    P: PatternCatalog<CapabilityId, GuardTag>,
    W: WorkerPort<Item>,
>(
    persisted: &mut PersistedState<S>,
    catalog: &P,
    contexts: &ContextStore<Item>,
    in_memory_metadata: &BTreeMap<EventId, AcceptedReportMetadata>,
    in_memory_reports: &BTreeMap<EventId, WorkerReport<Item>>,
    pending_reports: &VecDeque<PendingWorkerReport<Item>>,
    worker: &mut W,
) -> Result<UnackedReconcileOutcome<Item>, RuntimeError> {
    let Some(report) = worker.unacknowledged_report() else {
        return Ok(UnackedReconcileOutcome::None);
    };
    let report = normalize_worker_report(report);
    let seq = worker.unacknowledged_report_seq();
    let held = if let Some(seq) = seq {
        sequenced_report(persisted, in_memory_metadata, &report, seq)
    } else if unsequenced_report_waits_in_queue(&report, pending_reports) {
        HeldReport::WaitsInQueue
    } else if let WorkerReport::InDoubt { job } = report {
        in_doubt_held_report(persisted.view(), job)
    } else {
        HeldReport::Unsequenced {
            recorded: is_unacknowledged_report_already_persisted(
                persisted,
                catalog,
                contexts,
                in_memory_metadata,
                in_memory_reports,
                &report,
            ),
        }
    };
    let outcome = match held.fate(is_capped_droppable_report(persisted.view(), &report)) {
        HeldReportFate::LeaveHeld => return Ok(UnackedReconcileOutcome::None),
        // The next tick settles a reused-number report and reports `TickOutcome::ReportDropped`.
        HeldReportFate::Queue | HeldReportFate::ForgetReused(_) => {
            return Ok(UnackedReconcileOutcome::RetainedUnresolved { report, seq });
        }
        HeldReportFate::ForgetProcessed | HeldReportFate::ForgetUsed(_) => {
            UnackedReconcileOutcome::AcknowledgedPersisted(report.job_id())
        }
        // A capped numbered report waits behind older pending reports for the same job so it
        // cannot advance the cursor past them.
        HeldReportFate::ForgetCapped
            if is_capped_numbered_behind_pending(report.job_id(), seq, pending_reports) =>
        {
            return Ok(UnackedReconcileOutcome::RetainedUnresolved { report, seq });
        }
        HeldReportFate::ForgetCapped => UnackedReconcileOutcome::DroppedCapped(report.job_id()),
    };
    let settled = persisted.settle_without_event(&report, seq)?;
    acknowledge(worker, &report, settled);
    Ok(outcome)
}

/// Deterministic byte sink for canonical domain-separated FNV-1a-128 digests.
///
/// Intentionally does **not** implement [`core::hash::Hasher`] so durable
/// runtime digests can never silently depend on unstable Rust `std::hash::Hash`
/// representations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalDigestEncoder {
    state: u128,
}

impl Default for CanonicalDigestEncoder {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl CanonicalDigestEncoder {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

    /// Construct a fresh encoder initialized to the FNV-1a-128 offset basis.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { state: Self::OFFSET_BASIS }
    }

    /// Feed raw bytes directly into the FNV-1a-128 state.
    #[inline]
    pub fn write_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.state ^= u128::from(byte);
            self.state = self.state.wrapping_mul(Self::PRIME);
        }
    }

    /// Feed a single `u8` tag or byte.
    #[inline]
    pub fn write_u8(&mut self, value: u8) {
        self.write_bytes(&[value]);
    }

    /// Feed a little-endian `u16`.
    #[inline]
    pub fn write_u16(&mut self, value: u16) {
        self.write_bytes(&value.to_le_bytes());
    }

    /// Feed a little-endian `u64`.
    #[inline]
    pub fn write_u64(&mut self, value: u64) {
        self.write_bytes(&value.to_le_bytes());
    }

    /// Feed a platform-independent `u64` length prefix.
    #[inline]
    pub fn write_len(&mut self, len: usize) {
        self.write_u64(u64::try_from(len).unwrap_or(u64::MAX));
    }

    /// Feed a length-prefixed byte slice.
    #[inline]
    pub fn write_len_prefixed_bytes(&mut self, bytes: &[u8]) {
        self.write_len(bytes.len());
        self.write_bytes(bytes);
    }

    /// Feed a length-prefixed UTF-8 string slice.
    #[inline]
    pub fn write_str(&mut self, value: &str) {
        self.write_len_prefixed_bytes(value.as_bytes());
    }

    /// Feed a context item's deterministic canonical bytes via [`ContextItemBytes`].
    #[inline]
    pub fn write_context_item<Item: ContextItemBytes + ?Sized>(&mut self, item: &Item) {
        item.feed_canonical_bytes(&mut |bytes| self.write_bytes(bytes));
    }

    /// Feed a [`RetrySafetyEvidence`] value using its closed canonical tag and witness ID.
    #[inline]
    pub fn write_retry_safety_evidence(&mut self, evidence: RetrySafetyEvidence) {
        let kind_tag = match evidence.kind() {
            RetrySafetyKind::TypedSemantics => 0u8,
            RetrySafetyKind::ExplicitPolicy => 1u8,
        };
        self.write_u8(kind_tag);
        self.write_u64(evidence.witness_id().as_u64());
    }

    /// Feed a [`FailureKind`] value using its closed canonical discriminant tag.
    #[inline]
    pub fn write_failure_kind(&mut self, reason: FailureKind) {
        let kind_tag = match reason {
            FailureKind::CapabilityError => 0u8,
            FailureKind::ValidationRejected => 1u8,
            FailureKind::TimedOut => 2u8,
            FailureKind::Cancelled => 3u8,
        };
        self.write_u8(kind_tag);
    }

    /// Finalize the 128-bit digest state as a raw `u128`.
    #[inline]
    #[must_use]
    pub const fn finish_u128(&self) -> u128 {
        self.state
    }

    const fn finish_session_origin_digest(&self) -> SessionOriginDigest {
        SessionOriginDigest::from_u128(self.state)
    }
}

fn compute_worker_report_digest<Item: ContextItemBytes>(
    report: &WorkerReport<Item>,
) -> WorkerReportDigest {
    let mut encoder = CanonicalDigestEncoder::new();
    encoder.write_bytes(b"symbiote:worker-report:v2");
    match report {
        WorkerReport::Started { job } => {
            encoder.write_u8(0);
            encoder.write_u64(job.as_u64());
        }
        WorkerReport::InDoubt { job } => {
            encoder.write_u8(1);
            encoder.write_u64(job.as_u64());
        }
        WorkerReport::Reconciled { job } => {
            encoder.write_u8(2);
            encoder.write_u64(job.as_u64());
        }
        WorkerReport::RetryEvidence { job, evidence } => {
            encoder.write_u8(3);
            encoder.write_u64(job.as_u64());
            encoder.write_retry_safety_evidence(*evidence);
        }
        WorkerReport::CancelAcknowledged { job, cancel_event } => {
            encoder.write_u8(5);
            encoder.write_u64(job.as_u64());
            encoder.write_u16(*cancel_event.producer());
            encoder.write_u64(*cancel_event.seq());
        }
        WorkerReport::Succeeded { job, outcome, context_delta, expansion } => {
            encoder.write_u8(6);
            encoder.write_u64(job.as_u64());
            encoder.write_u16(outcome.as_u16());
            encoder.write_len(context_delta.len());
            for (idx, item) in context_delta.iter().enumerate() {
                encoder.write_len(idx);
                encoder.write_context_item(item);
                encoder.write_u8(0xff);
            }
            match expansion {
                None => encoder.write_u8(0),
                Some(ExpansionProposal::Inline(workflow)) => {
                    encoder.write_u8(1);
                    encode_workflow_net(&mut encoder, workflow);
                }
                Some(ExpansionProposal::PatternRef { id, version }) => {
                    encoder.write_u8(2);
                    encoder.write_str(id.as_str());
                    match version {
                        None => encoder.write_u8(0),
                        Some(ver) => {
                            encoder.write_u8(1);
                            encoder.write_u16(ver.as_u16());
                        }
                    }
                }
            }
        }
        WorkerReport::Failed { job, reason } => {
            encoder.write_u8(7);
            encoder.write_u64(job.as_u64());
            encoder.write_failure_kind(*reason);
        }
        WorkerReport::LateNotification { job, detail } => {
            encoder.write_u8(8);
            encoder.write_u64(job.as_u64());
            encoder.write_str(detail);
        }
    }
    WorkerReportDigest::from_u128(encoder.finish_u128())
}

fn encode_workflow_net(
    encoder: &mut CanonicalDigestEncoder,
    workflow: &WorkflowNet<CapabilityId, GuardTag>,
) {
    encoder.write_u16(workflow.entry().as_u16());
    encoder.write_u16(workflow.exit().as_u16());
    encoder.write_len(workflow.terminals().len());
    for place in workflow.terminals() {
        encoder.write_u16(place.as_u16());
    }
    encoder.write_len(workflow.net().places().len());
    for place in workflow.net().places() {
        encoder.write_u16(place.as_u16());
    }
    encoder.write_len(workflow.net().transitions().len());
    for transition in workflow.net().transitions() {
        encoder.write_u16(transition.id().as_u16());
        encoder.write_len(transition.inputs().len());
        for port in transition.inputs() {
            encoder.write_u16(port.place().as_u16());
            let kind_tag = match port.kind() {
                PortKind::Dependency => 0u8,
                PortKind::Control => 1u8,
            };
            encoder.write_u8(kind_tag);
            match port.guard() {
                None => encoder.write_u8(0),
                Some(tag) => {
                    encoder.write_u8(1);
                    encoder.write_u16(tag.as_u16());
                }
            }
        }
        encoder.write_len(transition.outputs().len());
        for place in transition.outputs() {
            encoder.write_u16(place.as_u16());
        }
        match transition.body() {
            TransitionBody::Atomic(cap) => {
                encoder.write_u8(0);
                encoder.write_u16(cap.as_u16());
            }
            TransitionBody::Composite(child) => {
                encoder.write_u8(1);
                encode_workflow_net(encoder, child);
            }
        }
    }
}

fn derive_session_identity<'a, Item: ContextItemBytes>(
    view: ExecutionView<'_>,
    contexts: &'a ContextStore<Item>,
) -> Option<(SessionBinding, ContextId, &'a Context<Item>)> {
    for accepted in view.event_log().accepted() {
        if let Fact::SessionStarted {
            session,
            workflow,
            initial_context_id,
            entry_outcome,
            run_salt,
            ..
        } = accepted.payload()
        {
            let initial_context = contexts.get(*initial_context_id)?;
            let mut encoder = CanonicalDigestEncoder::new();
            encoder.write_bytes(b"symbiote:session-binding:v2");
            encoder.write_u16(*accepted.id().producer());
            encoder.write_u64(*accepted.id().seq());
            encoder.write_u64(session.as_u64());
            encoder.write_u16(entry_outcome.as_u16());
            encoder.write_u64(initial_context_id.as_u64());
            encoder.write_len(initial_context.items().len());
            for (idx, item) in initial_context.items().iter().enumerate() {
                encoder.write_len(idx);
                encoder.write_context_item(item);
                encoder.write_u8(0xff);
            }
            encode_workflow_net(&mut encoder, workflow);
            let base_digest = encoder.finish_session_origin_digest();
            let digest = match run_salt {
                Some(salt) => base_digest.with_run_salt(*salt),
                None => base_digest,
            };
            return Some((
                SessionBinding::new(*session, digest),
                *initial_context_id,
                initial_context,
            ));
        }
    }
    None
}

fn check_worker_binding_compatible<Item: PartialEq, W: WorkerPort<Item>>(
    worker: &W,
    expected: Option<(SessionBinding, &Context<Item>)>,
) -> Result<(), RuntimeError> {
    match expected {
        None => match worker.session_binding() {
            Some(actual) => Err(RuntimeError::WorkerSessionMismatch { expected: None, actual }),
            None => {
                if worker.retention_state().has_retained_work()
                    || worker.session_initial_context().is_some()
                {
                    Err(RuntimeError::DirtyUnboundWorker { expected: None })
                } else {
                    Ok(())
                }
            }
        },
        Some((expected_binding, initial_context)) => worker
            .verify_session_binding_with_context(expected_binding, initial_context)
            .map_err(|err| match err {
                WorkerSessionError::AlreadyBound(actual) => {
                    RuntimeError::WorkerSessionMismatch { expected: Some(expected_binding), actual }
                }
                WorkerSessionError::DirtyUnbound => {
                    RuntimeError::DirtyUnboundWorker { expected: Some(expected_binding) }
                }
            }),
    }
}

fn verify_or_bind_worker<Item: PartialEq, W: WorkerPort<Item>>(
    worker: &mut W,
    expected: Option<(SessionBinding, &Context<Item>)>,
) -> Result<(), RuntimeError> {
    check_worker_binding_compatible(worker, expected)?;
    if let Some((expected_binding, initial_context)) = expected {
        if let Err(err) = worker.bind_session_with_context(expected_binding, initial_context) {
            return Err(match err {
                WorkerSessionError::AlreadyBound(actual) => {
                    RuntimeError::WorkerSessionMismatch { expected: Some(expected_binding), actual }
                }
                WorkerSessionError::DirtyUnbound => {
                    RuntimeError::DirtyUnboundWorker { expected: Some(expected_binding) }
                }
            });
        }
        if let Some(actual) = worker.session_binding()
            && actual != expected_binding
        {
            return Err(RuntimeError::WorkerSessionMismatch {
                expected: Some(expected_binding),
                actual,
            });
        }
        if let Some(actual_ctx) = worker.session_initial_context()
            && actual_ctx != initial_context
        {
            return Err(RuntimeError::WorkerSessionMismatch {
                expected: Some(expected_binding),
                actual: worker.session_binding().unwrap_or(expected_binding),
            });
        }
    }
    Ok(())
}

fn verify_recovered_contexts_against_sink<Item, C: ContextStoreSink<Item>>(
    view: ExecutionView<'_>,
    contexts: &ContextStore<Item>,
    context_sink: &mut C,
) -> Result<(), RuntimeError> {
    let mut referenced = Vec::new();
    for accepted in view.event_log().accepted() {
        collect_fact_context_ids(accepted.payload(), &mut referenced);
    }
    for ctx_id in referenced {
        let Some(context) = contexts.get(ctx_id) else {
            return Err(RuntimeError::IncompleteContextRecovery(ctx_id));
        };
        context_sink.ensure_persisted(ctx_id, context).map_err(RuntimeError::Store)?;
    }
    Ok(())
}

fn collect_fact_context_ids(fact: &Fact, out: &mut Vec<ContextId>) {
    match fact {
        Fact::SessionStarted { initial_context_id, .. } => out.push(*initial_context_id),
        Fact::SessionCompleted { head_context_id, .. } => out.push(*head_context_id),
        Fact::ContextUpdated { context_id, .. } => out.push(*context_id),
        Fact::JobCreated { input_tokens, .. } => {
            out.extend(input_tokens.iter().map(|(_, token)| *token.data()));
        }
        Fact::CompositeEntered { consumed_tokens, entry_context_id, .. } => {
            out.extend(consumed_tokens.iter().map(|token| *token.data()));
            out.push(*entry_context_id);
        }
        Fact::CompositeEntryRejected { consumed_tokens, .. } => {
            out.extend(consumed_tokens.iter().map(|token| *token.data()));
        }
        Fact::CompositeExited { exit_token, .. } => out.push(*exit_token.data()),
        Fact::JobSucceeded { output_context_id, .. } => out.push(*output_context_id),
        Fact::SessionCancelled { .. }
        | Fact::JobSubmitted { .. }
        | Fact::JobRunning { .. }
        | Fact::JobInDoubt { .. }
        | Fact::RetryEvidenceRecorded { .. }
        | Fact::JobRetried { .. }
        | Fact::CancelRequested { .. }
        | Fact::CancelAcknowledged { .. }
        | Fact::JobFailed { .. }
        | Fact::JobCancelled { .. }
        | Fact::LateNotificationRecorded { .. }
        | Fact::SpliceAdmitted { .. }
        | Fact::SpliceRejected { .. }
        | Fact::AdmissionsPaused { .. }
        | Fact::AdmissionsResumed { .. }
        | Fact::SteeringGuidanceQueued { .. } => {}
    }
}

fn normalize_worker_report<Item>(mut report: WorkerReport<Item>) -> WorkerReport<Item> {
    if let WorkerReport::LateNotification { detail, .. } = &mut report
        && detail.len() > MAX_LATE_NOTIFICATION_DETAIL_BYTES
    {
        let cut = detail.floor_char_boundary(MAX_LATE_NOTIFICATION_DETAIL_BYTES);
        detail.truncate(cut);
    }
    report
}

fn translate_worker_report<Item, S, P, C>(
    persisted: &PersistedState<S>,
    catalog: &P,
    contexts: &mut ContextStore<Item>,
    context_sink: &mut C,
    report: &WorkerReport<Item>,
) -> Result<(Command, Option<(PatternId, PatternVersion)>), RuntimeError>
where
    Item: Clone + Eq + Hash + ContextItemBytes,
    P: PatternCatalog<CapabilityId, GuardTag>,
    C: ContextStoreSink<Item>,
{
    match report {
        WorkerReport::Started { job } => Ok((Command::MarkRunning { job: *job }, None)),
        WorkerReport::InDoubt { job } => Ok((Command::MarkInDoubt { job: *job }, None)),
        WorkerReport::Reconciled { job } => Ok((Command::ReconcileRunning { job: *job }, None)),
        WorkerReport::RetryEvidence { job, evidence } => {
            Ok((Command::RecordRetryEvidence { job: *job, evidence: *evidence }, None))
        }
        WorkerReport::CancelAcknowledged { job, cancel_event } => {
            Ok((Command::AcknowledgeCancel { job: *job, cancel_event: *cancel_event }, None))
        }
        WorkerReport::Failed { job, reason } => {
            if persisted.view().job(*job).is_some_and(|rec| rec.phase() == JobPhase::Created) {
                // Workers only observe admitted Jobs; route premature Created failures
                // to a kernel-refused transition so EventId rejection persists cleanly
                // without killing undispatched work.
                Ok((Command::MarkRunning { job: *job }, None))
            } else {
                Ok((Command::ReportFailure { job: *job, reason: *reason }, None))
            }
        }
        WorkerReport::LateNotification { job, detail } => {
            Ok((Command::RecordLateNotification { job: *job, detail: detail.clone() }, None))
        }
        WorkerReport::Succeeded { job, outcome, context_delta, expansion } => {
            translate_succeeded_worker_report(
                persisted,
                catalog,
                contexts,
                context_sink,
                *job,
                *outcome,
                context_delta,
                expansion.as_ref(),
            )
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper separating Succeeded translation from general worker report dispatch"
)]
fn translate_succeeded_worker_report<Item, S, P, C>(
    persisted: &PersistedState<S>,
    catalog: &P,
    contexts: &mut ContextStore<Item>,
    context_sink: &mut C,
    job: JobId,
    outcome: GuardTag,
    context_delta: &[Item],
    expansion: Option<&ExpansionProposal>,
) -> Result<(Command, Option<(PatternId, PatternVersion)>), RuntimeError>
where
    Item: Clone + Eq + Hash + ContextItemBytes,
    P: PatternCatalog<CapabilityId, GuardTag>,
    C: ContextStoreSink<Item>,
{
    if persisted.view().job(job).is_none_or(|rec| rec.phase() != JobPhase::Running) {
        return Ok((
            Command::ReportSuccess {
                job,
                outcome,
                output_context_id: ContextId::const_new::<1>(),
                proposed_expansion: None,
            },
            None,
        ));
    }

    let (proposed_expansion, resolved_pattern) = match expansion {
        None => (None, None),
        Some(proposal) => {
            let Some((wf, resolved_pat)) = proposal.resolve_with_pattern(catalog) else {
                return Ok((
                    Command::ReportFailure { job, reason: FailureKind::ValidationRejected },
                    None,
                ));
            };
            (Some(wf), resolved_pat)
        }
    };

    let input = match persisted.derive_effective_input(job, contexts) {
        Ok(input) => input,
        Err(KernelError::Context(
            ContextError::LimitExceeded | ContextError::ByteLimitExceeded,
        )) => {
            return Ok((
                Command::ReportFailure { job, reason: FailureKind::ValidationRejected },
                None,
            ));
        }
        Err(err) => return Err(RuntimeError::Kernel(err)),
    };
    let Ok(extended) = input.context().extend(context_delta) else {
        return Ok((Command::ReportFailure { job, reason: FailureKind::ValidationRejected }, None));
    };
    let output_context_id = match contexts
        .intern_with_persist(extended, |id, ctx| context_sink.persist_context(id, ctx))
    {
        Ok(inner) => inner.map_err(RuntimeError::Context)?,
        Err(err) if err.is_permanent_record_error() => {
            return Ok((
                Command::ReportFailure { job, reason: FailureKind::ValidationRejected },
                None,
            ));
        }
        Err(err) => return Err(RuntimeError::Store(err)),
    };
    contexts.get(output_context_id).map_or(Ok(()), |stored| {
        context_sink.ensure_persisted(output_context_id, stored).map_err(RuntimeError::Store)
    })?;

    Ok((
        Command::ReportSuccess { job, outcome, output_context_id, proposed_expansion },
        resolved_pattern,
    ))
}

#[cfg(test)]
#[path = "../tests/unit/coordinator.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/coordinator.rs"]
mod proptests;
